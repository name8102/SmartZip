//! Configuration editor backed by the shared configuration schema.
use crate::{
    library::ConfigSnapshot,
    settings_fields::{Field, Kind, SECTIONS},
};
use gpui::base::Disableable;
use gpui::component::{
    button::{Button, ButtonVariants},
    checkbox::Checkbox,
    input::{Input, InputState, Textarea, TextareaState},
    select::{Select, SelectState},
    switch::Switch,
    tab::{Tab, TabBar},
    ActiveTheme, IndexPath, Sizable,
};
use gpui::Focusable;
use gpui::{
    div, prelude::*, App, AppContext, Context, Entity, IntoElement, Render, SharedString, Window,
};

struct Draft {
    field: &'static Field,
    original: String,
    value: String,
    input: Option<Entity<InputState>>,
    patterns: Option<Entity<TextareaState>>,
    select: Option<Entity<SelectState<Vec<SharedString>>>>,
    reset: bool,
    origin: String,
    explanation: Option<String>,
}

pub struct ConfigForm {
    fields: Vec<Draft>,
    _subscriptions: Vec<gpui::Subscription>,
    section: usize,
    pub saving: bool,
    preset: bool,
    pub(crate) search: Entity<InputState>,
    backend_list: Entity<crate::config_lists::ConfigLists>,
    source_list: Entity<crate::config_lists::ConfigLists>,
}

