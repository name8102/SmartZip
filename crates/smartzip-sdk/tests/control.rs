#![cfg(all(unix, feature = "client"))]
use smartzip_sdk::client::{Client, Control, Extraction, Phase, Scope, ServiceFailure, State};
use std::{fs, process::Command, sync::Mutex, time::Duration};

#[test]
#[ignore = "set SMARTZIP to the matching CLI built alongside its native worker"]
fn controlled_delivery_waits_for_resume_and_cleans_up_on_cancel() -> anyhow::Result<()> {
    let tmp = tempfile::tempdir()?;
    let dir = tmp.path().canonicalize()?;
    let file = dir.join("sample.bin");
    fs::File::create(&file)?.set_len(128 << 20)?;
    let archive = dir.join("input.zip");
    let status = Command::new(std::env::var_os("SMARTZIP").unwrap())
        .current_dir(&dir)
        .args([
            "--no-config",
            "--stateless",
            "a",
            "sample.bin",
            "-f",
            "zip",
            "--level",
            "1",
            "-o",
            "input.zip",
        ])
        .status()?;
    assert!(status.success());
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let out = dir.join("out");
    fs::create_dir(&out)?;
    for cancel in [false, true] {
        let control = Control::default();
        let pause = control.clone();
        let (tx, rx) = tokio::sync::oneshot::channel();
        let once = Mutex::new(Some(tx));
        let client = Client::new(dir.join("state"))
            .with_control(control.clone())
            .on_progress(move |progress| {
                if progress.phase == Phase::Extracting && progress.percent.is_some() {
                    if let Some(tx) = once.lock().unwrap().take() {
                        assert!(tx.send(pause.request_pause()).is_ok());
                    }
                }
            });
        let groups = rt.block_on(client.groups(std::slice::from_ref(&archive)))?;
        let result = rt.block_on(async {
            let signal = async {
                assert!(rx.await.unwrap().await);
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert_eq!(control.state(), State::Paused);
                if cancel {
                    control.cancel();
                } else {
                    control.resume();
                }
            };
            let delivery = client.extract(&groups[0], &out, None, Extraction::default());
            let (result, ()) = tokio::join!(delivery, async {
                tokio::time::timeout(Duration::from_secs(5), signal)
                    .await
                    .expect("no park acknowledgment");
            });
            result
        });
        if cancel {
            let error = result.err().unwrap();
            let problem = error.downcast_ref::<ServiceFailure>().unwrap();
            assert_eq!(
                (problem.category.as_str(), problem.scope),
                ("cancelled", Scope::Task)
            );
            assert_eq!(control.state(), State::Cancelled);
        } else {
            let delivery = result?;
            assert_eq!(fs::metadata(&delivery.files[0].0)?.len(), 128 << 20);
        }
        assert_eq!(fs::read_dir(&out)?.count(), 0);
        assert!(archive.exists());
    }
    Ok(())
}
