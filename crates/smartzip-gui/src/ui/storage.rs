//! Device-local state. Partial extractions and externally edited copies are
//! user files, not cache entries. Only the writer can authorize cleanup.
use super::*;
use crate::working_copy;
use smartzip_archive::write::{self, SaveResidue, SaveState};
use std::path::Path;

#[derive(Default)]
pub(super) struct Storage {
    info: Option<Info>,
    busy: bool,
    note: String,
}

struct Info {
    config: Option<PathBuf>,
    db: Option<(PathBuf, u64)>,
    status: String,
    copies: Vec<(PathBuf, PathBuf, bool)>,
    residues: Vec<SaveResidue>,
    errors: Vec<String>,
}

fn inspect() -> Info {
    let mut info = Info {
        config: None,
        db: None,
        status: String::new(),
        copies: vec![],
        residues: vec![],
        errors: vec![],
    };
    let options = LibraryOptions::default();
    let read = || -> Result<_, String> {
        let config = library::load_config(&options)?;
        let state = config.resolved.values.state;
        if state.mode == smartzip_config::StateMode::Off {
            return Ok((config.edit_path, None, "已停用本机数据库".into()));
        }
        let path = library::database_path(&options, state.database.as_deref())?;
        let (db, status) = if path.try_exists().map_err(|e| e.to_string())? {
            let size = path.metadata().map_err(|e| e.to_string())?.len();
            let data = smartzip_db::SmartZipDb::open_read_only(&path).map_err(|e| e.to_string())?;
            let summary = library::sync_summary(&data)?.replace("本机密码库", "本机数据库");
            (Some((path, size)), summary)
        } else {
            (None, "尚未写入本机数据".into())
        };
        Ok((config.edit_path, db, status))
    };
    match read() {
        Ok((config, db, status)) => {
            info.config = Some(config);
            info.db = db;
            info.status = status;
        }
        Err(e) => {
            info.status = format!("数据库不可用：{e}");
        }
    }
    match working_copy::list() {
        Ok(files) => {
            info.copies = files
                .iter()
                .map(|f| (f.path(), f.source().to_owned(), f.changed()))
                .collect()
        }
        Err(e) => info.errors.push(format!("读取工作副本失败：{e}")),
    }
    match write::known_residues() {
        Ok(s) => info.residues = s,
        Err(e) => info.errors.push(format!("读取保存记录失败：{e}")),
    }
    info
}

fn line(title: impl Into<SharedString>, caption: impl Into<SharedString>, cx: &App) -> gpui::Div {
    div()
        .py_2()
        .flex()
        .items_center()
        .gap_3()
        .border_b_1()
        .border_color(cx.theme().border.opacity(0.65))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_ellipsis().child(title.into()))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .whitespace_normal()
                        .child(caption.into()),
                ),
        )
}

fn show(id: impl Into<gpui::ElementId>, path: PathBuf) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .icon(IconName::FolderOpen)
        .tooltip(path.display().to_string())
        .accessibility_label("显示位置")
        .on_click(move |_, _, cx| cx.reveal_path(&path))
}
fn state_label(state: SaveState) -> &'static str {
    match state {
        SaveState::Discardable => "未写完 · 可清理",
        SaveState::Active => "正在保存",
        SaveState::Published => "已保存 · 可清理",
        SaveState::Interrupted => "保存中断 · 可回退原件",
        SaveState::Restored => "已还原 · 可清理",
        SaveState::Unverified => "状态不明 · 保留",
    }
}

