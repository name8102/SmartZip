use super::*;
use gpui::component::{
    checkbox::Checkbox,
    tab::{Tab, TabBar},
};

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
                                    .map(|n| {
                                        format!("已处理 {n} 个非空输入行（包含重复行），列表已更新")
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
    pub(super) fn toggle_password(&mut self, id: i64, cx: &mut Context<Self>) {
        self.password_reveal_generation += 1;
        self.revealed_password = None;
        if self.password_reveal_request == Some(id) {
            self.password_reveal_request = None;
            cx.notify();
            return;
        }
        self.password_reveal_request = Some(id);
        let generation = self.password_reveal_generation;
        let task = cx
            .background_executor()
            .spawn(async move { library::read_password(&LibraryOptions::default(), id) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                if this.password_reveal_generation != generation || this.page != Page::Passwords {
                    return;
                }
                match result {
                    Ok(value) => this.revealed_password = Some((id, value)),
                    Err(error) => {
                        this.password_reveal_request = None;
                        this.shared.update(cx, |state, cx| {
                            state.message = error;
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

    pub(super) fn passwords(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.shared.read(cx);
        let rows = state.passwords.clone();
        let sync = state.password_sync.clone();
        let query = state.password_query.clone();
        let more = state.password_more;
        let busy = state.library_busy;
        let loading = state.password_loading;
        let selected = self.password_selection.len();
        let filters = [
            ("", "全部"),
            ("enabled", "启用"),
            ("disabled", "禁用"),
            ("pinned", "置顶"),
        ];
        let filter_index = filters
            .iter()
            .position(|(status, _)| *status == query.status)
            .unwrap_or(0);
        let page_ids: Vec<_> = rows.iter().map(|row| row.id).collect();
        let all_selected = !page_ids.is_empty()
            && page_ids
                .iter()
                .all(|id| self.password_selection.contains(id));
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(sync),
                    )
                    .child(
                        control("refresh-memory")
                            .label("刷新")
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shared.update(cx, |s, cx| {
                                    s.reload_passwords();
                                    cx.notify();
                                })
                            })),
                    ),
            )
            .when_some(self.editing_password, |el, id| {
                el.child(
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .flex_wrap()
                        .child(format!("编辑 #{id} · 更改密码后不沿用原验证记录"))
                        .child(
                            control("cancel-pw-edit")
                                .label("取消编辑")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.editing_password = None;
                                    this.input.update(cx, |s, cx| s.set_value("", window, cx));
                                    cx.notify();
                                })),
                        ),
                )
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
                            .min_w(px(160.))
                            .child(Input::new(&self.input).large().mask_toggle()),
                    )
                    .child(
                        control("add-password")
                            .primary()
                            .label(if self.editing_password.is_some() {
                                "保存修改"
                            } else {
                                "添加密码"
                            })
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                let value = this.input.read(cx).value().to_string();
                                if value.is_empty() {
                                    return;
                                }
                                let editing = this.editing_password.take();
                                this.shared.update(cx, |s, cx| {
                                    s.background(move || {
                                        if let Some(id) = editing {
                                            return LibraryMessage::Mutation(
                                                library::edit_password(
                                                    &LibraryOptions::default(),
                                                    id,
                                                    &value,
                                                ),
                                            );
                                        }
                                        LibraryMessage::Mutation(
                                            library::add_password(
                                                &LibraryOptions::default(),
                                                &value,
                                                "manual",
                                                false,
                                            )
                                            .map(|_| "密码已保存".into()),
                                        )
                                    });
                                    cx.notify();
                                });
                                this.input
                                    .update(cx, |input, cx| input.set_value("", window, cx));
                            })),
                    )
                    .child(
                        control("import-passwords")
                            .label("导入…")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| this.password_file(false, cx))),
                    )
                    .child(
                        control("export-passwords")
                            .label("导出…")
                            .disabled(busy)
                            .on_click(cx.listener(|_, _, window, cx| {
                                let answer = confirm(
                                    window,
                                    "导出明文密码？",
                                    Some(
                                        "所有启用的密码将写入本地文本文件，请选择可信的保存位置。",
                                    ),
                                    &["取消", "选择保存位置"],
                                    cx,
                                );
                                cx.spawn(async move |this, cx| {
                                    if answer.await == Ok(1) {
                                        let _ = this
                                            .update(cx, |this, cx| this.password_file(true, cx));
                                    }
                                })
                                .detach();
                            })),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.password_search).large().cleanable(true)),
                    )
                    .child(
                        control("password-search")
                            .label("搜索")
                            .disabled(loading)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let text = this.password_search.read(cx).value().to_string();
                                this.shared.update(cx, |s, cx| {
                                    s.password_query.text = text;
                                    s.password_query.offset = 0;
                                    s.reload_passwords();
                                    cx.notify();
                                });
                            })),
                    ),
            )
            .child(
                TabBar::new("password-filters")
                    .underline()
                    .selected_index(filter_index)
                    .children(filters.iter().map(|(_, label)| Tab::new().label(*label)))
                    .on_click(cx.listener(move |this, index: &usize, _, cx| {
                        this.shared.update(cx, |s, cx| {
                            s.password_query.status = filters[*index].0.into();
                            s.password_query.offset = 0;
                            s.reload_passwords();
                            cx.notify();
                        })
                    })),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .flex_wrap()
                    .min_h(px(32.))
                    .child(
                        Checkbox::new("password-select-page")
                            .label("本页")
                            .checked(all_selected)
                            .disabled(page_ids.is_empty())
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                for id in &page_ids {
                                    if *checked {
                                        this.password_selection.insert(*id);
                                    } else {
                                        this.password_selection.remove(id);
                                    }
                                }
                                cx.notify();
                            })),
                    )
                    .when(selected > 0, |el| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(format!("已选 {selected} 条")),
                        )
                        .children(
                            [
                                (library::PasswordAction::Pin(true), "置顶"),
                                (library::PasswordAction::Enable(false), "禁用"),
                                (library::PasswordAction::Enable(true), "启用"),
                                (library::PasswordAction::Delete, "删除"),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(i, (action, label))| {
                                control(("password-bulk", i))
                                    .label(label)
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.password_action(
                                            this.password_selection.iter().copied().collect(),
                                            action,
                                            window,
                                            cx,
                                        )
                                    }))
                            }),
                        )
                        .child(
                            control("password-clear-selection")
                                .label("取消选择")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.password_selection.clear();
                                    cx.notify();
                                })),
                        )
                    }),
            )
            .when(loading, |el| {
                el.child(
                    div()
                        .text_base()
                        .text_color(cx.theme().muted_foreground)
                        .child("正在读取密码库…"),
                )
            })
            .child(
                div()
                    .id("password-list")
                    .max_h(px(480.))
                    .overflow_y_scroll()
                    .when(rows.is_empty() && !loading, |el| {
                        el.child(
                            div()
                                .py_8()
                                .text_base()
                                .text_color(cx.theme().muted_foreground)
                                .child("没有匹配的密码记录"),
                        )
                    })
                    .children(rows.into_iter().map(|row| {
                        let id = row.id;
                        let selected = self.password_selection.contains(&id);
                        let shown = self
                            .revealed_password
                            .as_ref()
                            .filter(|(shown, _)| *shown == id)
                            .map(|(_, v)| v.clone());
                        let value = shown.clone().unwrap_or_else(|| row.masked.into());
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .px_2()
                            .py_3()
                            .min_h(px(self.shared.read(cx).preferences.density.row_height()))
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .when(selected, |el| el.bg(cx.theme().sidebar_accent))
                            .child(
                                Checkbox::new(("pw-select", id as u64))
                                    .accessibility_label(format!("选择密码 {id}"))
                                    .checked(selected)
                                    .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                        if *checked {
                                            this.password_selection.insert(id);
                                        } else {
                                            this.password_selection.remove(&id);
                                        }
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap_1()
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_base()
                                                    .text_ellipsis()
                                                    .child(value),
                                            )
                                            .when(row.disabled, |el| {
                                                el.child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child("禁用"),
                                                )
                                            })
                                            .when(row.pinned, |el| {
                                                el.child(
                                                    div()
                                                        .text_sm()
                                                        .text_color(cx.theme().muted_foreground)
                                                        .child("置顶"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .text_ellipsis()
                                            .child(format!(
                                                "#{} · {} · 成功 {} · 关联 {} 个归档",
                                                id, row.source, row.success_count, row.archives
                                            )),
                                    ),
                            )
                            .when_some(shown, |el, value| {
                                let copy = value.clone();
                                el.child(
                                    control(("copy-password", id as u64))
                                        .label("复制")
                                        .on_click(move |_, _, cx| {
                                            cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                                copy.clone(),
                                            ))
                                        }),
                                )
                                .child(
                                    control(("edit-password", id as u64))
                                        .label("编辑")
                                        .disabled(busy)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.editing_password = Some(id);
                                            this.input.update(cx, |input, cx| {
                                                input.set_value(value.clone(), window, cx)
                                            });
                                            cx.notify();
                                        })),
                                )
                            })
                            .child(
                                control(("pw-reveal", id as u64))
                                    .tooltip(format!(
                                        "最近成功：{}",
                                        row.last_success_at.as_deref().unwrap_or("尚无")
                                    ))
                                    .label(if self.password_reveal_request == Some(id) {
                                        "隐藏"
                                    } else {
                                        "显示"
                                    })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.toggle_password(id, cx)
                                    })),
                            )
                            .child(
                                control(("pw-pin", id as u64))
                                    .label(if row.pinned { "取消置顶" } else { "置顶" })
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.password_action(
                                            vec![id],
                                            library::PasswordAction::Pin(!row.pinned),
                                            window,
                                            cx,
                                        )
                                    })),
                            )
                            .child(
                                control(("pw-delete", id as u64))
                                    .label("删除")
                                    .disabled(busy)
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.password_action(
                                            vec![id],
                                            library::PasswordAction::Delete,
                                            window,
                                            cx,
                                        )
                                    })),
                            )
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("第 {} 页", query.offset / library::PAGE_SIZE + 1))
                    .child(
                        div()
                            .flex()
                            .gap_1()
                            .child(
                                control("password-prev")
                                    .label("上一页")
                                    .disabled(query.offset == 0 || loading)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.shared.update(cx, |s, cx| {
                                            s.password_query.offset = s
                                                .password_query
                                                .offset
                                                .saturating_sub(library::PAGE_SIZE);
                                            s.reload_passwords();
                                            cx.notify();
                                        })
                                    })),
                            )
                            .child(
                                control("password-next")
                                    .label("下一页")
                                    .disabled(!more || loading)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.shared.update(cx, |s, cx| {
                                            s.password_query.offset += library::PAGE_SIZE;
                                            s.reload_passwords();
                                            cx.notify();
                                        })
                                    })),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .pt_4()
                    .text_base()
                    .child("清理密码库：保留前")
                    .child(
                        div()
                            .w(px(76.))
                            .child(Input::new(&self.cleanup_limit).large()),
                    )
                    .child("条及置顶项")
                    .child(
                        control("password-cleanup")
                            .label("预览…")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let Ok(limit) =
                                    this.cleanup_limit.read(cx).value().parse::<usize>()
                                else {
                                    this.shared.update(cx, |s, cx| {
                                        s.message = "请输入有效的保留数量".into();
                                        cx.notify();
                                    });
                                    return;
                                };
                                let shared = this.shared.clone();
                                let task = cx.background_executor().spawn(async move {
                                    library::cleanup_passwords(
                                        &LibraryOptions::default(),
                                        limit,
                                        None,
                                        false,
                                    )
                                });
                                cx.spawn(async move |this, cx| {
                                    let result = task.await;
                                    let _ = this.update(cx, |this, cx| match result {
                                        Ok(ids) => {
                                            this.cleanup_candidates = Some(ids);
                                            cx.notify();
                                        }
                                        Err(e) => shared.update(cx, |s, cx| {
                                            s.message = e;
                                            cx.notify();
                                        }),
                                    });
                                })
                                .detach();
                            })),
                    ),
            )
            .when_some(self.cleanup_candidates.clone(), |el, ids| {
                let count = ids.len();
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .text_base()
                        .child(format!("将禁用 {count} 条未置顶密码，可重新启用"))
                        .child(
                            control("cleanup-apply")
                                .label("确认禁用")
                                .disabled(busy || count == 0)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.password_action(
                                        ids.clone(),
                                        library::PasswordAction::Cleanup,
                                        window,
                                        cx,
                                    );
                                    this.cleanup_candidates = None;
                                })),
                        )
                        .child(
                            control("cleanup-dismiss")
                                .label("取消")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cleanup_candidates = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
    }
}
