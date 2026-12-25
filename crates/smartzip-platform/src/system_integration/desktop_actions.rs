use super::*;
// Match the installer: Exec has desktop-entry escaping, never shell interpolation.
fn quoted_executable(path: &Path) -> io::Result<String> {
    let value = path
        .to_str()
        .ok_or_else(|| io::Error::other("桌面启动器需要 UTF-8 可执行路径"))?;
    if value.contains(['\n', '\r', '\0']) {
        return Err(io::Error::other("桌面启动路径含不支持的控制字符"));
    }
    let mut value = value.replace('%', "%%");
    for character in ['\\', '"', '`', '$'] {
        value = value.replace(character, &format!("\\{character}"));
    }
    Ok(format!("\"{}\"", value.replace('\\', "\\\\")))
}
pub(super) fn contents(
    executable: &Path,
    packaged_launcher: Option<&Path>,
    items: &[QuickAction],
) -> io::Result<String> {
    // A packaged launcher supplies runtime libraries and backend discovery.
    let executable = if let Some(launcher) = packaged_launcher {
        if !launcher.is_absolute() || !launcher.is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "打包启动器必须是存在的绝对文件路径",
            ));
        }
        launcher
    } else {
        executable
    };
    let exec = quoted_executable(executable)?;
    let mime = archive_types()
        .iter()
        .map(|f| f.mime.as_str())
        .collect::<Vec<_>>()
        .join(";");
    validate_actions(items)?;
    let mut desktop=format!("[Desktop Entry]\nType=Application\nName=SmartZip\nIcon=org.smartzip.SmartZip\nComment=Extract and browse archives\nExec={exec} -- %F\nTerminal=false\nCategories=Utility;Archiving;\nMimeType={mime};\n");
    if !items.is_empty() {
        desktop.push_str("Actions=");
        for i in 1..=items.len() {
            desktop.push_str(&format!("Action{i};"));
        }
        desktop.push('\n');
    }
    for (index, item) in items.iter().enumerate() {
        let name = item.label.replace('\\', "\\\\");
        let flag = item.action.flag();
        let preset = item
            .preset
            .as_deref()
            .map(|value| format!(" --preset {value}"))
            .unwrap_or_default();
        desktop.push_str(&format!(
            "\n[Desktop Action Action{}]\nName={name}\nExec={exec} {flag}{preset} -- %F\n",
            index + 1
        ));
    }
    Ok(desktop)
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn presets_keep_their_order_and_are_never_shell_fragments() {
        let path = Path::new("/tmp/smartzip-gui");
        let mut items = default_quick_actions();
        items.reverse();
        items[0].preset = Some("归档_常用".into());
        items[0].label = r"中文 $% \s".into();
        let text = contents(path, None, &items).unwrap();
        assert!(text.contains("Actions=Action1;Action2;Action3;\n"));
        assert!(text.contains(
            "Name=中文 $% \\\\s\nExec=\"/tmp/smartzip-gui\" --create --preset 归档_常用 -- %F"
        ));
        assert!(text.find(" --create").unwrap() < text.find(" --browse").unwrap());
        assert!(!contents(path, None, &[]).unwrap().contains("Actions="));
        items[0].preset = Some("%F".into());
        assert!(contents(path, None, &items).is_err());
    }

    #[test]
    fn desktop_actions_preserve_literal_paths_and_multi_open() {
        let text = contents(
            Path::new("/opt/中文 space/$`100%\"/smartzip-gui"),
            None,
            &default_quick_actions(),
        )
        .unwrap();
        assert!(text.contains(" -- %F\n"));
        assert!(text.contains(" --quick-extract -- %F\n"));
        assert!(text.contains("100%%"));
        assert!(text.contains("\\\\$"));
        assert!(text.contains("MimeType=application/zip;"));
        assert!(contents(
            Path::new("/opt/bad\nExec=sh"),
            None,
            &default_quick_actions()
        )
        .is_err());
    }

    #[test]
    fn registration_preserves_packaged_launcher_for_both_actions() {
        let directory = tempfile::tempdir().unwrap();
        let launcher = directory.path().join("smartzip-gui");
        std::fs::write(&launcher, "#!/bin/sh\n").unwrap();
        let binary = directory.path().join(".smartzip-gui-wrapped");
        let text = contents(&binary, Some(&launcher), &default_quick_actions()).unwrap();
        let quoted = quoted_executable(&launcher).unwrap();
        assert!(text.contains(&format!("Exec={quoted} -- %F\n")));
        assert!(text.contains(&format!("Exec={quoted} --quick-extract -- %F\n")));
        assert!(!text.contains(".smartzip-gui-wrapped"));
        assert!(contents(
            &binary,
            Some(Path::new("relative-launcher")),
            &default_quick_actions()
        )
        .is_err());
        assert!(contents(
            &binary,
            Some(&directory.path().join("missing")),
            &default_quick_actions()
        )
        .is_err());
    }
}
