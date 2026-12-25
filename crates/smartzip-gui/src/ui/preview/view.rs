use super::*;
use gpui::{rgb, rgba, Div, FontWeight};

use crate::glyphs;
fn date(timestamp: Option<i64>) -> String {
    timestamp
        .and_then(|t| chrono::DateTime::from_timestamp(t, 0))
        .map(|v| {
            v.with_timezone(&chrono::Local)
                .format("%Y-%m-%d")
                .to_string()
        })
        .unwrap_or_else(|| "—".into())
}
fn separator(cx: &App) -> Div {
    div()
        .mx_1()
        .h(px(18.))
        .w(px(1.))
        .bg(cx.theme().border)
        .flex_shrink_0()
}
fn detail(label: &'static str, value: String, cx: &App) -> Div {
    div()
        .flex()
        .items_center()
        .gap_3()
        .w_full()
        .py_1()
        .child(div().text_color(cx.theme().muted_foreground).child(label))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_right()
                .text_ellipsis()
                .child(value),
        )
}

impl ArchivePane {
    fn toolbar(&self, wide: bool, cx: &mut Context<Self>) -> AnyElement {
        let nav = &self.sheet.nav;
        let selected = nav.current().is_some();
        let can_back = nav.can_back() || !self.parents.is_empty();
        let can_up = nav.location.directory != ROOT
            || !self.parents.is_empty()
            || nav.location.flat
            || !nav.location.query.is_empty();
        let is_folder = nav
            .current()
            .is_some_and(|id| nav.catalog.get(id).directory);
        div()
            .flex()
            .items_center()
            .w_full()
            .h(px(42.))
            .px_2()
            .flex_shrink_0()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                tool("tree", IconName::PanelLeftOpen, "目录树").on_click(cx.listener(
                    |this, _, _, cx| {
                        this.tree = !this.tree;
                        cx.notify()
                    },
                )),
            )
            .child(
                tool("back", IconName::ChevronLeft, "后退")
                    .disabled(!can_back)
                    .on_click(cx.listener(|this, _, w, cx| this.back(false, w, cx))),
            )
            .child(
                tool("next", IconName::ChevronRight, "前进")
                    .disabled(!nav.can_forward())
                    .on_click(cx.listener(|this, _, w, cx| this.back(true, w, cx))),
            )
            .child(
                tool("up", IconName::ArrowUp, "上一级")
                    .disabled(!can_up)
                    .on_click(cx.listener(|this, _, w, cx| this.parent(w, cx))),
            )
            .child(separator(cx))
            .child(
                tool(
                    "extract-selection",
                    IconName::PackageOpen,
                    "提取所选项目到…",
                )
                .label("提取…")
                .disabled(!selected)
                .on_click(cx.listener(|this, _, _, cx| this.extract_selection(cx))),
            )
            .child(
                tool(
                    "copy-files",
                    IconName::Copy,
                    "复制文件 · 准备好后可粘贴或拖到文件管理器",
                )
                .when(wide, |b| b.label("复制文件"))
                .disabled(!selected || self.action.is_some())
                .on_click(cx.listener(|this, _, _, cx| this.copy_files(cx))),
            )
            .child(
                tool("quicklook", IconName::Eye, "快速查看 · 空格")
                    .when(wide, |b| b.label("快速查看"))
                    .disabled(!selected || is_folder)
                    .on_click(cx.listener(|this, _, w, cx| this.expand(true, w, cx))),
            )
            .when(self.can_edit(), |el| el.child(self.edit_menu(cx)))
            .when(wide && self.can_decode(), |e| {
                e.child(self.names_button(cx))
            })
            .child(self.more(cx))
            .child(div().flex_1())
            .child(
                tool("list", IconName::List, "列表")
                    .when(!self.grid, |b| b.bg(cx.theme().secondary))
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.grid = false;
                        this.columns = 1;
                        this.focus(w, cx);
                        this.selected(false, cx)
                    })),
            )
            .child(
                tool("grid", IconName::Grid2x2, "缩略图")
                    .when(self.grid, |b| b.bg(cx.theme().secondary))
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.grid = true;
                        this.focus(w, cx);
                        this.selected(false, cx)
                    })),
            )
            .child(
                tool("inspector", IconName::PanelRight, "显示或隐藏预览")
                    .when(self.preview, |b| b.bg(cx.theme().secondary))
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.preview = !this.preview;
                        this.focus(w, cx);
                        this.selected(false, cx)
                    })),
            )
            .child(
                div().ml_2().w(px(if wide { 194. } else { 132. })).child(
                    Input::new(&self.search)
                        .small()
                        .cleanable(true)
                        .prefix(Icon::new(IconName::Search).size(px(13.))),
                ),
            )
            .into_any_element()
    }

    fn folders(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.sheet.nav.tree.len();
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(cx.theme().sidebar)
            .border_r_1()
            .border_color(cx.theme().border)
            .pt_2()
            .child(
                div()
                    .px_3()
                    .py_1()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("归档目录"),
            )
            .child(
                gpui::uniform_list(
                    "folders",
                    rows,
                    cx.processor(|this, range: std::ops::Range<usize>, _, cx| {
                        let nav = &this.sheet.nav;
                        range
                            .map(|i| {
                                let (id, depth) = nav.tree[i];
                                let node = nav.catalog.get(id);
                                let expandable = id != ROOT
                                    && node
                                        .children
                                        .first()
                                        .is_some_and(|&i| nav.catalog.get(i).directory);
                                let open = nav.expanded.contains(&id);
                                let selected = !nav.location.flat && nav.location.directory == id;
                                let label = if id == ROOT {
                                    this.sheet.view.name()
                                } else {
                                    node.name.to_string()
                                };
                                div().h(px(28.)).px_1().child(
                                    div()
                                        .id(("folder", id))
                                        .map(|el| drag::folder(el, id, cx))
                                        .h_full()
                                        .px_1()
                                        .rounded(px(5.))
                                        .flex()
                                        .items_center()
                                        .gap_1()
                                        .pl(px((depth.min(10) * 13) as f32))
                                        .when(selected, |e| {
                                            e.bg(if cx.theme().is_dark() {
                                                rgba(0xffffff18)
                                            } else {
                                                rgba(0x0a14231a)
                                            })
                                        })
                                        .when(!selected, |e| {
                                            e.hover(|e| e.bg(cx.theme().secondary))
                                        })
                                        .map(|e| {
                                            if expandable {
                                                e.child(
                                                    div()
                                                        .id(("branch", id))
                                                        .w(px(14.))
                                                        .child(
                                                            Icon::new(if open {
                                                                IconName::ChevronDown
                                                            } else {
                                                                IconName::ChevronRight
                                                            })
                                                            .size(px(12.)),
                                                        )
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.sheet.nav.toggle_tree(id);
                                                                cx.notify()
                                                            },
                                                        )),
                                                )
                                            } else {
                                                e.child(div().w(px(14.)))
                                            }
                                        })
                                        .child(if id == ROOT {
                                            glyphs::archive(17.)
                                        } else {
                                            glyphs::folder(17.)
                                        })
                                        .child(
                                            div().min_w_0().flex_1().text_ellipsis().child(label),
                                        )
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.visit(id, false, w, cx)
                                        })),
                                )
                            })
                            .collect()
                    }),
                )
                .w_full()
                .flex_1()
                .min_h_0(),
            )
            .child(
                div()
                    .p_2()
                    .border_t_1()
                    .border_color(cx.theme().border)
                    .child(
                        Button::new("flat")
                            .ghost()
                            .w_full()
                            .small()
                            .icon(IconName::List)
                            .label("全部文件")
                            .when(self.sheet.nav.location.flat, |b| b.bg(cx.theme().accent))
                            .on_click(cx.listener(|this, _, w, cx| this.visit(ROOT, true, w, cx))),
                    ),
            )
            .into_any_element()
    }
    fn list(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let nav = &self.sheet.nav;
        let (columns, grid) = (self.columns, self.grid);
        let rows = nav.rows.len();
        let wide = width >= 478.;
        let medium = width >= 372.;
        let sort = nav.order;
        let mut title = div()
            .h(px(25.))
            .w_full()
            .px_2()
            .flex()
            .items_center()
            .border_b_1()
            .border_color(cx.theme().border)
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .flex_shrink_0();
        for (col, label, size, visible) in [
            (Column::Name, "名称", 0., true),
            (Column::Size, "大小", 78., true),
            (Column::Packed, "压缩后", 78., wide),
            (Column::Modified, "修改日期", 99., medium),
        ] {
            if !visible {
                continue;
            }
            let arrow = if sort.column != col {
                ""
            } else if sort.descending {
                " ↓"
            } else {
                " ↑"
            };
            title = title.child(
                div()
                    .id(("sort", col as usize))
                    .flex()
                    .items_center()
                    .px_1()
                    .h_full()
                    .when(col == Column::Name, |e| e.flex_1().min_w_0())
                    .when(col != Column::Name, |e| {
                        e.border_l_1()
                            .border_color(cx.theme().border)
                            .w(px(size))
                            .justify_end()
                    })
                    .child(format!("{label}{arrow}"))
                    .hover(|s| s.bg(cx.theme().accent))
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.sheet.nav.sort(col);
                        this.focus(w, cx);
                        this.selected(false, cx)
                    })),
            );
        }
        let height = if matches!(
            self.shared.read(cx).preferences.density,
            crate::preferences::Density::Compact
        ) {
            24.
        } else {
            28.
        };
        let style = RowStyle {
            height,
            text: cx.theme().foreground,
            selected_text: rgb(0xffffff).into(),
            selection: rgb(if cx.theme().is_dark() {
                0x2863ad
            } else {
                0x176cdb
            })
            .into(),
            hover: cx.theme().accent,
            stripe: Some(
                if cx.theme().is_dark() {
                    rgba(0xffffff08)
                } else {
                    rgba(0x3040580b)
                }
                .into(),
            ),
        };
        let list = gpui::uniform_list(
            if grid { "member-grid" } else { "member-list" },
            rows.div_ceil(columns),
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                if grid && range.len() > 1 {
                    this.tiles(range.clone(), cx)
                }
                let nav = &this.sheet.nav;
                range
                    .map(|row| {
                        if grid {
                            return div()
                                .flex()
                                .w_full()
                                .h(px(122.))
                                .p_1()
                                .gap_1()
                                .children((0..columns).map(|col| {
                                    let i = row * columns + col;
                                    let Some(&id) = nav.rows.get(i) else {
                                        return div().flex_1().into_any_element();
                                    };
                                    let node = nav.catalog.get(id);
                                    let selected = nav.location.selection.selected.contains(&id);
                                    let image =
                                        node.index().and_then(|k| this.sheet.cache.thumbnail(k));
                                    let picture = match image {
                                        Some(thumb) => smartzip_files::picture(thumb.clone(), 1.),
                                        _ => glyphs::file(node, 38.).into_any_element(),
                                    };
                                    div()
                                        .id(("tile", id))
                                        .map(|el| {
                                            drag::row(el, this.tab, i, id, node.directory, cx)
                                        })
                                        .flex_1()
                                        .min_w_0()
                                        .h_full()
                                        .rounded(px(6.))
                                        .flex()
                                        .flex_col()
                                        .items_center()
                                        .justify_center()
                                        .gap_1()
                                        .p_1()
                                        .when(selected, |el| {
                                            el.bg(style.selection).text_color(style.selected_text)
                                        })
                                        .when(!selected, |el| el.hover(|s| s.bg(style.hover)))
                                        .child(
                                            div()
                                                .h(px(82.))
                                                .w_full()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .child(picture),
                                        )
                                        .child(
                                            div()
                                                .w_full()
                                                .text_center()
                                                .text_ellipsis()
                                                .child(node.name.to_string()),
                                        )
                                        .on_click(cx.listener(move |this, e, w, cx| {
                                            this.click(i, e, w, cx)
                                        }))
                                        .into_any_element()
                                }))
                                .into_any_element();
                        }
                        let id = nav.rows[row];
                        let node = nav.catalog.get(id);
                        let selected = nav.location.selection.selected.contains(&id);
                        let path = nav.location.flat || !nav.location.query.is_empty();
                        let text = if path {
                            nav.catalog.path(id)
                        } else {
                            node.name.to_string()
                        };
                        let label = if node.directory {
                            "".into()
                        } else {
                            size_label(node.size())
                        };
                        let number = |value: String, width: f32| {
                            div()
                                .w(px(width))
                                .text_sm()
                                .text_right()
                                .px_1()
                                .text_ellipsis()
                                .when(!selected, |e| e.text_color(cx.theme().muted_foreground))
                                .child(value)
                        };
                        div()
                            .h(px(height))
                            .px_1()
                            .child(
                                style
                                    .row(selected, row % 2 == 1)
                                    .id(("member", id))
                                    .map(|el| drag::row(el, this.tab, row, id, node.directory, cx))
                                    .rounded(px(4.))
                                    .px_1()
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .gap_2()
                                            .px_1()
                                            .child(glyphs::file(node, 17.))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .text_ellipsis()
                                                    .child(text),
                                            )
                                            .when(node.protected(), |e| {
                                                e.child(Icon::new(IconName::Lock).size(px(12.)))
                                            }),
                                    )
                                    .child(number(label, 78.))
                                    .when(wide, |e| e.child(number(size_label(node.packed()), 78.)))
                                    .when(medium, |e| e.child(number(date(node.modified()), 99.)))
                                    .on_click(
                                        cx.listener(move |this, e, w, cx| {
                                            this.click(row, e, w, cx)
                                        }),
                                    ),
                            )
                            .into_any_element()
                    })
                    .collect()
            }),
        )
        .track_scroll(&self.sheet.scroll)
        .flex_1()
        .min_h_0()
        .w_full();
        div()
            .size_full()
            .min_w_0()
            .min_h_0()
            .flex()
            .flex_col()
            .when(!grid, |e| e.child(title))
            .map(|el| {
                if rows == 0 {
                    el.child(div().p_4().text_color(cx.theme().muted_foreground).child(
                        if nav.location.query.is_empty() {
                            "空目录"
                        } else {
                            "没有找到匹配的条目"
                        },
                    ))
                } else {
                    el.child(list)
                }
            })
            .into_any_element()
    }

    fn footer(&self, cx: &mut Context<Self>) -> AnyElement {
        let nav = &self.sheet.nav;
        let loc = &nav.location;
        let mut bar = div()
            .h(px(27.))
            .flex_shrink_0()
            .w_full()
            .flex()
            .items_center()
            .px_2()
            .text_sm()
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().muted_foreground);
        if !self.parents.is_empty() {
            bar = bar.child(
                tool("leave-archive", IconName::ChevronLeft, "返回外层归档")
                    .on_click(cx.listener(|this, _, w, cx| this.pop(w, cx))),
            );
        }
        let crumbs = std::iter::once(ROOT).chain(nav.catalog.ancestors(loc.directory));
        let trail = div()
            .flex()
            .items_center()
            .min_w_0()
            .flex_1()
            .overflow_hidden()
            .children(crumbs.map(|id| {
                let name = if id == ROOT {
                    self.sheet.view.name()
                } else {
                    nav.catalog.get(id).name.to_string()
                };
                div()
                    .id(("path", id))
                    .map(|el| drag::folder(el, id, cx))
                    .flex()
                    .items_center()
                    .gap_1()
                    .flex_shrink_0()
                    .when(id != ROOT, |e| {
                        e.child(Icon::new(IconName::ChevronRight).size(px(11.)))
                    })
                    .child(div().max_w(px(144.)).px_1().text_ellipsis().child(name))
                    .hover(|s| s.text_color(cx.theme().primary))
                    .on_click(cx.listener(move |this, _, w, cx| this.visit(id, false, w, cx)))
            }));
        bar.child(trail)
            .when_some(self.action.as_ref(), |bar, (label, _)| {
                bar.child(label.clone()).child(
                    Button::new("cancel-action")
                        .ghost()
                        .xsmall()
                        .label("取消")
                        .on_click(cx.listener(|this, _, _, _| {
                            if let Some((_, token)) = &this.action {
                                token.cancel()
                            }
                        })),
                )
            })
            .when_some(self.playback.as_ref(), |bar, p| {
                bar.child(
                    Button::new("stop-playback")
                        .ghost()
                        .xsmall()
                        .label(if p.direct {
                            "停止播放"
                        } else {
                            "停止播放并清除临时文件"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.playback = None;
                            cx.notify()
                        })),
                )
            })
            .when_some(self.latest_output.clone(), |bar, path| {
                bar.child(
                    Button::new("reveal")
                        .xsmall()
                        .label("显示输出")
                        .on_click(move |_, _, cx| cx.reveal_path(&path)),
                )
            })
            .child(
                div()
                    .min_w_0()
                    .text_ellipsis()
                    .mx_2()
                    .child(self.status.clone()),
            )
            .child(format!(
                "{} 项 · 选中 {} 项",
                nav.rows.len(),
                loc.selection.selected.len()
            ))
            .child(div().ml_4().child(if self.grid {
                "空格  快速查看"
            } else {
                "空格  快速查看     ↑↓  连续预览"
            }))
            .into_any_element()
    }

    fn paging(&self, cx: &mut Context<Self>) -> AnyElement {
        let pos = self.sheet.nav.position().unwrap_or_default();
        let count = self.sheet.nav.rows.len();
        div()
            .flex()
            .gap_1()
            .items_center()
            .justify_center()
            .child(
                tool("previous", IconName::ChevronLeft, "上一个")
                    .disabled(pos == 0)
                    .on_click(cx.listener(|this, _, _, cx| this.step(-1, false, false, cx))),
            )
            .child(format!("{} / {count}", (pos + 1).min(count)))
            .child(
                tool("next-member", IconName::ChevronRight, "下一个")
                    .disabled(pos + 1 >= count)
                    .on_click(cx.listener(|this, _, _, cx| this.step(1, false, false, cx))),
            )
            .into_any_element()
    }
    fn content(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(id) = self.sheet.nav.current() else {
            return div().child("未选择项目").into_any_element();
        };
        let n = self.sheet.nav.catalog.get(id);
        if n.directory {
            return div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .child(glyphs::folder(66.))
                .child(format!("{} 个项目", n.children.len()))
                .into_any_element();
        }
        let Some(index) = n.index() else {
            return div().into_any_element();
        };
        if let Some(issue) = &self.issue {
            return match issue {
                Issue::Password if self.allow_password => div()
                    .w_full()
                    .px_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(match self.nested_unlock {
                        Some(NestedUnlock::Header(_)) => "打开内层归档需要密码",
                        Some(NestedUnlock::Member) => "读取外层归档中的文件需要密码",
                        None => "此文件需要密码",
                    })
                    .child(Input::new(&self.password).small())
                    .child(
                        Button::new("unlock")
                            .primary()
                            .small()
                            .label("打开")
                            .on_click(cx.listener(|this, _, w, cx| this.unlock(w, cx))),
                    )
                    .into_any_element(),
                Issue::Password => div().child("当前配置已关闭密码功能").into_any_element(),
                Issue::Message(message) => div().p_3().child(message.clone()).into_any_element(),
                _ => div().into_any_element(),
            };
        }
        match self.sheet.cache.get(index) {
            Some(Content::Picture { image, .. }) => {
                smartzip_files::picture(image.clone(), self.zoom)
            }
            Some(Content::Text { kind, text, .. }) => {
                smartzip_files::document(("text", index), *kind, text.clone())
            }
            Some(Content::Media(cost)) => div()
                .flex()
                .flex_col()
                .gap_3()
                .items_center()
                .child(
                    Button::new("play")
                        .icon(IconName::Play)
                        .label("播放")
                        .on_click(cx.listener(|this, _, _, cx| this.play(cx))),
                )
                .child(div().text_sm().child(match cost {
                    smartzip_archive::session::AccessCost::Direct => "直接读取，可拖动进度",
                    _ => "先提取到临时文件，再播放",
                }))
                .into_any_element(),
            Some(Content::Container) => Button::new("nested")
                .icon(IconName::FileArchive)
                .label("进入归档")
                .on_click(cx.listener(|this, _, w, cx| this.activate(w, cx)))
                .into_any_element(),
            Some(Content::External) => Button::new("external")
                .small()
                .icon(IconName::ExternalLink)
                .label("用默认应用打开")
                .on_click(cx.listener(|this, _, _, cx| this.open_external(cx)))
                .into_any_element(),
            None => div()
                .text_color(cx.theme().muted_foreground)
                .child(if self.busy { "正在读取…" } else { "" })
                .into_any_element(),
        }
    }
    fn inspector(&self, cx: &mut Context<Self>) -> AnyElement {
        let nav = &self.sheet.nav;
        let mut root =
            div()
                .size_full()
                .flex()
                .flex_col()
                .min_h_0()
                .border_l_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .w_full()
                        .h(px(30.))
                        .px_2()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("快速查看")
                        .child(tool("hide-preview", IconName::X, "关闭预览").on_click(
                            cx.listener(|this, _, _, cx| {
                                this.preview = false;
                                this.selected(false, cx)
                            }),
                        )),
                );
        if let Some(id) = nav.current() {
            let n = nav.catalog.get(id);
            let item = n.index().and_then(|i| self.sheet.cache.get(i));
            let image = matches!(item, Some(Content::Picture { .. }));
            let subtitle = match item {
                Some(Content::Picture { width, height, .. }) => {
                    format!("{} 图像 · {width} × {height}", n.extension().to_uppercase())
                }
                Some(Content::Text {
                    encoding, clipped, ..
                }) => format!("{encoding}{}", if *clipped { " · 仅显示开头" } else { "" }),
                _ => String::new(),
            };
            let area = div()
                .id("content")
                .flex_1()
                .min_h_0()
                .mx_2()
                .flex()
                .items_center()
                .justify_center()
                .overflow_hidden()
                .when(image, |e| {
                    e.on_click(cx.listener(|this, _, w, cx| this.expand(true, w, cx)))
                })
                .child(self.content(cx));
            let mut details = div()
                .id("file-info")
                .flex()
                .flex_col()
                .gap_1()
                .overflow_y_scroll()
                .max_h(px(240.))
                .px_4()
                .pb_3()
                .child(
                    div()
                        .text_ellipsis()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(n.name.to_string()),
                )
                .when(!subtitle.is_empty(), |e| {
                    e.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(subtitle),
                    )
                })
                .child(div().h(px(1.)).my_1().bg(cx.theme().border));
            if n.parent != ROOT {
                details = details.child(detail("位置", nav.catalog.path(n.parent), cx));
            }
            if !n.directory {
                details = details
                    .child(detail("大小", size_label(n.size()), cx))
                    .child(detail("压缩后", size_label(n.packed()), cx))
                    .child(detail("修改日期", date(n.modified()), cx));
                if let Some(method) = n.entry.as_ref().and_then(|e| e.method.as_ref()) {
                    details = details.child(detail("方法", method.clone(), cx));
                }
            }
            root = root.child(area).child(self.paging(cx)).child(details)
        }
        root.into_any_element()
    }

    fn expanded_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let nav = &self.sheet.nav;
        let name = nav
            .current()
            .map(|i| nav.catalog.get(i).name.to_string())
            .unwrap_or_default();
        let pos = nav.position().unwrap_or(0);
        let image = nav
            .current()
            .and_then(|id| nav.catalog.get(id).index())
            .and_then(|i| self.sheet.cache.get(i))
            .is_some_and(|i| matches!(i, Content::Picture { .. }));
        let strip = smartzip_files::strip_range(pos, nav.rows.len(), 11);
        let bar = div()
            .h(px(39.))
            .flex_shrink_0()
            .flex()
            .gap_2()
            .items_center()
            .px_2()
            .child(
                tool("dismiss-expanded", IconName::X, "返回 · 空格")
                    .on_click(cx.listener(|this, _, w, cx| this.expand(false, w, cx))),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_ellipsis()
                    .font_weight(FontWeight::MEDIUM)
                    .child(name),
            )
            .when(image, |e| {
                e.child(
                    tool("zoom-out", IconName::ZoomOut, "缩小").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.zoom = (this.zoom / 1.25).max(1.);
                            cx.notify()
                        },
                    )),
                )
                .child(div().text_sm().child(format!("{:.0}%", self.zoom * 100.)))
                .child(
                    tool("zoom-in", IconName::ZoomIn, "放大").on_click(cx.listener(
                        |this, _, _, cx| {
                            this.zoom = (this.zoom * 1.25).min(8.);
                            cx.notify()
                        },
                    )),
                )
            })
            .child(
                tool("fullscreen", IconName::Maximize, "全屏 · F11")
                    .on_click(cx.listener(|this, _, w, _| this.full(w))),
            )
            .child(self.paging(cx));
        let stage = div()
            .id("quick-look-stage")
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .justify_center()
            .items_center()
            .when(image, |e| {
                e.bg(rgb(0x151719)).when(self.zoom <= 1., |e| {
                    e.on_scroll(cx.listener(|this, e: &gpui::ScrollEvent, _, cx| {
                        let dy = e.delta.pixel_delta(px(20.)).y;
                        let now = Instant::now();
                        if dy.abs() > px(1.)
                            && this
                                .wheel
                                .is_none_or(|t| now.duration_since(t) > Duration::from_millis(100))
                        {
                            this.wheel = Some(now);
                            this.step(if dy > px(0.) { -1 } else { 1 }, false, false, cx);
                        }
                    }))
                })
            })
            .child(self.content(cx));
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(bar)
            .child(stage)
            .when(image, |e| {
                e.child(
                    div()
                        .h(px(67.))
                        .flex_shrink_0()
                        .flex()
                        .justify_center()
                        .items_center()
                        .gap_1()
                        .bg(rgb(0x222528))
                        .children(strip.filter_map(|i| {
                            let n = nav.catalog.get(nav.rows[i]);
                            if n.directory {
                                return None;
                            }
                            let picture =
                                match n.index().and_then(|k| self.sheet.cache.thumbnail(k)) {
                                    Some(thumb) => smartzip_files::picture(thumb.clone(), 1.),
                                    _ => glyphs::file(n, 20.).into_any_element(),
                                };
                            Some(
                                div()
                                    .id(("strip", i))
                                    .w(px(72.))
                                    .h(px(48.))
                                    .p(px(3.))
                                    .rounded(px(4.))
                                    .flex()
                                    .justify_center()
                                    .items_center()
                                    .when(i == pos, |e| e.border_2().border_color(rgb(0x86bdff)))
                                    .child(picture)
                                    .on_click(cx.listener(move |this, _, w, cx| {
                                        this.sheet.nav.pick(i, false, false);
                                        this.focus(w, cx);
                                        this.selected(false, cx)
                                    })),
                            )
                        })),
                )
            })
            .into_any_element()
    }
}

