use super::*;
use std::{io::Write, process::Command};
const DESKTOP_ID: &str = "org.smartzip.SmartZip.desktop";
fn launcher() -> io::Result<PathBuf> {
    let data = crate::PlatformPaths::try_new()?.data_dir;
    Ok(data
        .parent()
        .ok_or_else(|| io::Error::other("数据目录无效"))?
        .join("applications")
        .join(DESKTOP_ID))
}
pub(super) fn register() -> io::Result<PathBuf> {
    let path = launcher()?;
    let parent = path.parent().unwrap();
    std::fs::create_dir_all(parent)?;
    if path.is_symlink() {
        return Err(io::Error::other("拒绝替换符号链接启动器"));
    }
    let mut file = tempfile::NamedTempFile::new_in(parent)?;
    let packaged_launcher = std::env::var_os("SMARTZIP_GUI_LAUNCHER").map(PathBuf::from);
    file.write_all(
        desktop_actions::contents(
            &std::env::current_exe()?,
            packaged_launcher.as_deref(),
            &quick_actions()?,
        )?
        .as_bytes(),
    )?;
    file.as_file().sync_all()?;
    file.persist(&path).map_err(|e| e.error)?;
    // Optional MIME cache refresh; setting defaults is a separate explicit operation.
    let _ = Command::new("update-desktop-database").arg(parent).output();
    Ok(path)
}
pub(super) fn status() -> io::Result<IntegrationStatus> {
    let launcher = launcher()?;
    let mut associations = Vec::new();
    for format in archive_types() {
        let output = Command::new("xdg-mime")
            .args(["query", "default", &format.mime])
            .output()?;
        if !output.status.success() {
            return Err(io::Error::other("xdg-mime 无法读取默认打开方式"));
        }
        let app = String::from_utf8_lossy(&output.stdout).trim().to_owned();
        let is_default = app == DESKTOP_ID;
        associations.push(Association {
            format,
            application: (!app.is_empty()).then(|| PathBuf::from(app)),
            is_default,
        });
    }
    Ok(IntegrationStatus {
        bundle: launcher.is_file().then_some(launcher),
        associations,
        finder_installed: false,
    })
}
pub(super) fn set_default(
    extension: &str,
    done: Box<dyn Fn(Result<(), String>) + Send + Sync>,
) -> io::Result<()> {
    let format = archive_types()
        .into_iter()
        .find(|f| f.extension == extension)
        .ok_or_else(|| io::Error::other("不支持的归档类型"))?;
    if !launcher()?.is_file() {
        return Err(io::Error::other("请先注册打开方式"));
    }
    std::thread::spawn(move || {
        let result = Command::new("xdg-mime")
            .args(["default", DESKTOP_ID, &format.mime])
            .output()
            .map_err(|e| e.to_string())
            .and_then(|r| {
                if r.status.success() {
                    Ok(())
                } else {
                    Err("系统未能更改默认程序".into())
                }
            });
        done(result);
    });
    Ok(())
}
