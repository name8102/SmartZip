#[cfg(target_os = "macos")]
use std::io::Read;
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum OpenIntent {
    Default,
    Create,
    Preview,
    QuickExtract,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct OpenRequest {
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) intent: OpenIntent,
    pub(crate) preset: Option<String>,
}

pub(crate) fn parse_args(
    args: impl IntoIterator<Item = OsString>,
) -> Result<OpenRequest, &'static str> {
    let mut args = args.into_iter().peekable();
    let mut preset = None;
    let mut intent = OpenIntent::Default;
    while let Some(arg) = args.peek() {
        let next = match arg.to_str() {
            Some("--browse") => OpenIntent::Preview,
            Some("--create") => OpenIntent::Create,
            Some("--quick-extract") => OpenIntent::QuickExtract,
            Some("--preset") => {
                args.next();
                let name = args
                    .next()
                    .and_then(|s| s.into_string().ok())
                    .filter(|s| !s.is_empty() && !s.starts_with("--"))
                    .ok_or("--preset 需要预设名")?;
                if preset.replace(name).is_some() {
                    return Err("请只指定一个预设");
                }
                continue;
            }
            Some("--") => {
                args.next();
                break;
            }
            _ => break,
        };
        if intent != OpenIntent::Default {
            return Err("请只指定一种操作");
        }
        args.next();
        intent = next;
    }
    if preset.is_some() && !matches!(intent, OpenIntent::Create | OpenIntent::QuickExtract) {
        return Err("请用 --create 或 --quick-extract 指定预设操作");
    }
    let paths = args.map(PathBuf::from).collect();
    Ok(OpenRequest {
        paths,
        intent,
        preset,
    })
}

pub(crate) fn path_from_url(raw_url: &str) -> Option<PathBuf> {
    let url = url::Url::parse(raw_url).ok()?;
    if url.scheme() != "file"
        || url.username() != ""
        || url.password().is_some()
        || url.port().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || matches!(url.host_str(), Some(host) if !host.eq_ignore_ascii_case("localhost"))
    {
        return None;
    }
    url.to_file_path().ok()
}

fn smartzip_request_from_url(url: &url::Url, expected_token: Option<&str>) -> Option<OpenRequest> {
    if url.scheme() != "smartzip"
        || url.path() != ""
        || url.username() != ""
        || url.password().is_some()
        || url.port().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let intent = match url.host_str()? {
        "extract" => OpenIntent::QuickExtract,
        "create" => OpenIntent::Create,
        "browse" => OpenIntent::Preview,
        _ => return None,
    };
    let mut preset = None;
    let query = url.query()?;
    let mut paths = Vec::new();
    let mut token_seen = false;
    for pair in query.split('&') {
        let (key, _) = pair.split_once('=')?;
        if !matches!(key, "path" | "token" | "preset") {
            return None;
        }
        let (key, value) = url::form_urlencoded::parse(pair.as_bytes()).next()?;
        if key == "preset" {
            if preset.is_some()
                || intent == OpenIntent::Preview
                || !smartzip_config::valid_preset_name(&value)
            {
                return None;
            }
            preset = Some(value.into_owned());
        } else if key == "token" {
            if token_seen {
                return None;
            }
            token_seen = true;
            if value != expected_token? {
                return None;
            }
        } else {
            let path = PathBuf::from(value.into_owned());
            let path_string = path.to_str()?;
            if path_string.is_empty() || path_string.contains('\0') || !path.is_absolute() {
                return None;
            }
            paths.push(path);
        }
    }
    if !paths.is_empty() && token_seen && expected_token.is_some() {
        Some(OpenRequest {
            paths,
            intent,
            preset,
        })
    } else {
        None
    }
}

pub(crate) fn request_from_url(raw_url: &str, expected_token: Option<&str>) -> Option<OpenRequest> {
    let url = url::Url::parse(raw_url).ok()?;
    if url.scheme() == "file" {
        return Some(OpenRequest {
            paths: vec![path_from_url(raw_url)?],
            intent: OpenIntent::Default,
            preset: None,
        });
    }
    smartzip_request_from_url(&url, expected_token)
}

pub(crate) fn requests_from_urls(urls: impl IntoIterator<Item = String>) -> Vec<OpenRequest> {
    let urls: Vec<String> = urls.into_iter().collect();
    let expected_token = if urls.iter().any(|raw_url| {
        url::Url::parse(raw_url)
            .ok()
            .is_some_and(|url| url.scheme() == "smartzip")
    }) {
        finder_token()
    } else {
        None
    };
    requests_with_token(urls, expected_token.as_deref())
}

fn requests_with_token(
    urls: impl IntoIterator<Item = String>,
    expected_token: Option<&str>,
) -> Vec<OpenRequest> {
    urls.into_iter()
        .filter_map(|url| request_from_url(&url, expected_token))
        .collect()
}

