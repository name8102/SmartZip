//! Shared options for creating an archive and writing an edited one.
use super::*;
use crate::runtime::operations::Creation;
use gpui::{component::menu::PopupMenuItem, AnyElement};
use smartzip_config::compression::{capabilities, CompressionPreset, FORMATS};

pub(super) fn row(label: &'static str, field: impl IntoElement, cx: &App) -> gpui::Div {
    div()
        .w_full()
        .flex()
        .items_center()
        .gap_2()
        .min_h(px(31.))
        .child(
            div()
                .flex_shrink_0()
                .w(px(78.))
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(label),
        )
        .child(div().flex_1().min_w_0().child(field))
}

pub(super) fn choose<T: 'static>(
    id: &'static str,
    label: impl Into<SharedString>,
    choices: Vec<String>,
    selected: Option<usize>,
    cx: &Context<T>,
    select: fn(&mut T, usize, &mut Window, &mut Context<T>),
) -> AnyElement {
    let weak = cx.entity().downgrade();
    Button::new(id)
        .outline()
        .label(label)
        .icon(IconName::ChevronDown)
        .dropdown_menu(move |mut menu, _, _| {
            for (i, s) in choices.iter().enumerate() {
                let weak = weak.clone();
                menu = menu.item(
                    PopupMenuItem::new(s.clone())
                        .checked(selected == Some(i))
                        .on_click(move |_, window, cx| {
                            let _ = weak.update(cx, |this, cx| {
                                select(this, i, window, cx);
                                cx.notify();
                            });
                        }),
                );
            }
            menu
        })
        .into_any_element()
}

