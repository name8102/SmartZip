use super::*;
use gpui::component::menu::{DropdownMenu, PopupMenuItem};

fn reload(state: &mut Workspace, cx: &mut Context<Workspace>) {
    state.background(|| {
        LibraryMessage::Config(library::load_config(&LibraryOptions::default()).map(Box::new))
    });
    cx.notify();
}

impl View {
    pub(super) fn save_settings(&mut self, cx: &mut Context<Self>) {
        let state = self.shared.read(cx);
        if state.library_busy {
            return;
        }
        if self.page == Page::Presets {
            if self.preset_editor.is_some() {
                if let Err(error) = self.store_preset(cx) {
                    self.shared.update(cx, |s, cx| {
                        s.message = error;
                        cx.notify();
                    });
                }
            }
            return;
        }
        let Some(form) = &state.settings_form else {
            return;
        };
        let patches = form.read(cx).patches(cx);
        if !patches.is_empty() {
            self.shared.update(cx, |s, cx| {
                s.background(move || {
                    LibraryMessage::ConfigSaved(
                        library::set_config_fields(&LibraryOptions::default(), &patches)
                            .map(Box::new),
                    )
                });
                cx.notify();
            });
        }
    }

    pub(super) fn settings_keys(
        &mut self,
        event: &gpui::KeyDownEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = &event.keystroke;
        if matches!(self.page, Page::Settings | Page::Presets)
            && !self.quick
            && !event.is_held
            && key.key == "s"
            && key.modifiers.secondary(cx)
            && !key.modifiers.shift
        {
            self.save_settings(cx);
            cx.stop_propagation();
        }
    }

    fn reload_settings(&self, w: &mut Window, cx: &mut Context<Self>) {
        let state = self.shared.read(cx);
        if !state
            .settings_form
            .as_ref()
            .is_some_and(|f| !f.read(cx).patches(cx).is_empty())
        {
            self.shared.update(cx, reload);
            return;
        }
        let answer = confirm(
            w,
            "放弃未保存的修改？",
            Some("重新读取配置文件会丢弃当前表单的修改。"),
            &["继续编辑", "重新加载"],
            cx,
        );
        let shared = self.shared.clone();
        cx.spawn(async move |_, cx| {
            if answer.await == Ok(1) {
                shared.update(cx, reload);
            }
        })
        .detach();
    }

    pub(super) fn settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = self.shared.read(cx);
        let revision = state.config_revision;
        let busy = state.library_busy;
        let path = state.config.as_ref().map(|s| s.edit_path.clone());
        if state.settings_form_revision != revision || state.settings_form.is_none() {
            let snapshot = state.config.clone();
            let form = snapshot
                .as_ref()
                .map(|s| cx.new(|cx| crate::config_form::ConfigForm::new(s, window, cx)));
            self.shared.update(cx, |state, _| {
                state.settings_form = form;
                state.settings_form_revision = revision;
            });
        }
        let form = self.shared.read(cx).settings_form.clone();
        if let Some(f) = &form {
            if f.read(cx).saving != busy {
                f.update(cx, |form, cx| {
                    form.saving = busy;
                    cx.notify();
                });
            }
        }
        let shared = self.shared.clone();
        let head = div()
            .flex()
            .items_center()
            .gap_2()
            .flex_wrap()
            .flex_shrink_0()
            .child(div().flex_1().min_w(px(164.)).map(|d| {
                if let Some(f) = &form {
                    d.child(Input::new(&f.read(cx).search).cleanable(true))
                } else {
                    d.child("配置暂不可用，可修正后重新加载。")
                }
            }))
            .child(
                Button::new("save-config")
                    .primary()
                    .label("保存修改")
                    .disabled(busy || form.is_none())
                    .on_click(cx.listener(|s, _, _, cx| s.save_settings(cx))),
            )
            .child(
                Button::new("reload-config")
                    .ghost()
                    .label("重新加载")
                    .disabled(busy)
                    .on_click(cx.listener(|s, _, w, cx| s.reload_settings(w, cx))),
            )
            .child(
                Button::new("config-actions")
                    .ghost()
                    .icon(IconName::Ellipsis)
                    .tooltip("配置文件")
                    .disabled(busy)
                    .dropdown_menu(move |mut menu, _, _| {
                        if let Some(p) = path.clone() {
                            menu = menu.item(
                                PopupMenuItem::new("显示配置文件")
                                    .on_click(move |_, _, cx| cx.reveal_path(&p)),
                            );
                        }
                        let shared = shared.clone();
                        menu.item(
                            PopupMenuItem::new("初始化配置文件").on_click(move |_, _, cx| {
                                shared.update(cx, |s, cx| {
                                    s.background(|| {
                                        LibraryMessage::ConfigSaved(
                                            library::init_config(&LibraryOptions::default(), false)
                                                .map(Box::new),
                                        )
                                    });
                                    cx.notify();
                                });
                            }),
                        )
                    }),
            );
        div()
            .flex()
            .flex_col()
            .min_h_0()
            .flex_1()
            .gap_2()
            .child(head)
            .children(form)
    }
}