fn finder_url(request: &OpenRequest, token: &str) -> Option<String> {
    if token.is_empty() || request.paths.is_empty() {
        return None;
    }
    let mut url = url::Url::parse(match request.intent {
        OpenIntent::QuickExtract => "smartzip://extract",
        OpenIntent::Create => "smartzip://create",
        OpenIntent::Preview => "smartzip://browse",
        OpenIntent::Default => return None,
    })
    .ok()?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("token", token);
        if let Some(name) = request.preset.as_deref() {
            if request.intent == OpenIntent::Preview || !smartzip_config::valid_preset_name(name) {
                return None;
            }
            query.append_pair("preset", name);
        }
        for path in &request.paths {
            let path = path.to_str()?;
            if path.is_empty() || path.contains('\0') || !Path::new(path).is_absolute() {
                return None;
            }
            query.append_pair("path", path);
        }
    }
    let url: String = url.into();
    Some(url)
}

fn finder_request(args: &[OsString]) -> Result<OpenRequest, &'static str> {
    match args.split_first() {
        Some((flag, args)) if flag == "--finder-action" => parse_args(args.iter().cloned()),
        // Existing workflows use the original flag followed by literal paths.
        Some((flag, paths)) if flag == "--finder-quick-extract" => Ok(OpenRequest {
            paths: paths.iter().map(PathBuf::from).collect(),
            intent: OpenIntent::QuickExtract,
            preset: None,
        }),
        _ => Err("无法识别的 Finder 操作"),
    }
}

pub(crate) fn forward_finder_action(args: &[OsString]) -> Result<(), String> {
    let request = finder_request(args)?;
    let token = finder_token().ok_or("Finder 操作令牌不可用")?;
    let url = finder_url(&request, &token).ok_or("Finder 操作、预设或路径无效")?;
    forward_finder_url(&url)
}

#[cfg(target_os = "macos")]
fn finder_token() -> Option<String> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let path = smartzip_platform::PlatformPaths::try_new()
        .ok()?
        .data_dir
        .join("finder-open-token");
    std::fs::create_dir_all(path.parent()?).ok()?;
    if let Ok(token) = read_token(&path) {
        return Some(token);
    }
    let mut bytes = [0u8; 32];
    std::fs::File::open("/dev/urandom")
        .ok()?
        .read_exact(&mut bytes)
        .ok()?;
    let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    match OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)
    {
        Ok(mut file) => {
            file.write_all(token.as_bytes()).ok()?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return read_token(&path).ok();
        }
        Err(_) => return None,
    }
    read_token(&path).ok()
}

#[cfg(target_os = "macos")]
fn read_token(path: &Path) -> std::io::Result<String> {
    let metadata = std::fs::symlink_metadata(path)?;
    use std::os::unix::fs::PermissionsExt;
    if !metadata.file_type().is_file()
        || metadata.len() != 64
        || metadata.permissions().mode() & 0o077 != 0
    {
        return Err(std::io::Error::other("invalid private token file"));
    }
    let bytes = std::fs::read(path)?;
    let token = std::str::from_utf8(&bytes)
        .map_err(std::io::Error::other)?
        .to_owned();
    if bytes.len() != 64 || !token.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(std::io::Error::other("invalid token"));
    }
    Ok(token)
}

#[cfg(not(target_os = "macos"))]
fn finder_token() -> Option<String> {
    None
}

