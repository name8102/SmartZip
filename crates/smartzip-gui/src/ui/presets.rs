//! Presets share the actual operation controls. They are portable overrides,
//! never a recording of a job, a password or a local destination.
use super::codec::{choose, row, text, Codec};
use super::composer::{GROUPS, GROUP_NAMES};
use super::*;
use crate::{config_form::ConfigForm, runtime::operations::Creation};
use gpui::{component::menu::PopupMenuItem, AnyElement, Focusable};
use smartzip_config::{Preset, PresetAction, PresetGroup};

enum Fields {
    Extract(Entity<ConfigForm>),
    Create {
        codec: Entity<Codec>,
        template: Entity<InputState>,
        group: PresetGroup,
    },
}

pub(super) struct Editor {
    original: Option<(String, Preset)>,
    title: Entity<InputState>,
    fields: Fields,
    saved: Option<(String, Preset)>,
}

fn identifier(label: &str) -> String {
    label.split_whitespace().collect::<Vec<_>>().join("-")
}

fn summary(p: &Preset) -> String {
    if let Some(c) = &p.compression {
        let group = GROUPS.iter().position(|g| *g == p.group).unwrap_or(0);
        let mut parts = vec![c.format.to_uppercase(), GROUP_NAMES[group].to_owned()];
        if let Some(level) = c.level {
            parts.push(format!("级别 {level}"));
        }
        if let Some(n) = c.volume_bytes {
            parts.push(format!("{}/卷", size_label(n)));
        }
        if p.requires_password() {
            parts.push("加密".into());
        }
        return parts.join(" · ");
    }
    let mut parts = Vec::new();
    for f in crate::settings_fields::SECTIONS
        .iter()
        .flat_map(|s| s.fields)
    {
        if let Some(v) = p.overrides.get(f.key) {
            if let Some(v) = v.as_bool() {
                parts.push(format!("{}{}", if v { "开启" } else { "关闭" }, f.label));
            } else if let (Some(val), crate::settings_fields::Kind::Choice(opts)) =
                (v.as_str(), f.kind)
            {
                if let Some((_, title)) = opts.iter().find(|(k, _)| *k == val) {
                    parts.push(title.to_string());
                }
            } else {
                parts.push(f.label.into());
            }
        }
    }
    if parts.is_empty() {
        "沿用全局设置".into()
    } else {
        parts.join(" · ")
    }
}

impl View {
    fn begin_preset(
        &mut self,
        id: Option<String>,
        p: Preset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut snapshot = self.shared.read(cx).config.clone().ok_or("配置尚未就绪")?;
        let original = id.as_ref().map(|key| (key.clone(), p.clone()));
        let title = text(
            "预设名称",
            p.title(id.as_deref().unwrap_or_default()).to_owned(),
            window,
            cx,
        );
        let fields = match p.action {
            PresetAction::Extract => {
                snapshot
                    .resolved
                    .apply(
                        &p.overrides
                            .iter()
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect::<Vec<_>>(),
                    )
                    .map_err(|e| e.to_string())?;
                Fields::Extract(cx.new(|cx| ConfigForm::preset(&snapshot, &p, window, cx)))
            }
            PresetAction::Create => {
                let options = Creation::from_preset(p)?;
                let template = text(
                    "自动 · {name}.{format}",
                    options.template.clone(),
                    window,
                    cx,
                );
                let group = options.group;
                let codec = cx.new(|cx| {
                    let mut form = Codec::new(options, false, window, cx);
                    form.preset = true;
                    form
                });
                Fields::Create {
                    codec,
                    template,
                    group,
                }
            }
        };
        title.focus_handle(cx).focus(window, cx);
        self.preset_editor = Some(Editor {
            title,
            fields,
            original,
            saved: None,
        });
        self.shared.update(cx, |s, cx| {
            s.message.clear();
            cx.notify();
        });
        cx.notify();
        Ok(())
    }

    fn edit_preset(
        &mut self,
        id: Option<String>,
        p: Preset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(e) = self.begin_preset(id, p, window, cx) {
            self.shared.update(cx, |s, cx| {
                s.message = e;
                cx.notify();
            });
        }
    }

