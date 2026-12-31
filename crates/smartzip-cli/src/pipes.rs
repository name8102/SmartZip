//! Ordinary CLI data pipes; the framed service protocols never enter this module.
//! Decode to private storage first: a trailing CRC error must not leak a prefix.
use super::{Cli, Command};
use clap::{Args, CommandFactory};
use smartzip_archive::session::{ArchiveSession, OpenOptions, DEFAULT_BYTE_LIMIT};
use smartzip_core::SmartZipError;
use std::{
    fs::File,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};
use tempfile::TempDir;
use tokio_util::sync::CancellationToken;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
#[derive(Debug, Args, Default)]
pub(super) struct Input {
    /// Basename to give stdin ("-" only). No directories or volume discovery.
    #[arg(long)]
    pub stdin_name: Option<String>,
    /// Stdin spool size limit in bytes (default 8 GiB, positive).
    #[arg(long,value_parser=clap::value_parser!(u64).range(1..))]
    pub max_input_bytes: Option<u64>,
}
#[derive(Debug, Args, Default)]
pub(super) struct ArchiveIo {
    #[command(flatten)]
    pub input: Input,
    /// Stream JSON Lines, ending with one result record. Disables prompts.
    #[arg(long, conflicts_with = "json")]
    pub events: bool,
}
#[derive(Debug, Args)]
#[command(group(clap::ArgGroup::new("selection").required(true).args(["member","name"])))]
pub(super) struct Cat {
    /// Archive path, or - for stdin.
    path: PathBuf,
    /// Original zero-based file index from list --json.
    #[arg(long, short = 'm')]
    member: Option<u32>,
    /// Exact, unambiguous decoded member path.
    #[arg(long)]
    name: Option<String>,
    /// Additional explicit volumes. Repeat in physical order.
    #[arg(long = "volume")]
    volumes: Vec<PathBuf>,
    #[arg(long, default_value = "auto")]
    encoding: String,
    /// One known password for a file input, on stdin (not argv).
    #[arg(long)]
    password_stdin: bool,
    /// Emit JSON Lines on stderr, never into the payload.
    #[arg(long)]
    pub events: bool,
    #[command(flatten)]
    input: Input,
}

pub(super) fn dash(path: &Path) -> bool {
    path == Path::new("-")
}

pub(super) fn private_dir(prefix: &str) -> io::Result<TempDir> {
    smartzip_archive::safety::private_directory()
        .prefix(prefix)
        .tempdir()
}

fn cancelled(cancel: &CancellationToken) -> smartzip_core::Result<()> {
    if cancel.is_cancelled() {
        Err(SmartZipError::Cancelled)
    } else {
        Ok(())
    }
}
fn limit(message: &str) -> SmartZipError {
    SmartZipError::ResourceLimit {
        detail: message.into(),
    }
}
fn error(e: io::Error) -> SmartZipError {
    SmartZipError::io(None, e)
}

// Avoid tokio::io::stdin: its blocking read can hold runtime shutdown forever
// after SIGINT while an upstream producer keeps the pipe open but idle.
#[cfg(unix)]
fn ready(fd: i32, flags: i16, cancel: &CancellationToken) -> smartzip_core::Result<()> {
    let mut item = libc::pollfd {
        fd,
        events: flags,
        revents: 0,
    };
    loop {
        cancelled(cancel)?;
        // SAFETY: poll only updates the single descriptor in this stack frame.
        let n = unsafe { libc::poll(&mut item, 1, 100) };
        if n > 0 {
            return Ok(());
        }
        if n < 0 {
            let e = io::Error::last_os_error();
            if e.kind() != io::ErrorKind::Interrupted {
                return Err(error(e));
            }
        }
    }
}
fn input_file(path: &Path, cap: u64, cancel: &CancellationToken) -> smartzip_core::Result<()> {
    let mut out = File::create_new(path).map_err(error)?;
    let mut left = cap;
    let mut buffer = vec![0u8; 128 * 1024];
    let mut input = io::stdin().lock();
    loop {
        cancelled(cancel)?;
        #[cfg(unix)]
        ready(libc::STDIN_FILENO, libc::POLLIN, cancel)?;
        let n = input.read(&mut buffer).map_err(error)?;
        if n == 0 {
            return Ok(());
        }
        left = left
            .checked_sub(n as u64)
            .ok_or_else(|| limit("stdin exceeds --max-input-bytes"))?;
        out.write_all(&buffer[..n]).map_err(error)?;
    }
}

