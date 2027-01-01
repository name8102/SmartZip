use super::*;
use crate::ui::codec::{choose, row};
use gpui::component::checkbox::Checkbox;
use gpui::{AnyElement, Div};
use smartzip_config::Incremental;
use smartzip_engine::{layout::SingleRootNamePolicy as Naming, planning::PathConflict};

fn labels(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| s.to_string()).collect()
}

fn conflict(c: &PathConflict) -> &'static str {
    match c {
        PathConflict::Archive => "包内同名",
        PathConflict::Batch => "同批同名",
        PathConflict::Disk => "已有项目",
        PathConflict::Normalized => "名称规范化",
        PathConflict::Protected => "受保护的源文件",
        PathConflict::Unsafe => "路径不安全",
    }
}
fn action(row: &PlannedPath) -> &'static str {
    use PlanAction::*;
    match row.action {
        Write if row.nested_pending => "待分析",
        Write if !row.conflicts.is_empty() => "改名",
        Write => "写入",
        Directory => "目录",
        Reuse => "校验一致",
        SkipSize => "同大小跳过",
        Skip => "跳过",
        Overwrite => "替换",
        Ask => "待确认",
        Reject => "无法提取",
    }
}
fn options_button<T: 'static>(
    id: &'static str,
    labels_: &[&str],
    selected: usize,
    cx: &Context<T>,
    select: fn(&mut T, usize, &mut Window, &mut Context<T>),
) -> AnyElement {
    choose(
        id,
        labels_[selected].to_owned(),
        labels(labels_),
        Some(selected),
        cx,
        select,
    )
}
const CONFLICTS: [Conflict; 4] = [
    Conflict::Rename,
    Conflict::Skip,
    Conflict::Ask,
    Conflict::Overwrite,
];
const REUSE: [Incremental; 3] = [Incremental::Size, Incremental::Crc, Incremental::Off];
const NAMES: [Naming; 4] = [
    Naming::Auto,
    Naming::PreferArchiveName,
    Naming::PreferInnerName,
    Naming::PreserveBoth,
];