    pub(super) fn store_preset(&mut self, cx: &mut Context<Self>) -> Result<(), String> {
        let ed = self.preset_editor.as_mut().ok_or("未选择预设")?;
        let title = ed.title.read(cx).value().trim().to_string();
        if title.is_empty() {
            return Err("请填写名称".into());
        }
        let id = if let Some((id, original)) = &ed.original {
            if self
                .shared
                .read(cx)
                .config
                .as_ref()
                .and_then(|s| s.resolved.values.presets.get(id))
                != Some(original)
            {
                return Err("这项预设已更新，请重新打开后再编辑。".into());
            }
            id.clone()
        } else {
            identifier(&title)
        };
        let preset = match &ed.fields {
            Fields::Extract(form) => Preset::extract(&title, form.read(cx).overrides(cx)?),
            Fields::Create {
                codec,
                template,
                group,
            } => {
                let mut p = codec.read(cx).read_options(cx)?;
                p.template = template.read(cx).value().trim().to_string();
                p.group = *group;
                p.preset(title)
            }
        };
        self.shared.update(cx, |s, cx| {
            s.save_preset(id.clone(), Some(preset.clone()), ed.original.is_some(), cx)
        })?;
        ed.saved = Some((id, preset));
        cx.notify();
        Ok(())
    }

