//! Driver for scripts/bench_archive_session.py. All timings are in-process.
use serde_json::{json, Value};
use smartzip_archive::session::{ArchiveSession, OpenOptions, MAX_RANGE};
use smartzip_core::SmartZipError;
use std::{
    env,
    path::PathBuf,
    process::Command,
    time::{Duration, Instant},
};
use tokio_util::sync::CancellationToken;
use walkdir::WalkDir;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn staged_bytes() -> u64 {
    let root = env::temp_dir();
    assert_eq!(root.file_name().unwrap(), ".browse-tmp");
    WalkDir::new(root)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .filter_map(|e| e.metadata().ok())
        .map(|m| m.len())
        .sum()
}

// Outside all timed intervals. Count only this process and its direct workers.
fn snapshot(session: Option<&ArchiveSession>) -> Result<Value> {
    let pid = std::process::id().to_string();
    let children = Command::new("pgrep")
        .args(["-P", &pid, "-f", "smartzip-archive-worker"])
        .output()?;
    let rss = |pid: &str| -> Result<u64> {
        let out = Command::new("ps")
            .args(["-o", "rss=", "-p", pid])
            .output()?;
        Ok(std::str::from_utf8(&out.stdout)?.trim().parse::<u64>()? * 1024)
    };
    let mut workers = vec![];
    for child in std::str::from_utf8(&children.stdout)?.split_whitespace() {
        workers.push(rss(child)?);
    }
    Ok(
        json!({"host_rss":rss(&pid)?, "worker_rss":workers, "temp_bytes":staged_bytes(),
        "metrics":session.map(ArchiveSession::metrics)}),
    )
}

async fn preview(s: &ArchiveSession, index: u32, mode: &str) -> Result<u64> {
    let token = CancellationToken::new();
    let start = Instant::now();
    let n = if mode == "seek" {
        s.read_range(0, index as u64 * 1024 * 1024, 65536, token)
            .await?
            .bytes
            .len()
    } else {
        // Match member_preview::load for small text before UI rendering.
        if mode == "sliding" {
            // Prior implementation: fill the forward window on *every* key.
            let window = s.solid_window(index);
            if window.len() > 1 {
                s.prefetch(&window, token.clone()).await?;
            }
        } else {
            s.prefetch_preview(index, token.clone()).await?;
        }
        s.read_complete(index, MAX_RANGE, token).await?.len()
    };
    let us = start.elapsed().as_micros() as u64;
    assert_eq!(
        n,
        if mode == "seek" {
            65536
        } else {
            s.file(index)?.uncompressed_size.unwrap() as usize
        }
    );
    Ok(us)
}

async fn cancel(s: &ArchiveSession) -> Result<Value> {
    let token = CancellationToken::new();
    let start = Instant::now();
    let read = s.read_range(0, 0, 65536, token.clone());
    tokio::pin!(read);
    loop {
        tokio::select! {
            _ = &mut read => return Err("read finished before cancellation".into()),
            _ = tokio::time::sleep(Duration::from_millis(2)) => {
                let bytes = staged_bytes();
                if bytes > 0 {
                    let elapsed = start.elapsed();
                    let at = Instant::now();
                    token.cancel();
                    let result = read.await;
                    let us = at.elapsed().as_micros();
                    assert!(matches!(result, Err(SmartZipError::Cancelled)));
                    return Ok(json!({"cancel_us":us, "inflight_us":elapsed.as_micros(), "inflight_bytes":bytes}));
                }
            }
        }
    }
}

#[tokio::main(worker_threads = 2)]
async fn main() -> Result<()> {
    let path = PathBuf::from(env::args_os().nth(1).unwrap());
    let mode = env::args().nth(2).unwrap();
    let mut log = json!({"before":snapshot(None)?});
    let start = Instant::now();
    let s = ArchiveSession::open(OpenOptions::local(&path)?, CancellationToken::new()).await?;
    log["open_us"] = json!(start.elapsed().as_micros());
    log["count"] = json!(s.listing().entries.len());
    log["open"] = snapshot(Some(&s))?;
    assert!(!log["open"]["worker_rss"].as_array().unwrap().is_empty());
    if path.extension().unwrap() == "7z" {
        let block = s.file(0)?.native.as_ref().unwrap().block.unwrap();
        assert!(s
            .listing()
            .entries
            .iter()
            .all(|e| e.native.as_ref().unwrap().block == Some(block)));
    }
    if mode == "cancel" {
        log["cancel"] = cancel(&s).await?;
        log["cancelled"] = snapshot(Some(&s))?;
    } else {
        log["first_us"] = json!(preview(&s, 0, &mode).await?);
        log["first"] = snapshot(Some(&s))?;
        for (phase, indices) in [
            ("forward", (1..48).collect::<Vec<_>>()),
            ("reverse", (0..47).rev().collect()),
        ] {
            let mut times = vec![];
            for index in indices {
                times.push(preview(&s, index, &mode).await?);
            }
            log[phase] = snapshot(Some(&s))?;
            log[phase]["us"] = json!(times);
        }
    }
    let at = Instant::now();
    s.release_idle().await;
    log["release_us"] = json!(at.elapsed().as_micros());
    tokio::time::sleep(Duration::from_millis(100)).await;
    log["released"] = snapshot(Some(&s))?;
    drop(s);
    log["dropped"] = snapshot(None)?;
    println!("{}", log);
    Ok(())
}
