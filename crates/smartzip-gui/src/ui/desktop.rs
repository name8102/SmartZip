use super::*;
use crate::preferences::{ColorMode, Density};
use gpui::{KeyBinding, Menu, MenuItem};

gpui::actions!(
    smartzip,
    [
        OpenArchive,
        NewArchive,
        VerifyArchive,
        SubmitForm,
        AddExtract,
        ShowSettings,
        ShowAppearance,
        ShowHelp,
        ShowTasks,
        ShowHistory,
        ShowPasswords,
        Search,
        ToggleDetails,
        ToggleMode,
        Quit
    ]
);

pub(super) fn install_actions(cx: &mut App) {
    let context = std::rc::Rc::new(gpui::KeyBindingContextPredicate::parse("SmartZip").unwrap());
    let bind = |keys: &str, action: Box<dyn gpui::Action>| {
        KeyBinding::load(keys, action, Some(context.clone()), false, None, cx)
            .expect("valid SmartZip shortcut")
    };
    cx.bind_keys([
        bind("secondary-n", Box::new(NewArchive)),
        bind("secondary-t", Box::new(VerifyArchive)),
        bind("secondary-enter", Box::new(SubmitForm)),
        bind("secondary-o", Box::new(OpenArchive)),
        bind("secondary-shift-o", Box::new(AddExtract)),
        bind("secondary-,", Box::new(ShowSettings)),
        bind("secondary-f", Box::new(Search)),
        bind("secondary-1", Box::new(ShowTasks)),
        bind("secondary-2", Box::new(ShowHistory)),
        bind("secondary-3", Box::new(ShowPasswords)),
        bind("secondary-shift-d", Box::new(ToggleDetails)),
        bind("secondary-q", Box::new(Quit)),
        bind("secondary-shift-m", Box::new(ToggleMode)),
        bind("f1", Box::new(ShowHelp)),
    ]);
    cx.set_menus([
        Menu::new("SmartZip").items([
            MenuItem::action("偏好设置…", ShowSettings),
            MenuItem::action("外观与主题", ShowAppearance),
            MenuItem::separator(),
            MenuItem::action("退出 SmartZip", Quit),
        ]),
        Menu::new("文件").items([
            MenuItem::action("新建归档", NewArchive),
            MenuItem::action("打开归档…", OpenArchive),
            MenuItem::action("校验与恢复", VerifyArchive),
            MenuItem::action("添加解压…", AddExtract),
        ]),
        Menu::new("视图").items([
            MenuItem::action("任务中心", ShowTasks),
            MenuItem::action("历史记录", ShowHistory),
            MenuItem::action("密码库", ShowPasswords),
            MenuItem::action("搜索", Search),
            MenuItem::action("显示 / 隐藏详情", ToggleDetails),
            MenuItem::action("切换快速 / 完整模式", ToggleMode),
        ]),
        Menu::new("帮助").items([MenuItem::action("关于与快捷键", ShowHelp)]),
    ]);
}

pub(super) fn request_exit(shared: Entity<Workspace>, window: &mut Window, cx: &mut App) {
    let state = shared.read(cx);
    if state.quitting || state.exit_prompt_open {
        return;
    }
    let dirty = !state.dirty_archives.is_empty()
        || state
            .settings_form
            .as_ref()
            .is_some_and(|form| !form.read(cx).patches(cx).is_empty());
    let save_failed = state.queue_store.error.is_some();
    let work =
        !state.archive_work.is_empty() || state.queue.has_work() || state.previews.has_work();
    if !dirty && !work && !save_failed {
        shared.update(cx, |s, cx| {
            s.quitting = true;
            cx.notify();
        });
        return;
    }
    let can_save_queue = !save_failed
        && !dirty
        && !state.previews.has_active()
        && state.archive_work.is_empty()
        && state
            .queue
            .jobs
            .iter()
            .filter(|j| j.phase == Phase::Queued || j.phase.active())
            .all(|j| {
                j.request.durable()
                    && j.request.resolved.as_ref().is_some_and(|c| {
                        crate::queue_store::database_path(c)
                            .ok()
                            .flatten()
                            .is_some()
                    })
            });
    shared.update(cx, |s, _| s.exit_prompt_open = true);
    let detail = if save_failed {
        "队列保存失败。退出会取消当前任务并等待清理，但未保存的变更可能丢失，下次启动可能再次显示旧队列。可以继续使用并重试保存。"
    } else {
        match (dirty, work) {
            (true, true) => {
                "归档或设置有未保存的修改，仍有任务正在执行或等待。退出会放弃未保存的修改、取消任务，并等待后端退出与临时文件清理。"
            }
            (true, false) => "归档或设置有未保存的修改。请先保存。放弃修改不会删除外部编辑的工作副本。",
            _ => {
                "保留任务后，下次打开可手动重新开始未完成的工作，不会保存临时密码。取消任务只保留已写出的文件。"
            }
        }
    };
    let mut choices = vec![
        "继续使用",
        if save_failed {
            "接受队列保存失败并退出"
        } else if work {
            "取消任务并退出"
        } else {
            "放弃修改并退出"
        },
    ];
    if can_save_queue && work {
        choices.push("保留任务并退出");
    }
    let answer = confirm(window, "退出 SmartZip？", Some(detail), &choices, cx);
    cx.spawn(async move |cx| {
        let choice = answer.await.ok();
        shared.update(cx, |state, cx| {
            state.exit_prompt_open = false;
            if choice == Some(1) {
                for cancel in state.archive_work.values() {
                    cancel.cancel()
                }
            }
            if choice == Some(2) {
                state.queue.park_all();
                state.previews.cancel_all();
                state.quitting = true;
            } else if choice == Some(1) {
                state.exit_allow_queue_loss = save_failed;
                state.queue.cancel_all();
                state.previews.cancel_all();
                state.quitting = true;
            }
            cx.notify();
        });
    })
    .detach();
}

