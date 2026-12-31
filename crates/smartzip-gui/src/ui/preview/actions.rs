use super::*;
use crate::working_copy;
use std::{future::Future, path::Path};

impl ArchivePane {
    pub(super) fn background<
        T: Send + 'static,
        F: Future<Output = Result<T, String>> + Send + 'static,
    >(
        &mut self,
        label: &str,
        cx: &mut Context<Self>,
        work: impl FnOnce(CancellationToken) -> F,
        finish: impl FnOnce(&mut Self, T, &mut Context<Self>) + 'static,
    ) {
        if self.action.is_some() {
            self.status = "请等待当前操作完成，或先取消它".into();
            cx.notify();
            return;
        }
        let runtime = match io_runtime() {
            Ok(r) => r,
            Err(e) => {
                self.status = e;
                cx.notify();
                return;
            }
        };
        let cancel = CancellationToken::new();
        let shared = self.shared.clone();
        let tab = self.tab;
        shared.update(cx, |s, cx| {
            s.archive_work.insert(tab, cancel.clone());
            cx.notify()
        });
        self.action = Some((label.into(), cancel.clone()));
        self.status.clear();
        cx.notify();
        let task = runtime.spawn(work(cancel));
        cx.spawn(async move |weak, cx| {
            let result = task.await.unwrap_or_else(|e| Err(e.to_string()));
            let _ = shared.update(cx, |s, cx| {
                s.archive_work.remove(&tab);
                cx.notify()
            });
            let _ = weak.update(cx, |this, cx| {
                this.action = None;
                match result {
                    Ok(value) => finish(this, value, cx),
                    Err(e) => this.status = e,
                }
                cx.notify()
            });
        })
        .detach();
    }

    fn file(&self) -> Option<(Arc<ArchiveSession>, u32, String, u64)> {
        let n = self.sheet.nav.catalog.get(self.sheet.nav.current()?);
        if n.directory {
            return None;
        }
        Some((
            self.sheet.session.clone()?,
            match self.sheet.draft.content(n.index()?)? {
                draft::Content::Archive(i) => i,
                _ => return None,
            },
            n.name.to_string(),
            n.size().unwrap_or_default(),
        ))
    }
    pub(super) fn open_external(&mut self, cx: &mut Context<Self>) {
        if let Some(draft::Content::Disk(path, _)) = self
            .sheet
            .nav
            .current()
            .and_then(|id| self.sheet.nav.catalog.get(id).index())
            .and_then(|i| self.sheet.draft.content(i))
        {
            if working_copy::may_open(&path) {
                cx.open_with_system(&path)
            } else {
                cx.reveal_path(&path)
            }
            return;
        }
        let Some((session, index, name, _)) = self.file() else {
            return;
        };
        if !working_copy::may_open(Path::new(&name)) {
            self.status = "此类型可能运行程序或没有默认应用。请先提取并检查文件。".into();
            cx.notify();
            return;
        }
        let source = session
            .write_source()
            .ok()
            .filter(|_| self.parents.is_empty());
        let Some(source) = source else {
            self.status = "此为内层或只读归档，请先提取文件".into();
            cx.notify();
            return;
        };
        if let Some(copy) = self
            .copies
            .iter()
            .find(|c| c.index() == index && c.matches(&source) && c.stamp().is_ok())
        {
            cx.open_with_system(&copy.path());
            return;
        }
        self.background(
            "正在创建工作副本…",
            cx,
            |cancel| async move { working_copy::open(&session, index, &source, cancel).await },
            |this, copy, cx| {
                if working_copy::may_open(&copy.path()) {
                    cx.open_with_system(&copy.path())
                } else {
                    cx.reveal_path(&copy.path())
                }
                this.copies.push(copy);
                this.show_copies = true;
                this.status = "已打开独立副本。编辑后可选择写回。".into()
            },
        );
    }
    pub(super) fn play(&mut self, cx: &mut Context<Self>) {
        self.start_playback(false, cx)
    }
    fn start_playback(&mut self, temporary: bool, cx: &mut Context<Self>) {
        let Some((s, i, n, size)) = self.file() else {
            return;
        };
        self.playback.take();
        self.background(
            "正在准备播放…",
            cx,
            |cancel| async move { crate::media::start(s, i, &n, size, temporary, cancel).await },
            |this, mut playback, cx| {
                let handle = playback.done.take().expect("new playback");
                this.playback = Some(playback);
                let id = handle.id();
                this.player_id = Some(id);
                cx.spawn(async move |weak, cx| {
                    let result = handle.await.unwrap_or_else(|e| Err(e.to_string()));
                    let _ = weak.update(cx, |this, cx| {
                        if this.player_id == Some(id) {
                            this.playback = None;
                            this.player_id = None;
                            if let Err(e) = result {
                                this.status = e
                            }
                            cx.notify()
                        }
                    });
                })
                .detach();
            },
        );
    }