pub(super) async fn output(file: File, cap: u64, cancel: CancellationToken) -> Result<u64> {
    Ok(
        tokio::task::spawn_blocking(move || -> smartzip_core::Result<u64> {
            let mut file = file;
            let size = file.metadata().map_err(error)?.len();
            if size > cap {
                return Err(limit("payload exceeds --max-output-bytes"));
            }
            let mut buffer = vec![0u8; 128 * 1024];
            let mut remaining = size;
            while remaining != 0 {
                cancelled(&cancel)?;
                let wanted = remaining.min(buffer.len() as u64) as usize;
                file.read_exact(&mut buffer[..wanted]).map_err(error)?;
                #[cfg(unix)]
                {
                    // Keep a write within PIPE_BUF. A full consumer pipe must not
                    // leave cancellation waiting on a large blocking write.
                    let mut data = &buffer[..wanted];
                    while !data.is_empty() {
                        ready(libc::STDOUT_FILENO, libc::POLLOUT, &cancel)?;
                        let count = data.len().min(libc::PIPE_BUF);
                        // SAFETY: stdout is borrowed for a single synchronous write.
                        let n = unsafe {
                            libc::write(libc::STDOUT_FILENO, data.as_ptr().cast(), count)
                        };
                        if n < 0 {
                            let e = io::Error::last_os_error();
                            if matches!(
                                e.kind(),
                                io::ErrorKind::Interrupted | io::ErrorKind::WouldBlock
                            ) {
                                continue;
                            }
                            return Err(error(e));
                        }
                        if n == 0 {
                            return Err(error(io::ErrorKind::WriteZero.into()));
                        }
                        data = &data[n as usize..];
                    }
                }
                #[cfg(not(unix))]
                io::stdout().write_all(&buffer[..wanted]).map_err(error)?;
                remaining -= wanted as u64;
            }
            Ok(size)
        })
        .await??,
    )
}

impl Input {
    pub(super) async fn spool(
        &self,
        paths: &mut [PathBuf],
        default: &str,
        cancel: CancellationToken,
    ) -> Result<Option<TempDir>> {
        let Some(position) = paths.iter().position(|p| dash(p)) else {
            if self.stdin_name.is_some() || self.max_input_bytes.is_some() {
                return Err("--stdin-name/--max-input-bytes require '-'".into());
            }
            return Ok(None);
        };
        if paths.len() != 1 {
            return Err("stdin must be the only input".into());
        }
        let name = self.stdin_name.as_deref().unwrap_or(default);
        if name.is_empty()
            || matches!(name, "." | ".." | "-")
            || name.contains(['/', '\\', ':'])
            || name.chars().any(char::is_control)
            || name.len() > 240
        {
            return Err("stdin name must be one safe filename".into());
        }
        let tmp = private_dir(".smartzip-stdin-")?;
        let path = tmp.path().join(name);
        let sink = path.clone();
        let cap = self.max_input_bytes.unwrap_or(DEFAULT_BYTE_LIMIT);
        tokio::task::spawn_blocking(move || input_file(&sink, cap, &cancel)).await??;
        paths[position] = path;
        Ok(Some(tmp))
    }
}

pub(super) fn binary(command: &Command) -> bool {
    match command {
        Command::Cat(_) => true,
        Command::Extract(x) => x.stdout || x.output.as_deref().is_some_and(dash),
        _ => super::write::binary(command),
    }
}

