use super::*;

// Keep an editable file out of any cleanup triggered by tab/window close.
// A copy of an old version stays visible even after replacing its archive.
impl ArchivePane {
    pub(in crate::ui::preview) fn copy_bar(&self, cx: &Context<Self>) -> AnyElement {
        let mut bar = div()
            .w_full()
            .flex()
            .flex_col()
            .px_3()
            .py_1()
            .text_sm()
            .border_b_1()
            .border_color(cx.theme().border);
        bar = bar.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child("工作副本将在关闭窗口后保留。写回后请保存归档。")
                .child(
                    tool("close-copies", IconName::X, "关闭工作副本列表").on_click(cx.listener(
                        |t, _, _, cx| {
                            t.show_copies = false;
                            cx.notify()
                        },
                    )),
                ),
        );
        let mut list = div()
            .id("working-files")
            .max_h(px(152.))
            .overflow_y_scroll();
        for (i, copy) in self.copies.iter().enumerate() {
            let path = copy.path();
            let filename = path.file_name().unwrap_or_default().to_string_lossy();
            let location = copy
                .source()
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let same = self
                .sheet
                .view
                .original
                .as_ref()
                .is_some_and(|s| copy.matches(s));
            let changed = copy.changed();
            let staged = matches!(self.sheet.draft.content(u64::from(copy.index())),
                Some(draft::Content::Disk(p,ref version)) if p==path && copy.stamp().as_ref().is_ok_and(|v|v==version));
            let used = self
                .sheet
                .draft
                .content(u64::from(copy.index()))
                .is_some_and(|v| v.file() == Some(&path));
            let label = if staged {
                "待保存"
            } else if !same {
                "原件已变化"
            } else if changed {
                "已修改"
            } else {
                "未更改"
            };
            let line = div()
                .flex()
                .py_1()
                .items_center()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_ellipsis()
                        .child(format!("{filename}   ·   {location}")),
                )
                .child(div().text_color(cx.theme().muted_foreground).child(label))
                .child(
                    Button::new(("reopen", i))
                        .small()
                        .ghost()
                        .label("显示")
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                )
                .child(
                    Button::new(("adopt", i))
                        .small()
                        .label("写回")
                        .disabled(!same || staged || self.action.is_some())
                        .on_click(cx.listener(move |t, _, _, cx| t.adopt(i, cx))),
                )
                .child(
                    Button::new(("copyelsewhere", i))
                        .small()
                        .ghost()
                        .label("另存为…")
                        .on_click(cx.listener(move |t, _, _, cx| t.elsewhere(i, cx))),
                )
                .child(
                    tool(("discard-copy", i), IconName::Trash, "放弃工作副本")
                        .disabled(used || self.action.is_some())
                        .on_click(cx.listener(move |t, _, w, cx| t.discard_copy(i, w, cx))),
                );
            list = list.child(line)
        }
        if self.copies.is_empty() {
            list = list.child(div().py_1().child("没有外部工作副本"))
        }
        bar.child(list).into_any_element()
    }
    fn adopt(&mut self, i: usize, cx: &mut Context<Self>) {
        if !self.writable(cx) {
            return;
        }
        let Some(copy) = self.copies.get(i) else {
            return;
        };
        if !self
            .sheet
            .view
            .original
            .as_ref()
            .is_some_and(|s| copy.matches(s))
            || copy.stamp().is_err()
        {
            self.status = "原件或副本已变更，请另存为".into();
            cx.notify();
            return;
        }
        let result = self.sheet.draft.replace(
            &self.sheet.nav.catalog,
            &[(copy.index().into(), copy.path())],
        );
        self.edited(result, cx)
    }
    fn elsewhere(&mut self, i: usize, cx: &mut Context<Self>) {
        let Some(copy) = self.copies.get(i).cloned() else {
            return;
        };
        let path = copy.path();
        let rx = cx.prompt_for_new_path(
            self.sheet.view.path.parent().unwrap_or(Path::new(".")),
            path.file_name().and_then(|n| n.to_str()),
        );
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(out))) = rx.await {
                let _ = weak.update(cx, |t, cx| {
                    t.background(
                        "正在另存副本…",
                        cx,
                        |cancel| async move {
                            let before = copy.stamp().map_err(|e| e.to_string())?;
                            let mut temp =
                                tempfile::NamedTempFile::new_in(out.parent().ok_or("无效目录")?)
                                    .map_err(|e| e.to_string())?;
                            let mut opts = std::fs::OpenOptions::new();
                            opts.read(true);
                            #[cfg(unix)]
                            {
                                use std::os::unix::fs::OpenOptionsExt;
                                opts.custom_flags(libc::O_NOFOLLOW);
                            }
                            let mut input = opts.open(&path).map_err(|e| e.to_string())?;
                            io::copy(&mut input, &mut temp).map_err(|e| e.to_string())?;
                            if cancel.is_cancelled()
                                || before != copy.stamp().map_err(|e| e.to_string())?
                            {
                                return Err("操作已取消或文件仍在编辑中".into());
                            }
                            temp.persist_noclobber(&out).map_err(|e| e.to_string())?;
                            Ok(out)
                        },
                        |t, path, _| {
                            t.latest_output = Some(path);
                            t.status = "已另存副本".into()
                        },
                    )
                });
            }
        })
        .detach()
    }
    fn discard_copy(&mut self, i: usize, w: &mut Window, cx: &mut Context<Self>) {
        let Some(copy) = self.copies.get(i).cloned() else {
            return;
        };
        let rx = confirm(
            w,
            "放弃工作副本？",
            Some("请确认已关闭外部编辑器。副本中的修改将被丢弃，不会更改原归档。"),
            &["保留", "放弃副本"],
            cx,
        );
        cx.spawn(async move |weak, cx| {
            if rx.await.ok() == Some(1) {
                let _ = weak.update(cx, |t, cx| {
                    match copy.discard() {
                        Ok(()) => t.copies.retain(|v| v.path() != copy.path()),
                        Err(e) => t.status = e.to_string(),
                    }
                    cx.notify();
                });
            }
        })
        .detach()
    }
}
