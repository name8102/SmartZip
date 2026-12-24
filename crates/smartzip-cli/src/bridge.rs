use smartzip_db::{
    bridge::{self, Result, MAX_LINE},
    SmartZipDb,
};
use std::{
    io::{self, BufRead, Read, Write},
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

pub(super) fn run(mut db: SmartZipDb, role: Role) -> Result<()> {
    let db = db.connection_mut();
    bridge::start(db, matches!(role, Role::Hub))?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    if matches!(role, Role::Hub) {
        while let Some(line) = read_line(&mut input)? {
            let request = serde_json::from_slice(&line).map_err(|_| "invalid bridge request")?;
            let reply = bridge::exchange(db, &request)?;
            write_line(&mut output, serde_json::to_vec(&reply)?)?;
        }
        return Ok(());
    }
    let result = (|| -> Result<()> {
        loop {
            let request = bridge::request(db)?;
            write_line(&mut output, serde_json::to_vec(&request)?)?;
            let Some(line) = read_line(&mut input)? else {
                return Ok(());
            };
            let reply = serde_json::from_slice(&line).map_err(|_| "invalid bridge response")?;
            if !bridge::accept(db, &request, reply)? {
                for _ in 0..12 {
                    std::thread::sleep(Duration::from_millis(250));
                    if bridge::pending(db)? {
                        break;
                    }
                }
            }
        }
    })();
    bridge::interrupted(db)?;
    result
}