impl Render for ArchivePane {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let width = f32::from(window.viewport_size().width) - 50.;
        let tree = self.tree && width >= 790.;
        let preview = (self.preview || self.sheet.names.is_some()) && width >= 590.;
        let side = if width > 1100. { 370. } else { 300. };
        let middle = width - if tree { 186. } else { 0. } - if preview { side } else { 0. };
        self.columns = if self.grid && !self.expanded {
            (middle / 130.).floor().max(1.) as usize
        } else {
            1
        };
        let root = div()
            .size_full()
            .flex()
            .flex_col()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .key_context("Archive")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|pane, event: &KeyDownEvent, w, cx| {
                if event.keystroke.key == "escape" && cx.stop_active_drag(w) {
                    cx.stop_propagation();
                    return;
                }
                pane.key(event, w, cx);
            }))
            .on_drop(cx.listener(|t, s: &ExternalPaths, _, cx| {
                if t.repack.is_none() {
                    t.add_files(s.paths().to_vec(), cx);
                }
                cx.stop_propagation()
            }));
        if self.repack.is_some() {
            return root.child(self.repack_view(cx)).into_any_element();
        }
        if self.expanded {
            return root.child(self.expanded_view(cx)).into_any_element();
        }
        if self.sheet.names.is_some() && width < 590. {
            return root.child(self.names_view(cx)).into_any_element();
        }
        let mut split = h_resizable(("catalog", self.tab));
        if tree {
            split = split.child(
                resizable_panel()
                    .size(px(186.))
                    .size_range(px(120.)..px(480.))
                    .child(self.folders(cx)),
            );
        }
        split = split.child(
            resizable_panel()
                .size_range(px(205.)..px(10000.))
                .child(self.list(middle, cx)),
        );
        if preview {
            split = split.child(
                resizable_panel()
                    .size(px(side))
                    .size_range(px(210.)..px(1800.))
                    .child(if self.sheet.names.is_some() {
                        self.names_view(cx)
                    } else {
                        self.inspector(cx)
                    }),
            );
        }
        root.child(self.toolbar(width > 1020., cx))
            .child(self.edit_bar(cx))
            .child(div().flex_1().min_h_0().w_full().child(split))
            .child(self.footer(cx))
            .into_any_element()
    }
}