impl ConfigForm {
    pub fn new(snapshot: &ConfigSnapshot, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let values = toml::Value::try_from(&snapshot.resolved.values)
            .expect("validated configuration is TOML serializable");
        let explanations = snapshot.resolved.explanation();
        let fields: Vec<Draft> = SECTIONS
            .iter()
            .flat_map(|section| section.fields)
            .map(|field| {
                let current = smartzip_config::value_at(&values, field.key);
                let text = match field.kind {
                    Kind::Extensions | Kind::Patterns => current
                        .and_then(toml::Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(toml::Value::as_str)
                        .collect::<Vec<_>>()
                        .join(if field.kind == Kind::Patterns {
                            "\n"
                        } else {
                            ", "
                        }),
                    Kind::Text | Kind::Choice(_) => current
                        .and_then(toml::Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    _ => current.map(ToString::to_string).unwrap_or_default(),
                };
                let input = matches!(field.kind, Kind::Text | Kind::Number | Kind::Extensions)
                    .then(|| cx.new(|cx| InputState::new(window, cx).default_value(text.clone())));
                let patterns = (field.kind == Kind::Patterns).then(|| {
                    cx.new(|cx| {
                        TextareaState::new(window, cx)
                            .auto_grow(2, 5)
                            .default_value(text.clone())
                    })
                });
                let select = if let Kind::Choice(options) = field.kind {
                    let labels: Vec<SharedString> =
                        options.iter().map(|(_, label)| (*label).into()).collect();
                    let selected = options
                        .iter()
                        .position(|(value, _)| *value == text)
                        .map(IndexPath::new);
                    Some(cx.new(|cx| SelectState::new(labels, selected, window, cx)))
                } else {
                    None
                };
                Draft {
                    field,
                    original: text.clone(),
                    value: text,
                    input,
                    patterns,
                    select,
                    reset: false,
                    origin: snapshot
                        .resolved
                        .origins
                        .get(field.key)
                        .cloned()
                        .unwrap_or_else(|| "内置默认".into()),
                    explanation: explanations.get(field.key).cloned(),
                }
            })
            .collect();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索设置…"));
        let backend_list = cx.new(|cx| {
            crate::config_lists::ConfigLists::new(&snapshot.resolved.values, true, window, cx)
        });
        let source_list = cx.new(|cx| {
            crate::config_lists::ConfigLists::new(&snapshot.resolved.values, false, window, cx)
        });
        let mut subscriptions = vec![
            cx.observe(&search, |_, _, cx| cx.notify()),
            cx.observe(&backend_list, |_, _, cx| cx.notify()),
            cx.observe(&source_list, |_, _, cx| cx.notify()),
        ];
        for field in &fields {
            if let Some(input) = &field.input {
                subscriptions.push(cx.observe(input, |_, _, cx| cx.notify()));
            }
            if let Some(input) = &field.patterns {
                subscriptions.push(cx.observe(input, |_, _, cx| cx.notify()));
            }
            if let Some(select) = &field.select {
                subscriptions.push(cx.observe(select, |_, _, cx| cx.notify()));
            }
        }
        Self {
            fields,
            section: 0,
            preset: false,
            saving: false,
            backend_list,
            source_list,
            search,
            _subscriptions: subscriptions,
        }
    }

    pub fn preset(
        snapshot: &ConfigSnapshot,
        preset: &smartzip_config::Preset,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let mut form = Self::new(snapshot, window, cx);
        form.preset = true;
        for field in &mut form.fields {
            field.reset = !preset.overrides.contains_key(field.field.key);
        }
        form
    }

    fn portable_field(f: &Field) -> bool {
        f.key.starts_with("extraction.") && smartzip_config::portable::allowed(f.key)
    }

    pub fn overrides(
        &self,
        cx: &App,
    ) -> Result<std::collections::BTreeMap<String, toml::Value>, String> {
        self.patches(cx)
            .into_iter()
            .map(|(key, text)| {
                let label = self
                    .fields
                    .iter()
                    .find(|f| f.field.key == key)
                    .map(|f| f.field.label)
                    .unwrap_or("设置");
                let value = text
                    .as_deref()
                    .unwrap_or_default()
                    .parse::<toml::Value>()
                    .map_err(|_| format!("「{label}」的值无效，请修正或取消勾选"))?;
                Ok((key, value))
            })
            .collect()
    }

    /// TOML text is validated by the shared persistence layer, including invalid numeric input.
    pub fn focus_search(&self, window: &mut Window, cx: &mut App) {
        self.search.read(cx).focus_handle(cx).focus(window, cx);
    }
    pub fn patches(&self, cx: &App) -> Vec<(String, Option<String>)> {
        self.fields
            .iter()
            .filter_map(|draft| {
                if draft.field.kind == Kind::ReadOnly
                    || self.preset && (draft.reset || !Self::portable_field(draft.field))
                {
                    return None;
                }
                if draft.reset {
                    return Some((draft.field.key.into(), None));
                }
                let value = if draft.field.kind == Kind::List {
                    let backends = draft.field.key == "backends.installations";
                    (if backends {
                        &self.backend_list
                    } else {
                        &self.source_list
                    })
                    .read(cx)
                    .value(cx)
                } else if let Some(input) = &draft.patterns {
                    input.read(cx).value().to_string()
                } else if let (Kind::Choice(options), Some(select)) =
                    (draft.field.kind, &draft.select)
                {
                    select
                        .read(cx)
                        .selected_index(cx)
                        .and_then(|index| options.get(index.row))
                        .map(|(value, _)| (*value).to_owned())
                        .unwrap_or_else(|| draft.original.clone())
                } else {
                    draft
                        .input
                        .as_ref()
                        .map(|input| input.read(cx).value().to_string())
                        .unwrap_or_else(|| draft.value.clone())
                };
                if !self.preset && value == draft.original {
                    return None;
                }
                let encoded = encode_edit(draft.field.kind, value);
                Some((draft.field.key.into(), encoded))
            })
            .collect()
    }

    fn row(&self, index: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let draft = &self.fields[index];
        let field = draft.field;
        let locked = self.saving || self.preset && draft.reset;
        let editor = if draft.reset && !self.preset {
            div()
                .text_base()
                .text_color(cx.theme().muted_foreground)
                .child("保存后恢复继承值")
                .into_any_element()
        } else {
            match field.kind {
                Kind::List => {
                    let list = if field.key == "backends.installations" {
                        &self.backend_list
                    } else {
                        &self.source_list
                    };
                    list.update(cx, |list, _| list.saving = self.saving);
                    list.clone().into_any_element()
                }
                Kind::Bool => Switch::new(("setting-switch", index))
                    .accessibility_label(field.label)
                    .disabled(locked)
                    .checked(draft.value == "true")
                    .on_change(cx.listener(move |this, checked: &bool, _, cx| {
                        this.fields[index].value = checked.to_string();
                        cx.notify();
                    }))
                    .into_any_element(),
                Kind::Choice(_) => Select::new(
                    draft
                        .select
                        .as_ref()
                        .expect("choice field has select state"),
                )
                .disabled(locked)
                .into_any_element(),
                Kind::Patterns => Textarea::new(draft.patterns.as_ref().unwrap())
                    .disabled(locked)
                    .into_any_element(),
                Kind::Text | Kind::Number | Kind::Extensions => Input::new(
                    draft
                        .input
                        .as_ref()
                        .expect("editable text field has an input"),
                )
                .disabled(locked)
                .into_any_element(),
                Kind::ReadOnly => div()
                    .text_base()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{} · 暂不可用", draft.value))
                    .into_any_element(),
            }
        };
        let (inline_editor, list_editor) = if field.kind == Kind::List {
            (None, Some(editor))
        } else {
            (Some(editor), None)
        };
        let help = format!(
            "{}\n{} · 来源：{}{}",
            field.help,
            field.key,
            draft.origin,
            draft
                .explanation
                .as_ref()
                .map(|text| format!("\n{text}"))
                .unwrap_or_default(),
        );
        div()
            .py_2()
            .flex()
            .flex_col()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border.opacity(0.72))
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_3()
                    .when(self.preset, |d| {
                        d.child(
                            Checkbox::new(("preset-field", index))
                                .accessibility_label(format!("覆盖{}", field.label))
                                .checked(!draft.reset)
                                .disabled(self.saving)
                                .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                    this.fields[index].reset = !*checked;
                                    cx.notify();
                                })),
                        )
                    })
                    .child(
                        div()
                            .min_w(gpui::px(150.))
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .id(("field-caption", index))
                                    .text_sm()
                                    .font_weight(gpui::FontWeight::MEDIUM)
                                    .text_color(if locked {
                                        cx.theme().muted_foreground
                                    } else {
                                        cx.theme().foreground
                                    })
                                    .child(field.label)
                                    .tooltip(move |w, cx| {
                                        gpui::component::tooltip::Tooltip::new(help.clone())
                                            .build(w, cx)
                                    }),
                            )
                            .when(!self.preset && !field.help.is_empty(), |d| {
                                d.child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(field.help),
                                )
                            }),
                    )
                    .when_some(inline_editor, |row, editor| {
                        if field.kind == Kind::Bool {
                            row.child(editor)
                        } else {
                            row.child(
                                div()
                                    .min_w(gpui::px(148.))
                                    .flex_1()
                                    .max_w(gpui::px(360.))
                                    .child(editor),
                            )
                        }
                    })
                    .when(!self.preset && field.kind != Kind::ReadOnly, |row| {
                        row.child(div().w(gpui::px(54.)).flex().justify_end().when(
                            draft.reset
                                || !matches!(
                                    draft.origin.as_str(),
                                    smartzip_config::DEFAULTS_ORIGIN | "内置默认"
                                ),
                            |d| {
                                d.child(
                                    Button::new(("setting-reset", index))
                                        .ghost()
                                        .xsmall()
                                        .disabled(self.saving)
                                        .label(if draft.reset { "撤销" } else { "重置" })
                                        .tooltip("移除此项覆盖，恢复继承值")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.fields[index].reset = !this.fields[index].reset;
                                            cx.notify();
                                        })),
                                )
                            },
                        ))
                    }),
            )
            // The ordered editors need the full content width.
            .when_some(list_editor, |row, editor| row.child(editor))
    }
}

