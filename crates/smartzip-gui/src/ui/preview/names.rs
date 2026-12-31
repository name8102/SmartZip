use super::*;
use smartzip_archive::zip_names::{NameCatalog, NamePreview};
use smartzip_core::NameRules;
use smartzip_encoding::NameTransform;

pub(super) struct Panel {
    names: Arc<NameCatalog>,
    samples: Vec<u32>,
    index: u32,
    selected: Vec<u32>,
    local: bool,
    explore: bool,
    rules: NameRules,
    previous: Vec<NameRules>,
    preview: Option<NamePreview>,
}
impl Panel {
    fn sample(&mut self, index: u32) {
        self.index = index;
        let search = if self.explore {
            smartzip_encoding::Search::Explore
        } else {
            smartzip_encoding::Search::Suggested
        };
        self.preview = self.names.preview(index, &self.rules, search).ok()
    }
    pub fn follow(&mut self, nav: &Navigation) {
        self.selected = nav
            .selected_members(false)
            .into_iter()
            .filter_map(|i| i.try_into().ok())
            .collect();
        let current = nav
            .current()
            .and_then(|id| nav.catalog.get(id).index())
            .and_then(|index| index.try_into().ok());
        let i = current.or_else(|| self.selected.first().copied());
        let likely = i.filter(|&i| self.local || self.names.raw(i).is_some_and(|b| !b.is_ascii()));
        if let Some(i) = likely.or_else(|| self.samples.first().copied()).or(i) {
            self.sample(i)
        }
    }
    fn turn(&mut self, delta: isize) {
        if self.samples.is_empty() {
            return;
        }
        let pos = self
            .samples
            .iter()
            .position(|i| *i == self.index)
            .unwrap_or(0);
        let pos = (pos as isize + delta).rem_euclid(self.samples.len() as isize) as usize;
        self.local = false;
        self.sample(self.samples[pos]);
    }
}

#[derive(Clone)]
enum Rule {
    Use(NameTransform),
    Auto,
    AllAuto,
    Back,
}

