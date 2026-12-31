//! CLI spelling only. The actual previews and corrections are SDK operations.
use smartzip_core::EncodingMode;
use smartzip_core::NameRules;
use smartzip_encoding::NameTransform;
use std::{
    fs::File,
    io::{self, Read, Write},
    path::PathBuf,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Default, clap::Args)]
#[group(id = "name_changes", multiple = true)]
pub(super) struct Changes {
    /// Decode a ZIP member by original index: INDEX=CODEC. Repeatable.
    #[arg(long)]
    decode_name: Vec<String>,
    /// Undo a wrong decoding losslessly: INDEX=FROM:TO. Repeatable.
    #[arg(long)]
    repair_name: Vec<String>,
    /// Load index-scoped corrections saved by enc.
    #[arg(long)]
    name_rules: Option<PathBuf>,
}

impl Changes {
    pub(super) fn empty(&self) -> bool {
        self.decode_name.is_empty() && self.repair_name.is_empty() && self.name_rules.is_none()
    }
    pub(super) fn rules(&self, default: Option<String>) -> Result<NameRules> {
        let mut rules: NameRules = if let Some(path) = &self.name_rules {
            let file = File::open(path)?;
            if file.metadata()?.len() > 16 * 1024 * 1024 {
                return Err("name rules file too large".into());
            }
            let rules: NameRules = serde_json::from_reader(file.take(16 * 1024 * 1024 + 1))?;
            if rules.catalog_id.is_none() {
                return Err("name rules lack a catalog version; regenerate them with enc".into());
            }
            rules
        } else {
            NameRules::default()
        };
        if default.is_some() {
            rules.default = default;
        }
        for value in &self.decode_name {
            let (i, codec) = value.split_once('=').ok_or("expected INDEX=CODEC")?;
            rules.overrides.insert(
                i.parse()?,
                NameTransform::Decode {
                    encoding: codec.into(),
                },
            );
        }
        for value in &self.repair_name {
            let (i, pair) = value.split_once('=').ok_or("expected INDEX=FROM:TO")?;
            let (from, to) = pair.split_once(':').ok_or("expected INDEX=FROM:TO")?;
            rules.overrides.insert(
                i.parse()?,
                NameTransform::Repair {
                    from: from.into(),
                    to: to.into(),
                },
            );
        }
        if !rules.valid_for(usize::MAX) {
            return Err("unknown encoding in name rules".into());
        }
        Ok(rules)
    }
    pub(super) fn mode(&self, requested: EncodingMode, roots: usize) -> Result<EncodingMode> {
        if self.empty() {
            return Ok(requested);
        }
        if roots != 1 {
            return Err("scoped name rules require exactly one archive".into());
        }
        let default = if let EncodingMode::Override(codec) = requested {
            Some(codec)
        } else {
            None
        };
        Ok(EncodingMode::PerMember(self.rules(default)?))
    }
}

#[derive(Debug, clap::Args)]
pub(super) struct Preview {
    /// Inspect one physical archive from the payloads returned by detect.
    #[arg(long)]
    pub(super) payload: Option<String>,
    #[command(flatten)]
    changes: Changes,
    /// Set the default codec for unmarked legacy names.
    #[arg(long)]
    encoding: Option<String>,
    /// Inspect these original indices instead of a representative sample.
    #[arg(long, value_delimiter = ',')]
    index: Vec<u32>,
    /// Include every entry in the detailed comparison.
    #[arg(long, conflicts_with = "index")]
    all: bool,
    /// Show all reversible reinterpretations, even for apparently clean text.
    #[arg(long)]
    explore_repairs: bool,
    /// Save only codec rules (no names, secrets or archive paths); never overwrite.
    #[arg(long)]
    save_name_rules: Option<PathBuf>,
    /// Read a known input password from one line of stdin.
    #[arg(long)]
    password_stdin: bool,
}
impl Preview {
    pub(super) fn password(&self) -> Result<Option<String>> {
        if !self.password_stdin {
            return Ok(None);
        }
        let mut value = String::new();
        if io::stdin().read_line(&mut value)? == 0 {
            return Err("expected one line on stdin".into());
        }
        Ok(Some(value.trim_end_matches(['\r', '\n']).to_owned()))
    }