    fn delete_preset(
        &self,
        id: String,
        title: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let question = confirm(
            window,
            &format!("移除「{title}」？"),
            Some("已绑定的快捷菜单需要重新选择预设。启用同步后，这项更改也会同步。"),
            &["取消", "移除"],
            cx,
        );
        let shared = self.shared.clone();
        cx.spawn(async move |_, cx| {
            if question.await == Ok(1) {
                shared.update(cx, |s, cx| {
                    if let Err(e) = s.save_preset(id, None, false, cx) {
                        s.message = e;
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn preset_form(&self, ed: &Editor, cx: &mut Context<Self>) -> AnyElement {
        let busy = self.shared.read(cx).library_busy;
        let mut form = div()
            .max_w(px(800.))
            .mx_auto()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .min_w(px(170.))
                            .flex_1()
                            .child(Input::new(&ed.title).disabled(busy)),
                    )
                    .child(
                        Button::new("preset-cancel")
                            .ghost()
                            .label("取消")
                            .disabled(busy)
                            .on_click(cx.listener(|t, _, w, cx| {
                                t.preset_editor = None;
                                w.focus(&t.focus, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("preset-save")
                            .primary()
                            .label("保存预设")
                            .disabled(busy)
                            .on_click(cx.listener(|t, _, _, cx| {
                                if let Err(e) = t.store_preset(cx) {
                                    t.shared.update(cx, |s, cx| {
                                        s.message = e;
                                        cx.notify();
                                    });
                                }
                            })),
                    ),
            );
        match &ed.fields {
            Fields::Extract(fields) => {
                form = form
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child("勾选要固定的设置，其他选项随全局设置变化。"),
                    )
                    .child(fields.clone());
            }
            Fields::Create {
                codec,
                template,
                group,
            } => {
                let index = GROUPS.iter().position(|v| v == group).unwrap_or(0);
                form = form
                    .child(row(
                        "分组",
                        choose(
                            "preset-group",
                            GROUP_NAMES[index],
                            GROUP_NAMES.iter().map(|v| v.to_string()).collect(),
                            Some(index),
                            cx,
                            |t, i, _, _| {
                                if let Some(Editor {
                                    fields: Fields::Create { group, .. },
                                    ..
                                }) = &mut t.preset_editor
                                {
                                    *group = GROUPS[i];
                                }
                            },
                        ),
                        cx,
                    ))
                    .child(row("名称模板", Input::new(template), cx))
                    .child(
                        div()
                            .pl(px(86.))
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("{name} 名称 · {index} 序号 · {format} 格式"),
                    )
                    .child(codec.clone());
            }
        }
        form.into_any_element()
    }

    pub(super) fn presets(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.shared.read(cx);
        let Some(config) = state.config.as_ref().map(|s| &s.resolved.values) else {
            return empty_state("设置暂不可用", "请检查配置文件。", cx).into_any_element();
        };
        if self
            .preset_editor
            .as_ref()
            .and_then(|ed| ed.saved.as_ref())
            .is_some_and(|(k, p)| !state.library_busy && config.presets.get(k) == Some(p))
        {
            self.preset_editor = None;
        }
        if let Some(editor) = self.preset_editor.as_ref() {
            return self.preset_form(editor, cx);
        }
        let all = config.available_presets();
        let custom = config
            .presets
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let muted = cx.theme().muted_foreground;
        let mut content = div().flex().flex_col().max_w(px(860.)).mx_auto().gap_2();
        for (i, action, label) in [
            (0usize, PresetAction::Extract, "解压预设"),
            (1, PresetAction::Create, "压缩预设"),
        ] {
            content = content.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .mt_2()
                    .child(
                        div()
                            .text_base()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(label),
                    )
                    .child(
                        Button::new(("new-preset", i))
                            .small()
                            .outline()
                            .icon(IconName::Plus)
                            .label("新建")
                            .on_click(cx.listener(move |t, _, w, cx| {
                                t.edit_preset(
                                    None,
                                    if action == PresetAction::Create {
                                        Preset::create("", "zip", Some(5))
                                    } else {
                                        Preset::extract("", [])
                                    },
                                    w,
                                    cx,
                                )
                            })),
                    ),
            );
            for (n, (key, p)) in all
                .iter()
                .enumerate()
                .filter(|(_, (_, p))| p.action == action)
            {
                let own = custom.contains(key);
                let id = key.clone();
                let title = p.title(key).to_owned();
                let cloned = p.clone();
                let display = title.clone();
                content = content.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_1()
                        .py_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            Icon::new(if i == 0 {
                                IconName::PackageOpen
                            } else {
                                IconName::Archive
                            })
                            .size(px(19.))
                            .text_color(muted),
                        )
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_1()
                                .min_w_0()
                                .flex_1()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .text_sm()
                                        .child(title.clone())
                                        .when(!own, |d| {
                                            d.child(div().text_xs().text_color(muted).child("内置"))
                                        }),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted)
                                        .text_ellipsis()
                                        .child(summary(p)),
                                ),
                        )
                        .when(own, |d| {
                            let key = key.clone();
                            let p = p.clone();
                            d.child(
                                Button::new(("edit-preset", n))
                                    .small()
                                    .ghost()
                                    .label("编辑")
                                    .tooltip(format!("预设标识：{key}"))
                                    .on_click(cx.listener(move |t, _, w, cx| {
                                        t.edit_preset(Some(key.clone()), p.clone(), w, cx)
                                    })),
                            )
                        })
                        .child(
                            Button::new(("clone-preset", n))
                                .small()
                                .ghost()
                                .icon(IconName::Copy)
                                .label("复制")
                                .on_click(cx.listener(move |t, _, w, cx| {
                                    let mut copy = cloned.clone();
                                    copy.label = format!("{display} 副本");
                                    t.edit_preset(None, copy, w, cx);
                                })),
                        )
                        .when(own, |d| {
                            d.child(
                                Button::new(("delete-preset", n))
                                    .small()
                                    .ghost()
                                    .icon(IconName::Trash)
                                    .tooltip("移除预设")
                                    .on_click(cx.listener(move |t, _, w, cx| {
                                        t.delete_preset(id.clone(), title.clone(), w, cx)
                                    })),
                            )
                        }),
                );
            }
        }
        content.into_any_element()
    }

    fn pick_preset(&self, name: String, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("解压".into()),
        });
        let shared = self.shared.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                shared.update(cx, |s, cx| {
                    let resolved = s.config.as_ref().map(|snap| snap.resolved.clone());
                    if let Some(mut r) = resolved {
                        match r.apply_preset(&name, PresetAction::Extract) {
                            Ok(_) => s.submit(JobRequest {
                                operation: TaskOperation::Extract,
                                paths,
                                settings: TaskSettings::default(),
                                resolved: Some(r),
                            }),
                            Err(e) => s.message = format!("解压预设不可用：{e}"),
                        }
                    } else {
                        s.message = "请先解决设置中的错误".into();
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
    pub(super) fn extract_presets(&self, cx: &Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let all = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.resolved.values.available_presets())
            .unwrap_or_default();
        Button::new("extract-presets")
            .ghost()
            .icon(IconName::ChevronDown)
            .tooltip("使用解压预设…")
            .dropdown_menu(move |mut menu, _, _| {
                for (key, preset) in all
                    .iter()
                    .filter(|(_, p)| p.action == PresetAction::Extract)
                {
                    let weak = weak.clone();
                    let key = key.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{}…", preset.title(&key))).on_click(
                            move |_, _, cx| {
                                let _ = weak.update(cx, |t, cx| t.pick_preset(key.clone(), cx));
                            },
                        ),
                    );
                }
                let weak = weak.clone();
                menu.separator()
                    .item(PopupMenuItem::new("管理预设…").on_click(move |_, _, cx| {
                        let _ = weak.update(cx, |t, cx| t.page(Page::Presets, cx));
                    }))
            })
            .into_any_element()
    }
}