pub(super) fn redirect_extract(command: &mut Command, matches: &clap::ArgMatches) -> Result<()> {
    if !binary(command) {
        return Ok(());
    }
    let Command::Extract(x) = command else {
        return Ok(());
    };
    if x.paths.len() != 1 || x.members.len() != 1 {
        return Err("stdout requires exactly one input archive and --member INDEX".into());
    }
    // Reject extraction policy switches rather than pretending to honor them
    // in a stateless, single-member reader. Group IDs are not actual options.
    if let Some((_, args)) = matches.subcommand() {
        let mut app = Cli::command();
        app.build();
        let extract = app.find_subcommand("extract").expect("extract registered");
        for arg in extract.get_arguments() {
            let id = arg.get_id().as_str();
            if args.value_source(id) != Some(clap::parser::ValueSource::CommandLine) {
                continue;
            }
            if !matches!(
                id,
                "stdout"
                    | "output"
                    | "paths"
                    | "members"
                    | "volumes"
                    | "encoding"
                    | "events"
                    | "password_stdin"
                    | "no_save_password"
                    | "stdin_name"
                    | "max_input_bytes"
                    | "max_output_bytes"
                    | "stateless"
                    | "no_config"
                    | "non_interactive"
                    | "no_history"
                    | "no_recursive"
            ) {
                return Err(format!(
                    "--{} does not apply to member stdout; use cat --help",
                    id.replace('_', "-")
                )
                .into());
            }
        }
    }
    *command = Command::Cat(Cat {
        path: x.paths.remove(0),
        member: Some(x.members[0]),
        name: None,
        volumes: std::mem::take(&mut x.volumes),
        encoding: std::mem::take(&mut x.encoding),
        password_stdin: x.password_stdin,
        events: x.io.events,
        input: std::mem::take(&mut x.io.input),
    });
    Ok(())
}

pub(super) fn password(read: bool, cancel: &CancellationToken) -> Result<Option<String>> {
    if !read {
        return Ok(None);
    }
    use std::io::IsTerminal;
    let hidden = io::stdin().is_terminal();
    if hidden {
        eprint!("Password: ");
        io::stderr().flush()?;
    }
    let line = super::stdin_line(cancel, hidden, true);
    if hidden {
        eprintln!();
    }
    cancelled(cancel)?;
    // compare permits a blank line for the unencrypted side.
    let line = line.ok_or("expected one UTF-8 password line on stdin")?;
    Ok((!line.is_empty()).then_some(line))
}
pub(super) fn required_password(cancel: &CancellationToken) -> Result<String> {
    password(true, cancel)?.ok_or_else(|| "empty password on stdin".into())
}

pub(super) fn pipe_request(command: &Command) -> Option<(&ArchiveIo, &[PathBuf], bool)> {
    Some(match command {
        Command::Detect(c) => (
            &c.io,
            std::slice::from_ref(&c.path),
            !c.volumes.is_empty() || c.parts,
        ),
        Command::List(c) => (
            &c.io,
            std::slice::from_ref(&c.path),
            !c.volumes.is_empty() || c.pick_encoding,
        ),
        Command::Test(c) => (&c.io, &c.paths, !c.volumes.is_empty()),
        Command::Extract(c) => (
            &c.io,
            &c.paths,
            !c.volumes.is_empty() || c.pick_encoding || c.output.is_none(),
        ),
        _ => return None,
    })
}

/// Reject legacy plaintext before argument rewriting, diagnostics or any I/O.
/// "-p -" retains the explicit field order while taking its value off argv.
pub(super) fn check_secret_arguments(command: &Command) -> Result<()> {
    let values = match command {
        Command::List(c) => &c.password,
        Command::Test(c) => &c.password,
        Command::Extract(c) => &c.password,
        Command::Password(super::PasswordCmd::Add {
            legacy_value: Some(_),
            ..
        }) => {
            return Err(
                "password add reads stdin; do not put a password in process arguments".into(),
            )
        }
        _ => return Ok(()),
    };
    if values.iter().any(|v| v != "-") {
        return Err(
            "password literals are not accepted in process arguments; use --password-stdin or -p -"
                .into(),
        );
    }
    Ok(())
}

/// Apply after all configuration overrides, before the engine is compiled.
pub(super) fn configure(cli: &Cli, config: &mut smartzip_config::ResolvedConfig) -> Result<()> {
    let Some((stream, paths, incompatible)) = pipe_request(&cli.command) else {
        return Ok(());
    };
    let stdin = paths.iter().any(|p| dash(p));
    if stream.events && cli.explain {
        return Err("choose either --events or --explain".into());
    }
    if stdin && incompatible {
        return Err("stdin requires one complete archive without --volume/--parts/--pick-encoding; extract also requires -o DIR".into());
    }
    let credential = match &cli.command {
        Command::List(c) => c.password_stdin || !c.password.is_empty(),
        Command::Test(c) => c.password_stdin || !c.password.is_empty(),
        Command::Extract(c) => c.password_stdin || !c.password.is_empty(),
        _ => false,
    };
    if stdin || stream.events || credential {
        config.values.interaction.mode = smartzip_config::InteractionMode::Never;
    }
    if stdin {
        config.values.state.mode = smartzip_config::StateMode::Off;
        if config.values.limits.max_output_bytes == 0 {
            config.values.limits.max_output_bytes = DEFAULT_BYTE_LIMIT;
        }
    }
    Ok(())
}