impl Render for ConfigForm {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let query = self.search.read(cx).value().to_lowercase();
        let dirty = self.patches(cx).len();
        let choices = SECTIONS
            .iter()
            .enumerate()
            .filter(|(_, section)| !self.preset || section.fields.iter().any(Self::portable_field))
            .collect::<Vec<_>>();
        let selected = choices.get(self.section).map(|(i, _)| *i).unwrap_or(0);
        let offset: usize = SECTIONS[..selected].iter().map(|s| s.fields.len()).sum();
        let visible = self
            .fields
            .iter()
            .enumerate()
            .filter(|(i, d)| {
                if self.preset && !Self::portable_field(d.field) {
                    return false;
                }
                if query.is_empty() {
                    (offset..offset + SECTIONS[selected].fields.len()).contains(i)
                } else {
                    format!("{} {} {}", d.field.label, d.field.key, d.field.help)
                        .to_lowercase()
                        .contains(&query)
                }
            })
            .map(|(i, _)| i)
            .collect::<Vec<_>>();
        div()
            .flex()
            .flex_col()
            .w_full()
            .when(!self.preset, |d| d.min_h_0().flex_1())
            .when(self.preset || dirty > 0, |d| {
                d.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .py_1()
                        .flex_shrink_0()
                        .when(self.preset, |d| {
                            d.child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .child(Input::new(&self.search).cleanable(true)),
                            )
                        })
                        .child(
                            div()
                                .text_sm()
                                .text_color(if self.preset {
                                    cx.theme().muted_foreground
                                } else {
                                    cx.theme().primary
                                })
                                .child(if self.preset {
                                    format!("覆盖 {dirty} 项")
                                } else {
                                    format!("{dirty} 项未保存")
                                }),
                        ),
                )
            })
            .when(query.is_empty(), |d| {
                d.child(
                    TabBar::new("config-sections")
                        .underline()
                        .menu(true)
                        .selected_index(self.section)
                        .children(choices.iter().map(|(_, s)| Tab::new().label(s.label)))
                        .on_click(cx.listener(|t, i: &usize, _, cx| {
                            t.section = *i;
                            cx.notify();
                        })),
                )
            })
            .when(visible.is_empty(), |d| {
                d.child(
                    div()
                        .py_5()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("没有匹配的设置"),
                )
            })
            .child(
                div()
                    .id(("config-rows", selected))
                    .when(!self.preset, |d| d.flex_1().min_h_0().overflow_y_scroll())
                    .children(
                        visible
                            .into_iter()
                            .map(|i| self.row(i, cx))
                            .collect::<Vec<_>>(),
                    ),
            )
    }
}

