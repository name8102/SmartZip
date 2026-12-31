use super::*;
use smartzip_config::StateMode;
use smartzip_db::{
    known_archives::KnownArchiveRepository, password::PasswordRepository, sample_hash, SmartZipDb,
};
use smartzip_passwords::{
    PasswordCandidate, PasswordCandidateRequest, PasswordService, PasswordSource,
};

pub(crate) struct Memory {
    db: SmartZipDb,
    policy: smartzip_config::Passwords,
    state: smartzip_config::State,
}

impl Memory {
    pub(crate) fn open(
        cli: &crate::Cli,
        default_db: bool,
    ) -> Result<Option<Self>, Box<dyn std::error::Error>> {
        let (state, policy) = if default_db {
            if cli.db.is_some() || cli.stateless {
                return Err("--default-db conflicts with --db or --stateless".into());
            }
            let (selected, _) = crate::config_selection(cli)?;
            let config = smartzip_config::ResolvedConfig::load(selected.as_deref())?.values;
            (config.state, config.passwords)
        } else if cli.db.is_some() && !cli.stateless {
            (
                smartzip_config::State {
                    database: cli.db.clone(),
                    ..Default::default()
                },
                Default::default(),
            )
        } else {
            return Ok(None);
        };
        if state.mode == StateMode::Off {
            return Ok(None);
        }
        let db = crate::open_state_db(cli.shared_db, state.database.clone(), state.mode)?;
        Ok(Some(Self { db, policy, state }))
    }

    fn passwords(&self) -> PasswordService<'_> {
        PasswordService::configured(
            Some(PasswordRepository::new(self.db.connection())),
            self.policy.clone(),
            self.state.mode,
        )
    }

    fn archive(&self) -> KnownArchiveRepository<'_> {
        KnownArchiveRepository::new(self.db.connection())
    }
}

#[derive(Default)]
pub(super) struct Credentials {
    identity: Option<(String, i64)>,
    pub encoding: Option<String>,
    current: Option<PasswordCandidate>,
    pending: Option<std::vec::IntoIter<PasswordCandidate>>,
    save: bool,
}

impl Credentials {
    pub fn load(
        memory: Option<&Memory>,
        inputs: &[PathBuf],
        password: Option<String>,
        save: bool,
    ) -> WireResult<Self> {
        if password
            .as_ref()
            .is_some_and(|p| p.is_empty() || p.len() > 2048 || p.contains(['\n', '\r', '\0']))
        {
            return Err("invalid_request");
        }
        let mut result = Self {
            save,
            ..Default::default()
        };
        if let Some(value) = password {
            result.current = Some(PasswordCandidate {
                id: None,
                value,
                source: PasswordSource::Manual,
            });
        }
        let Some(memory) = memory else {
            if save {
                return Err("unsupported");
            }
            return Ok(result);
        };
        if result.current.is_some() && !memory.passwords().allows_prompt() {
            return Err("unsupported");
        }
        if save && (memory.state.mode != StateMode::ReadWrite || !memory.policy.save_success) {
            return Err("unsupported");
        }
        if memory.state.known_files != StateMode::Off {
            let fingerprint = if inputs.len() > 1 {
                sample_hash::sample_hash_volumes(inputs)
            } else {
                sample_hash::sample_hash(&inputs[0])
            };
            result.identity =
                fingerprint.and_then(|(hash, size)| Some((hash, i64::try_from(size).ok()?)));
            if let Some((hash, size)) = &result.identity {
                let repo = memory.archive();
                result.encoding = repo
                    .find(hash, *size)
                    .map_err(|_| "io")?
                    .and_then(|r| r.confirmed_encoding)
                    .filter(|s| smartzip_encoding::supported(s));
            }
        }
        Ok(result)
    }

    // Never attach a selected payload's evidence to the entire carrier.
    pub fn bind(&mut self, input: &smartzip_core::ArchiveInput) {
        if self.identity.is_some() && (input.offset != 0 || input.length.is_some()) {
            self.identity =
                sample_hash::sample_hash_segment(&input.path, input.offset, input.length)
                    .and_then(|(hash, size)| Some((hash, i64::try_from(size).ok()?)));
        }
    }

    pub fn password(&self) -> Option<String> {
        self.current.as_ref().map(|key| key.value.clone())
    }

    // Load only on a real challenge. A catalog can stay open indefinitely;
    // only the active credential survives the operation that needed it.
    pub fn finish_attempts(&mut self) {
        self.pending = None;
    }

    pub fn has_next(&mut self, memory: Option<&Memory>) -> WireResult<bool> {
        let Some(memory) = memory else {
            return Ok(false);
        };
        // An explicit credential must succeed on its own merits.
        if self
            .current
            .as_ref()
            .is_some_and(|key| key.source == PasswordSource::Manual)
        {
            return Ok(false);
        }
        if let Some(pending) = &self.pending {
            return Ok(pending.len() != 0);
        }
        let passwords = memory.passwords();
        let mut keys = Vec::new();
        let mut seen = std::collections::HashSet::new();
        if let Some(id) = self.current.as_ref().and_then(|key| key.id) {
            seen.insert(id);
        }
        if let Some((hash, size)) = &self.identity {
            for id in memory
                .archive()
                .password_ids(hash, *size)
                .map_err(|_| "io")?
            {
                if !seen.contains(&id) {
                    if let Some(key) = passwords.candidate_by_id(id).map_err(|_| "io")? {
                        seen.insert(id);
                        keys.push(key);
                    }
                }
            }
        }
        keys.extend(
            passwords
                .ranked_candidates(PasswordCandidateRequest {
                    manual: vec![],
                    include_empty: false,
                })
                .map_err(|_| "io")?
                .into_iter()
                .filter(|k| k.id.is_some_and(|id| !seen.contains(&id))),
        );
        let more = !keys.is_empty();
        self.pending = Some(keys.into_iter());
        Ok(more)
    }

    pub fn next(
        &mut self,
        memory: Option<&Memory>,
        cancel: &CancellationToken,
    ) -> WireResult<String> {
        if cancel.is_cancelled() {
            return Err("cancelled");
        }
        if !self.has_next(memory)? {
            return Err("password_required");
        }
        self.current = self.pending.as_mut().and_then(Iterator::next);
        self.password().ok_or("password_required")
    }

    pub fn verified(&mut self, memory: Option<&Memory>) -> WireResult<()> {
        if !self.save {
            return Ok(());
        }
        let (Some(memory), Some(key)) = (memory, &self.current) else {
            return Ok(());
        };
        if let Some(id) = memory.passwords().record_success(key).map_err(|_| "io")? {
            if let Some((hash, size)) = &self.identity {
                if memory.state.known_files == StateMode::ReadWrite {
                    memory
                        .archive()
                        .remember_passwords(hash, *size, &[id])
                        .map_err(|_| "io")?;
                }
            }
        }
        self.save = false;
        Ok(())
    }

    pub fn confirm_encoding(&self, memory: Option<&Memory>, encoding: &str) -> WireResult<()> {
        if let (Some(memory), Some((hash, size))) = (memory, &self.identity) {
            if memory.state.mode == StateMode::ReadWrite
                && memory.state.known_files == StateMode::ReadWrite
                && smartzip_encoding::supported(encoding)
            {
                memory
                    .archive()
                    .remember_encoding(hash, *size, encoding)
                    .map_err(|_| "io")?;
            }
        }
        Ok(())
    }
}
