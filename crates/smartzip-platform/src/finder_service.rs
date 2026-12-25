//! Finder Quick Actions. Stage all workflows before changing any generated item.
//! Foreign workflows, including edited copies, are never replaced or removed.
use crate::system_integration::{validate_actions, QuickAction};
use std::{
    io,
    path::{Path, PathBuf},
};
#[cfg(any(target_os = "macos", test))]
use {plist::Value, std::fs};

#[cfg(any(target_os = "macos", test))]
const SERVICE_NAME: &str = "SmartZip 快速解压.workflow";
#[cfg(any(target_os = "macos", test))]
const OWNER_MARKER: &str = ".smartzip-owner";
#[cfg(any(target_os = "macos", test))]
const OWNER_VALUE: &str = "SmartZip Finder Quick Action";

#[cfg(target_os = "macos")]
fn services() -> io::Result<PathBuf> {
    Ok(directories::BaseDirs::new()
        .ok_or_else(|| io::Error::other("找不到用户目录"))?
        .home_dir()
        .join("Library/Services"))
}
#[cfg(not(target_os = "macos"))]
fn unsupported() -> io::Error {
    io::Error::new(io::ErrorKind::Unsupported, "仅 macOS 支持 Finder 快速操作")
}

pub fn install(bundle: &Path, items: &[QuickAction]) -> io::Result<PathBuf> {
    validate_actions(items)?;
    #[cfg(target_os = "macos")]
    {
        let root = services()?;
        replace(&root, bundle, items)?;
        Ok(root)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = bundle;
        Err(unsupported())
    }
}

pub fn installed() -> io::Result<bool> {
    #[cfg(target_os = "macos")]
    {
        Ok(!owned_workflows(&services()?)?.is_empty())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(unsupported())
    }
}

pub fn remove() -> io::Result<()> {
    #[cfg(target_os = "macos")]
    {
        replace(&services()?, Path::new(""), &[])
    }
    #[cfg(not(target_os = "macos"))]
    {
        Err(unsupported())
    }
}

#[cfg(any(target_os = "macos", test))]
fn owned_workflows(root: &Path) -> io::Result<Vec<PathBuf>> {
    if !root.try_exists()? {
        return Ok(vec![]);
    }
    let mut paths = Vec::new();
    for entry in fs::read_dir(root)? {
        let path = entry?.path();
        if path
            .file_name()
            .and_then(|v| v.to_str())
            .is_some_and(|name| {
                name == SERVICE_NAME
                    || (name.starts_with("SmartZip ")
                        && name.ends_with(".workflow")
                        && name[9..]
                            .as_bytes()
                            .get(..2)
                            .is_some_and(|n| n.iter().all(u8::is_ascii_digit)))
            })
            && owns_service(&path)
        {
            paths.push(path);
        }
    }
    Ok(paths)
}

#[cfg(any(target_os = "macos", test))]
fn replace(root: &Path, bundle: &Path, items: &[QuickAction]) -> io::Result<()> {
    validate_actions(items)?;
    let old = owned_workflows(root)?;
    if items.is_empty() && old.is_empty() {
        return Ok(());
    }
    fs::create_dir_all(root)?;
    let scratch = tempfile::Builder::new()
        .prefix(".smartzip-finder-")
        .tempdir_in(root)?;
    let mut staged = Vec::new();
    for (index, item) in items.iter().enumerate() {
        // Finder can order Services independently; the numeric prefix keeps
        // the intended order visible, even in alphabetical menus.
        let title = format!(
            "SmartZip {:02} {}",
            index + 1,
            item.label.replace(['/', ':'], "／")
        );
        let path = root.join(format!("{title}.workflow"));
        if fs::symlink_metadata(&path).is_ok() && !owns_service(&path) {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("保留已修改或同名的快速操作：{}", path.display()),
            ));
        }
        let temp = scratch.path().join(format!("new-{index}"));
        let contents = temp.join("Contents");
        fs::create_dir_all(&contents)?;
        let document = contents.join("document.wflow");
        let info = contents.join("Info.plist");
        write_plist(&document, workflow_document(bundle, item))?;
        write_plist(&info, info_plist(&title))?;
        fs::write(
            contents.join(OWNER_MARKER),
            owner_manifest(&document, &info)?,
        )?;
        staged.push((temp, path));
    }
    let mut moved = Vec::new();
    let update = (|| {
        for (index, path) in old.into_iter().enumerate() {
            let backup = scratch.path().join(format!("old-{index}"));
            fs::rename(&path, &backup)?;
            moved.push((path, backup));
        }
        for (source, destination) in staged {
            fs::rename(&source, &destination)?;
            moved.push((source, destination));
        }
        Ok(())
    })();
    if let Err(error) = update {
        for (original, current) in moved.into_iter().rev() {
            if fs::rename(current, original).is_err() {
                return Err(io::Error::other(format!(
                    "无法还原全部快速操作，备份保留在 {}：{error}",
                    scratch.keep().display()
                )));
            }
        }
        return Err(error);
    }
    Ok(())
}