fn encode_edit(kind: Kind, value: String) -> Option<String> {
    match kind {
        Kind::Text | Kind::Number if value.trim().is_empty() => None,
        Kind::Text | Kind::Choice(_) => Some(toml::Value::String(value).to_string()),
        Kind::Patterns => Some(
            toml::Value::Array(
                value
                    .lines()
                    .filter(|s| !s.trim().is_empty())
                    .map(|s| toml::Value::String(s.into()))
                    .collect(),
            )
            .to_string(),
        ),
        Kind::Extensions => Some(
            toml::Value::Array(
                value
                    .split([',', '，'])
                    .map(|s| s.trim().trim_start_matches('.'))
                    .filter(|s| !s.is_empty())
                    .map(|s| toml::Value::String(s.to_ascii_lowercase()))
                    .collect(),
            )
            .to_string(),
        ),
        _ => Some(value),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edits_preserve_types_and_invalid_input_for_validation() {
        assert_eq!(encode_edit(Kind::Text, "  ".into()), None);
        assert_eq!(encode_edit(Kind::Number, "  ".into()), None);
        assert_eq!(
            encode_edit(Kind::Number, "not-a-number".into()),
            Some("not-a-number".into())
        );
        let path = "a \"quoted\" directory\\output";
        let encoded = encode_edit(Kind::Text, path.into()).unwrap();
        let parsed = encoded.parse::<toml::Value>().unwrap();
        assert_eq!(parsed.as_str(), Some(path));
    }
}
