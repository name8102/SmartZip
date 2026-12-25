use crate::library;
use gpui::{
    assets::IconName,
    base::{Disableable, StyledExt},
    component::{
        button::{Button, ButtonVariants},
        input::{Input, InputState},
        menu::{DropdownMenu, PopupMenuItem},
        ActiveTheme, Sizable,
    },
    div,
    prelude::*,
    px, Context, Entity, Focusable, IntoElement, Render, Window,
};
use smartzip_config::PresetAction;
use smartzip_platform::system_integration::{
    self as system, IntegrationStatus, QuickAction, QuickIntent,
};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

#[derive(Default)]
struct Menu {
    choices: Vec<QuickAction>,
    saved: Vec<QuickAction>,
    rows: Vec<QuickAction>,
    rename: Option<(usize, Entity<InputState>)>,
}

fn operation_label(action: &QuickAction) -> String {
    let title = match action.action {
        QuickIntent::Create => "压缩",
        QuickIntent::Extract => "解压",
        QuickIntent::Browse => "浏览",
    };
    match &action.preset {
        Some(name) => format!("{title} · {name}"),
        None => title.into(),
    }
}

impl Menu {
    fn load() -> Result<Self, String> {
        let config = library::load_config(&Default::default())?;
        let mut choices = system::default_quick_actions();
        for (name, preset) in config.resolved.values.available_presets() {
            let action = match preset.action {
                PresetAction::Create => QuickIntent::Create,
                PresetAction::Extract => QuickIntent::Extract,
            };
            let label = preset.title(&name).trim().to_string();
            choices.push(QuickAction {
                action,
                label,
                preset: Some(name),
            });
        }
        let saved = system::quick_actions().map_err(|e| e.to_string())?;
        Ok(Self {
            choices,
            rows: saved.clone(),
            saved,
            rename: None,
        })
    }

    fn dirty(&self) -> bool {
        self.rows != self.saved || self.rename.is_some()
    }

    fn available(&self, row: &QuickAction) -> bool {
        self.choices
            .iter()
            .any(|p| p.action == row.action && p.preset == row.preset)
    }

    fn validate(&self) -> Result<(), String> {
        system::validate_actions(&self.rows).map_err(|e| e.to_string())?;
        if let Some(row) = self.rows.iter().find(|row| !self.available(row)) {
            return Err(format!("{} 的预设已失效，请重新绑定或移除", row.label));
        }
        Ok(())
    }

    fn assign(&mut self, index: Option<usize>, choice: usize) {
        let Some(mut item) = self.choices.get(choice).cloned() else {
            return;
        };
        if let Some(index) = index {
            let Some(old) = self.rows.get(index) else {
                return;
            };
            // Preserve an explicit alias across a change of preset.
            if !self.choices.contains(old) {
                item.label.clone_from(&old.label);
            }
        }
        if self
            .rows
            .iter()
            .enumerate()
            .any(|(i, row)| Some(i) != index && row.label == item.label)
        {
            item.label = operation_label(&item);
        }
        if let Some(index) = index {
            self.rows[index] = item
        } else if self.rows.len() < system::MAX_ACTIONS {
            self.rows.push(item)
        }
    }
}

enum Reply {
    Status(std::io::Result<IntegrationStatus>, Result<Menu, String>),
    Operation(Result<String, String>),
}
pub struct SystemIntegration {
    status: Option<IntegrationStatus>,
    menu: Menu,
    busy: bool,
    message: String,
    tx: UnboundedSender<Reply>,
}

