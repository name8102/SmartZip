//! Synchronized history is a list of results, not a second task queue.
use super::*;
use gpui::AnyElement;
use std::{path::Path, sync::Arc};

const FILTERS: [(&str, &str); 6] = [
    ("", "全部结果"),
    ("completed", "已完成"),
    ("partial", "部分完成"),
    ("failed", "失败"),
    ("skipped", "已跳过"),
    ("cancelled", "已取消"),
];

pub(super) fn local_time(raw: &str) -> String {
    let parsed = chrono::DateTime::parse_from_rfc3339(raw)
        .map(|v| v.to_utc())
        .or_else(|_| {
            chrono::NaiveDateTime::parse_from_str(raw, "%Y-%m-%d %H:%M:%S").map(|v| v.and_utc())
        });
    parsed
        .map(|v| {
            v.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|_| raw.into())
}

pub(super) fn device_name(remote: Option<&str>) -> String {
    remote.map_or_else(
        || "本机".into(),
        |id| format!("设备 {}", id.chars().take(8).collect::<String>()),
    )
}

fn kind_label(kind: &str) -> &'static str {
    match kind {
        "extract" => "解压",
        "detect" => "识别",
        "test" | "verify" => "校验",
        "compress" | "create" | "write" => "压缩",
        "list" | "open" => "浏览",
        "update" | "edit" => "修改",
        "convert" => "转换",
        "recover" | "repair" => "抢救",
        "hash" => "文件摘要",
        "checksum" => "校验清单",
        _ => "归档操作",
    }
}

fn name(path: Option<&str>) -> String {
    path.and_then(|p| Path::new(p).file_name())
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_else(|| "未记录文件名".to_owned())
}

impl View {
    pub(super) fn history_keys(
        &mut self,
        event: &gpui::KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.quick || self.page != Page::History || !self.focus.is_focused(window) {
            return;
        }
        let s = self.shared.read(cx);
        let pos = s
            .history
            .iter()
            .position(|row| Some(&row.id) == s.history_detail_request.as_ref());
        let last = s.history.len().saturating_sub(1);
        let i = match event.keystroke.key.as_str() {
            "up" => pos.unwrap_or(0).saturating_sub(1),
            "down" => pos.map_or(0, |i| (i + 1).min(last)),
            "home" => 0,
            "end" => last,
            "escape" if pos.is_some() => {
                self.shared.update(cx, |s, cx| {
                    s.history_detail_request = None;
                    s.history_detail = None;
                    cx.notify();
                });
                return;
            }
            _ => return,
        };
        if let Some(item) = s.history.get(i).cloned() {
            self.history_scroll.scroll_to_item(i);
            self.inspect_history(&item, cx);
            cx.stop_propagation();
        }
    }
    fn inspect_history(&mut self, item: &library::HistorySummary, cx: &mut Context<Self>) {
        let item = item.clone();
        self.diagnostics_open = false;
        self.shared.update(cx, |s, cx| {
            s.load_detail(item);
            cx.notify();
        });
    }