impl Workspace {
    pub(super) fn persist_preferences(&mut self) {
        self.preferences.normalize();
        self.preferences_revision += 1;
        if self
            .preferences_writer
            .send((self.preferences_revision, self.preferences.clone()))
            .is_err()
        {
            self.preferences_saved = self.preferences_revision;
            self.message = "无法保存桌面偏好，当前会话仍可继续使用".into();
        }
    }
}

impl View {
    pub(super) fn change_appearance(
        &mut self,
        edit: impl FnOnce(&mut crate::preferences::Preferences),
        cx: &mut Context<Self>,
    ) {
        let preferences = self.shared.update(cx, |state, cx| {
            edit(&mut state.preferences);
            state.persist_preferences();
            cx.notify();
            state.preferences.clone()
        });
        crate::appearance::apply(&preferences, None, cx);
    }

    pub(super) fn appearance(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        use gpui::component::radio::RadioGroup;

        let p = self.shared.read(cx).preferences.clone();
        let row = |label: &'static str, editor: gpui::AnyElement| {
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_4()
                .py_4()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(div().w(px(160.)).text_base().child(label))
                .child(div().flex_1().min_w(px(260.)).child(editor))
        };
        div()
            .flex()
            .flex_col()
            .max_w(px(820.))
            .child(row(
                "主题",
                RadioGroup::horizontal("theme-mode")
                    .selected_index(ColorMode::ALL.iter().position(|mode| *mode == p.color_mode))
                    .children(ColorMode::ALL.into_iter().map(|mode| mode.label()))
                    .on_change(cx.listener(|this, index: &usize, _, cx| {
                        this.change_appearance(|p| p.color_mode = ColorMode::ALL[*index], cx);
                    }))
                    .into_any_element(),
            ))
            .child(row(
                "列表密度",
                RadioGroup::horizontal("density")
                    .selected_index(Some(usize::from(p.density == Density::Compact)))
                    .children(["标准", "紧凑"])
                    .on_change(cx.listener(|this, index: &usize, _, cx| {
                        this.change_appearance(
                            |p| {
                                p.density = if *index == 0 {
                                    Density::Comfortable
                                } else {
                                    Density::Compact
                                }
                            },
                            cx,
                        );
                    }))
                    .into_any_element(),
            ))
            .child(row(
                "界面字号",
                RadioGroup::horizontal("font-size")
                    .selected_index(
                        [12., 14., 16., 18.]
                            .iter()
                            .position(|value| *value == p.font_size),
                    )
                    .children(["12 px", "14 px", "16 px", "18 px"])
                    .on_change(cx.listener(|this, index: &usize, _, cx| {
                        this.change_appearance(|p| p.font_size = [12., 14., 16., 18.][*index], cx);
                    }))
                    .into_any_element(),
            ))
            .child(row(
                "减少动态效果",
                Switch::new("reduced-motion")
                    .accessibility_label("减少动态效果")
                    .checked(p.reduced_motion)
                    .on_change(cx.listener(|this, value: &bool, _, cx| {
                        this.change_appearance(|p| p.reduced_motion = *value, cx)
                    }))
                    .into_any_element(),
            ))
            .child(row(
                "双击归档时",
                Switch::new("default-open")
                    .checked(p.extract_on_open)
                    .label(if p.extract_on_open {
                        "直接解压"
                    } else {
                        "打开浏览"
                    })
                    .on_change(cx.listener(|t, v: &bool, _, cx| {
                        t.change_appearance(|p| p.extract_on_open = *v, cx)
                    }))
                    .into_any_element(),
            ))
            .child(row(
                "独立快速窗口",
                Switch::new("quick-close")
                    .checked(p.quick_close)
                    .label("全部成功后自动关闭")
                    .on_change(cx.listener(|t, v: &bool, _, cx| {
                        t.change_appearance(|p| p.quick_close = *v, cx)
                    }))
                    .into_any_element(),
            ))
            .child(row(
                "并行任务",
                super::codec::choose(
                    "parallel-jobs",
                    if p.parallel_jobs == 0 {
                        "自动".to_owned()
                    } else {
                        p.parallel_jobs.to_string()
                    },
                    std::iter::once("自动".to_owned())
                        .chain((1..=16).map(|v| v.to_string()))
                        .collect(),
                    Some(p.parallel_jobs),
                    cx,
                    |t, n, _, cx| t.change_appearance(|p| p.parallel_jobs = n, cx),
                ),
            ))
            .child(row(
                "系统通知",
                Switch::new("desktop-notifications")
                    .accessibility_label("系统通知")
                    .checked(p.notifications)
                    .on_change(cx.listener(|this, value: &bool, _, cx| {
                        this.change_appearance(|p| p.notifications = *value, cx)
                    }))
                    .into_any_element(),
            ))
    }

    pub(super) fn help(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let modifier = if cfg!(target_os = "macos") {
            "⌘"
        } else {
            "Ctrl"
        };
        let muted = cx.theme().muted_foreground;
        let mut content = div()
            .max_w(px(820.))
            .mx_auto()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .gap_3()
                    .items_center()
                    .pb_2()
                    .child(crate::glyphs::app(42.))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .text_xl()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("SmartZip"),
                            )
                            .child(div().text_sm().text_color(muted).child(format!(
                                "版本 {} · 独立归档管理器",
                                env!("CARGO_PKG_VERSION")
                            ))),
                    ),
            );
        for (title, items) in [
            (
                "浏览与预览",
                &[
                    ("O", "打开归档"),
                    ("F", "搜索文件名、路径和属性"),
                    ("G", "切换列表和网格"),
                    ("L", "预览和修正文件名编码"),
                    ("!空格", "放大预览，方向键连续切换"),
                    ("!F11", "切换全屏预览"),
                    ("!Esc", "退出预览或返回上层"),
                ][..],
            ),
            (
                "归档操作",
                &[
                    ("N", "新建归档"),
                    ("Shift+O", "添加解压任务"),
                    ("E", "预览选中内容的解压路径"),
                    ("!F2", "重命名"),
                    ("Shift+N", "新建目录"),
                    ("Z / Shift+Z", "撤销 / 重做"),
                    ("S", "保存待处理的修改"),
                    ("Shift+S", "转换格式、重新压缩或另存为"),
                    ("T", "校验与恢复"),
                ][..],
            ),
            (
                "工作区",
                &[
                    ("1 / 2 / 3", "任务 / 历史记录 / 密码库"),
                    ("Enter", "执行当前表单或继续所选任务"),
                    ("Shift+D", "显示或隐藏任务详情"),
                    ("Shift+M", "切换快速窗口"),
                    (",", "设置"),
                    ("Q", "退出"),
                ][..],
            ),
        ] {
            content = content.child(
                div()
                    .mt_3()
                    .py_1()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(title),
            );
            for &(key, label) in items {
                let keys = key.strip_prefix('!').map(str::to_owned).unwrap_or_else(|| {
                    key.split(" / ")
                        .map(|k| format!("{modifier}+{k}"))
                        .collect::<Vec<_>>()
                        .join(" / ")
                });
                content = content.child(
                    div()
                        .py_1()
                        .flex()
                        .items_center()
                        .gap_2()
                        .border_b_1()
                        .border_color(cx.theme().border.opacity(0.6))
                        .child(div().min_w_0().flex_1().child(label))
                        .child(div().text_sm().text_color(muted).child(keys)),
                );
            }
        }
        content
    }
}
