#![cfg(all(unix, feature = "client"))]
use smartzip_sdk::client::{Client, Mode};
use std::{fs, path::Path, process::Command};

fn pack(dir: &Path, source: &str, output: &str) -> anyhow::Result<()> {
    let status = Command::new(std::env::var_os("SMARTZIP").unwrap())
        .current_dir(dir)
        .args([
            "--no-config",
            "--stateless",
            "a",
            source,
            "-f",
            "zip",
            "-o",
            output,
        ])
        .status()?;
    assert!(status.success());
    Ok(())
}

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn deliver_every_payload_of_one_carrier() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let carrier = dir.join("carrier.bin");
    let mut bytes = b"MZ synthetic carrier".to_vec();
    let mut inner = Vec::new();
    for name in ["first", "second"] {
        let folder = dir.join(name);
        fs::create_dir(&folder)?;
        fs::write(folder.join("page.txt"), name)?;
        pack(&folder, "page.txt", "inner.zip")?;
        pack(&folder, "inner.zip", "outer.zip")?;
        inner.push(fs::read(folder.join("inner.zip"))?);
        bytes.extend(fs::read(folder.join("outer.zip"))?);
        bytes.extend(b"padding");
    }
    fs::write(&carrier, bytes)?;
    let client = Client::new(dir.join("state"));
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let groups = client.groups(&[carrier]).await?;
            for mode in [Mode::Layer, Mode::Recursive { keep: &[] }] {
                let delivery = client.extract(&groups[0], &dir, None, mode).await?;
                assert_eq!(delivery.root, delivery.directory());
                assert_eq!(delivery.files.len(), 2);
                let mut files = delivery.files.clone();
                files.sort();
                for (n, (path, _)) in files.iter().enumerate() {
                    let root = delivery.root.join(format!("carrier-{}", n + 1));
                    assert!(path.starts_with(&root));
                    match mode {
                        Mode::Layer => {
                            assert_eq!(*path, root.join("inner.zip"));
                            assert_eq!(fs::read(path)?, inner[n]);
                        }
                        Mode::Recursive { .. } => {
                            assert_eq!(fs::read_to_string(path)?, ["first", "second"][n]);
                        }
                    }
                }
            }
            Ok(())
        })
}
