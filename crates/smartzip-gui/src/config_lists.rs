//! Edit the password search order without exposing TOML.
use gpui::base::Disableable;
use gpui::component::{
    button::{Button, ButtonVariants},
    menu::{DropdownMenu, PopupMenuItem},
    Sizable,
};
use gpui::{div, prelude::*, Context, IntoElement, Render, Window};
use smartzip_config::PasswordSource;

pub struct ConfigLists {
    sources: Vec<PasswordSource>,
    pub saving: bool,
}
fn source_label(s: PasswordSource) -> &'static str {
    match s {
        PasswordSource::Manual => "手动输入",
        PasswordSource::Known => "已知归档",
        PasswordSource::Batch => "本批已用",
        PasswordSource::Empty => "空密码",
        PasswordSource::Database => "密码库",
    }
}
impl ConfigLists {
    pub fn new(config: &smartzip_config::SmartZipConfig) -> Self {
        Self {
            sources: config.passwords.sources.clone(),
            saving: false,
        }
    }
    pub fn value(&self) -> String {
        toml::Value::try_from(&self.sources).unwrap().to_string()
    }
}
impl Render for ConfigLists {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .flex()
            .flex_col()
            .gap_2()
            .children(self.sources.iter().copied().enumerate().map(|(i, s)| {
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(format!("{}. {}", i + 1, source_label(s))),
                    )
                    .child(
                        Button::new(("source-up", i))
                            .ghost()
                            .large()
                            .label("上移")
                            .disabled(self.saving || i == 0)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sources.swap(i, i - 1);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new(("source-remove", i))
                            .ghost()
                            .large()
                            .label("移除")
                            .disabled(self.saving)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sources.remove(i);
                                cx.notify();
                            })),
                    )
            }))
            .child({
                let entity = cx.entity();
                let sources = self.sources.clone();
                Button::new("source-add")
                    .large()
                    .label("添加来源")
                    .disabled(self.saving || sources.len() == 5)
                    .dropdown_menu(move |mut menu, _, _| {
                        for source in [
                            PasswordSource::Manual,
                            PasswordSource::Known,
                            PasswordSource::Batch,
                            PasswordSource::Empty,
                            PasswordSource::Database,
                        ] {
                            if sources.contains(&source) {
                                continue;
                            }
                            let entity = entity.clone();
                            menu = menu.item(PopupMenuItem::new(source_label(source)).on_click(
                                move |_, _, cx| {
                                    entity.update(cx, |this, cx| {
                                        this.sources.push(source);
                                        cx.notify();
                                    });
                                },
                            ));
                        }
                        menu
                    })
            })
    }
}