    pub(super) fn render(
        &self,
        opened: &smartzip_archive::session::OpenCatalog,
        json: bool,
    ) -> Result<()> {
        let result = opened.listing();
        if result.format != Some(smartzip_core::ArchiveFormat::Zip) {
            if !self.changes.empty() || self.encoding.is_some() || self.save_name_rules.is_some() {
                return Err("name rules require ZIP metadata".into());
            }
            let count = result.entries.len();
            let mut samples = Vec::new();
            let indices = if self.index.is_empty() {
                (0..if self.all { count } else { count.min(8) })
                    .map(|i| i as u32)
                    .collect()
            } else {
                self.index.clone()
            };
            for index in indices {
                let entry = result
                    .entries
                    .get(index as usize)
                    .ok_or("unknown member index")?;
                let name = entry.path.to_string_lossy();
                if json {
                    samples.push(
                        serde_json::json!({"index":index,"encoding":"backend","selected":name}),
                    );
                } else {
                    println!("#{index} {name:?}");
                }
            }
            if json {
                println!(
                    "{}",
                    serde_json::json!({"count":count,"samples":samples,"rules":null})
                );
            }
            return Ok(());
        }
        let catalog = opened
            .session()
            .ok_or("ZIP metadata requires a native session")?
            .name_catalog()?;
        let mut rules = self.changes.rules(
            self.encoding
                .clone()
                .filter(|s| !s.eq_ignore_ascii_case("auto")),
        )?;
        catalog.check(&rules)?;
        rules.catalog_id = Some(catalog.id().into());
        let mut indices = if self.all {
            (0..catalog.len() as u32).collect()
        } else if self.index.is_empty() {
            catalog.representative(8)
        } else {
            self.index.clone()
        };
        let mut unique = std::collections::HashSet::new();
        if !self.all {
            indices.extend(rules.overrides.keys().copied());
            indices.retain(|i| unique.insert(*i));
        }
        if indices.iter().any(|&i| i as usize >= catalog.len()) {
            return Err("unknown ZIP member index".into());
        }
        let search = if self.explore_repairs {
            smartzip_encoding::Search::Explore
        } else {
            smartzip_encoding::Search::Suggested
        };
        let mut out = io::BufWriter::new(io::stdout().lock());
        if json {
            write!(out, "{{\"count\":{},\"rules\":", catalog.len())?;
            serde_json::to_writer(&mut out, &rules)?;
            out.write_all(b",\"samples\":[")?;
        }
        for (pos, i) in indices.into_iter().enumerate() {
            let preview = catalog.preview(i, &rules, search)?;
            if json {
                if pos > 0 {
                    out.write_all(b",")?;
                }
                let raw = catalog.raw(i).unwrap();
                let mut value = serde_json::to_value(preview)?;
                let mut hex = String::with_capacity(2 * raw.len());
                for b in raw {
                    use std::fmt::Write;
                    write!(&mut hex, "{b:02x}")?;
                }
                value["raw_hex"] = serde_json::Value::String(hex);
                serde_json::to_writer(&mut out, &value)?;
            } else {
                println!(
                    "#{i}  {}  {:.0}%  {:?}",
                    preview.encoding,
                    preview.confidence * 100.0,
                    preview.automatic
                );
                if let Some(profile) = preview.local_profile {
                    println!(
                        "  local CJK v{}  {}  score {:.2}  margin {:.2}",
                        preview.scorer_version, profile.encoding, profile.score, profile.margin
                    );
                }
                if preview.selected.as_ref() != Some(&preview.automatic) {
                    println!(
                        "  selected  {:?}",
                        preview.selected.as_deref().unwrap_or("<cannot decode>")
                    );
                }
                for candidate in preview.candidates {
                    if let NameTransform::Decode { encoding } = candidate.transform {
                        println!("  {encoding:14} {:?}", candidate.name)
                    }
                }
                for repair in preview.repairs {
                    if let NameTransform::Repair { from, to } = repair.transform {
                        println!("  --repair-name {i}={from}:{to}  {:?}", repair.name)
                    }
                }
            }
        }
        if let Some(path) = &self.save_name_rules {
            // Reject invalid rules before creating the file.
            for i in 0..catalog.len() {
                catalog.name(i as u32, &rules)?;
            }
            let mut file = File::create_new(path)?;
            serde_json::to_writer_pretty(&mut file, &rules)?;
            file.write_all(b"\n")?;
            file.sync_all()?;
        }
        if json {
            out.write_all(b"]}\n")?;
            out.flush()?;
        }
        Ok(())
    }
}