impl Planner {
    fn settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let p = self.options();
        let destination = match p.destination {
            DestinationIntent::Parent => 0,
            DestinationIntent::Exact => 1,
            DestinationIntent::Merge => 2,
            DestinationIntent::Beside => 3,
        };
        let layout = if p.flatten {
            4
        } else {
            match p.layout.unwrap_or_default() {
                Layout::Conservative => 0,
                Layout::Smart => 1,
                Layout::Raw => 2,
                Layout::FlatSingle => 3,
            }
        };
        let recursive = self.start.job.settings.recursive.unwrap_or_else(|| {
            self.start
                .job
                .resolved
                .as_ref()
                .is_some_and(|s| s.values.extraction.recursion.enabled)
        });
        let conflicts = CONFLICTS
            .iter()
            .position(|c| Some(*c) == p.conflict)
            .unwrap_or_default();
        let reuse = REUSE
            .iter()
            .position(|c| Some(*c) == p.incremental)
            .unwrap_or_default();
        let naming = NAMES
            .iter()
            .position(|n| Some(*n) == p.naming)
            .unwrap_or_default();
        let mut body = div()
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .when(!self.selective(), |d| {
                d.child(row("预设", self.extract_presets(cx), cx))
            })
            .child(row(
                "目标位置",
                options_button(
                    "destination",
                    &[
                        "在目标下新建",
                        "目标就是最终目录",
                        "原路径合入目标",
                        "各自源文件旁",
                    ],
                    destination,
                    cx,
                    |s, i, _, cx| {
                        s.edit().destination = match i {
                            1 => DestinationIntent::Exact,
                            2 => DestinationIntent::Merge,
                            3 => DestinationIntent::Beside,
                            _ => DestinationIntent::Parent,
                        };
                        s.refresh(false, cx);
                    },
                ),
                cx,
            ))
            .child(row(
                "目录结构",
                options_button(
                    "layout",
                    &[
                        "保守折叠",
                        "智能折叠",
                        "完整保留",
                        "单链平铺",
                        "只保留文件名",
                    ],
                    layout,
                    cx,
                    |s, i, _, cx| {
                        let p = s.edit();
                        p.flatten = i == 4;
                        p.layout = Some(match i {
                            1 => Layout::Smart,
                            2 => Layout::Raw,
                            3 => Layout::FlatSingle,
                            _ => Layout::Conservative,
                        });
                        s.start.job.settings.smart_layout = None;
                        s.refresh(false, cx);
                    },
                ),
                cx,
            ));
        if matches!(
            p.destination,
            DestinationIntent::Parent | DestinationIntent::Beside
        ) && !p.flatten
        {
            if self.start.job.paths.len() == 1 {
                body = body.child(row("目录名称", Input::new(&self.name), cx));
            }
            if p.name.is_none() {
                body = body.child(row(
                    "名称来源",
                    options_button(
                        "naming",
                        &["自动判断", "用包名", "用内层名称", "内外都保留"],
                        naming,
                        cx,
                        |s, i, _, cx| {
                            s.edit().naming = Some(NAMES[i]);
                            s.refresh(false, cx);
                        },
                    ),
                    cx,
                ));
            }
        }
        if let Some(base) = &self.start.relative {
            body = body.child(
                Checkbox::new("relative")
                    .checked(p.relative_to.is_some())
                    .label(format!("相对 {} 提取", base.display()))
                    .on_change(cx.listener(|s, v: &bool, _, cx| {
                        let path = s.start.relative.clone();
                        s.edit().relative_to = if *v { path } else { None };
                        s.refresh(false, cx);
                    })),
            );
        }
        body = body
            .child(row(
                "遇到同名",
                options_button(
                    "conflict",
                    &["自动改名", "跳过", "询问", "替换已有文件"],
                    conflicts,
                    cx,
                    |s, i, _, cx| {
                        s.edit().conflict = Some(CONFLICTS[i]);
                        s.refresh(false, cx);
                    },
                ),
                cx,
            ))
            .child(row(
                "复用已有",
                options_button(
                    "reuse",
                    &["同路径和大小", "校验 CRC", "不复用"],
                    reuse,
                    cx,
                    |s, i, _, cx| {
                        s.edit().incremental = Some(REUSE[i]);
                        s.refresh(false, cx);
                    },
                ),
                cx,
            ))
            .child(div().h(px(1.)).my_1().bg(cx.theme().border))
            .child(row("仅包含", Input::new(&self.include), cx))
            .child(row("排除", Input::new(&self.exclude), cx));
        if !self.selective() {
            let filtered = !p.include.is_empty() || !p.exclude.is_empty();
            body = body.child(
                Checkbox::new("recursive")
                    .label(if filtered {
                        "继续展开筛选出的归档"
                    } else {
                        "递归解压内层归档"
                    })
                    .checked(recursive)
                    .on_change(cx.listener(|s, v: &bool, _, cx| {
                        s.start.job.settings.recursive = Some(*v);
                        s.refresh(false, cx);
                    })),
            );
        }
        body = body.child(
            div().child(
                Button::new("advanced-options")
                    .ghost()
                    .small()
                    .icon(if self.show_advanced {
                        IconName::ChevronDown
                    } else {
                        IconName::ChevronRight
                    })
                    .label(if self.start.job.paths.len() > 1 {
                        "批量路径与清理"
                    } else {
                        "清理选项"
                    })
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.show_advanced = !s.show_advanced;
                        cx.notify();
                    })),
            ),
        );
        if self.show_advanced {
            if self.start.job.paths.len() > 1 {
                body = body.child(row(
                    "相对根目录",
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(div().flex_1().min_w_0().child(Input::new(&self.batch_root)))
                        .child(
                            Button::new("batch-folder")
                                .ghost()
                                .icon(IconName::FolderOpen)
                                .on_click(cx.listener(|s, _, w, cx| s.folder(true, w, cx))),
                        ),
                    cx,
                ));
            }
            body = body
                .child(
                    Checkbox::new("skip-system")
                        .label("排除系统元数据")
                        .checked(p.clean_system)
                        .on_change(cx.listener(|s, v: &bool, _, cx| {
                            s.edit().clean_system = *v;
                            s.refresh(false, cx);
                        })),
                )
                .child(
                    Checkbox::new("skip-empty")
                        .label("忽略空目录")
                        .checked(p.clean_empty)
                        .on_change(cx.listener(|s, v: &bool, _, cx| {
                            s.edit().clean_empty = *v;
                            s.refresh(false, cx);
                        })),
                )
                .child(row("清理规则", Input::new(&self.cleanup), cx))
                .child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("只筛掉包内项目，不清理目标目录里的现有文件。"),
                );
        }
        if !self.selective() {
            let action = self
                .start
                .job
                .settings
                .source_action(self.start.job.resolved.as_ref().map(|r| &r.values));
            if self.show_advanced || action != smartzip_config::Cleanup::Keep {
                let label = if action == smartzip_config::Cleanup::Delete {
                    "成功后永久删除原包"
                } else {
                    "成功后将原包移入回收站"
                };
                body = body.child(
                    Checkbox::new("clean-original")
                        .checked(action != smartzip_config::Cleanup::Keep)
                        .label(label)
                        .on_change(cx.listener(|s, v: &bool, _, cx| {
                            s.start.job.settings.delete_source = Some(*v);
                            s.refresh(false, cx);
                        })),
                );
            }
        }
        div()
            .id("plan-options")
            .h_full()
            .overflow_y_scroll()
            .p_3()
            .child(body)
            .into_any_element()
    }

    fn item(&self, index: usize, cx: &mut Context<Self>) -> AnyElement {
        let key @ (group, i) = self.rows[index];
        let Some(row) = self.row(key) else {
            return div().into_any_element();
        };
        let name = if self.start.job.paths.len() > 1 {
            let archive = &self.preview.as_ref().unwrap().plans()[group].archive;
            format!(
                "{} / {}",
                archive.file_name().unwrap_or_default().to_string_lossy(),
                row.source.display()
            )
        } else {
            row.source.display().to_string()
        };
        let target = row
            .target
            .as_ref()
            .map(|path| {
                let base = self
                    .start
                    .job
                    .settings
                    .output
                    .as_deref()
                    .unwrap_or(Path::new(""));
                path.strip_prefix(base)
                    .unwrap_or(path)
                    .display()
                    .to_string()
            })
            .unwrap_or_else(|| match row.reason.as_deref() {
                Some("omitted") => "未选择".into(),
                Some("filtered") => "已过滤".into(),
                _ => "—".into(),
            });
        let state = action(row);
        let description = row
            .conflicts
            .iter()
            .map(conflict)
            .collect::<Vec<_>>()
            .join("、");
        let alert = matches!(
            row.action,
            PlanAction::Ask | PlanAction::Overwrite | PlanAction::Reject
        );
        let color = if alert {
            cx.theme().danger
        } else if !description.is_empty() {
            cx.theme().primary
        } else {
            cx.theme().muted_foreground
        };
        let togglable = self.selective()
            && row.action != PlanAction::Reject
            && row.reason.as_deref() != Some("filtered");
        let selected = self.selected == Some(key);
        div()
            .id(("path-row", index))
            .h(px(32.))
            .w_full()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .text_sm()
            .when(selected, |e| e.bg(cx.theme().accent))
            .when(!selected, |e| e.hover(|e| e.bg(cx.theme().secondary)))
            .when(self.selective(), |e| {
                e.child(div().w(px(19.)).flex_shrink_0().when(togglable, |e| {
                    e.child(
                        Checkbox::new(("planned", index))
                            .checked(!self.options().omit_indices.contains(&row.index))
                            .disabled(self.phase != Phase::Idle)
                            .on_change(cx.listener(move |s, _, _, cx| s.toggle(group, i, cx))),
                    )
                }))
            })
            .child(div().flex_1().min_w_0().text_ellipsis().child(name))
            .child(div().flex_1().min_w_0().text_ellipsis().child(target))
            .child(
                div()
                    .w(px(112.))
                    .flex_shrink_0()
                    .text_right()
                    .text_ellipsis()
                    .text_color(color)
                    .child(if description.is_empty() {
                        state.into()
                    } else {
                        format!("{description} · {state}")
                    }),
            )
            .on_click(cx.listener(move |s, e: &gpui::ClickEvent, w, cx| {
                s.selected = Some(key);
                w.focus(&s.focus, cx);
                if e.click_count() == 2 {
                    s.begin_rename(key, w, cx);
                }
                cx.notify();
            }))
            .into_any_element()
    }

    fn list(&self, cx: &mut Context<Self>) -> Div {
        let mut body = div().flex_1().min_w_0().h_full().flex().flex_col().child(
            div()
                .flex()
                .gap_2()
                .flex_shrink_0()
                .h(px(32.))
                .items_center()
                .px_2()
                .border_b_1()
                .border_color(cx.theme().border)
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .when(self.selective(), |e| e.child(div().w(px(19.))))
                .child(div().flex_1().child("归档路径"))
                .child(div().flex_1().child("输出路径"))
                .child(div().w(px(112.)).text_right().child("处理方式")),
        );
        if self.rows.is_empty() {
            body = body.child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .p_3()
                    .gap_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(if self.phase != Phase::Idle {
                        "正在读取目录…"
                    } else if !self.error.is_empty() {
                        "无法生成预览"
                    } else if self.only_conflicts {
                        "没有路径冲突"
                    } else {
                        "没有匹配的项目"
                    }),
            );
        } else {
            body = body.child(
                gpui::uniform_list(
                    "planned-paths",
                    self.rows.len(),
                    cx.processor(|s, range: std::ops::Range<usize>, _, cx| {
                        range.map(|i| s.item(i, cx)).collect()
                    }),
                )
                .flex_1()
                .min_h_0(),
            );
        }
        if self.renaming.is_some() {
            body = body.child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .gap_1()
                    .p_2()
                    .text_sm()
                    .child("输出路径")
                    .child(div().flex_1().min_w_0().child(Input::new(&self.rename)))
                    .child(
                        Button::new("apply-rename")
                            .outline()
                            .label("应用")
                            .on_click(cx.listener(|s, _, w, cx| s.apply_rename(w, cx))),
                    )
                    .child(Button::new("cancel-rename").ghost().label("取消").on_click(
                        cx.listener(|s, _, w, cx| {
                            s.renaming = None;
                            w.focus(&s.focus, cx);
                            cx.notify();
                        }),
                    )),
            );
        } else if let Some(key) = self.selected {
            if let Some(path) = self.row(key) {
                let mut info = path.source.display().to_string();
                if let Some(dest) = &path.target {
                    info.push_str(&format!("   →   {}", dest.display()));
                }
                if let Some(reason) = &path.reason {
                    if !matches!(reason.as_str(), "omitted" | "filtered") {
                        info.push_str(&format!("   ·   {reason}"));
                    }
                }
                let area = div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .p_2()
                    .text_sm()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .id("selected-path")
                            .flex_1()
                            .min_w_0()
                            .max_h(px(90.))
                            .overflow_y_scroll()
                            .child(info),
                    )
                    .when(self.selective(), |e| {
                        e.child(
                            Button::new("rename-path")
                                .ghost()
                                .icon(IconName::Pencil)
                                .label("改名")
                                .on_click(
                                    cx.listener(move |s, _, w, cx| s.begin_rename(key, w, cx)),
                                ),
                        )
                    });
                body = body.child(area);
            }
        }
        body
    }

    fn summary(&self) -> String {
        let c = &self.counts;
        if self.phase == Phase::Expanding {
            return "正在临时解压并校验内层归档…".into();
        }
        if let Some(archives) = self.preview.as_ref().and_then(|p| p.staged_archives()) {
            return format!(
                "已验证 {} 个归档 · 保存 {} 项 · 保留原包",
                archives, c.write
            );
        }
        if self.phase != Phase::Idle {
            return "正在检查路径…".into();
        }
        if c.ask > 0 && self.selective() {
            return format!("{} 个同名项目待处理，请改名或调整同名策略", c.ask);
        }
        let mut labels = vec![format!("写入 {} 项", c.write)];
        for (n, label) in [
            (c.overwrite, "替换"),
            (c.reuse, "复用"),
            (c.skip, "跳过"),
            (c.ask, "待确认"),
            (c.reject, "无法提取"),
        ] {
            if n > 0 {
                labels.push(format!("{label} {n}"));
            }
        }
        if c.pending {
            labels.push("内层待分析".into());
        }
        labels.join("  ·  ")
    }
}