pub(super) async fn prepare(
    command: &mut Command,
    cancel: CancellationToken,
) -> Result<Option<TempDir>> {
    let credential = match command {
        Command::List(c) if c.password_stdin || !c.password.is_empty() => {
            Some((&mut c.password, dash(&c.path)))
        }
        Command::Test(c) if c.password_stdin || !c.password.is_empty() => {
            Some((&mut c.password, c.paths.iter().any(|p| dash(p))))
        }
        Command::Extract(c) if c.password_stdin || !c.password.is_empty() => {
            Some((&mut c.password, c.paths.iter().any(|p| dash(p))))
        }
        _ => None,
    };
    if let Some((values, shared)) = credential {
        if shared {
            return Err("stdin can carry either an archive or a password, not both".into());
        }
        if values.is_empty() {
            values.push(required_password(&cancel)?);
        } else {
            for value in values {
                *value = required_password(&cancel)?;
            }
        }
    }
    let (stream, paths): (&ArchiveIo, &mut [PathBuf]) = match command {
        Command::Detect(c) => (&c.io, std::slice::from_mut(&mut c.path)),
        Command::List(c) => (&c.io, std::slice::from_mut(&mut c.path)),
        Command::Test(c) => (&c.io, &mut c.paths),
        Command::Extract(c) => (&c.io, &mut c.paths),
        _ => return Ok(None),
    };
    stream.input.spool(paths, "stdin.archive", cancel).await
}

pub(super) async fn cat(request: &mut Cat, limit: Option<u64>) -> Result<()> {
    let cancel = CancellationToken::new();
    let signal = cancel.clone();
    let handler = tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal.cancel();
        }
    });
    let result = cat_inner(request, limit, cancel).await;
    handler.abort();
    result
}
async fn cat_inner(request: &mut Cat, limit: Option<u64>, cancel: CancellationToken) -> Result<()> {
    if dash(&request.path) && (request.password_stdin || !request.volumes.is_empty()) {
        return Err(
            "stdin archive cannot share stdin with a password or additional volumes".into(),
        );
    }
    let _source = request
        .input
        .spool(
            std::slice::from_mut(&mut request.path),
            "stdin.archive",
            cancel.clone(),
        )
        .await?;
    let mut options = if request.volumes.is_empty() {
        OpenOptions::local(&request.path)?
    } else {
        OpenOptions::authorized(
            std::iter::once(request.path.clone())
                .chain(request.volumes.iter().cloned())
                .collect(),
        )?
    };
    let cap = limit.filter(|n| *n != 0).unwrap_or(DEFAULT_BYTE_LIMIT);
    options.byte_limit = cap;
    if request.password_stdin {
        options.password = Some(required_password(&cancel)?);
    }
    options.encoding = super::parse_encoding_mode(&request.encoding);
    let session = ArchiveSession::open(options, cancel.clone()).await?;
    let index = if let Some(id) = request.member {
        id
    } else {
        let name = request.name.as_deref().ok_or("missing member selection")?;
        let mut matching = session
            .listing()
            .entries
            .iter()
            .filter(|e| e.path.to_str() == Some(name))
            .filter_map(|e| e.native.as_ref().map(|n| n.reference.index));
        let id = matching.next().ok_or("member not found")?;
        if matching.next().is_some() {
            return Err("ambiguous name; use --member INDEX".into());
        }
        id
    };
    session.file(index)?;
    let staging = private_dir(".smartzip-stdout-")?;
    let batch = session
        .stage(&[index], Some(staging.path()), cancel.clone())
        .await?;
    if request.events {
        super::stream::binary_progress("cat", "verified")?;
    }
    let count = output(batch.open(index)?, cap, cancel).await?;
    if request.events {
        super::stream::binary_result("cat", count)?;
    }
    Ok(())
}
