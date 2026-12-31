#![cfg(all(unix, feature = "client"))]
use smartzip_sdk::client::{ArchivePassword, Client, Extraction};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn temporary_password_is_not_a_future_candidate_but_history_is_readable() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    fs::write(dir.join("page"), b"synthetic")?;
    let secret = "  synthetic test only  ";
    let mut create = Command::new(std::env::var_os("SMARTZIP").unwrap())
        .current_dir(&dir)
        .args([
            "--no-config",
            "--stateless",
            "a",
            "page",
            "-o",
            "pages.zip",
            "--password-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()?;
    create.stdin.take().unwrap().write_all(secret.as_bytes())?;
    assert!(create.wait()?.success());
    let carrier = dir.join("image.jpg");
    let mut bytes = b"\xff\xd8\xff\xe0\x00\x02\xff\xd9".to_vec();
    bytes.extend(fs::read(dir.join("pages.zip"))?);
    fs::write(&carrier, bytes)?;
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            use std::os::unix::fs::PermissionsExt;
            let shared = dir.join("shared");
            fs::create_dir(&shared)?;
            fs::set_permissions(&shared, fs::Permissions::from_mode(0o2770))?;
            let db = shared.join("history.sqlite");
            fs::write(&db, [])?;
            fs::set_permissions(&db, fs::Permissions::from_mode(0o660))?;
            let permanent = Client::new(dir.join("first")).with_shared_database(&db);
            let once = Client::new(dir.join("second"))
                .with_shared_database(&db)
                .with_temporary_password();
            let groups = once.groups(&[carrier]).await?;
            let group = &groups[0];
            let first = once
                .extract(group, &dir, Some(secret), Extraction::default())
                .await?;
            assert_eq!(fs::read(&first.files[0].0)?, b"synthetic");
            drop(first);
            let error = once
                .extract(group, &dir, None, Extraction::default())
                .await
                .err()
                .unwrap();
            assert!(error.is::<ArchivePassword>(), "{error:#}");
            let _ = permanent
                .extract(group, &dir, Some(secret), Extraction::default())
                .await?;
            let remembered = once
                .extract(group, &dir, None, Extraction::default())
                .await?;
            assert_eq!(fs::read(&remembered.files[0].0)?, b"synthetic");
            assert!(!dir.join("first/history.sqlite").exists());
            assert!(!dir.join("second/history.sqlite").exists());
            Ok(())
        })
}
