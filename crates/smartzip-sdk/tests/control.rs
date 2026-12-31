#![cfg(all(unix, feature = "client"))]
use smartzip_sdk::client::{Client, Control, Extraction, Phase, Scope, ServiceFailure, State};
use std::{
    fs,
    process::Command,
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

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
        let once = AtomicBool::new(false);
        let client = Client::new(dir.join("state"))
            .with_control(control.clone())
            .on_progress(move |progress| {
                if progress.phase == Phase::Extracting
                    && progress.percent.is_some()
                    && !once.swap(true, Ordering::Relaxed)
                {
                    pause.pause();
                }
            });
        let groups = rt.block_on(client.groups(std::slice::from_ref(&archive)))?;
        let result = std::thread::scope(|scope| {
            let signal = scope.spawn(|| {
                for _ in 0..500 {
                    if control.state() == State::Paused {
                        std::thread::sleep(Duration::from_millis(50));
                        assert_eq!(control.state(), State::Paused);
                        if cancel {
                            control.cancel();
                        } else {
                            control.resume();
                        }
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                control.cancel();
                panic!("no park acknowledgment");
            });
            let delivery =
                rt.block_on(client.extract(&groups[0], &out, None, Extraction::default()));
            signal.join().unwrap();
            delivery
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