#[cfg(any(target_os = "macos", test))]
fn owns_service(path: &Path) -> bool {
    if !path.is_dir()
        || path.is_symlink()
        || fs::read_dir(path).map_or(true, |entries| entries.count() != 1)
    {
        return false;
    }
    let contents = path.join("Contents");
    if !contents.is_dir() || contents.is_symlink() {
        return false;
    }
    let entries = match fs::read_dir(&contents) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    let mut names = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => return false,
        };
        if entry.path().is_symlink() {
            return false;
        }
        names.push(entry.file_name());
    }
    names.sort();
    if names
        != [
            std::ffi::OsString::from(OWNER_MARKER),
            std::ffi::OsString::from("Info.plist"),
            std::ffi::OsString::from("document.wflow"),
        ]
    {
        return false;
    }
    let marker = match fs::read_to_string(contents.join(OWNER_MARKER)) {
        Ok(marker) => marker,
        Err(_) => return false,
    };
    let expected = format!(
        "{OWNER_VALUE}\ndocument.wflow={}\nInfo.plist={}\n",
        content_hash(&contents.join("document.wflow")),
        content_hash(&contents.join("Info.plist")),
    );
    marker == expected
}

#[cfg(any(target_os = "macos", test))]
fn content_hash(path: &Path) -> String {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return String::new(),
    };
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    format!("{hash:016x}")
}

#[cfg(any(target_os = "macos", test))]
fn owner_manifest(document: &Path, info: &Path) -> io::Result<String> {
    let document_hash = content_hash(document);
    let info_hash = content_hash(info);
    if document_hash.is_empty() || info_hash.is_empty() {
        return Err(io::Error::other("unable to fingerprint generated workflow"));
    }
    Ok(format!(
        "{OWNER_VALUE}\ndocument.wflow={document_hash}\nInfo.plist={info_hash}\n"
    ))
}

#[cfg(any(target_os = "macos", test))]
fn write_plist(path: &Path, value: Value) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    plist::to_writer_xml(&mut file, &value).map_err(io::Error::other)
}

