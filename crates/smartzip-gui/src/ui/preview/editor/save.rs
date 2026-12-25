use super::*;
use write::Source;
impl ArchivePane {
    pub(in crate::ui::preview) fn source(&mut self, cx: &mut Context<Self>) -> Option<Source> {
        let source = (|| -> Result<_, String> {
            let snapshot = self
                .sheet
                .view
                .original
                .as_ref()
                .ok_or("不能直接修改嵌入或内层归档")?;
            snapshot
                .check()
                .map_err(|_| "打开后原件已变化。请先重新打开，工作副本会保留。")?;
            let mut source = self
                .sheet
                .session
                .as_ref()
                .ok_or("该格式仅可读取")?
                .write_source()
                .map_err(|e| e.to_string())?;
            // Preserve the exact versions checked on open, including all parts.
            source.version = snapshot.version.clone();
            source.remaining_volumes = snapshot.remaining_volumes.clone();
            Ok(source)
        })();
        match source {
            Ok(s) => Some(s),
            Err(e) => {
                self.status = e;
                cx.notify();
                None
            }
        }
    }
    pub(in crate::ui::preview) fn save(
        &mut self,
        save_as: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.writable(cx) {
            return;
        }
        if self.sheet.conflicts > 0 {
            self.status = "请重命名或删除有冲突的项目".into();
            cx.notify();
            return;
        }
        let path = self.sheet.view.path.clone();
        let format = write::format_for(&path);
        if save_as
            || format.is_none()
            || self
                .sheet
                .view
                .original
                .as_ref()
                .is_some_and(|s| !s.remaining_volumes.is_empty())
            || (self.encrypted_source()
                && self
                    .sheet
                    .session
                    .as_ref()
                    .is_some_and(|s| !s.has_password()))
        {
            self.open_repack(save_as, window, cx);
        } else if self.sheet.draft.dirty() {
            self.commit(path, true, WriteOptions::default(), None, cx);
        }
    }
    pub(in crate::ui::preview) fn commit(
        &mut self,
        output: PathBuf,
        replace: bool,
        mut options: WriteOptions,
        original_key: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if !self.writable(cx) {
            return;
        }
        let Some(mut source) = self.source(cx) else {
            return;
        };
        if let Some(key) = original_key {
            source.password = Some(key);
        }
        if let Some(limit) = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.resolved.values.limits.max_output_bytes)
            .filter(|n| *n != 0)
        {
            options.max_unpacked_bytes = Some(limit);
        }
        let edits = match self.sheet.draft.commands() {
            Ok(items) => items,
            Err(e) => {
                self.status = e.to_string();
                cx.notify();
                return;
            }
        };
        let nav = &self.sheet.nav;
        let selected = nav.current().map(|i| nav.catalog.path(i));
        let location = nav.catalog.path(nav.location.directory);
        if options.comment.is_none() && write::format_for(&output) == Some("zip") {
            options.comment = self.sheet.draft.comment.clone()
        }
        let password = if options.decrypt {
            None
        } else {
            options.password.clone().or_else(|| source.password.clone())
        };
        let input = source.path.clone();
        let mut copies = self.copies.clone();
        let eligible = replace
            && output == input
            && options.prefix.is_empty()
            && !options.flatten
            && !options.contents_only;
        let updates: Vec<_> = copies
            .iter()
            .enumerate()
            .filter_map(|(pos, copy)| {
                if !eligible || !copy.matches(&source) {
                    return None;
                }
                let old = copy.index() as u64;
                let draft::Content::Disk(path, stamp) = self.sheet.draft.content(old)? else {
                    return None;
                };
                if path != copy.path() {
                    return None;
                }
                let node = nav.catalog.by_index(old)?;
                Some((pos, nav.catalog.path(node), stamp))
            })
            .collect();
        let history = self.shared.read(cx).config.as_ref().and_then(|c| {
            crate::queue_store::database_path(&c.resolved)
                .ok()
                .flatten()
        });
        let req = WriteRequest {
            source: Some(source),
            edits,
            output,
            options,
            replace,
            ..Default::default()
        };
        self.editing = None;
        self.playback = None;
        self.background(
            "正在写入并验证归档…",
            cx,
            |cancel| async move {
                let report = write::execute(req, cancel, |_| {})
                    .await
                    .map_err(|e| format!("未保存：{e}"))?;
                let path = report.outputs.first().cloned().ok_or("没有生成归档")?;
                let mut report = report;
                if let Some(db) = history {
                    let result = smartzip_db::SmartZipDb::open(db).and_then(|db| {
                        smartzip_db::history::HistoryRepository::new(db.connection()).record(
                            smartzip_db::history::NewHistory {
                                kind: if replace { "edit" } else { "convert" },
                                status: "completed",
                                input_path: input.to_str(),
                                output_path: path.to_str(),
                                sample_hash: None,
                                file_size: None,
                            },
                        )
                    });
                    if let Err(e) = result {
                        report
                            .warnings
                            .push(format!("归档已保存，但操作历史未写入：{e}"));
                    }
                }
                let saved = ArchiveView::saved(path.clone(), password)
                    .await
                    .map(Arc::new);
                if let Ok(view) = &saved {
                    if let Some(original) = &view.original {
                        for (pos, name, stamp) in updates {
                            let mut entries = view
                                .catalog
                                .entries()
                                .filter(|e| !e.directory && e.path == name);
                            let Some(entry) = entries.next() else {
                                continue;
                            };
                            if entries.next().is_some() || entry.size != Some(stamp.bytes) {
                                continue;
                            }
                            let Ok(index) = u32::try_from(entry.index) else {
                                continue;
                            };
                            if let Err(e) = copies[pos].committed(original, index, stamp) {
                                report
                                    .warnings
                                    .push(format!("已保存，工作副本需要重新打开：{e}"));
                            }
                        }
                    }
                }
                Ok((path, report, saved, copies))
            },
            move |this, (path, report, saved, copies), cx| {
                this.copies = copies;
                this.repack = None;
                this.latest_output = Some(path.clone());
                this.sheet.cache.clear(cx);
                this.shared.update(cx, |s, cx| {
                    s.dirty_archives.remove(&this.tab);
                    cx.notify()
                });
                match saved {
                    Ok(view) => {
                        this.shared.update(cx, |s, cx| {
                            if let Some(job) = s.previews.jobs.iter_mut().find(|j| j.id == this.tab)
                            {
                                job.request.paths = vec![path.clone()];
                                job.result = JobDetail::Archive(view.clone());
                            }
                            cx.notify()
                        });
                        this.sheet = Sheet::new(view);
                        let nav = &mut this.sheet.nav;
                        if let Some(id) = nav.catalog.directory(&location) {
                            nav.visit(id, false)
                        }
                        let search = this.search.read(cx).value();
                        if !search.is_empty() {
                            nav.filter(&search)
                        }
                        if let Some(pos) = selected.and_then(|path| {
                            nav.rows
                                .iter()
                                .position(|&row| nav.catalog.path(row) == path)
                        }) {
                            nav.pick(pos, false, false)
                        }
                        this.selected(false, cx);
                        this.status = format!("已保存并验证 {} 项", report.members);
                    }
                    Err(error) => {
                        this.cancel.cancel();
                        this.generation += 1;
                        this.sheet.draft = Default::default();
                        this.shared.update(cx, |s, cx| {
                            s.previews.close(this.tab);
                            s.enqueue(vec![path], TaskOperation::List);
                            s.message = format!("已保存，正在尝试重新打开：{error}");
                            cx.notify()
                        })
                    }
                }
                if !report.warnings.is_empty() {
                    this.report = Some(report.warnings)
                }
            },
        )
    }
    pub(in crate::ui::preview) fn compare_archives(&mut self, cx: &mut Context<Self>) {
        if self.require_saved(cx) {
            return;
        }
        let Some(source) = self.source(cx) else {
            return;
        };
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("比较".into()),
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let Some(path) = paths.into_iter().next() else {
                    return;
                };
                let _ = weak.update(cx, |t, cx| {
                    t.background(
                        "正在比较名称和内容…",
                        cx,
                        |cancel| async move {
                            let other = Source::capture(path, None).map_err(|e| e.to_string())?;
                            write::compare(source, other, cancel)
                                .await
                                .map_err(|e| e.to_string())
                        },
                        |this, report, _| {
                            let mut lines = vec![format!(
                                "相同 {} 项，差异 {} 项",
                                report.equal,
                                report.differences.len()
                            )];
                            for diff in report.differences {
                                let why = if diff.left.is_empty() {
                                    "仅对方有"
                                } else if diff.right.is_empty() {
                                    "仅本归档有"
                                } else {
                                    "内容或类型不同"
                                };
                                lines.push(format!("{why}    {}", diff.name))
                            }
                            this.report = Some(lines)
                        },
                    )
                });
            }
        })
        .detach();
    }
    pub(in crate::ui::preview) fn export_list(&mut self, cx: &mut Context<Self>) {
        if self.require_saved(cx) {
            return;
        }
        let Some(source) = self.source(cx) else {
            return;
        };
        let label = format!("{}.json", self.sheet.view.name());
        let rx =
            cx.prompt_for_new_path(source.path.parent().unwrap_or(Path::new(".")), Some(&label));
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(path))) = rx.await {
                let _ = weak.update(cx, |t, cx| {
                    t.background(
                        "正在导出成员清单…",
                        cx,
                        |cancel| async move {
                            let manifest = write::inspect(source, cancel)
                                .await
                                .map_err(|e| e.to_string())?;
                            let temp = tempfile::NamedTempFile::new_in(
                                path.parent().unwrap_or(Path::new(".")),
                            )
                            .map_err(|e| e.to_string())?;
                            serde_json::to_writer_pretty(temp.as_file(), &manifest)
                                .map_err(|e| e.to_string())?;
                            temp.persist_noclobber(&path).map_err(|e| e.to_string())?;
                            Ok(path)
                        },
                        |this, path, _| {
                            this.status = "已导出成员清单".into();
                            this.latest_output = Some(path)
                        },
                    )
                });
            }
        })
        .detach()
    }
}
