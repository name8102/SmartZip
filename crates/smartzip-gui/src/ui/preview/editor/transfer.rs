use super::*;
use smartzip_files::file_clipboard as clipboard;

impl ArchivePane {
    pub(in crate::ui::preview) fn choose_input(
        &mut self,
        replace: bool,
        mode: write::UpdateMode,
        cx: &mut Context<Self>,
    ) {
        if !self.writable(cx) {
            return;
        }
        let target = self
            .sheet
            .nav
            .current()
            .and_then(|i| self.sheet.nav.catalog.get(i).index());
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: !replace,
            multiple: !replace,
            prompt: Some(if replace { "替换" } else { "添加" }.into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = weak.update(cx, |this, cx| {
                    if replace {
                        if let (Some(index), Some(path)) = (target, paths.first()) {
                            let result = this
                                .sheet
                                .draft
                                .replace(&this.sheet.nav.catalog, &[(index, path.clone())]);
                            this.edited(result, cx)
                        }
                    } else {
                        this.merge_files(paths, mode, cx)
                    }
                });
            }
        })
        .detach()
    }
    pub(in crate::ui::preview) fn add_files(
        &mut self,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        self.merge_files(paths, write::UpdateMode::default(), cx);
    }
    fn merge_files(
        &mut self,
        paths: Vec<PathBuf>,
        mode: write::UpdateMode,
        cx: &mut Context<Self>,
    ) {
        self.import_at(paths, mode, self.sheet.nav.location.directory, cx)
    }
    pub(in crate::ui::preview) fn import_at(
        &mut self,
        paths: Vec<PathBuf>,
        mode: write::UpdateMode,
        folder: NodeId,
        cx: &mut Context<Self>,
    ) {
        if !self.writable(cx) {
            return;
        }
        let catalog = self.sheet.nav.catalog.clone();
        let at = catalog.path(folder);
        self.background(
            "正在读取输入…",
            cx,
            |cancel| async move {
                tokio::task::spawn_blocking(move || draft::enumerate(paths, &at, &cancel))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| e.to_string())
            },
            move |t, rows, cx| t.merge_staged(&catalog, rows, mode, None, cx),
        );
    }

    fn merge_staged(
        &mut self,
        catalog: &Arc<smartzip_files::Catalog>,
        rows: Vec<draft::Row>,
        mode: write::UpdateMode,
        temp: Option<Arc<tempfile::TempDir>>,
        cx: &mut Context<Self>,
    ) {
        if !Arc::ptr_eq(catalog, &self.sheet.nav.catalog) || !self.can_edit() {
            self.status = "目标归档已变化，请重新添加".into();
            return;
        }
        match self.sheet.draft.merge(catalog, rows, mode) {
            Ok((new, replaced, skip)) => {
                if new + replaced > 0 {
                    if let Some(temp) = temp {
                        self.shared.update(cx, |s, _| s.clipboard.push(temp));
                    }
                    self.changed(cx);
                }
                self.status = format!("新增 {new} 项 · 更新 {replaced} 项 · 跳过 {skip} 项");
            }
            Err(error) => self.status = error.to_string(),
        }
    }
    pub(in crate::ui::preview) fn paste(&mut self, cx: &mut Context<Self>) {
        if !self.writable(cx) {
            return;
        }
        let read = clipboard::read();
        cx.spawn(async move |weak, cx| {
            let result = read.await;
            let _ = weak.update(cx, |t, cx| {
                t.status = match result {
                    Ok(Some(files)) if !files.paths.is_empty() && files.others.is_empty() => {
                        t.add_files(files.paths, cx);
                        return;
                    }
                    Ok(_) => "剪贴板中没有可直接添加的本地文件".into(),
                    Err(e) => e.to_string(),
                };
                cx.notify()
            });
        })
        .detach()
    }
    pub(in crate::ui::preview) fn export(&mut self, cx: &mut Context<Self>) -> Option<Export> {
        if self.require_saved(cx) {
            return None;
        }
        let nav = &self.sheet.nav;
        if self.sheet.session.is_none()
            || nav.location.selection.selected.is_empty()
            || self.action.is_some()
        {
            self.status = "暂时无法复制所选文件".into();
            cx.notify();
            return None;
        }
        Some(Export {
            _view: self.sheet.view.clone(),
            session: self.sheet.session.clone()?,
            selection: Selection::from_nav(nav),
        })
    }

    pub(in crate::ui::preview) fn copy_files(&mut self, cx: &mut Context<Self>) {
        let Some(source) = self.export(cx) else {
            return;
        };
        self.background(
            "正在准备剪贴板文件…",
            cx,
            |cancel| async move {
                let files = source.prepare(&cancel, true).await?;
                clipboard::write(files.paths(), false)
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(files)
            },
            |t, files, cx| {
                let n = files.items.len();
                t.shared
                    .update(cx, |s, _| s.clipboard.push(files.temp.clone()));
                t.status = if files.drag.is_some() {
                    format!("已复制 {n} 项，可拖出或粘贴到文件管理器")
                } else {
                    format!("已复制 {n} 项，可在其他归档或文件管理器中粘贴")
                };
                t.sheet.prepared = Some(files);
            },
        );
    }

    pub(in crate::ui::preview) fn receive(&mut self, source: Export, cx: &mut Context<Self>) {
        if !self.writable(cx) {
            return;
        }
        let nav = &self.sheet.nav;
        let catalog = nav.catalog.clone();
        let at = catalog.path(nav.location.directory);
        self.background(
            "正在复制所选文件…",
            cx,
            |cancel| async move {
                let files = source.prepare(&cancel, false).await?;
                tokio::task::spawn_blocking(move || {
                    let rows =
                        draft::enumerate(files.paths(), &at, &cancel).map_err(|e| e.to_string())?;
                    if cancel.is_cancelled() {
                        return Err("已取消复制".into());
                    }
                    Ok((files.temp, rows))
                })
                .await
                .map_err(|e| e.to_string())?
            },
            move |t, (temp, rows), cx| {
                t.merge_staged(&catalog, rows, write::UpdateMode::NewOnly, Some(temp), cx)
            },
        );
    }
}

