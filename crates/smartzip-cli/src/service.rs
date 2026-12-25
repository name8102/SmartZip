//! A single, bounded stdin request. Use the same policy compiler and execution
//! path as the CLI, without argv secrets or caller-controlled backend discovery.
use super::*;
use serde::Deserialize;
use std::io::Read;

const MAX_REQUEST: u64 = 4 * 1024 * 1024;
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

#[derive(Deserialize, PartialEq, Eq, Clone, Copy)]
#[serde(rename_all = "snake_case")]
enum Operation {
    List,
    Detect,
    Test,
    Extract,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    op: Operation,
    inputs: Vec<PathBuf>,
    output: Option<PathBuf>,
    password: Option<String>,
    #[serde(default)]
    temporary: bool,
    members: Option<Vec<u32>>,
    #[serde(default)]
    rules: Rules,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Rules {
    recursive: bool,
    max_depth: Option<usize>,
    keep_extensions: Vec<String>,
    layout: Option<smartzip_config::Layout>,
    scan_embedded: Option<bool>,
    encoding: Option<String>,
    max_files: Option<u64>,
    max_output_bytes: Option<u64>,
    min_free_bytes: Option<u64>,
    max_nested_candidates: Option<usize>,
    keep_nested: Option<bool>,
    reject_links: Option<bool>,
}

pub(super) fn resolve(cli: Cli) -> Result<(Cli, Option<clap::ArgMatches>)> {
    if !matches!(cli.command, Command::Service) {
        return Ok((cli, None));
    }
    let mut data = Vec::new();
    std::io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_REQUEST {
        return Err("service request too large".into());
    }
    // A serde error may include a supplied value. Never echo the request.
    let request: Request = serde_json::from_slice(&data).map_err(|_| "invalid service request")?;
    prepare(cli, request)
}

fn prepare(original: Cli, request: Request) -> Result<(Cli, Option<clap::ArgMatches>)> {
    let Request {
        op,
        inputs,
        output,
        members,
        password,
        temporary,
        rules,
    } = request;
    if inputs.is_empty()
        || inputs.iter().any(|p| !p.is_absolute())
        || (matches!(op, Operation::List | Operation::Detect) && inputs.len() != 1)
        || output.is_some() != (op == Operation::Extract)
        || output.as_ref().is_some_and(|p| !p.is_absolute())
        || members
            .as_ref()
            .is_some_and(|m| m.is_empty() || inputs.len() != 1 || op != Operation::Extract)
    {
        return Err("invalid service inputs, member selection or output".into());
    }
    let mut args = vec![
        "smartzip".to_owned(),
        "--no-config".into(),
        "--non-interactive".into(),
        "--suspicious-encoding=accept".into(),
    ];
    if original.stateless {
        args.push("--stateless".into());
    }
    for (name, value) in [
        ("max-files", rules.max_files),
        ("max-output-bytes", rules.max_output_bytes),
        ("min-free-bytes", rules.min_free_bytes),
        (
            "max-nested-candidates",
            rules.max_nested_candidates.map(|n| n as u64),
        ),
    ] {
        if let Some(value) = value {
            args.push(format!("--{name}={value}"));
        }
    }
    match op {
        Operation::Extract => {
            args.extend(["extract".into(), "--force".into(), "--manifest".into()]);
            args.push("--discard-incomplete".into());
            args.push(format!("--output={}", output.unwrap().display()));
            if rules.reject_links.unwrap_or(true) {
                args.push("--set=extraction.output.reject_links=true".into());
            }
            if !rules.recursive || members.is_some() {
                args.push("--no-recursive".into());
            }
            if rules.scan_embedded == Some(false) {
                args.push("--embedded=ignore".into());
            }
            if let Some(layout) = rules.layout {
                let layout = serde_json::to_value(layout)?;
                args.push(format!(
                    "--layout={}",
                    layout.as_str().ok_or("invalid layout")?
                ));
            }
            if let Some(n) = rules.max_depth {
                args.push(format!("--recursion-limit={n}"));
            }
            if !rules.keep_extensions.is_empty() {
                args.push(format!(
                    "--set=extraction.recursion.keep_extensions={}",
                    toml::Value::try_from(rules.keep_extensions)?
                ));
            }
            if let Some(keep) = rules.keep_nested {
                args.push(format!(
                    "--set=extraction.cleanup.nested_archives='{}'",
                    if keep { "keep" } else { "delete" }
                ));
            }
        }
        Operation::List => args.push("list".into()),
        Operation::Test => args.push("test".into()),
        Operation::Detect => args.push("detect".into()),
    }
    // clap propagates a global repeatable option from only one command
    // level. Keep all --set patches together below the subcommand.
    if temporary {
        args.extend([
            "--set=passwords.save_success=false".into(),
            "--set=passwords.record_statistics=false".into(),
        ]);
    }
    if let Some(encoding) = rules.encoding {
        args.push(format!("--encoding={encoding}"));
    }
    args.push("--json".into());
    args.extend(inputs.into_iter().map(|p| p.display().to_string()));
    let matches = Cli::command().try_get_matches_from(args)?;
    let mut cli = Cli::from_arg_matches(&matches)?;
    cli.db = original.db;
    if let (Command::Extract(x), Some(selection)) = (&mut cli.command, members) {
        x.members = selection;
    }
    if let Some(value) = password {
        if value.is_empty() || value.len() > 2048 || value.contains(['\n', '\r', '\0']) {
            return Err("expected a non-empty single line password".into());
        }
        let candidates = match &mut cli.command {
            Command::Extract(x) => &mut x.password,
            Command::Test(x) => &mut x.password,
            Command::List(x) => &mut x.password,
            _ => return Err("operation does not accept a password".into()),
        };
        if !temporary && !cli.stateless {
            let db = open_state_db(cli.db.clone(), smartzip_config::StateMode::ReadWrite)?;
            let repo = PasswordRepository::new(db.connection());
            if repo.get_by_value(&value)?.is_none() {
                repo.upsert(smartzip_db::password::NewPassword {
                    value: &value,
                    source: "service",
                    pinned: false,
                })?;
            }
        }
        candidates.push(value);
    }
    Ok((cli, Some(matches)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn selected_members_never_silently_turn_into_full_extraction() {
        let mut req = json!({"op":"extract","inputs":["/in"],"output":"/out","members":[]});
        let resolve = |req| {
            prepare(
                Cli::parse_from(["sz", "--stateless", "service"]),
                serde_json::from_value(req).unwrap(),
            )
        };
        assert!(resolve(req.clone()).is_err());
        req["members"] = json!([9, 7]);
        req["password"] = json!("  example  ");
        req["temporary"] = json!(true);
        req["rules"] =
            json!({"recursive":true, "keep_extensions":["cbz"],"max_files":123, "layout":"raw"});
        let (cli, matches) = resolve(req).unwrap();
        assert!(cli.no_recursive);
        let mut cfg = smartzip_config::ResolvedConfig::load(None).unwrap();
        apply_cli_overrides(&cli, &matches.unwrap(), &mut cfg).unwrap();
        assert_eq!(cfg.values.extraction.recursion.keep_extensions, ["cbz"]);
        assert_eq!(cfg.values.limits.max_files, 123);
        assert!(!cfg.values.passwords.save_success);
        assert!(!cfg.values.passwords.record_statistics);
        assert!(cfg.values.extraction.output.reject_links);
        let Command::Extract(x) = cli.command else {
            panic!()
        };
        assert_eq!(x.password, ["  example  "]);
        assert_eq!(x.members, [9, 7]);
    }
}