impl ArchivePane {
    pub(super) fn can_decode(&self) -> bool {
        self.sheet
            .session
            .as_ref()
            .is_some_and(|s| s.listing().format == Some(smartzip_core::ArchiveFormat::Zip))
    }
    pub(super) fn names_button(&self, cx: &mut Context<Self>) -> Button {
        let choice = if self.sheet.names.is_some() {
            "关闭编码"
        } else {
            "名称编码"
        };
        Button::new("encoding")
            .ghost()
            .small()
            .label(choice)
            .tooltip("对比编码与修复乱码")
            .when(self.sheet.names.is_some(), |b| b.bg(cx.theme().secondary))
            .on_click(cx.listener(|t, _, w, cx| {
                t.focus(w, cx);
                t.toggle_names(cx)
            }))
    }
    pub(super) fn toggle_names(&mut self, cx: &mut Context<Self>) {
        if self.sheet.names.take().is_some() {
            self.selected(false, cx);
            return;
        }
        if self.require_saved(cx) {
            return;
        }
        let Some(session) = self.sheet.session.clone() else {
            return;
        };
        self.background(
            "正在分析名称…",
            cx,
            |cancel| async move {
                tokio::task::spawn_blocking(move || {
                    let names = session.name_catalog().map_err(|e| e.to_string())?;
                    if cancel.is_cancelled() {
                        return Err("已取消".to_string());
                    }
                    Ok(Panel {
                        samples: names.representative(12),
                        index: 0,
                        selected: vec![],
                        rules: session.name_rules(),
                        local: false,
                        explore: false,
                        names,
                        preview: None,
                        previous: vec![],
                    })
                })
                .await
                .map_err(|e| e.to_string())?
            },
            |t, mut panel, cx| {
                panel.follow(&t.sheet.nav);
                t.sheet.names = Some(panel);
                t.selected(false, cx);
            },
        )
    }
    fn choose_rule(&mut self, action: Rule, cx: &mut Context<Self>) {
        let Some(panel) = self.sheet.names.as_ref() else {
            return;
        };
        let Some(session) = self.sheet.session.clone() else {
            return;
        };
        let mut rules = panel.rules.clone();
        let back = matches!(&action, Rule::Back);
        let local = panel.local;
        match action {
            Rule::AllAuto => rules = NameRules::default(),
            Rule::Back => {
                let Some(old) = panel.previous.last() else {
                    return;
                };
                rules = old.clone()
            }
            Rule::Auto if local => {
                for index in &panel.selected {
                    rules.overrides.remove(index);
                }
            }
            Rule::Auto => rules.default = None,
            Rule::Use(NameTransform::Decode { encoding }) if !local => {
                rules.default = Some(encoding)
            }
            Rule::Use(change) => {
                if local {
                    for index in &panel.selected {
                        rules.overrides.insert(*index, change.clone());
                    }
                } else {
                    rules.overrides.insert(panel.index, change);
                }
            }
        }
        if rules == panel.rules {
            return;
        }
        self.background(
            "正在更新目录…",
            cx,
            |cancel| async move {
                tokio::task::spawn_blocking(move || {
                    let session = session.with_name_rules(rules.clone()).map_err(|_| {
                        "这项规则无法无损处理全部目标。可改为“仅所选”，或选择其他编码。".to_string()
                    })?;
                    if cancel.is_cancelled() {
                        return Err("已取消".into());
                    }
                    let files = crate::archive_browser::files(session.listing());
                    Ok((Arc::new(session), files, rules))
                })
                .await
                .map_err(|e| e.to_string())?
            },
            move |t, (reader, files, rules), cx| {
                if let Some(names) = &mut t.sheet.names {
                    if back {
                        names.previous.pop();
                    } else {
                        if names.previous.len() >= 8 {
                            names.previous.remove(0);
                        }
                        names.previous.push(names.rules.clone())
                    }
                    names.rules = rules;
                }
                t.sheet.nav.replace_catalog(files.clone());
                t.sheet.base = files;
                t.sheet.session = Some(reader);
                t.sheet.cache.clear(cx);
                t.selected(false, cx)
            },
        )
    }
    pub(super) fn names_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(p) = &self.sheet.names else {
            return div().into_any_element();
        };
        let mut pane = div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .border_l_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(px(32.))
                    .px_2()
                    .flex_shrink_0()
                    .child(div().flex_1().font_weight(gpui::FontWeight::MEDIUM).child(
                        if self.sheet.view.encoding.is_empty() || self.sheet.view.encoding == "auto"
                        {
                            "名称编码".to_string()
                        } else {
                            format!("名称编码 · {}", self.sheet.view.encoding)
                        },
                    ))
                    .child(
                        tool("undo-codec", IconName::Undo2, "撤销编码更改")
                            .disabled(p.previous.is_empty())
                            .on_click(cx.listener(|t, _, _, cx| t.choose_rule(Rule::Back, cx))),
                    )
                    .child(
                        tool("close-codec", IconName::X, "关闭")
                            .on_click(cx.listener(|t, _, _, cx| t.toggle_names(cx))),
                    ),
            );
        let mut scope = div().flex().items_center().gap_2().px_2().py_1();
        for (local, title) in [
            (false, "整个归档".to_string()),
            (true, format!("仅所选（{}）", p.selected.len())),
        ] {
            scope = scope.child(
                Button::new(("scope", local as usize))
                    .small()
                    .label(title)
                    .when(local == p.local, |b| b.primary())
                    .disabled(local && p.selected.is_empty())
                    .on_click(cx.listener(move |t, _, _, cx| {
                        if let Some(panel) = &mut t.sheet.names {
                            panel.local = local;
                            panel.follow(&t.sheet.nav)
                        }
                        cx.notify()
                    })),
            )
        }
        pane = pane.child(scope);
        let selected = p.rules.default.as_deref().unwrap_or("自动");
        let current = format!("{}  ·  {} 个局部修正", selected, p.rules.overrides.len());
        pane = pane.child(
            div()
                .px_3()
                .py_1()
                .text_sm()
                .text_color(cx.theme().muted_foreground)
                .child(current),
        );
        let Some(preview) = &p.preview else {
            return pane
                .child(div().p_3().child("没有可预览的名称"))
                .into_any_element();
        };
        let mut list = div()
            .id("codecs")
            .min_h_0()
            .flex_1()
            .overflow_y_scroll()
            .p_2();
        let step = |next| {
            tool(
                if next { "next-sample" } else { "prev-sample" },
                if next {
                    IconName::ChevronRight
                } else {
                    IconName::ChevronLeft
                },
                "切换代表性样本",
            )
            .on_click(cx.listener(move |t, _, _, cx| {
                if let Some(panel) = &mut t.sheet.names {
                    panel.turn(if next { 1 } else { -1 })
                }
                cx.notify()
            }))
        };
        list = list
            .child(
                div()
                    .flex()
                    .items_center()
                    .px_1()
                    .child(div().flex_1().text_sm().child(format!(
                        "样本  ·  {}  {:.0}%",
                        preview.encoding,
                        preview.confidence * 100.
                    )))
                    .when(!p.local && p.samples.len() > 1, |el| {
                        el.child(step(false)).child(step(true))
                    }),
            )
            .child(
                div().p_1().font_weight(gpui::FontWeight::MEDIUM).child(
                    preview
                        .selected
                        .clone()
                        .unwrap_or_else(|| preview.automatic.clone()),
                ),
            );
        let row = |i: usize, label: String, name: String, rule: Rule, active: bool| {
            div()
                .id(("candidate", i))
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(px(5.))
                .cursor_pointer()
                .when(active, |e| e.bg(cx.theme().sidebar_accent))
                .hover(|e| e.bg(cx.theme().secondary))
                .on_click(cx.listener(move |t, _, _, cx| t.choose_rule(rule.clone(), cx)))
                .child(div().text_sm().text_color(cx.theme().primary).child(label))
                .child(div().text_sm().whitespace_normal().child(name))
        };
        let auto = p.rules.default.is_none() && !p.rules.overrides.contains_key(&p.index);
        list = list.child(row(
            0,
            "自动判断".into(),
            preview.automatic.clone(),
            Rule::Auto,
            auto,
        ));
        for (i, c) in preview.candidates.iter().enumerate() {
            let NameTransform::Decode { encoding } = &c.transform else {
                continue;
            };
            let active = if p.local {
                p.rules.overrides.get(&p.index) == Some(&c.transform)
            } else {
                p.rules.default.as_ref() == Some(encoding)
            };
            list = list.child(row(
                i + 1,
                encoding.clone(),
                c.name.clone(),
                Rule::Use(c.transform.clone()),
                active,
            ))
        }
        if preview.damage == smartzip_encoding::Damage::Lossy {
            list = list.child(
                div()
                    .px_1()
                    .text_sm()
                    .child("含替换字符，需从原始字节重读。"),
            );
        } else if !preview.automatic.is_ascii() {
            list = list.child(
                Button::new("more-repairs")
                    .small()
                    .ghost()
                    .label(if p.explore {
                        "仅显示疑似乱码修复"
                    } else {
                        "比较全部可逆修复"
                    })
                    .on_click(cx.listener(|t, _, _, cx| {
                        if let Some(panel) = &mut t.sheet.names {
                            panel.explore = !panel.explore;
                            panel.sample(panel.index)
                        }
                        cx.notify()
                    })),
            );
        }
        if !preview.repairs.is_empty() {
            list = list.child(div().px_1().mt_2().text_sm().child(if p.local {
                "可逆修复 · 仅所选"
            } else {
                "可逆修复 · 仅此样本"
            }));
            for (i, c) in preview.repairs.iter().enumerate() {
                let NameTransform::Repair { from, to } = &c.transform else {
                    continue;
                };
                list = list.child(row(
                    i + 128,
                    format!("{from} → {to}"),
                    c.name.clone(),
                    Rule::Use(c.transform.clone()),
                    p.rules.overrides.get(&p.index) == Some(&c.transform),
                ))
            }
        }
        pane.child(list)
            .child(
                div()
                    .p_2()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child("点击示例即更改浏览和提取名称，不会改写原件。"),
            )
            .when(!p.rules.is_auto(), |e| {
                e.child(
                    Button::new("reset-names")
                        .small()
                        .ghost()
                        .label("全部恢复自动")
                        .on_click(cx.listener(|t, _, _, cx| t.choose_rule(Rule::AllAuto, cx))),
                )
            })
            .into_any_element()
    }
}
