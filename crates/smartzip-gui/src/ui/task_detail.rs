//! Selected batch and file inspector.
use super::*;

impl View {
    pub(super) fn file_detail(&mut self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let (job_id, node) = self.selected_file.as_ref()?;
        let job = self
            .shared
            .read(cx)
            .queue
            .jobs
            .iter()
            .find(|j| j.id == *job_id)?;
        let file = job.files.iter().find(|f| f.node_id == *node)?.clone();
        let output = file.output.clone();
        Some(
            div()
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(if file.parent_id.is_none() {
                            "根归档详情"
                        } else if file.depth == 0 {
                            "候选入口详情"
                        } else {
                            "嵌套归档详情"
                        }),
                )
                .child(
                    div()
                        .text_size(px(20.))
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(
                            file.path
                                .file_name()
                                .unwrap_or(file.path.as_os_str())
                                .to_string_lossy()
                                .into_owned(),
                        ),
                )
                .child(div().text_base().child(file_status(&file)))
                .child(div().text_sm().child(file.path.display().to_string()))
                .child(
                    div()
                        .text_base()
                        .child(format!("当前阶段：{}", stage_label(&file.stage))),
                )
                .when(!file.backend.is_empty(), |el| {
                    el.child(
                        div()
                            .text_base()
                            .child(format!("后端：{}", file_backend_label(&file.backend))),
                    )
                })
                .when(file.committed, |el| {
                    el.child(div().text_base().child("本文件输出已成功提交"))
                })
                .when_some(file.root_outcome.clone(), |el, outcome| {
                    el.child(
                        div()
                            .text_base()
                            .child(format!("包含嵌套归档的结果：{}", state_label(&outcome))),
                    )
                })
                .when_some(file.volumes.clone(), |el, volumes| {
                    el.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .pt_3()
                            .child(div().text_base().child(if volumes.candidates.len() > 1 {
                                "分卷候选"
                            } else {
                                "输入成员"
                            }))
                            .when(!volumes.diagnostic.is_empty(), |el| {
                                el.child(
                                    div()
                                        .text_sm()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(volumes.diagnostic.clone()),
                                )
                            })
                            .children(volumes.candidates.iter().enumerate().map(
                                |(index, candidate)| {
                                    let adopted = volumes.selected.iter().any(|selected| {
                                        selected.len() == candidate.len()
                                            && selected.iter().all(|path| candidate.contains(path))
                                    });
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap_1()
                                        .py_2()
                                        .child(div().text_sm().child(format!(
                                            "候选 {} · {} 卷{}",
                                            index + 1,
                                            candidate.len(),
                                            if adopted { " · 已采用" } else { "" }
                                        )))
                                        .children(candidate.iter().map(|path| {
                                            div()
                                                .text_sm()
                                                .text_color(cx.theme().muted_foreground)
                                                .child(path.display().to_string())
                                        }))
                                },
                            ))
                            .when(volumes.candidates.is_empty(), |el| {
                                el.children(
                                    volumes.members.iter().map(|path| {
                                        div().text_sm().child(path.display().to_string())
                                    }),
                                )
                            }),
                    )
                })
                .child(
                    control("file-output")
                        .icon(IconName::FolderOpen)
                        .label("打开输出目录")
                        .disabled(output.is_none())
                        .on_click(move |_, _, cx| {
                            if let Some(path) = &output {
                                cx.reveal_path(path);
                            }
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_2()
                        .child(div().text_base().child("文件记录"))
                        .children(file.events.iter().rev().take(30).map(|event| {
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(event.clone())
                        })),
                )
                .into_any_element(),
        )
    }

    fn repeat_job(&mut self, id: u64, adjust: bool, cx: &mut Context<Self>) {
        self.selected_file = None;
        self.shared.update(cx, |state, cx| {
            let Some(job) = state.queue.jobs.iter().find(|j| j.id == id) else {
                return;
            };
            let mut request = job.request.clone();
            request.settings.queued_task_id = None;
            request.settings.passwords.clear();
            if request.operation == TaskOperation::Recover && !job.outputs.is_empty() {
                request.settings.tools.retry = true;
            }
            if request.operation == TaskOperation::Selection {
                state.plan(request, None, None, Page::Tasks);
            } else if request.operation == TaskOperation::Extract {
                if adjust {
                    state.queue.enqueue_held(request);
                } else {
                    state.queue.enqueue(request);
                }
            } else if adjust
                || request
                    .settings
                    .creation
                    .as_ref()
                    .is_some_and(|c| c.encrypted)
            {
                state.configure(request);
            } else {
                state.submit(request);
            }
            cx.notify();
        });
    }

