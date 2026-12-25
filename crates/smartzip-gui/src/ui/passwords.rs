use super::*;
use gpui::component::checkbox::Checkbox;

#[derive(Clone, Copy)]
enum Use {
    Reveal,
    Edit,
    Copy,
    Fill,
}
const FILTERS: [(&str, &str); 4] = [
    ("", "全部"),
    ("enabled", "已启用"),
    ("pinned", "已置顶"),
    ("disabled", "已禁用"),
];

impl View {
    pub(super) fn password_file(&mut self, export: bool, cx: &mut Context<Self>) {
        if export {
            let receiver =
                cx.prompt_for_new_path(&std::env::temp_dir(), Some("smartzip-passwords.txt"));
            let shared = self.shared.clone();
            cx.spawn(async move |_, cx| {
                if let Ok(Ok(Some(path))) = receiver.await {
                    shared.update(cx, |state, cx| {
                        state.background(move || {
                            LibraryMessage::Mutation(
                                library::export_passwords(&LibraryOptions::default(), &path)
                                    .map(|n| format!("已导出 {n} 条明文密码")),
                            )
                        });
                        cx.notify();
                    });
                }
            })
            .detach();
        } else {
            let receiver = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: None,
            });
            let shared = self.shared.clone();
            cx.spawn(async move |_, cx| {
                if let Ok(Ok(Some(paths))) = receiver.await {
                    if let Some(path) = paths.into_iter().next() {
                        shared.update(cx, |state, cx| {
                            state.background(move || {
                                LibraryMessage::Mutation(
                                    library::import_passwords(
                                        &LibraryOptions::default(),
                                        &path,
                                        "gui-import",
                                    )
                                    .map(|(lines, added)| {
                                        format!(
                                            "导入 {lines} 行 · 新增 {added} 条 · 重复 {} 条",
                                            lines - added
                                        )
                                    }),
                                )
                            });
                            cx.notify();
                        });
                    }
                }
            })
            .detach();
        }
    }
    fn password_action(
        &mut self,
        ids: Vec<i64>,
        action: library::PasswordAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ids.is_empty() {
            return;
        }
        let shared = self.shared.clone();
        self.revealed_password = None;
        self.password_reveal_request = None;
        self.password_reveal_generation += 1;
        if matches!(action, library::PasswordAction::Delete) {
            let answer = confirm(
                window,
                "删除密码记录？",
                Some(&format!(
                    "将删除 {} 条记录。已启用同步时其他设备也会删除此密码。已有归档和输出不受影响，此操作无法撤销。",
                    ids.len()
                )),
                &["保留", "删除"],
                cx,
            );
            cx.spawn(async move |_, cx| {
                if answer.await == Ok(1) {
                    shared.update(cx, |s, cx| {
                        s.background(move || {
                            LibraryMessage::Mutation(library::change_passwords(
                                &LibraryOptions::default(),
                                &ids,
                                action,
                            ))
                        });
                        cx.notify();
                    });
                }
            })
            .detach();
        } else {
            shared.update(cx, |s, cx| {
                s.background(move || {
                    LibraryMessage::Mutation(library::change_passwords(
                        &LibraryOptions::default(),
                        &ids,
                        action,
                    ))
                });
                cx.notify();
            });
        }
    }

    pub(super) fn close_password_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password_form = false;
        self.editing_password = None;
        self.input.update(cx, |s, cx| s.set_value("", window, cx));
        self.password_source
            .update(cx, |s, cx| s.set_value("", window, cx));
        self.cleanup_candidates = None;
        self.cleanup_open = false;
        self.revealed_password = None;
        self.password_reveal_request = None;
        self.password_reveal_generation += 1;
        window.focus(&self.focus, cx);
        cx.notify();
    }

    fn form(
        &mut self,
        record: Option<i64>,
        value: String,
        source: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        use gpui::Focusable;
        self.close_password_form(w, cx);
        self.password_form = true;
        self.editing_password = record;
        self.input.update(cx, |s, cx| s.set_value(value, w, cx));
        self.password_source
            .update(cx, |s, cx| s.set_value(source, w, cx));
        self.input.focus_handle(cx).focus(w, cx);
        cx.notify();
    }

    pub(super) fn save_password(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if !self.password_form || self.saving_password || self.shared.read(cx).library_busy {
            return;
        }
        let value = self.input.read(cx).value().to_string();
        let id = self.editing_password;
        let source = self.password_source.read(cx).value().trim().to_owned();
        let source = if source.is_empty() {
            "manual".into()
        } else {
            source
        };
        if value.is_empty() {
            self.shared.update(cx, |s, cx| {
                s.message = "请填写密码".into();
                cx.notify();
            });
            return;
        }
        self.saving_password = true;
        let generation = self.password_reveal_generation;
        let task = cx.background_executor().spawn(async move {
            let options = LibraryOptions::default();
            if let Some(id) = id {
                library::edit_password(&options, id, &value, &source)
            } else {
                library::add_password(&options, &value, &source, false).map(|_| "密码已保存".into())
            }
        });
        cx.spawn_in(w, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |t, w, cx| {
                t.saving_password = false;
                if result.is_ok() && t.password_reveal_generation == generation {
                    t.close_password_form(w, cx);
                }
                t.shared.update(cx, |s, cx| {
                    if result.is_ok() {
                        s.reload_passwords();
                    }
                    s.message = result.unwrap_or_else(|e| e);
                    cx.notify();
                });
            });
        })
        .detach();
        cx.notify();
    }

    fn password_value(&mut self, id: i64, action: Use, w: &mut Window, cx: &mut Context<Self>) {
        self.password_reveal_generation += 1;
        self.revealed_password = None;
        if matches!(action, Use::Reveal) && self.password_reveal_request == Some(id) {
            self.password_reveal_request = None;
            cx.notify();
            return;
        }
        self.password_reveal_request = matches!(action, Use::Reveal).then_some(id);
        let generation = self.password_reveal_generation;
        let prompt = self.selected_prompt(cx);
        let task = cx
            .background_executor()
            .spawn(async move { library::read_password(&LibraryOptions::default(), id) });
        cx.spawn_in(w, async move |weak, cx| {
            let result = task.await;
            let _ = weak.update_in(cx, |t, w, cx| {
                if t.password_reveal_generation != generation || t.page != Page::Passwords {
                    return;
                }
                let Some(row) = t
                    .shared
                    .read(cx)
                    .passwords
                    .iter()
                    .find(|r| r.id == id)
                    .cloned()
                else {
                    return;
                };
                match result {
                    Ok(value) => match action {
                        Use::Edit => t.form(Some(id), value, row.source, w, cx),
                        Use::Copy => {
                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(value));
                            t.shared.update(cx, |s, cx| {
                                s.message = "已复制密码".into();
                                cx.notify();
                            });
                        }
                        Use::Reveal => t.revealed_password = Some((id, value)),
                        Use::Fill => {
                            // Fill a single still-open request, without submitting it.
                            if prompt.is_some() && prompt == t.selected_prompt(cx) && !row.disabled
                            {
                                use gpui::Focusable;
                                t.prompt_secret
                                    .update(cx, |s, cx| s.set_value(value, w, cx));
                                t.prompt_secret.focus_handle(cx).focus(w, cx);
                            }
                        }
                    },
                    Err(e) => {
                        t.password_reveal_request = None;
                        t.shared.update(cx, |s, cx| {
                            s.message = e;
                            cx.notify();
                        });
                    }
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn export_password_file(&self, window: &mut Window, cx: &mut Context<Self>) {
        let answer = confirm(
            window,
            "导出明文密码？",
            Some("保存已启用的密码，每行一个。明文文件不会自动同步，目标文件必须是新文件。"),
            &["取消", "选择保存位置…"],
            cx,
        );
        cx.spawn(async move |weak, cx| {
            if answer.await == Ok(1) {
                let _ = weak.update(cx, |t, cx| t.password_file(true, cx));
            }
        })
        .detach();
    }

    fn cleanup_password_library(&mut self, cx: &mut Context<Self>) {
        let Ok(limit) = self.cleanup_limit.read(cx).value().parse::<usize>() else {
            self.shared.update(cx, |s, cx| {
                s.message = "请填写要保留的数量".into();
                cx.notify();
            });
            return;
        };
        let task = cx.background_executor().spawn(async move {
            library::cleanup_passwords(&LibraryOptions::default(), limit, None, false)
        });
        cx.spawn(async move |weak, cx| {
            let result = task.await;
            let _ = weak.update(cx, |t, cx| {
                if !t.cleanup_open || t.cleanup_limit.read(cx).value().parse::<usize>() != Ok(limit)
                {
                    return;
                }
                match result {
                    Ok(ids) => {
                        t.cleanup_candidates = Some(ids);
                        cx.notify();
                    }
                    Err(e) => t.shared.update(cx, |s, cx| {
                        s.message = e;
                        cx.notify();
                    }),
                }
            });
        })
        .detach();
    }

    pub(super) fn passwords(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use library::PasswordAction as Action;
        let state = self.shared.read(cx);
        let q = &state.password_query;
        let more = q.offset + state.passwords.len() < state.password_count;
        let loading = state.password_loading;
        let busy = state.library_busy || self.saving_password;
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let wide = window.viewport_size().width >= px(960.);
        let ids = state.passwords.iter().map(|v| v.id).collect::<Vec<_>>();
        let all = !ids.is_empty() && ids.iter().all(|i| self.password_selection.contains(i));
        let picked = self.password_selection.len();
        let fill = self.selected_prompt(cx).is_some_and(|(preview, id, _)| {
            let queue = if preview {
                &state.previews
            } else {
                &state.queue
            };
            queue.jobs.iter().any(|j| {
                j.id == id && matches!(j.prompt, Some(InteractionRequest::Password { .. }))
            })
        });
        let filter = FILTERS
            .iter()
            .position(|(s, _)| *s == q.status)
            .unwrap_or_default();
        let mut page = div().flex().flex_col().flex_1().min_h_0().min_w_0().child(
            div()
                .flex()
                .flex_shrink_0()
                .items_center()
                .flex_wrap()
                .gap_2()
                .px_4()
                .py_2()
                .child(
                    div()
                        .flex_1()
                        .min_w(px(162.))
                        .child(Input::new(&self.password_search).cleanable(true)),
                )
                .child(codec::choose(
                    "pw-filter",
                    FILTERS[filter].1,
                    FILTERS.iter().map(|s| s.1.to_owned()).collect(),
                    Some(filter),
                    cx,
                    |t, i, _, cx| {
                        t.shared.update(cx, |s, cx| {
                            s.password_query.status = FILTERS[i].0.into();
                            s.password_query.offset = 0;
                            s.reload_passwords();
                            cx.notify();
                        })
                    },
                ))
                .child(
                    Button::new("pw-add")
                        .primary()
                        .icon(IconName::Plus)
                        .label("添加")
                        .disabled(busy || self.password_form)
                        .on_click(cx.listener(|t, _, w, cx| {
                            t.form(None, String::new(), String::new(), w, cx)
                        })),
                )
                .child(
                    Button::new("pw-import")
                        .outline()
                        .label("导入…")
                        .disabled(busy)
                        .on_click(cx.listener(|t, _, _, cx| t.password_file(false, cx))),
                )
                .child(
                    Button::new("pw-export")
                        .ghost()
                        .label("导出…")
                        .disabled(busy)
                        .on_click(cx.listener(|t, _, w, cx| t.export_password_file(w, cx))),
                )
                .child(
                    Button::new("pw-clean")
                        .ghost()
                        .label("整理…")
                        .disabled(busy || self.password_form)
                        .on_click(cx.listener(|t, _, _, cx| {
                            t.cleanup_open = !t.cleanup_open;
                            t.cleanup_candidates = None;
                            cx.notify();
                        })),
                ),
        );
        if self.password_form {
            page = page.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_4()
                    .pb_3()
                    .when_some(self.editing_password, |e, id| {
                        e.child(div().text_xs().text_color(muted).child(format!(
                            "编辑 #{id} · 改变密码值会清除旧关联，仅改来源则保留。"
                        )))
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .flex_wrap()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(150.))
                                    .child(Input::new(&self.input).mask_toggle().disabled(busy)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(118.))
                                    .child(Input::new(&self.password_source).disabled(busy)),
                            )
                            .child(
                                Button::new("save-password")
                                    .primary()
                                    .label("保存")
                                    .disabled(busy)
                                    .on_click(cx.listener(|t, _, w, cx| t.save_password(w, cx))),
                            )
                            .child(
                                Button::new("cancel-password")
                                    .ghost()
                                    .label("取消")
                                    .disabled(self.saving_password)
                                    .on_click(
                                        cx.listener(|t, _, w, cx| t.close_password_form(w, cx)),
                                    ),
                            ),
                    ),
            );
        }
        if self.cleanup_open {
            let mut row = div()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_2()
                .px_4()
                .pb_2()
                .text_sm();
            if let Some(ids) = &self.cleanup_candidates {
                row = row
                    .child(format!(
                        "将禁用 {} 条未置顶记录，以后可以重新启用。",
                        ids.len()
                    ))
                    .child(
                        Button::new("apply-clean")
                            .outline()
                            .label("确认禁用")
                            .disabled(ids.is_empty() || busy)
                            .on_click(cx.listener(|t, _, w, cx| {
                                if let Some(ids) = t.cleanup_candidates.take() {
                                    t.password_action(ids, Action::Cleanup, w, cx);
                                }
                                t.cleanup_open = false;
                                cx.notify();
                            })),
                    );
            } else {
                row = row
                    .child("保留前")
                    .child(div().w(px(86.)).child(Input::new(&self.cleanup_limit)))
                    .child("条和所有置顶记录")
                    .child(
                        Button::new("preview-clean")
                            .outline()
                            .label("预览")
                            .on_click(cx.listener(|t, _, _, cx| t.cleanup_password_library(cx))),
                    );
            }
            page =
                page.child(
                    row.child(Button::new("close-clean").ghost().label("取消").on_click(
                        cx.listener(|t, _, _, cx| {
                            t.cleanup_open = false;
                            t.cleanup_candidates = None;
                            cx.notify();
                        }),
                    )),
                );
        }
        let head = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .flex_wrap()
            .gap_3()
            .px_4()
            .min_h(px(35.))
            .border_y_1()
            .border_color(border)
            .text_xs()
            .text_color(muted)
            .child(
                Checkbox::new("pw-all")
                    .checked(all)
                    .disabled(ids.is_empty())
                    .label("本页")
                    .on_click(cx.listener(move |t, checked: &bool, _, cx| {
                        if *checked {
                            t.password_selection.extend(ids.iter().copied())
                        } else {
                            t.password_selection.clear();
                        }
                        cx.notify();
                    })),
            )
            .when(picked > 0, |d| {
                d.child(format!("已选 {picked} 条")).children(
                    [
                        (Action::Pin(true), "置顶"),
                        (Action::Pin(false), "取消置顶"),
                        (Action::Enable(true), "启用"),
                        (Action::Enable(false), "禁用"),
                        (Action::Delete, "删除"),
                    ]
                    .into_iter()
                    .enumerate()
                    .map(|(i, (a, label))| {
                        Button::new(("pw-batch", i))
                            .small()
                            .ghost()
                            .label(label)
                            .disabled(busy)
                            .on_click(cx.listener(move |t, _, w, cx| {
                                t.password_action(
                                    t.password_selection.iter().copied().collect(),
                                    a,
                                    w,
                                    cx,
                                )
                            }))
                    }),
                )
            })
            .when(picked == 0, |d| {
                d.child(if loading {
                    "正在查询…".to_owned()
                } else {
                    format!("{} 条", state.password_count)
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_ellipsis()
                        .child(state.password_sync.clone()),
                )
                .child(
                    Button::new("pw-reload")
                        .ghost()
                        .small()
                        .label("刷新")
                        .disabled(loading)
                        .on_click(cx.listener(|t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.reload_passwords();
                                cx.notify();
                            })
                        })),
                )
            });
        page = page.child(head);
        let mut rows = div()
            .id(SharedString::from(format!(
                "pw-rows-{}",
                state.password_version
            )))
            .flex_1()
            .min_h_0()
            .overflow_y_scroll();
        if state.passwords.is_empty() && !loading {
            rows = rows.child(if q.status.is_empty() && q.text.is_empty() {
                empty_state(
                    "还没有密码",
                    "可以添加已知密码，或导入每行一个密码的文本文件。",
                    cx,
                )
            } else {
                empty_state("没有匹配项", "试试其他来源或清除筛选。", cx)
            });
        }
        for r in &state.passwords {
            let id = r.id;
            let shown = self
                .revealed_password
                .as_ref()
                .filter(|(who, _)| *who == id);
            let disabled = r.disabled;
            let pinned = r.pinned;
            let checked = self.password_selection.contains(&id);
            let label = match r.source.as_str() {
                "manual" => "手动添加",
                "import" | "gui-import" => "导入",
                "verified" | "extract" => "解压保存",
                s => s,
            };
            let recent = r.last_success_at.as_deref().map(history::local_time);
            let subtitle = if disabled {
                "已禁用".into()
            } else if let Some(time) = recent {
                format!(
                    "最近使用 {time} · {} 次 · {} 个归档",
                    r.success_count, r.archives
                )
            } else if pinned {
                "已置顶".into()
            } else {
                String::new()
            };
            let mut row = div()
                .flex()
                .items_center()
                .gap_2()
                .px_4()
                .min_h(px(44.))
                .py_1()
                .border_b_1()
                .border_color(border.opacity(0.6))
                .text_sm()
                .when(checked, |d| d.bg(cx.theme().sidebar_accent))
                .child(
                    Checkbox::new(("pw-choice", id as u64))
                        .accessibility_label(format!("选择记录 {id}"))
                        .checked(checked)
                        .on_click(cx.listener(move |t, checked: &bool, _, cx| {
                            if *checked {
                                t.password_selection.insert(id);
                            } else {
                                t.password_selection.remove(&id);
                            }
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .child(
                            div()
                                .text_ellipsis()
                                .child(shown.map_or_else(|| r.masked.into(), |(_, v)| v.clone())),
                        )
                        .when(!wide, |d| {
                            d.child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .text_ellipsis()
                                    .child(format!("#{id}   {label}  {subtitle}")),
                            )
                        }),
                )
                .when(wide, |d| {
                    d.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .child(div().text_ellipsis().child(format!("#{id}    {label}")))
                            .when(!subtitle.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .text_ellipsis()
                                        .child(subtitle.clone()),
                                )
                            }),
                    )
                });
            if fill && !disabled {
                row = row.child(
                    Button::new(("pw-fill", id as u64))
                        .small()
                        .primary()
                        .label("填入")
                        .on_click(
                            cx.listener(move |t, _, w, cx| t.password_value(id, Use::Fill, w, cx)),
                        ),
                );
            }
            for (key, icon, title, action) in [
                (
                    "pw-see",
                    IconName::Eye,
                    if shown.is_some() {
                        "隐藏"
                    } else {
                        "显示密码"
                    },
                    Use::Reveal,
                ),
                ("pw-copy", IconName::Copy, "复制密码", Use::Copy),
                ("pw-edit", IconName::Pencil, "编辑密码和来源", Use::Edit),
            ] {
                row = row.child(
                    Button::new((key, id as u64))
                        .small()
                        .ghost()
                        .icon(icon)
                        .accessibility_label(title)
                        .tooltip(title)
                        .disabled(busy || self.password_form)
                        .when(key == "pw-see" && shown.is_some(), |b| b.primary())
                        .on_click(
                            cx.listener(move |t, _, w, cx| t.password_value(id, action, w, cx)),
                        ),
                );
            }
            row = row
                .child(
                    Button::new(("pw-pin", id as u64))
                        .small()
                        .ghost()
                        .disabled(busy)
                        .label(if pinned { "取消置顶" } else { "置顶" })
                        .when(pinned, |b| b.primary())
                        .on_click(cx.listener(move |t, _, w, cx| {
                            t.password_action(vec![id], Action::Pin(!pinned), w, cx)
                        })),
                )
                .child(
                    Button::new(("pw-enable", id as u64))
                        .small()
                        .ghost()
                        .disabled(busy)
                        .label(if disabled { "启用" } else { "禁用" })
                        .on_click(cx.listener(move |t, _, w, cx| {
                            t.password_action(vec![id], Action::Enable(disabled), w, cx)
                        })),
                )
                .child(
                    Button::new(("pw-delete", id as u64))
                        .small()
                        .ghost()
                        .icon(IconName::Trash)
                        .tooltip("删除")
                        .disabled(busy)
                        .on_click(cx.listener(move |t, _, w, cx| {
                            t.password_action(vec![id], Action::Delete, w, cx)
                        })),
                );
            rows = rows.child(row);
        }
        page.child(rows).when(more || q.offset > 0, |d| {
            d.child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .px_4()
                    .py_1()
                    .border_t_1()
                    .border_color(border)
                    .child(
                        Button::new("pw-prev")
                            .small()
                            .ghost()
                            .label("上一页")
                            .icon(IconName::ChevronLeft)
                            .disabled(loading || q.offset == 0)
                            .on_click(cx.listener(|t, _, _, cx| {
                                t.shared.update(cx, |s, cx| {
                                    s.password_query.offset =
                                        s.password_query.offset.saturating_sub(library::PAGE_SIZE);
                                    s.reload_passwords();
                                    cx.notify();
                                })
                            })),
                    )
                    .child(div().text_xs().text_color(muted).child(format!(
                        "{} / {} 页",
                        q.offset / library::PAGE_SIZE + 1,
                        state.password_count.div_ceil(library::PAGE_SIZE)
                    )))
                    .child(
                        Button::new("pw-next")
                            .small()
                            .ghost()
                            .label("下一页")
                            .icon(IconName::ChevronRight)
                            .disabled(loading || !more)
                            .on_click(cx.listener(|t, _, _, cx| {
                                t.shared.update(cx, |s, cx| {
                                    s.password_query.offset += library::PAGE_SIZE;
                                    s.reload_passwords();
                                    cx.notify();
                                })
                            })),
                    ),
            )
        })
    }
}
