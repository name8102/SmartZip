use super::*;
enum TaskRow {
    Batch(usize, u64),
    File(usize, usize, usize),
}
impl View {
    pub(super) fn drop_area(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .min_w_0()
            .flex_1()
            .justify_center()
            .items_center()
            .gap_3()
            .p_4()
            .when(!self.quick, |e| e.child(crate::glyphs::app(56.)))
            .child(
                div()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child("拖入归档即可解压"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        Button::new("drop-extract")
                            .primary()
                            .icon(IconName::PackageOpen)
                            .label("解压…")
                            .on_click(
                                cx.listener(|t, _, _, cx| t.pick(TaskOperation::Extract, cx)),
                            ),
                    )
                    .when(!self.quick, |d| d.child(self.extract_presets(cx)))
                    .child(
                        Button::new("drop-plan")
                            .ghost()
                            .icon(IconName::List)
                            .label("预览解压…")
                            .on_click(cx.listener(|t, _, _, cx| t.pick_plan(cx))),
                    )
                    .child(
                        Button::new("drop-open")
                            .outline()
                            .icon(IconName::FolderOpen)
                            .label("浏览…")
                            .on_click(cx.listener(|t, _, _, cx| {
                                t.page(Page::Preview, cx);
                                t.pick(TaskOperation::List, cx);
                            })),
                    )
                    .child(
                        Button::new("drop-compress")
                            .outline()
                            .icon(IconName::Archive)
                            .label("新建归档")
                            .on_click(cx.listener(|t, _, _, cx| t.page(Page::Create, cx))),
                    ),
            )
    }
    pub(super) fn actions(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.shared.read(cx);
        let paused = state.queue.paused;
        let view = cx.entity();
        let has_finished = state
            .queue
            .jobs
            .iter()
            .any(|job| !job.phase.active() && job.phase != Phase::Queued);
        div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(
                Button::new("extract")
                    .primary()
                    .icon(IconName::Plus)
                    .label("解压…")
                    .on_click(cx.listener(|this, _, _, cx| this.pick(TaskOperation::Extract, cx))),
            )
            .child(self.extract_presets(cx))
            .child(
                Button::new("pick-plan")
                    .ghost()
                    .label("预览解压…")
                    .on_click(cx.listener(|t, _, _, cx| t.pick_plan(cx))),
            )
            .child(
                Button::new("new-archive")
                    .ghost()
                    .icon(IconName::Archive)
                    .label("新建归档")
                    .on_click(cx.listener(|t, _, _, cx| t.page(Page::Create, cx))),
            )
            .child(
                Button::new("queue-options")
                    .ghost()
                    .icon(IconName::SlidersHorizontal)
                    .label("解压选项")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.shared.update(cx, |state, cx| {
                            state.preferences.queue_settings_open =
                                !state.preferences.queue_settings_open;
                            state.persist_preferences();
                            cx.notify();
                        });
                    })),
            )
            .when(
                paused || state.queue.jobs.iter().any(|j| j.phase == Phase::Queued),
                |e| {
                    e.child(
                        Button::new("pause")
                            .ghost()
                            .label(if paused {
                                "开始等待任务"
                            } else {
                                "暂停自动启动"
                            })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.shared.update(cx, |state, cx| {
                                    if state.queue.paused {
                                        state.queue.start_all();
                                    } else {
                                        state.queue.paused = true;
                                    }
                                    cx.notify();
                                })
                            })),
                    )
                },
            )
            .child(
                Button::new("queue-menu")
                    .ghost()
                    .icon(IconName::Ellipsis)
                    .tooltip("更多操作")
                    .dropdown_menu(move |menu, _, _| {
                        let prepare = view.clone();
                        let details = view.clone();
                        let clear = view.clone();
                        menu.item(
                            gpui::component::menu::PopupMenuItem::new("添加并配置…").on_click(
                                move |_, _, cx| {
                                    prepare.update(cx, |this, cx| {
                                        this.pick_with_hold(TaskOperation::Extract, true, cx);
                                    })
                                },
                            ),
                        )
                        .item(
                            gpui::component::menu::PopupMenuItem::new("显示 / 隐藏详情").on_click(
                                move |_, _, cx| {
                                    details.update(cx, |this, cx| {
                                        this.change_appearance(
                                            |p| p.detail_visible = !p.detail_visible,
                                            cx,
                                        );
                                    })
                                },
                            ),
                        )
                        .item(
                            gpui::component::menu::PopupMenuItem::new("移除已结束项")
                                .disabled(!has_finished)
                                .on_click(move |_, _, cx| {
                                    clear.update(cx, |this, cx| {
                                        this.shared.update(cx, |state, cx| {
                                            state.queue.remove_finished();
                                            cx.notify();
                                        });
                                        this.selected_file = None;
                                        this.task_selection.clear();
                                    })
                                }),
                        )
                    }),
            )
            .when(!self.task_selection.is_empty(), |el| {
                el.child(
                    control("cancel-selected")
                        .label(format!("取消所选 {} 项", self.task_selection.len()))
                        .on_click(cx.listener(|this, _, _, cx| {
                            let selected: Vec<_> = this.task_selection.drain().collect();
                            this.shared.update(cx, |state, cx| {
                                for (id, root) in selected {
                                    state.queue.cancel_root(id, &root);
                                }
                                cx.notify();
                            });
                        })),
                )
                .child(
                    control("retry-selected")
                        .label("重试所选")
                        .on_click(cx.listener(|this, _, _, cx| {
                            let selected: Vec<_> = this.task_selection.drain().collect();
                            this.shared.update(cx, |state, cx| {
                                let count = selected
                                    .into_iter()
                                    .filter(|(id, root)| {
                                        state.queue.retry_root(*id, root).is_some()
                                    })
                                    .count();
                                state.message = format!("已添加 {count} 个重试任务");
                                cx.notify();
                            });
                        })),
                )
            })
    }

    pub(super) fn task_overview(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut counts = [0usize; 5];
        for job in &self.shared.read(cx).queue.jobs {
            if job.files.is_empty() {
                counts[0] += 1;
                counts[job_category(job.phase)] += 1;
            } else {
                for file in job.files.iter().filter(|file| file.parent_id.is_none()) {
                    counts[0] += 1;
                    counts[file_category(file)] += 1;
                }
            }
        }
        TabBar::new("task-filter")
            .underline()
            .small()
            .selected_index(self.task_filter)
            .children(
                ["全部", "进行中", "待处理", "已完成", "失败 / 取消"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, label)| Tab::new().label(format!("{label}  {}", counts[index]))),
            )
            .on_click(cx.listener(|this, index: &usize, _, cx| {
                this.task_filter = *index;
                cx.notify();
            }))
    }

    pub(super) fn tasks_page(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        use gpui::component::resizable::v_resizable;
        let state = self.shared.read(cx);
        let empty = state.queue.jobs.is_empty();
        let detail_width = state.preferences.detail_width;
        let queue_settings_open = state.preferences.queue_settings_open;
        let resize_workspace = self.shared.clone();
        let show_detail = state.preferences.detail_visible && state.queue.selected().is_some();
        let inspector = (queue_settings_open || show_detail) && self.selected_prompt(cx).is_none();
        let list = div()
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .min_w_0()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.shared.update(cx, |state, cx| {
                    state.enqueue(paths.paths().to_vec(), TaskOperation::Extract);
                    cx.notify();
                })
            }))
            .when(!empty, |el| {
                el.child(
                    div()
                        .px_3()
                        .py_1()
                        .flex_shrink_0()
                        .child(self.task_overview(cx)),
                )
                .child(
                    div()
                        .px_3()
                        .pb_2()
                        .flex_shrink_0()
                        .child(Input::new(&self.search).small().cleanable(true)),
                )
                .child(self.tasks(cx))
            })
            .when(empty, |el| el.child(self.drop_area(cx)));
        let panes = if inspector {
            let details = div()
                .id("task-inspector")
                .size_full()
                .min_w_0()
                .overflow_y_scroll()
                .p_4()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .mb_4()
                        .child(
                            div()
                                .text_base()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(if queue_settings_open {
                                    "解压选项"
                                } else {
                                    "详情"
                                }),
                        )
                        .child(
                            control("close-inspector")
                                .icon(IconName::X)
                                .tooltip("关闭侧栏")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.shared.update(cx, |state, cx| {
                                        if state.preferences.queue_settings_open {
                                            state.preferences.queue_settings_open = false;
                                        } else {
                                            state.preferences.detail_visible = false;
                                        }
                                        state.persist_preferences();
                                        cx.notify();
                                    });
                                })),
                        ),
                )
                .child(if queue_settings_open {
                    self.quick_controls(None, cx).into_any_element()
                } else {
                    self.detail(cx).into_any_element()
                });
            if window.viewport_size().width >= px(1000.) {
                h_resizable("task-panes")
                    .on_resize(move |panes, _, cx| {
                        if let Some(width) = panes.read(cx).sizes().last().copied() {
                            resize_workspace.update(cx, |state, _| {
                                state.preferences.detail_width = width.as_f32();
                                state.persist_preferences();
                            });
                        }
                    })
                    .child(
                        resizable_panel()
                            .size_range(px(300.)..px(5000.))
                            .child(list),
                    )
                    .child(
                        resizable_panel()
                            .size(px(detail_width))
                            .size_range(px(280.)..px(520.))
                            .fixed()
                            .child(details),
                    )
                    .into_any_element()
            } else {
                v_resizable("task-panes-narrow")
                    .child(
                        resizable_panel()
                            .size_range(px(180.)..px(5000.))
                            .child(list),
                    )
                    .child(
                        resizable_panel()
                            .size(px(280.))
                            .size_range(px(160.)..px(5000.))
                            .child(details),
                    )
                    .into_any_element()
            }
        } else {
            list.into_any_element()
        };
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when(!empty || queue_settings_open, |el| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .flex_shrink_0()
                        .child(self.actions(cx)),
                )
            })
            .child(self.prompt(cx))
            .child(div().flex_1().min_h_0().child(panes))
    }

    pub(super) fn quick_page(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui::component::menu::PopupMenuItem;
        let state = self.shared.read(cx);
        let empty = state.queue.jobs.is_empty();
        let other = state.queue.jobs.len() > 1;
        let prompt = self.selected_prompt(cx).is_some();
        let jobs = state
            .queue
            .jobs
            .iter()
            .map(|j| (j.id, format!("{} · {}", j.title(), j.phase.label())))
            .collect::<Vec<_>>();
        let selected = state.queue.selected;
        let weak = cx.entity().downgrade();
        let menu = Button::new("quick-jobs")
            .ghost()
            .small()
            .label(format!("{} 项任务", jobs.len()))
            .icon(IconName::ChevronDown)
            .dropdown_menu(move |mut menu, _, _| {
                for (id, s) in &jobs {
                    let weak = weak.clone();
                    let id = *id;
                    menu = menu.item(
                        PopupMenuItem::new(s.clone())
                            .checked(Some(id) == selected)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |t, cx| {
                                    t.shared.update(cx, |s, cx| {
                                        s.queue.selected = Some(id);
                                        cx.notify();
                                    })
                                });
                            }),
                    );
                }
                menu
            });
        div()
            .id("quick-actions")
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .on_drop(cx.listener(|t, paths: &ExternalPaths, _, cx| {
                t.shared.update(cx, |s, cx| {
                    s.enqueue(paths.paths().to_vec(), TaskOperation::Extract);
                    cx.notify();
                })
            }))
            .child(
                div()
                    .id("quick-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .when(empty, |e| e.child(self.drop_area(cx)))
                    .when(!empty && !prompt, |e| e.child(self.detail(cx)))
                    .when(prompt, |e| e.child(self.prompt(cx)))
                    .when(empty && !prompt, |e| {
                        e.child(div().mt_3().child(self.quick_controls(None, cx)))
                    }),
            )
            .when(!empty, |e| {
                e.child(
                    div()
                        .h(px(39.))
                        .px_3()
                        .flex_shrink_0()
                        .border_t_1()
                        .border_color(cx.theme().border)
                        .flex()
                        .items_center()
                        .gap_2()
                        .when(other, |e| e.child(menu))
                        .child(div().flex_1())
                        .child(
                            Button::new("quick-add")
                                .small()
                                .ghost()
                                .icon(IconName::Plus)
                                .label("继续解压…")
                                .on_click(
                                    cx.listener(|t, _, _, cx| t.pick(TaskOperation::Extract, cx)),
                                ),
                        )
                        .child(
                            Button::new("quick-open")
                                .ghost()
                                .small()
                                .label("新建归档")
                                .on_click(cx.listener(|t, _, _, cx| t.page(Page::Create, cx))),
                        ),
                )
            })
    }
    pub(super) fn tasks(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let state = self.shared.read(cx);
        let query = self.search.read(cx).value().to_lowercase();
        let mut rows = Vec::new();
        let height = state.preferences.density.row_height() + 14.;
        for (index, job) in state.queue.jobs.iter().enumerate() {
            let task_match = query.is_empty()
                || job.request.operation.label().contains(&query)
                || job.title().to_lowercase().contains(&query)
                || job
                    .request
                    .paths
                    .iter()
                    .chain(&job.outputs)
                    .any(|p| p.to_string_lossy().to_lowercase().contains(&query));
            let mut descendants: std::collections::HashMap<_, Vec<usize>> = Default::default();
            for (n, f) in job
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.parent_id.is_some())
            {
                descendants.entry(&f.root_id).or_default().push(n);
            }
            let mut roots = Vec::new();
            for (n, file) in job
                .files
                .iter()
                .enumerate()
                .filter(|(_, f)| f.parent_id.is_none())
            {
                let children = descendants.remove(&file.root_id).unwrap_or_default();
                let selected = self.task_filter == 0 || file_category(file) == self.task_filter;
                let match_entry = task_match
                    || file.path.to_string_lossy().to_lowercase().contains(&query)
                    || children.iter().any(|&i| {
                        job.files[i]
                            .path
                            .to_string_lossy()
                            .to_lowercase()
                            .contains(&query)
                    });
                if !selected || !match_entry {
                    continue;
                }
                roots.push(TaskRow::File(index, n, children.len()));
                if self.expanded_roots.contains(&file.node_id) || !query.is_empty() {
                    roots.extend(children.into_iter().map(|n| TaskRow::File(index, n, 0)));
                }
            }
            if roots.is_empty()
                && (!task_match
                    || self.task_filter != 0 && job_category(job.phase) != self.task_filter)
            {
                continue;
            }
            rows.push(TaskRow::Batch(index, job.id));
            let many = job.files.len() > 1;
            if many || job.phase.active() || self.expanded_batches.contains(&job.id) {
                rows.extend(roots);
            }
        }
        if rows.is_empty() {
            return empty_state("没有匹配项", "换个关键词或筛选条件。", cx).into_any_element();
        }
        gpui::uniform_list(
            "task-rows",
            rows.len(),
            cx.processor(move |t, range: std::ops::Range<usize>, window, cx| {
                range
                    .map(|row| {
                        let q = &t.shared.read(cx).queue;
                        let item = match rows[row] {
                            TaskRow::Batch(i, id) => {
                                if q.jobs.get(i).is_some_and(|j| j.id == id) {
                                    t.batch(i, cx)
                                } else {
                                    div().into_any_element()
                                }
                            }
                            TaskRow::File(i, n, count) => {
                                if let Some((j, f)) =
                                    q.jobs.get(i).and_then(|j| j.files.get(n).map(|f| (j, f)))
                                {
                                    let (id, phase, nested) =
                                        (j.id, j.phase, f.parent_id.is_some());
                                    t.file_task_row(
                                        id,
                                        f.clone(),
                                        count,
                                        phase,
                                        nested,
                                        window.viewport_size().width < px(760.),
                                        cx,
                                    )
                                    .into_any_element()
                                } else {
                                    div().into_any_element()
                                }
                            }
                        };
                        div().w_full().h(px(height)).overflow_hidden().child(item)
                    })
                    .collect()
            }),
        )
        .flex_1()
        .min_h_0()
        .w_full()
        .into_any_element()
    }
    fn batch(&self, index: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let q = &self.shared.read(cx).queue;
        let job = &q.jobs[index];
        let id = job.id;
        let label = job.title();
        let selected = q.selected == Some(id) && self.selected_file.is_none();
        let show_root = job.files.len() == 1 && !job.phase.active();
        let operation = job.request.operation;
        let icon = match operation {
            TaskOperation::Create => IconName::Archive,
            TaskOperation::Extract | TaskOperation::Selection => IconName::PackageOpen,
            TaskOperation::Detect => IconName::ScanSearch,
            TaskOperation::Recover => IconName::FolderOpen,
            _ => IconName::ShieldCheck,
        };
        let status = if job.parking {
            "暂停中"
        } else if job.phase == Phase::Queued && q.is_held(id) {
            "等待开始"
        } else {
            job.phase.label()
        };
        let subtitle = if job.phase.active() {
            job.stage.clone()
        } else if job.phase == Phase::Queued {
            if job.needs_secret() {
                "请重新输入归档密码".into()
            } else {
                format!("{} 个输入", job.request.paths.len())
            }
        } else if matches!(job.phase, Phase::Failed | Phase::Partial) {
            job.stage.clone()
        } else if let Some(path) = job.outputs.first() {
            path.display().to_string()
        } else {
            job.request
                .paths
                .first()
                .map_or_else(String::new, |p| p.display().to_string())
        };
        div()
            .id(("job", id))
            .size_full()
            .flex()
            .gap_2()
            .items_center()
            .px_3()
            .border_b_1()
            .border_color(cx.theme().border)
            .when(selected, |el| el.bg(cx.theme().sidebar_accent))
            .when(!selected, |el| el.hover(|s| s.bg(cx.theme().sidebar)))
            .when(show_root, |el| {
                el.child(
                    Button::new(("expand-job", id))
                        .small()
                        .ghost()
                        .icon(if self.expanded_batches.contains(&id) {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .on_click(cx.listener(move |t, _, _, cx| {
                            if !t.expanded_batches.remove(&id) {
                                t.expanded_batches.insert(id);
                            }
                            cx.notify();
                        })),
                )
            })
            .child(Icon::new(icon).size(px(19.)).text_color(if selected {
                cx.theme().primary
            } else {
                cx.theme().muted_foreground
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_ellipsis()
                                    .min_w_0()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .child(label),
                            )
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(operation.label()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_ellipsis()
                            .text_color(cx.theme().muted_foreground)
                            .child(subtitle),
                    ),
            )
            .when(job.phase == Phase::Running, |el| {
                el.child(
                    div().w(px(64.)).child(
                        Progress::new(("progress", id))
                            .small()
                            .value(job.progress.unwrap_or_default())
                            .loading(job.progress.is_none()),
                    ),
                )
            })
            .child(
                div()
                    .text_sm()
                    .flex_shrink_0()
                    .text_color(phase_color(job.phase, cx))
                    .child(status),
            )
            .when(job.phase == Phase::Queued, |el| {
                el.child(
                    Button::new(("launch", id))
                        .small()
                        .outline()
                        .icon(IconName::Play)
                        .tooltip("手动开始")
                        .disabled(job.needs_secret())
                        .on_click(cx.listener(move |t, _, _, cx| {
                            t.shared.update(cx, |s, cx| {
                                s.queue.start(id);
                                cx.notify();
                            })
                        })),
                )
            })
            .on_click(cx.listener(move |t, _, _, cx| {
                t.selected_file = None;
                t.shared.update(cx, |s, cx| {
                    s.queue.selected = Some(id);
                    s.preferences.detail_visible = true;
                    s.preferences.queue_settings_open = false;
                    cx.notify();
                })
            }))
            .into_any_element()
    }

    pub(super) fn file_task_row(
        &mut self,
        id: u64,
        file: smartzip_engine::task_manager::FileTaskSnapshot,
        children: usize,
        batch_phase: Phase,
        nested: bool,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let node = file.node_id.clone();
        let bulk_node = file.root_id.clone();
        let bulk_selected = self.task_selection.contains(&(id, bulk_node.clone()));
        let selected = self
            .selected_file
            .as_ref()
            .is_some_and(|(job, n)| *job == id && *n == node);
        let done = file.root_outcome.is_some() || !batch_phase.active();
        let cancelled = file.cancel_requested;
        let paused = file.pause_requested;
        let status = file_status(&file);
        let name = file
            .path
            .file_name()
            .unwrap_or(file.path.as_os_str())
            .to_string_lossy()
            .into_owned();
        let name = match &file.volumes {
            Some(v) if v.candidates.len() > 1 => {
                format!("{name} · {} 个候选分卷组", v.candidates.len())
            }
            Some(v) if v.members.len() > 1 => format!("{name} · {} 卷", v.members.len()),
            _ if nested && file.depth == 0 => format!("候选入口 · {name}"),
            _ => name,
        };
        let selected_node = node.clone();
        let toggle_node = node.clone();
        let pause_node = node.clone();
        let cancel_node = node.clone();
        let retry_node = node.clone();
        let priority_node = node.clone();
        let retry = matches!(
            file.root_outcome.as_deref(),
            Some("failed" | "partial" | "cancelled")
        );
        let expanded = self.expanded_roots.contains(&node);
        div()
            .id(SharedString::from(format!("file-{}", node)))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .py_1()
            .min_h(px(
                self.shared.read(cx).preferences.density.row_height() + 36.
            ))
            .border_t_1()
            .border_color(cx.theme().border)
            .when(nested, |row| {
                row.pl(px(40. + 12. * file.depth.min(4) as f32))
            })
            .when(selected, |row| row.bg(cx.theme().sidebar_accent))
            .hover(|row| row.bg(cx.theme().sidebar))
            .when(
                !nested && file.root_outcome.is_none() && !file.cancel_requested,
                |row| {
                    row.child(
                        control(SharedString::from(format!("prioritize-{node}")))
                            .label("优先")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.shared.update(cx, |state, cx| {
                                    state.queue.prioritize_root(id, &priority_node);
                                    cx.notify();
                                });
                            })),
                    )
                },
            )
            .when(!nested, |row| {
                row.child(
                    gpui::component::checkbox::Checkbox::new(SharedString::from(format!(
                        "bulk-{node}"
                    )))
                    .checked(bulk_selected)
                    .accessibility_label(format!("选择 {name}"))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if !this.task_selection.remove(&(id, bulk_node.clone())) {
                            this.task_selection.insert((id, bulk_node.clone()));
                        }
                        cx.notify();
                    })),
                )
            })
            .when(children != 0, |e| {
                e.child(
                    Button::new(SharedString::from(format!("expand-{node}")))
                        .small()
                        .ghost()
                        .label(if children == 0 {
                            "·".into()
                        } else if expanded {
                            format!("▾ {children}")
                        } else {
                            format!("▸ {children}")
                        })
                        .disabled(children == 0)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if !this.expanded_roots.remove(&toggle_node) {
                                this.expanded_roots.insert(toggle_node.clone());
                            }
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .when(compact, |el| {
                        el.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().muted_foreground)
                                .child(status.clone()),
                        )
                    })
                    .child(
                        control(SharedString::from(format!("select-{node}")))
                            .justify_start()
                            .px_0()
                            .w_full()
                            .min_w_0()
                            .accessibility_label(name.clone())
                            .child(div().w_full().min_w_0().text_ellipsis().child(name))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.selected_file = Some((id, selected_node.clone()));
                                this.shared.update(cx, |state, cx| {
                                    state.queue.selected = Some(id);
                                    cx.notify();
                                });
                            })),
                    )
                    .child(
                        div()
                            .text_sm()
                            .text_ellipsis()
                            .text_color(cx.theme().muted_foreground)
                            .child(stage_label(
                                &file
                                    .root_activity
                                    .as_ref()
                                    .map(|(_, stage)| stage.clone())
                                    .unwrap_or_else(|| file.stage.clone()),
                            )),
                    ),
            )
            .when(!compact, |row| {
                row.child(div().w(px(104.)).text_sm().child(status.clone()))
            })
            .when(file.state == "running" && file.progress.is_some(), |row| {
                row.child(
                    div()
                        .w(px(45.))
                        .text_sm()
                        .child(format!("{:.0}%", file.progress.unwrap_or_default())),
                )
            })
            .when(!nested, |row| {
                row.child(
                    div()
                        .flex()
                        .gap_1()
                        .when(!done, |actions| {
                            actions
                                .child(
                                    control(SharedString::from(format!("pause-{node}")))
                                        .label(if paused { "继续" } else { "暂停" })
                                        .disabled(cancelled)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.shared.update(cx, |state, cx| {
                                                state.queue.pause_root(id, &pause_node, !paused);
                                                cx.notify();
                                            });
                                        })),
                                )
                                .child(
                                    control(SharedString::from(format!("cancel-{node}")))
                                        .label("取消")
                                        .disabled(cancelled)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.shared.update(cx, |state, cx| {
                                                state.queue.cancel_root(id, &cancel_node);
                                                cx.notify();
                                            });
                                        })),
                                )
                        })
                        .when(retry, |actions| {
                            actions.child(
                                control(SharedString::from(format!("retry-{node}")))
                                    .label(if batch_phase.active() {
                                        "批次结束后重试"
                                    } else {
                                        "重试"
                                    })
                                    .disabled(batch_phase.active())
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.shared.update(cx, |state, cx| {
                                            state.queue.retry_root(id, &retry_node);
                                            cx.notify();
                                        });
                                    })),
                            )
                        }),
                )
            })
    }
}