    pub(super) fn copy_paths(&mut self, cx: &mut Context<Self>) {
        let nav = &self.sheet.nav;
        let items = nav
            .rows
            .iter()
            .copied()
            .filter(|id| nav.location.selection.selected.contains(id))
            .map(|id| nav.catalog.path(id))
            .collect::<Vec<_>>();
        if !items.is_empty() {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(items.join("\n")));
            self.status = format!("已复制 {} 条路径", items.len());
            cx.notify()
        }
    }

    pub(super) fn ids(&self, all: bool) -> Vec<u32> {
        let ids = if all {
            self.sheet.nav.catalog.members([ROOT], true)
        } else {
            self.sheet.nav.selected_members(true)
        };
        ids.into_iter()
            .filter_map(|i| u32::try_from(i).ok())
            .collect()
    }
    fn check(&mut self, all: bool, cx: &mut Context<Self>) {
        if self.require_saved(cx) {
            return;
        }
        let Some(session) = self.sheet.session.clone() else {
            return;
        };
        let indices = self.ids(all);
        self.background(
            "正在校验…",
            cx,
            |cancel| async move {
                session
                    .verify(&indices, cancel)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(indices.len())
            },
            |this, count, _| this.status = format!("{count} 个文件校验通过"),
        );
    }
    pub(super) fn extract_selection(&mut self, cx: &mut Context<Self>) {
        self.extract(false, cx)
    }
    fn extract(&mut self, all: bool, cx: &mut Context<Self>) {
        if self.require_saved(cx) {
            return;
        }
        let Some(session) = self.sheet.session.clone() else {
            return;
        };
        let nav = &self.sheet.nav;
        let indices: Vec<u32> = if all {
            Vec::new()
        } else {
            nav.selected_members(false)
                .into_iter()
                .filter_map(|i| u32::try_from(i).ok())
                .collect()
        };
        if !all && indices.is_empty() {
            self.status = "未选择可提取的文件或目录".into();
            cx.notify();
            return;
        }
        let relative = (!all && nav.location.directory != ROOT)
            .then(|| PathBuf::from(nav.catalog.path(nav.location.directory)));
        let source = &self.parents.first().unwrap_or(&self.sheet).view.path;
        let location = source.parent().map(Path::to_owned);
        let selection = crate::runtime::plans::Selection::bind(
            session,
            self.sheet.view.clone(),
            !self.parents.is_empty(),
        );
        self.shared.update(cx, |s, cx| {
            let Some(config) = s.config.as_ref() else {
                return;
            };
            let resolved = config.resolved.clone();
            let mut plan = smartzip_engine::planning::PlanOptions::from_config(&resolved.values);
            plan.indices = indices;
            // A selection is usually being copied out, not reorganizing the archive.
            if !all {
                plan.destination = smartzip_engine::planning::DestinationIntent::Merge;
                plan.relative_to = relative.clone();
            }
            let dest = &resolved.values.extraction.output;
            let output = s
                .settings
                .output
                .clone()
                .or_else(|| {
                    (dest.destination == smartzip_config::Destination::Directory)
                        .then(|| dest.directory.clone())
                        .flatten()
                })
                .or(location);
            let request = JobRequest {
                operation: TaskOperation::Selection,
                paths: vec![self.sheet.view.path.clone()],
                settings: TaskSettings {
                    output,
                    selection: Some(selection),
                    plan: Some(plan),
                    ..Default::default()
                },
                resolved: Some(resolved),
            };
            s.plan(request, None, relative, Page::Preview);
            cx.notify();
        });
    }

    pub(super) fn more(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let target = cx.entity().downgrade();
        let file = self.file().is_some();
        let selected = !self.sheet.nav.location.selection.selected.is_empty();
        let native = self.sheet.session.is_some();
        let original = self.can_edit();
        let decode = self.can_decode();
        let playing = self.playback.is_some();
        let media = self.sheet.nav.current().is_some_and(|i| {
            PreviewKind::for_name(&self.sheet.nav.catalog.get(i).name) == PreviewKind::Media
        });
        tool("more", IconName::Ellipsis, "更多操作").dropdown_menu(move |mut menu, _, _| {
            macro_rules! action {
                ($when:expr,$title:expr,$callback:expr) => {
                    if $when {
                        let weak = target.clone();
                        menu =
                            menu.item(PopupMenuItem::new($title).on_click(move |_, window, cx| {
                                let _ = weak.update(cx, |this, cx| ($callback)(this, window, cx));
                            }));
                    }
                };
            }
            action!(native, "提取全部到…", |t: &mut Self, _, cx| t
                .extract(true, cx));
            action!(
                native && selected,
                "校验所选文件",
                |t: &mut Self, _, cx| t.check(false, cx)
            );
            action!(native, "校验全部", |t: &mut Self, _, cx| t
                .check(true, cx));
            action!(file, "用外部应用打开…", |t: &mut Self, _, cx| t
                .open_external(cx));
            action!(media, "临时提取后播放", |t: &mut Self, _, cx| t
                .start_playback(true, cx));
            action!(
                playing,
                "停止播放",
                |t: &mut Self, _, cx: &mut Context<Self>| {
                    t.playback = None;
                    cx.notify()
                }
            );
            action!(native && selected, "复制文件", |t: &mut Self, _, cx| t
                .copy_files(cx));
            action!(
                decode,
                "名称编码与乱码修复…",
                |t: &mut Self, _, cx| t.toggle_names(cx)
            );
            action!(original, "比较归档…", |t: &mut Self, _, cx| t
                .compare_archives(cx));
            action!(original, "导出成员清单…", |t: &mut Self, _, cx| t
                .export_list(cx));
            action!(selected, "复制路径", |t: &mut Self, _, cx| t
                .copy_paths(cx));
            action!(
                true,
                "显示原始归档",
                |t: &mut Self, _, cx: &mut Context<Self>| cx
                    .reveal_path(&t.parents.first().unwrap_or(&t.sheet).view.path)
            );
            menu
        })
    }
}