// Capture identity rather than a path. A refresh, undo, or nested archive can
// reuse row numbers without referring to the same files.
pub(in crate::ui::preview) struct Selection {
    catalog: Arc<smartzip_files::Catalog>,
    directory: NodeId,
    pub(in crate::ui::preview) selected: std::collections::HashSet<NodeId>,
}
impl Selection {
    pub(in crate::ui::preview) fn from_nav(nav: &Navigation) -> Self {
        Self {
            catalog: nav.catalog.clone(),
            directory: nav.location.directory,
            selected: nav.location.selection.selected.clone(),
        }
    }
    pub(in crate::ui::preview) fn matches(&self, nav: &Navigation) -> bool {
        Arc::ptr_eq(&self.catalog, &nav.catalog)
            && self.directory == nav.location.directory
            && self.selected == nav.location.selection.selected
    }
}

pub(in crate::ui::preview) struct Export {
    _view: Arc<ArchiveView>,
    session: Arc<ArchiveSession>,
    selection: Selection,
}

pub(in crate::ui::preview) struct Prepared {
    temp: Arc<tempfile::TempDir>,
    selection: Selection,
    items: Vec<(PathBuf, bool)>,
    drag: Option<gpui::FileDragPaths>,
}
impl Prepared {
    fn paths(&self) -> Vec<PathBuf> {
        self.items.iter().map(|(p, _)| p.clone()).collect()
    }
    pub(in crate::ui::preview) fn native(
        &mut self,
        nav: &Navigation,
    ) -> Option<gpui::ExternalDragPayload> {
        if !self.selection.matches(nav) {
            return None;
        }
        self.drag.take().map(gpui::ExternalDragPayload::Files)
    }
}
impl Export {
    async fn prepare(
        self,
        cancel: &CancellationToken,
        clipboard: bool,
    ) -> Result<Prepared, String> {
        let indices = self
            .selection
            .catalog
            .members(self.selection.selected.iter().copied(), true)
            .into_iter()
            .map(u32::try_from)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        if indices.is_empty() {
            return Err("所选项目中没有可复制的文件".into());
        }
        let temp = smartzip_archive::safety::private_directory()
            .prefix("smartzip-transfer-")
            .tempdir()
            .map_err(|e| e.to_string())?;
        let staged = self
            .session
            .stage(&indices, Some(temp.path()), cancel.clone())
            .await
            .map_err(|e| e.to_string())?;
        let cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let root = temp.path().join("files");
            let output = staged.publish(&root, &cancel).map_err(|e| e.to_string())?;
            let parent = self.selection.catalog.path(self.selection.directory);
            let items = transfer_roots(
                &root,
                Path::new(&parent),
                output.iter().map(|v| v.path.as_path()),
            )?;
            let drag = if clipboard
                && (cfg!(target_os = "macos") || std::env::var_os("WAYLAND_DISPLAY").is_some())
            {
                drag_paths(
                    &root,
                    &temp.path().join("drag"),
                    output.iter().map(|m| m.path.as_path()),
                    &items,
                    &cancel,
                )
                .ok()
            } else {
                None
            };
            if cancel.is_cancelled() {
                return Err("已取消复制".into());
            }
            Ok(Prepared {
                drag,
                temp: Arc::new(temp),
                selection: self.selection,
                items,
            })
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

fn transfer_roots<'a>(
    root: &Path,
    parent: &Path,
    paths: impl IntoIterator<Item = &'a Path>,
) -> Result<Vec<(PathBuf, bool)>, String> {
    let mut items = std::collections::BTreeSet::new();
    for path in paths {
        // Strip only an exact prefix retained by the archive's path sanitizer.
        let (base, relative) = match path.strip_prefix(parent) {
            Ok(suffix) if !suffix.as_os_str().is_empty() => (parent, suffix),
            _ => (Path::new(""), path),
        };
        let mut parts = relative.components();
        let Some(std::path::Component::Normal(first)) = parts.next() else {
            return Err("无法确定复制路径".into());
        };
        items.insert((root.join(base).join(first), parts.next().is_some()));
    }
    Ok(items.into_iter().collect())
}

// A native recipient may negotiate Move, not Copy. Offer a one-shot tree
// of names pointing at the verified files, never the clipboard's own paths.
// Filesystems without hard links retain the ordinary paste operation.
fn drag_paths<'a>(
    root: &Path,
    drag: &Path,
    members: impl Iterator<Item = &'a Path>,
    items: &[(PathBuf, bool)],
    cancel: &CancellationToken,
) -> io::Result<gpui::FileDragPaths> {
    for path in members {
        if cancel.is_cancelled() {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let link = drag.join(path);
        let parent = link.parent().ok_or(io::ErrorKind::InvalidInput)?;
        std::fs::create_dir_all(parent)?;
        std::fs::hard_link(root.join(path), link)?;
    }
    let entries = items
        .iter()
        .map(|(path, dir)| {
            let relative = path.strip_prefix(root).map_err(io::Error::other)?;
            Ok((drag.join(relative), *dir))
        })
        .collect::<io::Result<Vec<_>>>()?;
    Ok(gpui::FileDragPaths::new(entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn dragging_a_nested_folder_does_not_consume_the_clipboard() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("files");
        let drag = temp.path().join("drag");
        let member = Path::new("目录/目录/子项 & 100%.txt");
        let sibling = Path::new("目录/目录/子目录/--another.txt");
        let paths = [member, sibling];
        for path in paths {
            let p = root.join(path);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, b"123").unwrap();
        }
        let items = transfer_roots(&root, Path::new("目录"), paths).unwrap();
        assert_eq!(items, vec![(root.join("目录/目录"), true)]);
        let native = drag_paths(
            &root,
            &drag,
            paths.into_iter(),
            &items,
            &CancellationToken::new(),
        )
        .unwrap();
        let dest = temp.path().join("destination");
        let [(folder, true)] = native.entries() else {
            panic!("one folder expected")
        };
        std::fs::rename(folder, &dest).unwrap();
        assert_eq!(std::fs::read(dest.join("子项 & 100%.txt")).unwrap(), b"123");
        assert_eq!(std::fs::read(root.join(member)).unwrap(), b"123");
        let cancel = CancellationToken::new();
        cancel.cancel();
        assert_eq!(
            drag_paths(&root, &drag, paths.into_iter(), &items, &cancel)
                .unwrap_err()
                .kind(),
            io::ErrorKind::Interrupted
        );
        assert!(!drag.join(member).exists());
    }
}