impl Render for Planner {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.phase == Phase::Publishing {
            return div().p_3().child("正在复核并保存预览结果…");
        }
        let staged = self
            .preview
            .as_ref()
            .is_some_and(|p| p.staged_archives().is_some());
        let compact = window.viewport_size().width < px(830.);
        let top = div()
            .px_3()
            .pb_2()
            .flex()
            .items_center()
            .flex_shrink_0()
            .gap_1()
            .child(
                Button::new("back-plan")
                    .ghost()
                    .icon(IconName::ArrowLeft)
                    .tooltip("返回 · Esc")
                    .on_click(cx.listener(|s, _, _, cx| s.back(cx))),
            )
            .when(
                self.options().destination == DestinationIntent::Beside,
                |d| d.child(div().flex_1().child("按各自源文件所在目录放置")),
            )
            .when(
                self.options().destination != DestinationIntent::Beside,
                |d| {
                    d.child(div().flex_1().min_w_0().child(Input::new(&self.target)))
                        .child(
                            Button::new("choose-output")
                                .outline()
                                .icon(IconName::FolderOpen)
                                .label("选择…")
                                .on_click(cx.listener(|s, _, w, cx| s.folder(false, w, cx))),
                        )
                },
            )
            .child(
                Button::new("plan-options-toggle")
                    .ghost()
                    .icon(IconName::PanelRight)
                    .label(if self.show_options && compact {
                        "看路径"
                    } else {
                        "选项"
                    })
                    .on_click(cx.listener(|s, _, _, cx| {
                        s.show_options = !s.show_options;
                        cx.notify();
                    })),
            );
        let filters = div()
            .flex()
            .items_center()
            .px_3()
            .py_1()
            .gap_3()
            .text_sm()
            .child(
                Checkbox::new("conflicts-only")
                    .checked(self.only_conflicts)
                    .label(format!("只看冲突 ({})", self.counts.conflicts))
                    .on_change(cx.listener(|s, v: &bool, _, cx| {
                        s.only_conflicts = *v;
                        s.rebuild();
                        cx.notify();
                    })),
            )
            .child(
                Checkbox::new("filtered")
                    .checked(self.show_skips)
                    .label("显示过滤项")
                    .on_change(cx.listener(|s, v: &bool, _, cx| {
                        s.show_skips = *v;
                        s.rebuild();
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("plan-secret")
                    .ghost()
                    .small()
                    .icon(IconName::Lock)
                    .label(if self.start.job.settings.passwords.is_empty() {
                        "密码"
                    } else {
                        "本次密码已设"
                    })
                    .on_click(cx.listener(|s, _, w, cx| {
                        s.show_secret = !s.show_secret;
                        if s.show_secret {
                            s.secret.update(cx, |v, cx| v.focus(w, cx));
                        } else {
                            s.secret.update(cx, |v, cx| v.set_value("", w, cx));
                        }
                        cx.notify();
                    })),
            )
            .when(
                !self.selective() && self.start.pending.is_none()
                    && self.start.job.paths.len() == 1 && !staged,
                |d| {
                    let expanding = self.phase == Phase::Expanding;
                    d.child(
                        Button::new("exact-plan")
                            .outline()
                            .small()
                            .label(if expanding { "取消展开" } else { "精确递归预览" })
                            .tooltip("临时解压并校验，最多 2 GiB、5 万项、256 个内层候选；仅支持新根目录，不读取密码库")
                            .disabled((self.phase != Phase::Idle && !expanding) || self.show_secret)
                            .on_click(cx.listener(|s, _, _, cx| {
                                s.check(false, s.phase != Phase::Expanding, cx)
                            })),
                    )
                },
            )
            .child(
                Button::new("refresh-plan")
                    .ghost()
                    .small()
                    .label(if staged { "放弃暂存" } else { "重新检查" })
                    .disabled(self.phase != Phase::Idle)
                    .on_click(cx.listener(|s, _, _, cx| s.refresh(false, cx))),
            );
        let body = div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .border_t_1()
            .border_color(cx.theme().border)
            .when(!compact || !self.show_options, |e| e.child(self.list(cx)))
            .when(self.show_options, |e| {
                e.child(
                    div()
                        .when(!compact, |e| {
                            e.w(px(298.)).border_l_1().border_color(cx.theme().border)
                        })
                        .when(compact, |e| e.flex_1())
                        .h_full()
                        .child(self.settings(cx)),
                )
            });
        let footer = div()
            .flex()
            .gap_2()
            .p_3()
            .items_center()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(if self.error.is_empty() {
                        cx.theme().muted_foreground
                    } else {
                        cx.theme().danger
                    })
                    .max_h(px(100.))
                    .id("plan-status")
                    .overflow_y_scroll()
                    .child(if self.error.is_empty() {
                        self.summary()
                    } else {
                        self.error.clone()
                    }),
            )
            .child(
                Button::new("cancel-plan")
                    .ghost()
                    .label("返回")
                    .on_click(cx.listener(|s, _, _, cx| s.back(cx))),
            )
            .child(
                Button::new("start-plan")
                    .primary()
                    .label(if staged {
                        "保存预览结果"
                    } else if self.counts.overwrite > 0 {
                        "确认替换并解压"
                    } else if self.selective() {
                        "提取"
                    } else {
                        "开始解压"
                    })
                    .disabled(!self.can_start())
                    .on_click(cx.listener(|s, _, _, cx| s.run(cx))),
            );
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|s, e: &gpui::KeyDownEvent, w, cx| {
                match e.keystroke.key.as_str() {
                    "escape" => {
                        if s.renaming.take().is_some() {
                            w.focus(&s.focus, cx);
                        } else if s.show_secret {
                            s.secret.update(cx, |i, cx| i.set_value("", w, cx));
                            s.show_secret = false;
                            w.focus(&s.focus, cx);
                        } else {
                            s.back(cx);
                        }
                    }
                    "f2" if s.renaming.is_none() => {
                        if let Some(id) = s.selected {
                            s.begin_rename(id, w, cx);
                        }
                    }
                    _ => return,
                }
                cx.stop_propagation();
                cx.notify();
            }))
            .child(top)
            .child(filters)
            .when(self.show_secret, |e| {
                e.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_3()
                        .pb_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .child(Input::new(&self.secret).mask_toggle()),
                        )
                        .child(
                            Button::new("use-once")
                                .outline()
                                .label("仅本次使用")
                                .on_click(cx.listener(|s, _, w, cx| s.use_secret(w, cx))),
                        ),
                )
            })
            .child(body)
            .child(footer)
    }
}