#[cfg(target_os = "macos")]
fn forward_finder_url(url: &str) -> Result<(), String> {
    let status = std::process::Command::new("/usr/bin/open")
        .args(["-b", "org.smartzip.SmartZip", url])
        .status()
        .map_err(|e| format!("failed to invoke Finder handoff: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("Finder handoff exited with {status}"))
    }
}

#[cfg(not(target_os = "macos"))]
fn forward_finder_url(_url: &str) -> Result<(), String> {
    Err("Finder quick extract is unsupported on this platform".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_quick_extract_only_as_first_flag() {
        let r = parse_args([
            OsString::from("--quick-extract"),
            OsString::from("--"),
            OsString::from("-archive.zip"),
        ])
        .unwrap();
        assert_eq!(r.intent, OpenIntent::QuickExtract);
        assert_eq!(r.paths, vec![PathBuf::from("-archive.zip")]);
        let r = parse_args([
            OsString::from("archive.zip"),
            OsString::from("--quick-extract"),
        ])
        .unwrap();
        assert_eq!(r.intent, OpenIntent::Default);
        assert_eq!(r.paths[1], PathBuf::from("--quick-extract"));
        let r = parse_args([
            OsString::from("--"),
            OsString::from("a.zip"),
            OsString::from("--"),
        ])
        .unwrap();
        assert_eq!(r.paths, vec![PathBuf::from("a.zip"), PathBuf::from("--")]);
    }
    #[test]
    fn create_with_preset_distinguishes_flags_from_literal_names() {
        let r = parse_args(
            [
                "--create",
                "--preset",
                "共享 ZIP",
                "--",
                "--browse",
                "a & b",
            ]
            .map(OsString::from),
        )
        .unwrap();
        assert_eq!(r.intent, OpenIntent::Create);
        assert_eq!(r.preset.as_deref(), Some("共享 ZIP"));
        assert_eq!(r.paths, [PathBuf::from("--browse"), PathBuf::from("a & b")]);
        assert!(parse_args(["--create", "--preset", "--"].map(OsString::from)).is_err());
        assert!(parse_args(["--browse", "--quick-extract"].map(OsString::from)).is_err());
    }
    #[test]
    fn file_url_decodes_unicode_and_rejects_remote() {
        assert_eq!(
            request_from_url("file:///tmp/%E4%B8%AD%E6%96%87%20archive.zip", None)
                .unwrap()
                .paths[0],
            PathBuf::from("/tmp/中文 archive.zip")
        );
        assert_eq!(request_from_url("file://server/archive.zip", None), None);
        assert_eq!(request_from_url("file:///tmp/archive.zip?x=1", None), None);
        assert_eq!(
            request_from_url("https://example.com/archive.zip", None),
            None
        );
    }
    #[test]
    fn finder_actions_keep_literal_paths_and_binding() {
        for (flag, intent, preset) in [
            ("--create", OpenIntent::Create, Some("压缩_1")),
            ("--quick-extract", OpenIntent::QuickExtract, Some("整理")),
            ("--browse", OpenIntent::Preview, None),
        ] {
            let mut raw = vec!["--finder-action", flag];
            if let Some(name) = preset {
                raw.extend(["--preset", name]);
            }
            raw.extend(["--", "/tmp/中文 & %2F+ #?.zip", "/tmp/--preset"]);
            let request =
                finder_request(&raw.into_iter().map(OsString::from).collect::<Vec<_>>()).unwrap();
            assert_eq!(request.intent, intent);
            assert_eq!(request.preset.as_deref(), preset);
            let url = finder_url(&request, "abc").unwrap();
            assert_eq!(request_from_url(&url, Some("abc")), Some(request));
            assert!(request_from_url(&url, Some("wrong")).is_none());
            assert!(request_from_url(&format!("{url}&preset=another"), Some("abc")).is_none());
        }
        let legacy =
            finder_request(&["--finder-quick-extract", "/tmp/a.zip"].map(OsString::from)).unwrap();
        assert_eq!(legacy.intent, OpenIntent::QuickExtract);
        assert_eq!(legacy.preset, None);
    }

    #[test]
    fn smartzip_url_roundtrips_multiple_paths() {
        let paths = vec![
            PathBuf::from("/tmp/中文 archive.zip"),
            PathBuf::from("/tmp/a&b.zip"),
        ];
        let url = finder_url(
            &OpenRequest {
                paths: paths.clone(),
                intent: OpenIntent::QuickExtract,
                preset: None,
            },
            "test-token",
        )
        .unwrap();
        assert_eq!(
            request_from_url(&url, Some("test-token")),
            Some(OpenRequest {
                paths,
                intent: OpenIntent::QuickExtract,
                preset: None
            })
        );
    }
    #[test]
    fn smartzip_url_accepts_large_selections_without_application_caps() {
        let paths: Vec<_> = (0..1001)
            .map(|i| PathBuf::from(format!("/tmp/{}/archive-{i}.zip", "a".repeat(300))))
            .collect();
        let url = finder_url(
            &OpenRequest {
                paths: paths.clone(),
                intent: OpenIntent::QuickExtract,
                preset: None,
            },
            "test-token",
        )
        .unwrap();
        assert!(url.len() > 256 * 1024);
        assert_eq!(
            request_from_url(&url, Some("test-token")).unwrap().paths,
            paths
        );
    }
    #[test]
    fn smartzip_url_rejects_unlisted_parts() {
        assert_eq!(
            request_from_url(
                "smartzip://extract/foo?token=test-token&path=%2Ftmp%2Fa.zip",
                Some("test-token")
            ),
            None
        );
        assert_eq!(
            request_from_url(
                "smartzip://other?token=test-token&path=%2Ftmp%2Fa.zip",
                Some("test-token")
            ),
            None
        );
        assert_eq!(
            request_from_url(
                "smartzip://extract?token=test-token&path=%2Ftmp%2Fa.zip&x=y",
                Some("test-token")
            ),
            None
        );
        assert_eq!(
            request_from_url(
                "smartzip://extract?token=test-token&path=relative.zip",
                Some("test-token")
            ),
            None
        );
    }

    #[test]
    fn keeps_mixed_url_intents_separate() {
        let requests = requests_with_token(
            [
                "file:///tmp/a.zip".into(),
                "smartzip://extract?token=test-token&path=%2Ftmp%2Fb.zip".into(),
            ],
            Some("test-token"),
        );
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].intent, OpenIntent::Default);
        assert_eq!(requests[1].intent, OpenIntent::QuickExtract);
    }
}