pub(super) fn text<T: 'static>(
    hint: &'static str,
    initial: impl Into<SharedString>,
    window: &mut Window,
    cx: &mut Context<T>,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(hint)
            .default_value(initial)
    })
}
fn size(bytes: Option<u64>) -> String {
    let Some(n) = bytes else { return String::new() };
    for (k, unit) in [(1 << 30, "GiB"), (1 << 20, "MiB"), (1 << 10, "KiB")] {
        if n > 0 && n % k == 0 {
            return format!("{} {unit}", n / k);
        }
    }
    n.to_string()
}
fn parse_size(s: &str) -> Result<Option<u64>, String> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let (num, unit) = s.split_at(s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len()));
    let factor = match unit.trim().to_ascii_lowercase().as_str() {
        "b" | "" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1 << 20,
        "g" | "gb" | "gib" => 1 << 30,
        _ => return Err("大小请用 B、KiB、MiB 或 GiB".into()),
    };
    num.parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(factor))
        .filter(|n| *n != 0)
        .map(Some)
        .ok_or("大小必须为正整数，示例：100 MiB".into())
}
fn filters(s: &str) -> Vec<String> {
    s.split([';', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Credentials live only in the input state. A format change cannot turn
/// encryption off behind the user's back.
pub(super) struct Codec {
    pub(super) options: Creation,
    pub(super) editing: bool,
    pub(super) preset: bool,
    pub(super) decrypt: bool,
    pub(super) protected: bool,
    advanced: bool,
    error: String,
    password: Entity<InputState>,
    threads: Entity<InputState>,
    dictionary: Entity<InputState>,
    volumes: Entity<InputState>,
    properties: Entity<InputState>,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    prefix: Entity<InputState>,
    comment: Entity<InputState>,
}

impl Codec {
    pub(super) fn new(
        mut options: Creation,
        editing: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        if options.codec.format.is_empty() {
            options.codec.format = "7z".into();
        }
        let p = &options.codec;
        Self {
            threads: text(
                "自动",
                p.threads.map(|n| n.to_string()).unwrap_or_default(),
                window,
                cx,
            ),
            dictionary: text("自动，例如 64 MiB", size(p.dictionary_bytes), window, cx),
            volumes: text("不分卷，例如 2 GiB", size(p.volume_bytes), window, cx),
            properties: text(
                "键=值，空格分隔",
                p.properties
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(" "),
                window,
                cx,
            ),
            include: text("例如 *.png; *.svg", p.include.join("; "), window, cx),
            exclude: text("例如 *.tmp; .DS_Store", p.exclude.join("; "), window, cx),
            prefix: text("归档内的目标目录", options.prefix.clone(), window, cx),
            comment: text(
                "可选",
                options.comment.clone().unwrap_or_default(),
                window,
                cx,
            ),
            password: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder("新密码")
                    .masked(true)
            }),
            options,
            editing,
            preset: false,
            advanced: false,
            decrypt: false,
            protected: false,
            error: String::new(),
        }
    }
    pub(super) fn clear_secret(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.password
            .update(cx, |s, cx| s.set_value("", window, cx));
    }
    pub(super) fn read_options(&self, cx: &App) -> Result<Creation, String> {
        let mut options = self.options.clone();
        let p = &mut options.codec;
        let value = |i: &Entity<InputState>| i.read(cx).value().to_string();
        let caps = capabilities(&p.format).ok_or("不支持的压缩格式")?;
        p.volume_bytes = parse_size(&value(&self.volumes))?;
        let threads = value(&self.threads);
        p.threads = if caps.threads && !threads.trim().is_empty() {
            Some(
                threads
                    .trim()
                    .parse::<u32>()
                    .ok()
                    .filter(|n| (1..=256).contains(n))
                    .ok_or("线程数范围是 1–256")?,
            )
        } else {
            None
        };
        p.dictionary_bytes = if caps.dictionary {
            parse_size(&value(&self.dictionary))?
        } else {
            None
        };
        if caps.comment {
            let comment = value(&self.comment);
            options.comment = (!comment.is_empty()).then_some(comment);
        } else {
            options.comment = None;
        }
        if !self.editing {
            p.include = filters(&value(&self.include));
            p.exclude = filters(&value(&self.exclude));
            options.prefix = value(&self.prefix);
        }
        p.properties.clear();
        if !p.format.ends_with("zst") {
            for entry in value(&self.properties).split_whitespace() {
                let (key, val) = entry.split_once('=').ok_or("额外参数请写成 键=值")?;
                if p.properties.insert(key.into(), val.into()).is_some() {
                    return Err(format!("重复参数：{key}"));
                }
            }
        }
        if !options.encrypted {
            p.encrypt_headers = None;
        }
        p.validate().map_err(|e| e.to_string())?;
        Ok(options)
    }
    pub(super) fn password(&self, cx: &App) -> Option<String> {
        self.options
            .encrypted
            .then(|| self.password.read(cx).value().to_string())
            .filter(|s| !s.is_empty())
    }
    fn format(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let format = FORMATS[index];
        if format == self.options.codec.format {
            return;
        }
        let caps = capabilities(format).unwrap();
        if self.options.encrypted && !caps.encryption {
            self.error = "此格式不能加密。如确需明文，请先关闭加密。".into();
            return;
        }
        self.error.clear();
        let old = &self.options.codec;
        self.options.codec = CompressionPreset {
            format: format.into(),
            contents_only: old.contents_only,
            flatten: old.flatten,
            ..Default::default()
        };
        for input in [&self.dictionary, &self.properties, &self.threads] {
            input.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }
    fn toggle(
        &self,
        id: &'static str,
        label: &'static str,
        checked: bool,
        cx: &mut Context<Self>,
        set: fn(&mut Self, bool),
    ) -> Switch {
        Switch::new(id)
            .small()
            .checked(checked)
            .label(label)
            .on_change(cx.listener(move |this, value: &bool, _, cx| {
                set(this, *value);
                cx.notify();
            }))
    }
}

fn level_text(n: u8) -> String {
    match n {
        0 => "0 · 仅存储".into(),
        1 => "1 · 最快".into(),
        3 => "3 · 快速".into(),
        5 => "5 · 常规".into(),
        7 => "7 · 高压缩".into(),
        9 => "9 · 极高".into(),
        _ => n.to_string(),
    }
}
impl Render for Codec {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let opt = &self.options;
        let p = &opt.codec;
        let caps = capabilities(&p.format).unwrap();
        let mut panel = div().w_full().flex().flex_col().gap_2().child(row(
            "格式",
            div()
                .flex()
                .gap_2()
                .items_center()
                .child(choose(
                    "format",
                    p.format.to_ascii_uppercase(),
                    FORMATS.iter().map(|s| s.to_ascii_uppercase()).collect(),
                    FORMATS.iter().position(|v| v == &p.format),
                    cx,
                    Self::format,
                ))
                .when(caps.single, |e| {
                    e.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("每包仅一个文件"),
                    )
                }),
            cx,
        ));
        if let Some(max) = caps.levels {
            let start = if p.format.ends_with("zst") { 1 } else { 0 };
            let label = p.level.map(level_text).unwrap_or_else(|| "自动".into());
            let choices = std::iter::once("自动".into())
                .chain((start..=max).map(level_text))
                .collect::<Vec<_>>();
            panel = panel.child(row(
                "压缩级别",
                choose(
                    "level",
                    label,
                    choices,
                    Some(p.level.map_or(0, |n| (1 + n - start) as usize)),
                    cx,
                    |s, i, _, _| {
                        let zstd = s.options.codec.format.ends_with("zst");
                        s.options.codec.level = (i > 0).then(|| i as u8 - u8::from(!zstd));
                    },
                ),
                cx,
            ));
        }
        if caps.encryption {
            panel = panel.child(row(
                "加密",
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(self.toggle(
                        "encryption",
                        if self.preset {
                            "每次询问密码"
                        } else if self.editing {
                            "设新密码"
                        } else {
                            "设置密码"
                        },
                        opt.encrypted,
                        cx,
                        |s, v| {
                            s.options.encrypted = v;
                            s.error.clear();
                            if v {
                                s.decrypt = false
                            }
                        },
                    ))
                    .when(opt.encrypted && !self.preset, |e| {
                        e.child(div().min_w_0().flex_1().child(Input::new(&self.password)))
                    }),
                cx,
            ));
            if caps.headers && opt.encrypted {
                panel = panel.child(row(
                    "",
                    self.toggle(
                        "headers",
                        "同时加密文件名",
                        p.encrypt_headers.unwrap_or(false),
                        cx,
                        |s, v| s.options.codec.encrypt_headers = Some(v),
                    ),
                    cx,
                ));
            }
        }
        if self.editing && self.protected {
            panel = panel.child(row(
                "原有加密",
                self.toggle(
                    "cleartext",
                    "明确移除加密",
                    self.decrypt,
                    cx,
                    |s, v| {
                        s.decrypt = v;
                        if v {
                            s.options.encrypted = false
                        }
                    },
                ),
                cx,
            ));
        }
        if !self.error.is_empty() {
            panel = panel.child(
                div()
                    .text_color(cx.theme().danger)
                    .text_sm()
                    .child(self.error.clone()),
            );
        }
        panel = panel.child(
            div()
                .border_t_1()
                .pt_1()
                .border_color(cx.theme().border)
                .child(
                    Button::new("advanced")
                        .ghost()
                        .small()
                        .icon(if self.advanced {
                            IconName::ChevronDown
                        } else {
                            IconName::ChevronRight
                        })
                        .label("高级选项")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.advanced = !this.advanced;
                            cx.notify();
                        })),
                ),
        );
        if !self.advanced {
            return panel;
        }
        if !caps.methods.is_empty() {
            let names = std::iter::once("自动".into())
                .chain(caps.methods.iter().map(|s| s.to_string()))
                .collect::<Vec<_>>();
            panel = panel.child(row(
                "算法",
                choose(
                    "method",
                    p.method.clone().unwrap_or_else(|| "自动".into()),
                    names,
                    p.method
                        .as_ref()
                        .and_then(|m| {
                            caps.methods
                                .iter()
                                .position(|s| s.eq_ignore_ascii_case(m))
                                .map(|i| i + 1)
                        })
                        .or(Some(0)),
                    cx,
                    |s, i, _, _| {
                        let c = &mut s.options.codec;
                        c.method = (i != 0)
                            .then(|| capabilities(&c.format).unwrap().methods[i - 1].to_string());
                    },
                ),
                cx,
            ));
        }
        for (visible, label, input) in [
            (caps.threads, "线程", &self.threads),
            (caps.dictionary, "字典", &self.dictionary),
            (true, "每卷大小", &self.volumes),
            (caps.comment && !self.preset, "ZIP 注释", &self.comment),
            (!p.format.ends_with("zst"), "编码参数", &self.properties),
        ] {
            if visible {
                panel = panel.child(row(label, Input::new(input), cx));
            }
        }
        if caps.solid {
            let values = ["自动", "固实", "非固实"];
            let index = match p.solid {
                None => 0,
                Some(true) => 1,
                Some(false) => 2,
            };
            panel = panel.child(row(
                "固实模式",
                choose(
                    "solid",
                    values[index],
                    values.iter().map(|s| s.to_string()).collect(),
                    Some(index),
                    cx,
                    |s, i, _, _| s.options.codec.solid = [None, Some(true), Some(false)][i],
                ),
                cx,
            ));
        }
        if !self.editing {
            if !caps.single {
                let i = if p.flatten {
                    2
                } else {
                    usize::from(p.contents_only)
                };
                let modes = ["保留目录", "仅目录内容", "平铺文件"];
                panel = panel
                    .child(row(
                        "目录结构",
                        choose(
                            "paths",
                            modes[i],
                            modes.iter().map(|s| s.to_string()).collect(),
                            Some(i),
                            cx,
                            |s, i, _, _| {
                                s.options.codec.contents_only = i == 1;
                                s.options.codec.flatten = i == 2;
                            },
                        ),
                        cx,
                    ))
                    .when(!self.preset, |d| {
                        d.child(row("包内位置", Input::new(&self.prefix), cx))
                    });
            }
            panel = panel
                .child(row("仅包含", Input::new(&self.include), cx))
                .child(row("排除", Input::new(&self.exclude), cx))
                .when(!self.preset, |d| {
                    d.child(row(
                        "完成后",
                        div()
                            .flex()
                            .flex_wrap()
                            .gap_3()
                            .child(self.toggle("verify", "校验归档", opt.verify, cx, |s, v| {
                                s.options.verify = v
                            }))
                            .child(self.toggle(
                                "reveal",
                                "显示位置",
                                opt.reveal,
                                cx,
                                |s, v| s.options.reveal = v,
                            )),
                        cx,
                    ))
                });
        }
        panel
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn size_units_do_not_silently_change_bytes() {
        for n in [1, 4096, 13 << 20, 12_345, 8 << 30] {
            assert_eq!(parse_size(&size(Some(n))).unwrap(), Some(n));
        }
        assert_eq!(parse_size("2 gib").unwrap(), Some(2 << 30));
        for s in ["-1", "3.5GiB", "0", "18446744073709551615g", "1x"] {
            assert!(parse_size(s).is_err());
        }
    }
}
