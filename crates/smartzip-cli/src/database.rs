//! Maintenance never opens the configured database through the normal
//! read/write startup path: that would upgrade the original before copying it.
use super::{config_selection, Cli, Command, PlatformPaths, SmartZipDb};
use std::path::PathBuf;

#[derive(Debug, clap::Args)]
pub(super) struct Output {
    /// New file in an existing directory. The file will contain private data.
    destination: PathBuf,
    /// Report only the schema versions, size and whether sync is configured.
    #[arg(long)]
    pub(super) json: bool,
}

pub(super) fn run(cli: &Cli) -> Result<(), Box<dyn std::error::Error>> {
    if cli.stateless || cli.explain || cli.preset.is_some() || !cli.runtime_set.is_empty() {
        return Err(
            "database maintenance cannot use --stateless, --explain, --preset or --set".into(),
        );
    }
    let (command, out, report) = match &cli.command {
        Command::Backup(out) => {
            let source = match &cli.db {
                Some(file) => file.clone(),
                None => {
                    let (selected, _) = config_selection(cli)?;
                    let config = smartzip_config::ResolvedConfig::load(selected.as_deref())
                        .map_err(|_| {
                            "cannot read configuration; specify the source database with --db"
                        })?;
                    if config.values.state.mode == smartzip_config::StateMode::Off {
                        return Err(
                            "persistent state is disabled; specify the source with --db".into()
                        );
                    }
                    match config.values.state.database {
                        Some(file) => file,
                        None => PlatformPaths::try_new()?.db_path(),
                    }
                }
            };
            (
                "backup",
                out,
                SmartZipDb::backup_file(source, &out.destination)?,
            )
        }
        Command::Migrate {
            output: out,
            same_device: true,
        } => {
            let source = cli
                .db
                .as_ref()
                .ok_or("offline migration requires --db SOURCE before migrate")?;
            (
                "migrate",
                out,
                SmartZipDb::migrate_offline(source, &out.destination)?,
            )
        }
        _ => {
            return Err(
                "use --same-device only for an offline move; use sync between devices".into(),
            )
        }
    };
    if out.json {
        return super::stream::report(command, &report, 0, false);
    }
    println!(
        "{command}: {} bytes; schema {} -> {}",
        report.bytes, report.source_version, report.version
    );
    if report.sync_configured {
        eprintln!(
            "This database contains a sync identity. Activate only one copy on the same device."
        );
    }
    Ok(())
}