impl SystemIntegration {
    pub fn new(cx: &mut Context<Self>) -> Self {
        let (tx, mut rx) = unbounded_channel();
        cx.spawn(async move |entity, cx| {
            while let Some(reply) = rx.recv().await {
                if entity
                    .update(cx, |this, cx| {
                        this.busy = false;
                        match reply {
                            Reply::Status(status, menu) => {
                                match status {
                                    Ok(status) => this.status = Some(status),
                                    Err(error) => this.message = error.to_string(),
                                }
                                match menu {
                                    Ok(mut menu) => {
                                        if this.menu.dirty() && menu.saved != this.menu.rows {
                                            menu.rows = std::mem::take(&mut this.menu.rows);
                                            menu.rename = this.menu.rename.take();
                                        }
                                        this.menu = menu;
                                    }
                                    Err(error) => this.message = error,
                                }
                            }
                            Reply::Operation(result) => {
                                this.message = result.unwrap_or_else(|error| error);
                                this.refresh(cx);
                            }
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();
        Self {
            status: None,
            menu: Default::default(),
            busy: false,
            message: String::new(),
            tx,
        }
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Reply::Status(system::status(), Menu::load()));
        });
        cx.notify();
    }

    fn operation(
        &mut self,
        action: impl FnOnce() -> Result<String, String> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        if self.busy {
            return;
        }
        self.busy = true;
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(Reply::Operation(action()));
        });
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        if let Err(error) = self.menu.validate() {
            self.message = error;
            cx.notify();
            return;
        }
        let rows = self.menu.rows.clone();
        let installed = self.status.as_ref().is_some_and(|s| {
            if cfg!(target_os = "macos") {
                s.finder_installed
            } else {
                s.bundle.is_some()
            }
        });
        self.operation(
            move || {
                system::save_quick_actions(&rows).map_err(|e| e.to_string())?;
                if installed {
                    let update = if cfg!(target_os = "macos") {
                        if rows.is_empty() {
                            system::remove_finder_service()
                        } else {
                            system::install_finder_service().map(drop)
                        }
                    } else {
                        system::register_application().map(drop)
                    };
                    if let Err(e) = update {
                        return Err(format!("已保存到本机，但系统菜单未更新：{e}"));
                    }
                }
                Ok("快捷菜单已保存".into())
            },
            cx,
        )
    }

    fn choose(&self, index: Option<usize>, cx: &mut Context<Self>) -> impl IntoElement {
        let row = index.map(|i| &self.menu.rows[i]);
        let title = if let Some(row) = row {
            if self.menu.available(row) {
                operation_label(row)
            } else {
                "预设失效".into()
            }
        } else {
            "添加操作".into()
        };
        let selected = row.and_then(|row| {
            self.menu
                .choices
                .iter()
                .position(|p| p.action == row.action && p.preset == row.preset)
        });
        let choices = self
            .menu
            .choices
            .iter()
            .map(|p| {
                if p.preset.is_some() {
                    format!("{} · {}", operation_label(p), p.label)
                } else {
                    p.label.clone()
                }
            })
            .collect::<Vec<_>>();
        let weak = cx.entity().downgrade();
        Button::new(("action-bind", index.unwrap_or(system::MAX_ACTIONS)))
            .small()
            .ghost()
            .label(title)
            .icon(if row.is_some() {
                IconName::ChevronDown
            } else {
                IconName::Plus
            })
            .disabled(
                self.busy
                    || self.menu.rename.is_some()
                    || choices.is_empty()
                    || (row.is_none() && self.menu.rows.len() >= system::MAX_ACTIONS),
            )
            .dropdown_menu(move |mut menu, _, _| {
                for (i, label) in choices.iter().enumerate() {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label.clone())
                            .checked(Some(i) == selected)
                            .on_click(move |_, _, cx| {
                                let _ = weak.update(cx, |this, cx| {
                                    this.menu.assign(index, i);
                                    this.message.clear();
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu
            })
    }

    fn row(&self, i: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let item = &self.menu.rows[i];
        let controls = div()
            .flex()
            .items_center()
            .gap_1()
            .min_h(px(31.))
            .border_b_1()
            .border_color(cx.theme().border);
        if let Some((_, input)) = self.menu.rename.as_ref().filter(|(index, _)| *index == i) {
            return controls
                .child(div().min_w_0().flex_1().child(Input::new(input).small()))
                .child(
                    Button::new("rename-done")
                        .small()
                        .label("确定")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if let Some((_, input)) = &this.menu.rename {
                                let label = input.read(cx).value().trim().to_owned();
                                if !label.is_empty() {
                                    this.menu.rows[i].label = label;
                                    this.menu.rename = None;
                                    cx.notify();
                                }
                            }
                        })),
                )
                .child(
                    Button::new("rename-cancel")
                        .small()
                        .ghost()
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.menu.rename = None;
                            cx.notify();
                        })),
                );
        }
        let locked = self.busy || self.menu.rename.is_some();
        controls
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(item.label.clone()),
            )
            .child(self.choose(Some(i), cx))
            .child(
                Button::new(("rename", i))
                    .small()
                    .ghost()
                    .icon(IconName::Pencil)
                    .tooltip("重命名")
                    .disabled(locked)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        let text = this.menu.rows[i].label.clone();
                        let input = cx.new(|cx| InputState::new(window, cx).default_value(text));
                        input.focus_handle(cx).focus(window, cx);
                        this.menu.rename = Some((i, input));
                        cx.notify();
                    })),
            )
            .child(
                Button::new(("up", i))
                    .small()
                    .ghost()
                    .icon(IconName::ChevronUp)
                    .tooltip("上移")
                    .disabled(locked || i == 0)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if i > 0 {
                            this.menu.rows.swap(i, i - 1);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new(("down", i))
                    .small()
                    .ghost()
                    .icon(IconName::ChevronDown)
                    .tooltip("下移")
                    .disabled(locked || i + 1 == self.menu.rows.len())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if i + 1 < this.menu.rows.len() {
                            this.menu.rows.swap(i, i + 1);
                            cx.notify();
                        }
                    })),
            )
            .child(
                Button::new(("remove", i))
                    .small()
                    .ghost()
                    .icon(IconName::Minus)
                    .tooltip("移除操作")
                    .disabled(locked)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.menu.rows.remove(i);
                        cx.notify();
                    })),
            )
    }

    fn set_default(&mut self, extension: &str, cx: &mut Context<Self>) {
        if self.busy {
            return;
        }
        self.busy = true;
        self.message = "请完成系统确认".into();
        let tx = self.tx.clone();
        let label = extension.to_owned();
        if let Err(error) = system::set_default(
            extension,
            Box::new(move |result| {
                let _ = tx.send(Reply::Operation(
                    result.map(|_| format!(".{label} 的默认程序已更新")),
                ));
            }),
        ) {
            self.busy = false;
            self.message = error.to_string();
        }
        cx.notify();
    }
}

