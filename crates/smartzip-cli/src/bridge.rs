use smartzip_config::portable;
use smartzip_db::{
    bridge::{self, settings, Result, MAX_LINE},
    SmartZipDb,
};
use std::{
    io::{self, BufRead, Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(super) enum Role {
    Client,
    Hub,
}

fn read_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut line = vec![];
    input
        .take(MAX_LINE as u64 + 2)
        .read_until(b'\n', &mut line)?;
    if line.last() == Some(&b'\n') {
        line.pop();
    } else if line.is_empty() {
        return Ok(None);
    }
    if line.len() > MAX_LINE {
        return Err("bridge frame too large".into());
    }
    Ok(Some(line))
}

pub(super) fn library(db: &SmartZipDb) -> Result<()> {
    let line = read_line(&mut io::stdin().lock())?.ok_or("missing library request")?;
    let response = smartzip_db::library::execute(db.connection(), &line)?;
    println!("{response}");
    Ok(())
}

fn write_line(out: &mut impl Write, line: Vec<u8>) -> Result<()> {
    if line.len() > MAX_LINE {
        return Err("bridge frame too large".into());
    }
    out.write_all(&line)?;
    out.write_all(b"\n")?;
    out.flush()?;
    Ok(())
}

// A malformed or unwritable configuration must not stall archive history.
// Leave failed projections pending, and report the issue without any field values.
fn reconcile(db: &mut SmartZipDb, path: &Path) -> Result<()> {
    let actual = portable::read(path)?;
    settings::observe(db.connection_mut(), &actual, portable::validate)?;
    let changes = settings::pending(db.connection())?;
    if !changes.is_empty() {
        // A writer may have published a newer generation while we compared
        // the local baseline. Reobserve it rather than blindly replacing it.
        if portable::read(path)? != actual {
            return Ok(());
        }
        portable::apply(path, &changes)?;
        let written = portable::read(path)?;
        if !changes
            .iter()
            .all(|(name, value)| written.get(name) == value.as_ref())
        {
            return Err("configuration changed during synchronization".into());
        }
        settings::confirm(db.connection_mut(), &changes)?;
    }
    Ok(())
}

fn sync_config(db: &mut SmartZipDb, path: Option<&Path>) -> Result<()> {
    if let Some(path) = path {
        let failed = reconcile(db, path).is_err();
        settings::set_error(db.connection(), failed)?;
    }
    Ok(())
}

pub(super) fn run(
    mut db: SmartZipDb,
    role: Role,
    passwords_only: bool,
    config: Option<PathBuf>,
) -> Result<()> {
    let config = if passwords_only {
        if !matches!(role, Role::Client) {
            return Err("--passwords-only requires the client role".into());
        }
        bridge::start_passwords_only(db.connection_mut())?;
        None
    } else {
        bridge::start(db.connection_mut(), matches!(role, Role::Hub))?;
        config
    };
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    if matches!(role, Role::Hub) {
        while let Some(line) = read_line(&mut input)? {
            let request = serde_json::from_slice(&line).map_err(|_| "invalid bridge request")?;
            let reply =
                bridge::exchange_checked(db.connection_mut(), &request, portable::validate)?;
            write_line(&mut output, serde_json::to_vec(&reply)?)?;
        }
        return Ok(());
    }
    let result = (|| -> Result<()> {
        loop {
            sync_config(&mut db, config.as_deref())?;
            let request = bridge::request(db.connection())?;
            write_line(&mut output, serde_json::to_vec(&request)?)?;
            let Some(line) = read_line(&mut input)? else {
                return Ok(());
            };
            let reply = serde_json::from_slice(&line).map_err(|_| "invalid bridge response")?;
            if !bridge::accept_checked(db.connection_mut(), &request, reply, portable::validate)? {
                sync_config(&mut db, config.as_deref())?;
                for _ in 0..12 {
                    std::thread::sleep(Duration::from_millis(250));
                    if bridge::pending(db.connection())? {
                        break;
                    }
                }
            }
        }
    })();
    bridge::interrupted(db.connection())?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn new(hub: bool) -> SmartZipDb {
        let mut db = SmartZipDb::in_memory().unwrap();
        bridge::start(db.connection_mut(), hub).unwrap();
        db
    }
    fn exchange(client: &mut SmartZipDb, hub: &mut SmartZipDb, path: &Path) {
        reconcile(client, path).unwrap();
        let request = bridge::request(client.connection()).unwrap();
        let response =
            bridge::exchange_checked(hub.connection_mut(), &request, portable::validate).unwrap();
        bridge::accept_checked(
            client.connection_mut(),
            &request,
            response,
            portable::validate,
        )
        .unwrap();
        reconcile(client, path).unwrap();
    }

    #[test]
    fn file_projection_survives_restart_and_does_not_export_host_settings() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.toml");
        let b = dir.path().join("b.toml");
        fs::write(
            &a,
            r#"[state]
database = "/a/private.db"
[limits]
max_files = 333
[extraction.output]
layout = "smart"
[presets."快速"]
action = "create"
compression = {format="zip",level=1}
"#,
        )
        .unwrap();
        fs::write(
            &b,
            r#"# preserve
[state]
database = "/b/private.db"
[extraction.output]
layout = "raw"
"#,
        )
        .unwrap();
        let mut one = new(false);
        let mut hub = new(true);
        let path = dir.path().join("two.db");
        let mut two = SmartZipDb::open(&path).unwrap();
        bridge::start(two.connection_mut(), false).unwrap();
        reconcile(&mut one, &a).unwrap();
        let data = serde_json::to_string(&bridge::request(one.connection()).unwrap()).unwrap();
        assert!(!data.contains("private.db") && !data.contains("max_files"));
        exchange(&mut one, &mut hub, &a);
        assert!(settings::shared_presets(hub.connection())
            .unwrap()
            .contains_key("快速"));
        reconcile(&mut two, &b).unwrap();
        let request = bridge::request(two.connection()).unwrap();
        let response =
            bridge::exchange_checked(hub.connection_mut(), &request, portable::validate).unwrap();
        bridge::accept_checked(two.connection_mut(), &request, response, portable::validate)
            .unwrap();
        // Stop here, before the pending projection reaches disk.
        drop(two);
        let mut two = SmartZipDb::open(&path).unwrap();
        bridge::start(two.connection_mut(), false).unwrap();
        reconcile(&mut two, &b).unwrap();
        assert_eq!(portable::read(&b).unwrap(), portable::read(&a).unwrap());
        let text = fs::read_to_string(&b).unwrap();
        assert!(
            text.contains("/b/private.db") && text.contains("# preserve") && !text.contains("/a/")
        );
        assert!(settings::pending(two.connection()).unwrap().is_empty());
        // Two independent offline edits must merge by portable key.
        portable::apply(&b, &[("presets.快速".into(), None)].into()).unwrap();
        portable::apply(
            &a,
            &[("extraction.output.layout".into(), Some("\"raw\"".into()))].into(),
        )
        .unwrap();
        exchange(&mut one, &mut hub, &a);
        exchange(&mut two, &mut hub, &b);
        exchange(&mut one, &mut hub, &a);
        let values = portable::read(&a).unwrap();
        assert_eq!(values, portable::read(&b).unwrap());
        assert!(!values.contains_key("presets.快速"));
        assert!(settings::shared_presets(hub.connection())
            .unwrap()
            .is_empty());
        assert_eq!(values["extraction.output.layout"], "\"raw\"");
        assert!(fs::read_to_string(&a).unwrap().contains("max_files = 333"));
    }

    #[test]
    fn hub_rejects_nonportable_values_before_acknowledging_them() {
        let mut hub = new(true);
        let mut client = new(false);
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "[extraction.output]\nlayout='raw'\n").unwrap();
        reconcile(&mut client, file.path()).unwrap();
        let mut wire = serde_json::to_value(bridge::request(client.connection()).unwrap()).unwrap();
        wire["changes"][0][1]["name"] = "state.database".into();
        let invalid = serde_json::from_value(wire).unwrap();
        assert!(
            bridge::exchange_checked(hub.connection_mut(), &invalid, portable::validate).is_err()
        );
        exchange(&mut client, &mut hub, file.path());
        assert!(!bridge::pending(client.connection()).unwrap());
    }
}