    pub(super) fn history_filter(
        &self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut library::HistoryQuery),
    ) {
        self.history_scroll.set_offset(Default::default());
        self.shared.update(cx, |s, cx| {
            s.history_query.offset = 0;
            update(&mut s.history_query);
            s.history_detail_request = None;
            s.history_detail = None;
            s.reload_history();
            cx.notify();
        })
    }

    pub(super) fn history(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let wide = window.viewport_size().width >= px(966.);
        let state = self.shared.read(cx);
        if wide && !state.history_loading && state.history_detail_request.is_none() {
            if let Some(first) = state.history.first().cloned() {
                self.inspect_history(&first, cx);
            }
        }
        let state = self.shared.read(cx);
        let q = state.history_query.clone();
        let (loading, more) = (state.history_loading, state.history_more);
        let selected = state.history_detail_request.as_deref();
        let rows = &state.history;
        let muted = cx.theme().muted_foreground;
        let border = cx.theme().border;
        let bar = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .flex_shrink_0()
            .border_b_1()
            .border_color(border)
            .px_4()
            .py_2()
            .child(
                TabBar::new("history-tabs")
                    .underline()
                    .selected_index(q.archives as usize)
                    .child(Tab::new().label("全部操作"))
                    .child(Tab::new().label("上次解压"))
                    .on_click(cx.listener(move |t, i: &usize, _, cx| {
                        t.history_filter(cx, |q| {
                            q.archives = *i == 1;
                            q.status.clear();
                        })
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(170.))
                    .child(Input::new(&self.history_search).cleanable(true)),
            )
            .when(!q.archives, |bar| {
                let i = FILTERS
                    .iter()
                    .position(|(v, _)| *v == q.status)
                    .unwrap_or_default();
                bar.child(codec::choose(
                    "history-state",
                    FILTERS[i].1,
                    FILTERS.iter().map(|v| v.1.to_owned()).collect(),
                    Some(i),
                    cx,
                    |t, i, _, cx| t.history_filter(cx, |q| q.status = FILTERS[i].0.into()),
                ))
            })
            .child(codec::choose(
                "history-devices",
                if q.local_only {
                    "仅本机"
                } else {
                    "所有设备"
                },
                vec!["所有设备".into(), "仅本机".into()],
                Some(q.local_only as usize),
                cx,
                |t, i, _, cx| t.history_filter(cx, |q| q.local_only = i != 0),
            ))
            .child(
                Button::new("history-reload")
                    .ghost()
                    .small()
                    .label("刷新")
                    .disabled(loading)
                    .on_click(cx.listener(|t, _, _, cx| {
                        t.shared.update(cx, |s, cx| {
                            s.history_detail_request = None;
                            s.history_detail = None;
                            s.reload_history();
                            cx.notify();
                        })
                    })),
            );
        let mut list = div()
            .id(SharedString::from(format!(
                "history-rows-{}",
                state.history_version
            )))
            .flex_1()
            .min_h_0()
            .track_scroll(&self.history_scroll)
            .overflow_y_scroll();
        if rows.is_empty() {
            list = list.child(if loading {
                div().p_5().text_sm().text_color(muted).child("正在读取…")
            } else if q.text.is_empty() && q.status.is_empty() && !q.local_only && q.offset == 0 {
                if q.archives {
                    empty_state(
                        "尚无解压记录",
                        "成功解压过的位置会保留在这里，即使文件已移走。",
                        cx,
                    )
                } else {
                    empty_state("尚无历史记录", "完成的操作会出现在这里。", cx)
                }
            } else {
                empty_state("没有匹配的记录", "试试文件名、日期或其他设备。", cx)
            });
        }
        for (i, row) in rows.iter().enumerate() {
            let e = &row.entry;
            let active = Some(row.id.as_str()) == selected;
            let title = name(
                if matches!(e.kind.as_str(), "create" | "compress" | "convert") {
                    e.output_path.as_deref().or(e.input_path.as_deref())
                } else {
                    e.input_path.as_deref().or(e.output_path.as_deref())
                },
            );
            let device = device_name((!e.local).then_some(e.device.as_str()));
            let kind = kind_label(&e.kind);
            let subtitle = format!("{kind}    {}    {device}", local_time(&e.finished_at));
            let item = row.clone();
            list = list.child(
                div()
                    .id(("history-row", i))
                    .flex()
                    .px_4()
                    .py_2()
                    .gap_3()
                    .items_center()
                    .border_b_1()
                    .border_color(border.opacity(0.54))
                    .cursor_pointer()
                    .when(active, |d| d.bg(cx.theme().sidebar_accent))
                    .when(!active, |d| {
                        d.hover(|d| d.bg(cx.theme().sidebar_accent.opacity(0.55)))
                    })
                    .child(if matches!(e.kind.as_str(), "hash" | "checksum") {
                        crate::glyphs::document(26.)
                    } else {
                        crate::glyphs::archive(26.)
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_ellipsis()
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(muted)
                                    .text_ellipsis()
                                    .child(subtitle),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .flex_shrink_0()
                            .text_color(if e.status == "failed" {
                                cx.theme().danger
                            } else {
                                muted
                            })
                            .child(if q.archives {
                                e.file_size
                                    .map(|n| size_label(n as u64))
                                    .unwrap_or_default()
                            } else {
                                state_label(&e.status).to_owned()
                            }),
                    )
                    .on_click(cx.listener(move |t, _, w, cx| {
                        w.focus(&t.focus, cx);
                        t.inspect_history(&item, cx);
                    })),
            );
        }
        let count = rows.len();
        let footer = div()
            .flex()
            .items_center()
            .px_3()
            .py_1()
            .gap_2()
            .border_t_1()
            .border_color(border)
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(muted)
                    .child(if count == 0 {
                        "0 项".into()
                    } else if more || q.offset > 0 {
                        format!("第 {}–{} 项", q.offset + 1, q.offset + count)
                    } else {
                        format!("{count} 项")
                    }),
            )
            .when(more || q.offset > 0, |d| {
                d.child(
                    Button::new("history-prev")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronLeft)
                        .label("上一页")
                        .disabled(q.offset == 0 || loading)
                        .on_click(cx.listener(|t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.history_query.offset =
                                    s.history_query.offset.saturating_sub(library::PAGE_SIZE);
                                s.reload_history();
                                cx.notify();
                            })
                        })),
                )
                .child(
                    Button::new("history-next")
                        .ghost()
                        .small()
                        .label("下一页")
                        .icon(IconName::ChevronRight)
                        .disabled(!more || loading)
                        .on_click(cx.listener(|t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.history_query.offset += library::PAGE_SIZE;
                                s.reload_history();
                                cx.notify();
                            })
                        })),
                )
            });
        let selected = selected
            .and_then(|key| rows.iter().find(|item| item.id == key))
            .cloned();
        let inspection = state.history_detail.clone();
        let has_rows = !rows.is_empty();
        let mut body = div().flex().flex_1().min_h_0().min_w_0();
        if wide || selected.is_none() {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .flex_1()
                    .min_w_0()
                    .child(list)
                    .child(footer),
            );
        }
        if let Some(item) = selected {
            body = body.child(
                div()
                    .id("history-inspect")
                    .p_4()
                    .overflow_y_scroll()
                    .when(wide, |d| {
                        d.w(px(364.))
                            .flex_shrink_0()
                            .border_l_1()
                            .border_color(border)
                    })
                    .when(!wide, |d| d.flex_1())
                    .child(self.history_inspection(item, inspection, wide, cx)),
            );
        } else if wide && has_rows {
            body = body.child(
                div()
                    .border_l_1()
                    .border_color(border)
                    .w(px(364.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_sm()
                    .text_color(muted)
                    .child("选择一项查看位置和详情"),
            );
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(bar)
            .child(body)
    }

    fn history_inspection(
        &self,
        item: library::HistorySummary,
        inspection: Option<Arc<library::HistoryInspection>>,
        wide: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let e = item.entry;
        let muted = cx.theme().muted_foreground;
        let mut pane = div()
            .flex()
            .flex_col()
            .gap_3()
            .text_sm()
            .min_w_0()
            .when(!wide, |el| {
                el.child(
                    Button::new("history-back")
                        .ghost()
                        .small()
                        .icon(IconName::ChevronLeft)
                        .label("返回列表")
                        .on_click(cx.listener(|t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.history_detail_request = None;
                                s.history_detail = None;
                                cx.notify();
                            })
                        })),
                )
            })
            .child(
                div()
                    .text_base()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(format!(
                        "{} · {}",
                        kind_label(&e.kind),
                        state_label(&e.status)
                    )),
            )
            .child(div().text_sm().text_color(muted).child(format!(
                "{}    {}",
                local_time(&e.finished_at),
                device_name((!e.local).then_some(&e.device))
            )));
        let mut actions = div().flex().flex_wrap().gap_2();
        for (i, label, value, exists) in [
            (
                0usize,
                "来源",
                e.input_path,
                inspection.as_ref().and_then(|v| v.input_available),
            ),
            (
                1,
                "当时的输出位置",
                e.output_path,
                inspection.as_ref().and_then(|v| v.output_available),
            ),
        ] {
            let Some(path) = value.filter(|p| !p.is_empty()) else {
                continue;
            };
            let copy = path.clone();
            pane = pane.child(
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().text_xs().text_color(muted).child(label))
                            .child(
                                Button::new(("history-copy", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(IconName::Copy)
                                    .tooltip("复制路径")
                                    .on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            copy.clone(),
                                        ));
                                    }),
                            ),
                    )
                    .child(path.clone())
                    .when(exists == Some(false), |d| {
                        d.child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("已移走或暂时不可用"),
                        )
                    }),
            );
            if !e.local || exists != Some(true) {
                continue;
            }
            if i == 1 {
                actions = actions.child(
                    Button::new("history-reveal")
                        .outline()
                        .small()
                        .icon(IconName::FolderOpen)
                        .label("显示位置")
                        .on_click(move |_, _, cx| cx.reveal_path(Path::new(&path))),
                );
            } else if matches!(
                e.kind.as_str(),
                "extract"
                    | "edit"
                    | "open"
                    | "verify"
                    | "list"
                    | "test"
                    | "recover"
                    | "convert"
                    | "update"
            ) {
                let browse = path.clone();
                actions = actions.child(
                    Button::new("history-open")
                        .outline()
                        .small()
                        .label("打开归档")
                        .on_click(cx.listener(move |t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.enqueue(vec![PathBuf::from(&browse)], TaskOperation::List);
                                cx.notify();
                            })
                        })),
                );
                if e.kind == "extract" {
                    actions = actions.child(
                        Button::new("history-repeat")
                            .primary()
                            .small()
                            .label("再次解压")
                            .on_click(cx.listener(move |t, _, _, cx| {
                                t.shared.update(cx, |s, cx| {
                                    s.enqueue(vec![PathBuf::from(&path)], TaskOperation::Extract);
                                    cx.notify();
                                });
                                t.page(Page::Tasks, cx);
                            })),
                    );
                }
            }
        }
        pane = pane.child(actions);
        if !e.local {
            pane = pane.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("来自其他设备的路径仅供查看。"),
            );
        }
        if let Some(bytes) = e.file_size {
            pane = pane.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child(size_label(bytes as u64)),
            );
        }
        if let Some(detail) = inspection.as_ref().and_then(|i| i.detail.clone()) {
            if e.local && detail.inputs.len() > 1 && detail.task.kind == "extract" {
                let inputs = detail.inputs.clone();
                pane = pane.child(
                    Button::new("history-repeat-batch")
                        .small()
                        .outline()
                        .label(format!("重新配置整批（{} 项）", inputs.len()))
                        .on_click(cx.listener(move |t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.enqueue_with_hold(inputs.clone(), TaskOperation::Extract, true);
                                cx.notify();
                            });
                            t.page(Page::Tasks, cx);
                        })),
                );
            }
            for f in detail.files.iter().filter(|f| f.reason.is_some()).take(30) {
                pane = pane.child(div().text_sm().child(format!(
                    "{}  {}",
                    name(Some(&f.input_path)),
                    f.reason.as_deref().unwrap_or_default()
                )));
            }
            pane = pane.child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when(!detail.events.is_empty() || detail.files.len() > 1, |d| {
                        d.child(
                            Button::new("history-events")
                                .ghost()
                                .small()
                                .icon(if self.diagnostics_open {
                                    IconName::ChevronDown
                                } else {
                                    IconName::ChevronRight
                                })
                                .label("本机详情")
                                .on_click(cx.listener(|t, _, _, cx| {
                                    t.diagnostics_open = !t.diagnostics_open;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        Button::new("history-diagnostic")
                            .ghost()
                            .small()
                            .label("导出诊断…")
                            .on_click(cx.listener({
                                let detail = detail.clone();
                                move |t, _, _, cx| t.export_history(detail.clone(), cx)
                            })),
                    ),
            );
            if self.diagnostics_open {
                for file in detail.files.iter().take(100) {
                    pane = pane.child(div().text_sm().child(format!(
                        "{}  {}",
                        state_label(&file.status),
                        file.input_path
                    )));
                }
                for e in detail.events.iter().rev().take(100) {
                    pane = pane.child(div().text_xs().text_color(muted).child(format!(
                        "{}  {}",
                        local_time(&e.created_at),
                        e.message
                    )));
                }
            }
        }
        pane.into_any_element()
    }

    fn export_history(&self, detail: Arc<library::TaskDetail>, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_new_path(Path::new("."), Some("smartzip-diagnostic.json"));
        let shared = self.shared.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(path))) = receiver.await {
                let result = cx
                    .background_executor()
                    .spawn(async move { library::export_diagnostics(&detail, &path) })
                    .await;
                shared.update(cx, |s, cx| {
                    s.message = result
                        .map(|_| "诊断已导出（不含密码与任务参数）".to_owned())
                        .unwrap_or_else(|e| e);
                    cx.notify();
                });
            }
        })
        .detach();
    }
}