impl Render for SystemIntegration {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let bundle = self.status.as_ref().and_then(|s| s.bundle.clone());
        let installed = self.status.as_ref().is_some_and(|s| s.finder_installed);
        let blocked = self.busy || self.menu.dirty() || self.menu.choices.is_empty();
        let muted = cx.theme().muted_foreground;
        let can_register = !cfg!(target_os = "macos") || bundle.is_some();
        let mut page = div()
            .flex()
            .flex_col()
            .gap_2()
            .text_sm()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_semibold().child("本机快捷菜单"))
                    .child(self.choose(None, cx))
                    .child(div().flex_1())
                    .child(
                        Button::new("menu-reset")
                            .small()
                            .ghost()
                            .label("恢复默认")
                            .disabled(self.busy || self.menu.choices.is_empty())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.menu.rows = system::default_quick_actions();
                                this.menu.rename = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("menu-save")
                            .small()
                            .label("保存菜单")
                            .disabled(self.busy || self.menu.rename.is_some() || !self.menu.dirty())
                            .on_click(cx.listener(|this, _, _, cx| this.save(cx))),
                    ),
            )
            .children((0..self.menu.rows.len()).map(|i| self.row(i, cx)))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_color(muted)
                            .child(if cfg!(target_os = "macos") {
                                if installed {
                                    "FileFlux Browser 与 Finder 快速操作"
                                } else {
                                    "FileFlux Browser · Finder 未安装"
                                }
                            } else {
                                "FileFlux Browser 与桌面启动器"
                            }),
                    )
                    .when(cfg!(target_os = "macos"), |el| {
                        el.child(
                            Button::new("finder-install")
                                .small()
                                .label(if installed {
                                    "更新 Finder"
                                } else {
                                    "安装到 Finder"
                                })
                                .disabled(
                                    blocked
                                        || bundle.is_none()
                                        || self.menu.rows.is_empty()
                                        || self.menu.validate().is_err(),
                                )
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.operation(
                                        || {
                                            system::install_finder_service()
                                                .map(|_| "已更新 Finder 快速操作".into())
                                                .map_err(|e| e.to_string())
                                        },
                                        cx,
                                    )
                                })),
                        )
                        .when(installed, |el| {
                            el.child(
                                Button::new("finder-remove")
                                    .small()
                                    .ghost()
                                    .label("移除 Finder 菜单")
                                    .disabled(self.busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.operation(
                                            || {
                                                system::remove_finder_service()
                                                    .map(|_| "已移除 Finder 菜单".into())
                                                    .map_err(|e| e.to_string())
                                            },
                                            cx,
                                        )
                                    })),
                            )
                        })
                    }),
            )
            .when(!self.message.is_empty(), |el| {
                el.child(div().child(self.message.clone()))
            })
            .child(
                div()
                    .mt_3()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_semibold().flex_1().child("默认打开方式"))
                    .child(
                        Button::new("integration-refresh")
                            .small()
                            .ghost()
                            .label("刷新")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                    )
                    .when_some(bundle.clone(), |el, path| {
                        el.child(
                            Button::new("integration-reveal")
                                .small()
                                .ghost()
                                .label("显示位置")
                                .on_click(move |_, _, cx| cx.reveal_path(&path)),
                        )
                    })
                    .child(
                        Button::new("integration-register")
                            .small()
                            .label("注册打开方式")
                            .disabled(
                                self.busy
                                    || !can_register
                                    || (!cfg!(target_os = "macos") && blocked),
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.operation(
                                    || {
                                        system::register_application()
                                            .map(|_| "已注册为可选打开方式".into())
                                            .map_err(|e| e.to_string())
                                    },
                                    cx,
                                )
                            })),
                    ),
            )
            .when(!can_register, |el| {
                el.child(
                    div()
                        .text_color(muted)
                        .child("请从固定位置的 SmartZip.app 启动后配置 Finder 和文件关联。"),
                )
            });
        if let Some(status) = &self.status {
            for association in &status.associations {
                let ext = association.format.extension.clone();
                let app = if association.is_default {
                    "SmartZip".into()
                } else {
                    association
                        .application
                        .as_ref()
                        .and_then(|p| p.file_name())
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "未指定".into())
                };
                page = page.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(div().w(px(90.)).child(format!(".{ext}")))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .text_color(muted)
                                .child(app),
                        )
                        .child(
                            Button::new(gpui::SharedString::from(format!("default-{ext}")))
                                .small()
                                .ghost()
                                .label(if association.is_default {
                                    "当前默认"
                                } else {
                                    "设为默认"
                                })
                                .disabled(self.busy || bundle.is_none() || association.is_default)
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.set_default(&ext, cx)),
                                ),
                        ),
                );
            }
        }
        page
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn assign_preserves_alias_and_rejects_missing_presets() {
        let mut menu = Menu {
            choices: system::default_quick_actions(),
            ..Default::default()
        };
        menu.choices.push(QuickAction {
            action: QuickIntent::Create,
            preset: Some("工作_7z".into()),
            label: "压缩工作文件".into(),
        });
        menu.assign(None, 2);
        menu.assign(Some(0), 3);
        assert_eq!(menu.rows[0], menu.choices[3]);
        menu.rows[0].label = "自定义".into();
        menu.assign(Some(0), 1);
        assert_eq!(menu.rows[0].label, "自定义");
        assert_eq!(menu.rows[0].preset, None);
        menu.assign(None, 3);
        assert!(menu.validate().is_ok());
        menu.choices.pop();
        assert!(menu.validate().is_err());
    }
}