    fn pending_secret(&self, id: u64, secret: bool, cx: &Context<Self>) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.task_password).mask_toggle()),
            )
            .child(
                Button::new("set-task-password")
                    .outline()
                    .label(if secret { "清除" } else { "仅本次" })
                    .on_click(cx.listener(move |t, _, window, cx| {
                        let value = t.task_password.read(cx).value().to_string();
                        if value.is_empty() && !secret {
                            return;
                        }
                        t.shared.update(cx, |s, cx| {
                            if let Err(e) =
                                s.queue.set_task_password(id, (!secret).then_some(value))
                            {
                                s.message = e.into();
                            }
                            cx.notify();
                        });
                        t.task_password
                            .update(cx, |v, cx| v.set_value("", window, cx));
                    })),
            )
    }

    pub(super) fn detail(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if !self.quick {
            if let Some(detail) = self.file_detail(cx) {
                return detail;
            }
        }
        let queue = &self.shared.read(cx).queue;
        let Some(job) = queue.selected() else {
            return div().into_any_element();
        };
        let id = job.id;
        let operation = job.request.operation;
        let title = job.title();
        let phase = job.phase;
        let active = phase.active();
        let queued = phase == Phase::Queued;
        let done = !active && !queued;
        let selected = job.outputs.first().cloned();
        let encrypted = job
            .request
            .settings
            .creation
            .as_ref()
            .is_some_and(|p| p.encrypted);
        let password_set = !job.request.settings.passwords.is_empty();
        let has_report = job.result.has_diagnostics();
        let progress = job.progress;
        let stage = if job.parking {
            "正在暂停并清理临时文件".into()
        } else if queued && job.needs_secret() {
            "需要重新输入新归档的密码".into()
        } else if queued && queue.is_held(id) {
            "已保留，等待手动开始".into()
        } else if queued && job.persisting {
            "正在保存任务".into()
        } else if active && job.progress.is_some() {
            format!("{}  ·  {:.0}%", job.stage, progress.unwrap())
        } else {
            job.stage.clone()
        };
        let report = job.result.report();
        if self.detail_state != Some((id, phase)) {
            self.task_config_open = queued;
            self.diagnostics_open = false;
            self.detail_state = Some((id, phase));
        }
        let mut body = div()
            .flex()
            .flex_col()
            .min_w_0()
            .gap_3()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        if matches!(
                            operation,
                            TaskOperation::Create
                                | TaskOperation::Extract
                                | TaskOperation::Selection
                        ) {
                            crate::glyphs::app(24.)
                        } else {
                            crate::glyphs::document(22.)
                        },
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_ellipsis()
                            .child(title),
                    ),
            )
            .child(
                div()
                    .text_sm()
                    .text_color(phase_color(phase, cx))
                    .child(format!("{} · {}", operation.label(), stage)),
            );
        if active {
            body = body.child(
                Progress::new("current-progress")
                    .small()
                    .value(progress.unwrap_or_default())
                    .loading(progress.is_none() && phase == Phase::Running)
                    .accessibility_label("进度"),
            );
        }
        if let Some(path) = selected.as_ref() {
            body = body.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(path.display().to_string()),
            );
        }
        if queued
            && (encrypted
                || matches!(
                    operation,
                    TaskOperation::Extract | TaskOperation::Check | TaskOperation::Recover
                ))
        {
            body = body.child(self.pending_secret(id, password_set, cx));
        }
        let mut buttons = div().flex().flex_wrap().items_center().gap_2();
        if queued {
            buttons = buttons.child(
                Button::new("start")
                    .primary()
                    .icon(IconName::Play)
                    .label("开始")
                    .disabled(job.needs_secret())
                    .on_click(cx.listener(move |t, _, _, cx| {
                        t.shared.update(cx, |s, cx| {
                            s.queue.start(id);
                            cx.notify();
                        })
                    })),
            );
            if matches!(operation, TaskOperation::Extract | TaskOperation::Selection) {
                buttons = buttons.child(
                    Button::new("preview-task")
                        .outline()
                        .label("预览路径…")
                        .on_click(cx.listener(move |t, _, _, cx| t.preview_task(id, cx))),
                );
            }
            if queue
                .jobs
                .iter()
                .filter(|j| j.phase == Phase::Queued)
                .count()
                > 1
            {
                for (index, label) in ["提前", "延后"].into_iter().enumerate() {
                    buttons = buttons.child(
                        Button::new(("reorder", index))
                            .ghost()
                            .small()
                            .label(label)
                            .on_click(cx.listener(move |t, _, _, cx| {
                                t.shared.update(cx, |s, cx| {
                                    if index == 0 {
                                        s.queue.move_up(id);
                                    } else {
                                        s.queue.move_down(id);
                                    }
                                    cx.notify();
                                })
                            })),
                    );
                }
            }
        }
        if active && job.request.durable() && phase != Phase::Cancelling {
            buttons = buttons.child(
                Button::new("hold")
                    .outline()
                    .label("暂停")
                    .tooltip("停止当前处理，保留任务以便重新开始")
                    .on_click(cx.listener(move |t, _, _, cx| {
                        t.shared.update(cx, |s, cx| {
                            s.queue.park(id);
                            cx.notify();
                        })
                    })),
            );
        }
        if queued || active {
            buttons = buttons.child(
                Button::new("cancel")
                    .ghost()
                    .label("取消任务")
                    .disabled(phase == Phase::Cancelling)
                    .on_click(cx.listener(move |t, _, _, cx| {
                        t.shared.update(cx, |s, cx| {
                            s.queue.cancel(id);
                            cx.notify();
                        })
                    })),
            );
        }
        if let Some(path) = selected {
            if operation == TaskOperation::Create {
                let archive = path.clone();
                buttons = buttons.child(
                    Button::new("browse-output")
                        .primary()
                        .label("打开归档")
                        .on_click(cx.listener(move |t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.enqueue(vec![archive.clone()], TaskOperation::List);
                                cx.notify();
                            });
                            t.page(Page::Preview, cx);
                        })),
                );
            }
            buttons = buttons.child(
                Button::new("reveal")
                    .outline()
                    .icon(IconName::FolderOpen)
                    .label("显示位置")
                    .on_click(move |_, _, cx| cx.reveal_path(&path)),
            );
        }
        if done {
            let retained = job.result.retained();
            if let Some(path) = retained.first().cloned() {
                buttons = buttons.child(
                    Button::new("show-incomplete")
                        .outline()
                        .icon(IconName::FolderOpen)
                        .label(format!("查看保留的文件 ({})", retained.len()))
                        .tooltip("与正式输出分开保存，内容可能不完整")
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                );
            }
        }
        if done
            && phase != Phase::Completed
            && !job
                .request
                .settings
                .selection
                .as_ref()
                .is_some_and(|s| s.binding.temporary_source)
        {
            buttons = buttons.child(
                Button::new("retry")
                    .outline()
                    .label(if operation == TaskOperation::Recover {
                        "补卷后重试"
                    } else {
                        "重试"
                    })
                    .on_click(cx.listener(move |t, _, _, cx| t.repeat_job(id, false, cx))),
            );
        }
        if done && !self.quick && job.result.recoverable() && job.request.paths.len() == 1 {
            let mut job = job.request.clone();
            job.operation = TaskOperation::Recover;
            job.settings.output = None;
            job.settings.queued_task_id = None;
            job.settings.plan = None;
            buttons = buttons.child(
                Button::new("rescue-input")
                    .outline()
                    .label("抢救文件…")
                    .on_click(cx.listener(move |t, _, _, cx| {
                        t.shared.update(cx, |s, cx| {
                            s.configure(job.clone());
                            cx.notify();
                        });
                    })),
            );
        }
        if done
            && !self.quick
            && (operation != TaskOperation::Selection || phase == Phase::Completed)
            && !job
                .request
                .settings
                .selection
                .as_ref()
                .is_some_and(|s| s.binding.temporary_source)
        {
            buttons = buttons.child(
                Button::new("reconfigure")
                    .ghost()
                    .label(if operation == TaskOperation::Extract {
                        "按原配置新建"
                    } else {
                        "调整后再做"
                    })
                    .on_click(cx.listener(move |t, _, _, cx| t.repeat_job(id, true, cx))),
            );
        }
        body = body.child(buttons);
        if !report.is_empty() && (!self.quick || phase != Phase::Completed) {
            let is_digest = operation == TaskOperation::Digest;
            let mut result = div()
                .flex()
                .flex_col()
                .gap_1()
                .text_sm()
                .border_t_1()
                .border_color(cx.theme().border)
                .pt_2()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child("结果")
                        .child(
                            Button::new("copy-summary")
                                .small()
                                .ghost()
                                .icon(IconName::Copy)
                                .label(if is_digest {
                                    "复制摘要"
                                } else {
                                    "复制结果"
                                })
                                .on_click(cx.listener(move |t, _, _, cx| {
                                    if let Some(j) =
                                        t.shared.read(cx).queue.jobs.iter().find(|j| j.id == id)
                                    {
                                        let lines = match &j.result {
                                            crate::runtime::JobDetail::Work(r) => {
                                                r.lines.join("\n")
                                            }
                                            other => other.report().join("\n"),
                                        };
                                        cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                                            lines,
                                        ));
                                    }
                                })),
                        ),
                );
            for line in report.iter().take(40) {
                result = result.child(div().child(line.clone()));
            }
            if report.len() > 40 {
                result = result.child("仅显示前 40 行，复制可查看完整结果");
            }
            body = body.child(result);
        }
        if queued
            && !self.quick
            && operation == TaskOperation::Extract
            && job.request.settings.plan.is_none()
        {
            body = body.child(
                Button::new("edit-extract")
                    .ghost()
                    .small()
                    .icon(if self.task_config_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .label(if queued {
                        "本次解压选项"
                    } else {
                        "解压选项"
                    })
                    .on_click(cx.listener(|t, _, _, cx| {
                        t.task_config_open = !t.task_config_open;
                        cx.notify();
                    })),
            );
            if self.task_config_open {
                body = body.child(self.quick_controls(Some(id), cx));
            }
        }
        if !self.quick {
            body = body.child(
                Button::new("show-report")
                    .small()
                    .ghost()
                    .icon(if self.diagnostics_open {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .label("输入、输出与技术诊断")
                    .on_click(cx.listener(|t, _, _, cx| {
                        t.diagnostics_open = !t.diagnostics_open;
                        cx.notify();
                    })),
            );
            if self.diagnostics_open {
                let job = self.shared.read(cx).queue.selected().unwrap();
                let mut diagnostics = div()
                    .text_sm()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!(
                        "输入 {} 项 · 输出 {} 项",
                        job.request.paths.len(),
                        job.outputs.len()
                    ));
                if !job.backend.is_empty() && job.backend != "自动 · 待定" {
                    diagnostics = diagnostics.child(job.backend_label());
                }
                for (i, path) in job
                    .request
                    .paths
                    .iter()
                    .chain(&job.outputs)
                    .take(120)
                    .cloned()
                    .enumerate()
                {
                    diagnostics = diagnostics.child(
                        div()
                            .id(("diagnostic-path", i))
                            .cursor_pointer()
                            .child(path.display().to_string())
                            .on_click(move |_, _, cx| cx.reveal_path(&path)),
                    );
                }
                if has_report {
                    diagnostics = diagnostics.child(
                        Button::new("copy-result")
                            .small()
                            .outline()
                            .label("复制结果 JSON")
                            .on_click(cx.listener(|t, _, _, cx| {
                                if let Some(Ok(text)) = t
                                    .shared
                                    .read(cx)
                                    .queue
                                    .selected()
                                    .and_then(|j| j.result.diagnostics())
                                {
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                                }
                            })),
                    );
                }
                for event in job.events.iter().rev().take(50) {
                    diagnostics = diagnostics.child(div().text_xs().child(event.clone()));
                }
                body = body.child(diagnostics);
            }
        }
        body.into_any_element()
    }
}