#[cfg(any(target_os = "macos", test))]
fn dict(entries: impl IntoIterator<Item = (&'static str, Value)>) -> Value {
    Value::Dictionary(
        entries
            .into_iter()
            .map(|(key, value)| (String::from(key), value))
            .collect(),
    )
}

#[cfg(any(target_os = "macos", test))]
fn shell_quote(value: &Path) -> String {
    let value = value.to_string_lossy();
    format!("'{}'", value.replace('\'', "'\\''"))
}

#[cfg(any(target_os = "macos", test))]
fn workflow_document(bundle: &Path, item: &QuickAction) -> Value {
    let executable = bundle.join("Contents/MacOS/smartzip-gui");
    let preset = item
        .preset
        .as_deref()
        .map(|name| format!(" --preset {}", shell_quote(Path::new(name))))
        .unwrap_or_default();
    let command = format!(
        r#"exec {} --finder-action {}{preset} -- "$@""#,
        shell_quote(&executable),
        item.action.flag()
    );
    let action = dict([
        (
            "action",
            dict([
                (
                    "ActionParameters",
                    dict([
                        ("COMMAND_STRING", Value::String(command)),
                        ("inputMethod", Value::Integer(1.into())),
                        ("shell", Value::String("/bin/sh".into())),
                    ]),
                ),
                (
                    "BundleIdentifier",
                    Value::String("com.apple.RunShellScript".into()),
                ),
                (
                    "ActionBundlePath",
                    Value::String("/System/Library/Automator/Run Shell Script.action".into()),
                ),
                ("ActionName", Value::String("Run Shell Script".into())),
            ]),
        ),
        ("isViewVisible", Value::Integer(1.into())),
    ]);
    dict([
        ("AMDocumentVersion", Value::String("2".into())),
        ("actions", Value::Array(vec![action])),
        ("connectors", dict([])),
        (
            "workflowMetaData",
            dict([
                (
                    "applicationBundleID",
                    Value::String("com.apple.finder".into()),
                ),
                (
                    "inputTypeIdentifier",
                    Value::String("com.apple.Automator.fileSystemObject".into()),
                ),
                (
                    "workflowTypeIdentifier",
                    Value::String("com.apple.Automator.servicesMenu".into()),
                ),
                ("presentationMode", Value::Integer(15.into())),
            ]),
        ),
    ])
}

#[cfg(any(target_os = "macos", test))]
fn info_plist(title: &str) -> Value {
    dict([(
        "NSServices",
        Value::Array(vec![dict([
            ("NSMessage", Value::String("runWorkflowAsService".into())),
            (
                "NSMenuItem",
                dict([("default", Value::String(title.into()))]),
            ),
            (
                "NSSendFileTypes",
                Value::Array(vec![Value::String("public.item".into())]),
            ),
            (
                "NSRequiredContext",
                dict([(
                    "NSApplicationIdentifier",
                    Value::String("com.apple.finder".into()),
                )]),
            ),
        ])]),
    )])
}

#[cfg(test)]
mod tests {
    use super::*;
    fn create() -> QuickAction {
        QuickAction {
            action: crate::system_integration::QuickIntent::Create,
            preset: Some("常用_1".into()),
            label: "存档 / 备份".into(),
        }
    }
    #[test]
    fn updates_only_owned_workflows_in_requested_order() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path();
        let mut items = crate::system_integration::default_quick_actions();
        items[2] = create();
        replace(folder, folder, &items).unwrap();
        let first = folder.join("SmartZip 01 浏览归档.workflow");
        assert!(owns_service(&first));
        let edited = folder.join("SmartZip 03 存档 ／ 备份.workflow");
        fs::write(edited.join("note"), b"keep").unwrap();
        assert!(replace(folder, folder, &items).is_err());
        assert!(owns_service(&first));
        items.reverse();
        replace(folder, folder, &items).unwrap();
        assert!(!first.exists());
        let moved = folder.join("SmartZip 01 存档 ／ 备份.workflow");
        assert!(owns_service(&moved));
        let info = Value::from_file(moved.join("Contents/Info.plist")).unwrap();
        assert_eq!(
            info.as_dictionary().unwrap()["NSServices"]
                .as_array()
                .unwrap()[0]
                .as_dictionary()
                .unwrap()["NSMenuItem"]
                .as_dictionary()
                .unwrap()["default"]
                .as_string(),
            Some("SmartZip 01 存档 ／ 备份")
        );
        replace(folder, folder, &[]).unwrap();
        assert_eq!(fs::read(edited.join("note")).unwrap(), b"keep");
        assert!(owned_workflows(folder).unwrap().is_empty());
    }

    #[test]
    fn workflow_quotes_bundle_paths_and_arguments() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("workflow.plist");
        write_plist(
            &path,
            workflow_document(Path::new("/tmp/a path/it's SmartZip.app"), &create()),
        )
        .unwrap();
        let value = Value::from_file(&path).unwrap();
        let action = &value
            .as_dictionary()
            .unwrap()
            .get("actions")
            .unwrap()
            .as_array()
            .unwrap()[0];
        let action = action
            .as_dictionary()
            .unwrap()
            .get("action")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            action.get("BundleIdentifier").unwrap().as_string(),
            Some("com.apple.RunShellScript")
        );
        let parameters = action
            .get("ActionParameters")
            .unwrap()
            .as_dictionary()
            .unwrap();
        assert_eq!(
            parameters.get("inputMethod").unwrap().as_signed_integer(),
            Some(1)
        );
        assert_eq!(
            parameters.get("shell").unwrap().as_string(),
            Some("/bin/sh")
        );
        let command = parameters
            .get("COMMAND_STRING")
            .unwrap()
            .as_string()
            .unwrap();
        assert!(command.contains("'/tmp/a path/it'\\''s SmartZip.app/Contents/MacOS/smartzip-gui'"));
        assert!(command.contains("--finder-action --create --preset '常用_1' -- \"$@\""));
    }

    #[test]
    fn owner_marker_distinguishes_generated_bundle() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join(SERVICE_NAME);
        fs::create_dir_all(bundle.join("Contents")).unwrap();
        assert!(!owns_service(&bundle));
        let contents = bundle.join("Contents");
        fs::write(contents.join("document.wflow"), b"workflow").unwrap();
        fs::write(contents.join("Info.plist"), b"info").unwrap();
        fs::write(
            contents.join(OWNER_MARKER),
            owner_manifest(
                &contents.join("document.wflow"),
                &contents.join("Info.plist"),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(owns_service(&bundle));
        fs::write(contents.join("Info.plist"), b"user-owned\n").unwrap();
        assert!(!owns_service(&bundle));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn automator_runs_generated_workflow_with_file_arguments() {
        if !Path::new("/usr/bin/automator").is_file() {
            return;
        }
        use std::os::unix::fs::PermissionsExt;

        let root = tempfile::tempdir().unwrap();
        let app = root.path().join("SmartZip app's.app");
        let executable = app.join("Contents/MacOS/smartzip-gui");
        fs::create_dir_all(executable.parent().unwrap()).unwrap();
        let log = root.path().join("arguments.log");
        fs::write(
            &executable,
            format!("#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\n", shell_quote(&log)),
        )
        .unwrap();
        fs::set_permissions(&executable, fs::Permissions::from_mode(0o755)).unwrap();

        let workflow = root.path().join("SmartZip.workflow/Contents");
        fs::create_dir_all(&workflow).unwrap();
        write_plist(
            &workflow.join("document.wflow"),
            workflow_document(&app, &create()),
        )
        .unwrap();
        let input = root.path().join("中文 $ (a); file's.zip");
        fs::write(&input, b"test").unwrap();
        let status = std::process::Command::new("/usr/bin/automator")
            .args([
                "-i",
                input.to_str().unwrap(),
                workflow.join("document.wflow").to_str().unwrap(),
            ])
            .status()
            .unwrap();
        assert!(status.success());
        assert_eq!(
            fs::read_to_string(log).unwrap(),
            format!(
                "--finder-action\n--create\n--preset\n常用_1\n--\n{}\n",
                input.display()
            )
        );
    }
}