impl View {
    pub(super) fn inspect_storage(&mut self, cx: &mut Context<Self>) {
        if self.storage.busy {
            return;
        }
        self.storage.busy = true;
        cx.spawn(async move |weak, cx| {
            let info = cx.background_executor().spawn(async { inspect() }).await;
            let _ = weak.update(cx, |s, cx| {
                s.storage.info = Some(info);
                s.storage.busy = false;
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn backup(&mut self, db: PathBuf, cx: &mut Context<Self>) {
        let name = format!(
            "SmartZip-{}.sqlite",
            chrono::Local::now().format("%Y%m%d-%H%M")
        );
        let target = cx.prompt_for_new_path(Path::new("."), Some(&name));
        cx.spawn(async move |weak, cx| {
            let Ok(Ok(Some(target))) = target.await else {
                return;
            };
            if weak
                .update(cx, |s, cx| {
                    if s.storage.busy {
                        return false;
                    }
                    s.storage.note = "正在备份…".into();
                    s.storage.busy = true;
                    cx.notify();
                    true
                })
                .ok()
                != Some(true)
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move {
                    let report = smartzip_db::SmartZipDb::backup_file(db, &target)
                        .map_err(|e| format!("备份失败：{e}"))?;
                    Ok::<_, String>(format!(
                        "已备份到 {}（{}）",
                        target.display(),
                        size_label(report.bytes)
                    ))
                })
                .await;
            let _ = weak.update(cx, |s, cx| {
                s.storage.note = result.unwrap_or_else(|e| e);
                s.storage.busy = false;
                cx.notify();
            });
        })
        .detach();
    }

    fn residue(&mut self, path: PathBuf, restore: bool, w: &mut Window, cx: &mut Context<Self>) {
        let (title, action, detail) = if restore {
            (
                "回退这次中断的保存？",
                "回退原件",
                "将这组归档还原到保存前状态。写入的临时数据仍会保留。",
            )
        } else {
            (
                "清理这次保存的暂存文件？",
                "清理",
                "不会删除已保存的归档、提取结果或外部工作副本。",
            )
        };
        let answer = confirm(
            w,
            title,
            Some(&format!("{detail}\n{}", path.display())),
            &["取消", action],
            cx,
        );
        cx.spawn(async move |weak, cx| {
            if answer.await != Ok(1) {
                return;
            }
            if weak
                .update(cx, |s, cx| {
                    if s.storage.busy {
                        return false;
                    }
                    s.storage.busy = true;
                    cx.notify();
                    true
                })
                .ok()
                != Some(true)
            {
                return;
            }
            let result = cx
                .background_executor()
                .spawn(async move {
                    if restore {
                        write::recover(&path)
                    } else {
                        write::cleanup_residue(&path)
                    }
                })
                .await;
            let _ = weak.update(cx, |s, cx| {
                s.storage.note = match result {
                    Ok(()) if restore => "已回退，确认原件后可清理暂存。".into(),
                    Ok(()) => "暂存文件已清理。".into(),
                    Err(e) => format!("未完成：{e}"),
                };
                s.storage.busy = false;
                s.inspect_storage(cx);
            });
        })
        .detach();
    }

    pub(super) fn storage_page(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let muted = cx.theme().muted_foreground;
        let busy = self.storage.busy;
        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .max_w(px(860.))
            .mx_auto()
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child("本机数据与同步"),
                    )
                    .child(
                        Button::new("refresh-store")
                            .small()
                            .ghost()
                            .label(if busy { "读取中…" } else { "刷新" })
                            .disabled(busy)
                            .on_click(cx.listener(|s, _, _, cx| s.inspect_storage(cx))),
                    ),
            )
            .when(!self.storage.note.is_empty(), |d| {
                d.child(div().text_sm().child(self.storage.note.clone()))
            });
        let Some(info) = &self.storage.info else {
            return body.into_any_element();
        };
        if let Some((db, bytes)) = &info.db {
            let copy = db.clone();
            body=body.child(line(format!("数据库 · {}",size_label(*bytes)),info.status.clone(),cx)
                .child(show("show-db",db.clone()))
                .child(Button::new("backup-local").small().outline().label("备份数据库…").disabled(busy)
                    .on_click(cx.listener(move|s,_,_,cx|s.backup(copy.clone(),cx)))))
                .child(div().text_sm().text_color(muted).child("备份包含密码、历史和本机同步身份。请妥善保管，仅用于本机恢复；其他设备请使用同步。"));
        } else {
            body = body.child(div().text_sm().child(info.status.clone()));
        }
        if let Some(path) = &info.config {
            body = body.child(
                line("设置文件", path.display().to_string(), cx)
                    .child(show("show-config", path.clone())),
            );
        }
        body = body.child(
            div()
                .mt_4()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .child("保存暂存"),
        );
        if info.residues.is_empty() {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("没有待处理的保存。浏览缓存随标签释放，抢救出的文件保留在输出位置。"),
            );
        }
        for (i, item) in info.residues.iter().enumerate() {
            let path = item.output.as_ref().unwrap_or(&item.stage);
            let stage = item.stage.clone();
            let caption = format!(
                "{} · {}  {}",
                state_label(item.state),
                size_label(item.bytes),
                item.detail.as_deref().unwrap_or_default()
            );
            let mut row = line(path.display().to_string(), caption, cx)
                .child(show(("show-residue", i), stage.clone()));
            let restore = item.state == SaveState::Interrupted;
            if restore || item.state.can_cleanup() {
                row =
                    row.child(
                        Button::new(("act-residue", i))
                            .small()
                            .outline()
                            .label(if restore {
                                "回退原件…"
                            } else {
                                "清理…"
                            })
                            .disabled(busy)
                            .on_click(cx.listener(move |s, _, w, cx| {
                                s.residue(stage.clone(), restore, w, cx)
                            })),
                    );
            }
            body = body.child(row);
        }
        body = body
            .child(
                div()
                    .mt_4()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(format!("外部工作副本 · {}", info.copies.len())),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(muted)
                    .child("编辑的文件独立保留。打开对应归档后，可在工作副本中写回、另存或放弃。"),
            );
        for (i, (path, source, changed)) in info.copies.iter().enumerate() {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let original = source.clone();
            body = body.child(
                line(
                    format!("{name} · {}", if *changed { "已修改" } else { "未更改" }),
                    source.display().to_string(),
                    cx,
                )
                .child(show(("show-copy", i), path.clone()))
                .child(
                    Button::new(("open-source", i))
                        .ghost()
                        .small()
                        .label("打开归档")
                        .on_click(cx.listener(move |s, _, _, cx| {
                            s.shared.update(cx, |t, cx| {
                                t.enqueue(vec![original.clone()], TaskOperation::List);
                                cx.notify();
                            });
                            s.page(Page::Preview, cx);
                        })),
                ),
            );
        }
        for message in &info.errors {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child(message.clone()),
            );
        }
        body.into_any_element()
    }
}
