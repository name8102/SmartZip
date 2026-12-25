use super::*;
use crate::{
    draft::{self, Naming},
    working_copy,
};
use smartzip_archive::write::{self, WriteOptions, WriteRequest};
use std::{io, path::Path};
mod copies;
mod repack;
mod save;
pub(super) use repack::Repack;
pub(super) mod transfer;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Field {
    Rename,
    Move,
    Copy,
    Mkdir,
    Comment,
}
impl Field {
    fn label(self) -> &'static str {
        match self {
            Self::Rename => "重命名",
            Self::Move => "移动到",
            Self::Copy => "复制到",
            Self::Mkdir => "新建目录",
            Self::Comment => "ZIP 注释",
        }
    }
}
impl ArchivePane {
    pub(super) fn can_edit(&self) -> bool {
        self.parents.is_empty() && self.sheet.view.original.is_some()
    }
    pub(super) fn writable(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.can_edit() {
            self.status = "此处仅支持浏览和提取".into()
        } else if self.action.is_some() {
            self.status = "请先完成当前操作".into()
        } else {
            return true;
        }
        cx.notify();
        false
    }
    pub(super) fn require_saved(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.sheet.draft.dirty() {
            return false;
        }
        self.status = "归档还未保存。请先保存更改，避免误用旧内容。".into();
        cx.notify();
        true
    }
    pub(super) fn changed(&mut self, cx: &mut Context<Self>) {
        self.sheet.names = None;
        let draft = &self.sheet.draft;
        let catalog = draft.catalog(&self.sheet.base);
        self.sheet.conflicts = draft.conflicts(&catalog);
        self.sheet.nav.replace_catalog(catalog);
        self.sheet.cache.clear(cx);
        self.shared.update(cx, |s, cx| {
            if draft.dirty() {
                s.dirty_archives.insert(self.tab);
            } else {
                s.dirty_archives.remove(&self.tab);
            }
            cx.notify()
        });
        self.selected(false, cx)
    }
    pub(super) fn edited(&mut self, result: io::Result<()>, cx: &mut Context<Self>) {
        match result {
            Ok(()) => self.changed(cx),
            Err(e) => {
                self.status = e.to_string();
                cx.notify()
            }
        }
    }
    pub(super) fn delete(&mut self, cx: &mut Context<Self>) {
        if !self.writable(cx) {
            return;
        }
        self.sheet.draft.delete(&self.sheet.nav);
        self.changed(cx);
    }
    pub(super) fn undo(&mut self, redo: bool, cx: &mut Context<Self>) {
        if self.writable(cx) && self.sheet.draft.undo(redo) {
            self.changed(cx)
        }
    }
    pub(super) fn field(&mut self, field: Field, window: &mut Window, cx: &mut Context<Self>) {
        if !self.writable(cx) {
            return;
        }
        let nav = &self.sheet.nav;
        let folder = nav.catalog.path(nav.location.directory);
        let current = nav.current();
        let multiple = draft::roots(nav).len() > 1;
        let initial = match field {
            Field::Rename if multiple => "{n} - {name}".to_string(),
            Field::Rename => {
                let Some(id) = current else { return };
                nav.catalog.path(id)
            }
            Field::Mkdir => draft::join(&folder, "新建文件夹"),
            Field::Move | Field::Copy => folder,
            Field::Comment => {
                if let Some(s) = self.sheet.draft.comment.clone() {
                    s
                } else {
                    let Some(source) = self.source(cx) else {
                        return;
                    };
                    let target = cx.entity().downgrade();
                    let handle = window.window_handle();
                    self.background(
                        "正在读取注释…",
                        cx,
                        |cancel| async move {
                            write::inspect(source, cancel)
                                .await
                                .map(|v| v.comment.unwrap_or_default())
                                .map_err(|e| e.to_string())
                        },
                        move |_, value, cx| {
                            cx.defer(move |cx| {
                                let _ = handle.update(cx, |_, w, cx| {
                                    let _ = target
                                        .update(cx, |t, cx| t.begin_field(field, value, w, cx));
                                });
                            })
                        },
                    );
                    return;
                }
            }
        };
        self.begin_field(field, initial, window, cx)
    }
    fn begin_field(
        &mut self,
        field: Field,
        initial: String,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editing = Some(field);
        self.edit_input.update(cx, |input, cx| {
            input.set_value(initial.clone(), w, cx);
            if matches!(field, Field::Rename | Field::Mkdir) {
                let start = initial.rfind('/').map_or(0, |i| i + 1);
                let end = initial[start..]
                    .rfind('.')
                    .filter(|p| *p > 0)
                    .map_or(initial.len(), |p| start + p);
                input.set_selected_range(start..end, cx)
            } else {
                input.select_all(w, cx)
            }
        });
        self.edit_input.focus_handle(cx).focus(w, cx);
        cx.notify()
    }
    pub(super) fn apply_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.editing else { return };
        if !self.writable(cx) {
            return;
        }
        let text = self.edit_input.read(cx).value().to_string();
        if text.is_empty() && !matches!(field, Field::Move | Field::Copy | Field::Comment) {
            self.status = "名称不能为空".into();
            cx.notify();
            return;
        }
        let nav = &self.sheet.nav;
        let draft = &mut self.sheet.draft;
        let result = match field {
            Field::Mkdir => draft.mkdir(&text),
            Field::Rename => draft.rename(nav, Naming::Rename, &text),
            Field::Move => draft.rename(nav, Naming::Move, &text),
            Field::Copy => draft.rename(nav, Naming::Copy, &text),
            Field::Comment => {
                draft.set_comment(text);
                Ok(())
            }
        };
        if result.is_ok() {
            self.editing = None;
            self.focus(window, cx)
        }
        self.edited(result, cx);
    }
    pub(super) fn edit_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut bar = div().flex().flex_col().flex_shrink_0();
        let line = || {
            div()
                .flex()
                .flex_shrink_0()
                .w_full()
                .items_center()
                .gap_2()
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .text_sm()
        };
        let draft = &self.sheet.draft;
        if draft.dirty() || draft.can_redo() {
            let count = draft.count();
            let conflicts = self.sheet.conflicts;
            bar = bar.child(
                line()
                    .child(
                        tool("undo", IconName::Undo2, "撤销")
                            .disabled(!draft.can_undo())
                            .on_click(cx.listener(|t, _, _, cx| t.undo(false, cx))),
                    )
                    .child(
                        tool("redo", IconName::Redo2, "重做")
                            .disabled(!draft.can_redo())
                            .on_click(cx.listener(|t, _, _, cx| t.undo(true, cx))),
                    )
                    .child(if count == 0 {
                        "已撤销所有更改".to_string()
                    } else {
                        format!("{count} 项更改尚未保存")
                    })
                    .when(conflicts > 0, |e| {
                        e.child(
                            div()
                                .text_color(cx.theme().danger)
                                .child(format!("{conflicts} 个名称冲突")),
                        )
                    })
                    .child(div().flex_1())
                    .child(
                        Button::new("discard-edits")
                            .small()
                            .ghost()
                            .label("全部撤销")
                            .disabled(count == 0)
                            .on_click(cx.listener(|t, _, _, cx| {
                                if !t.writable(cx) {
                                    return;
                                }
                                while t.sheet.draft.undo(false) {}
                                t.changed(cx)
                            })),
                    )
                    .child(
                        Button::new("save-as")
                            .small()
                            .label("另存为…")
                            .on_click(cx.listener(|t, _, w, cx| t.save(true, w, cx))),
                    )
                    .child(
                        Button::new("save")
                            .small()
                            .primary()
                            .label("保存")
                            .disabled(!draft.dirty() || self.action.is_some() || conflicts > 0)
                            .on_click(cx.listener(|t, _, w, cx| t.save(false, w, cx))),
                    ),
            );
        }
        if let Some(field) = self.editing {
            let hint = match field {
                Field::Rename if draft::roots(&self.sheet.nav).len() > 1 => {
                    "{n} 序号  {name} 文件名  {stem} 主名  {ext} 扩展名"
                }
                Field::Move | Field::Copy => "留空表示归档根目录",
                Field::Comment => "留空清除注释",
                _ => "可使用相对路径",
            };
            bar = bar.child(
                line()
                    .child(field.label())
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(Input::new(&self.edit_input).small()),
                    )
                    .child(div().text_color(cx.theme().muted_foreground).child(hint))
                    .child(
                        Button::new("commit")
                            .primary()
                            .small()
                            .label("确定")
                            .on_click(cx.listener(|t, _, w, cx| t.apply_field(w, cx))),
                    )
                    .child(
                        tool("cancel-field", IconName::X, "取消").on_click(cx.listener(
                            |t, _, w, cx| {
                                t.editing = None;
                                t.focus(w, cx);
                                cx.notify()
                            },
                        )),
                    ),
            );
        }
        if self.show_copies {
            bar = bar.child(self.copy_bar(cx))
        }
        if let Some(report) = &self.report {
            bar =
                bar.child(
                    line()
                        .items_start()
                        .child(
                            div()
                                .id("archive-report")
                                .flex_1()
                                .min_w_0()
                                .max_h(px(222.))
                                .overflow_y_scroll()
                                .children(
                                    report
                                        .iter()
                                        .take(500)
                                        .map(|l| div().py_1().child(l.clone())),
                                )
                                .when(report.len() > 500, |d| {
                                    d.child(format!(
                                        "另有 {} 项，完整内容可导出清单。",
                                        report.len() - 500
                                    ))
                                }),
                        )
                        .child(tool("close-report", IconName::X, "关闭结果").on_click(
                            cx.listener(|t, _, _, cx| {
                                t.report = None;
                                cx.notify()
                            }),
                        )),
                );
        }
        bar.into_any_element()
    }
    pub(super) fn edit_menu(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let target = cx.entity().downgrade();
        let nav = &self.sheet.nav;
        let selected = !nav.location.selection.selected.is_empty();
        let file = nav.current().is_some_and(|i| !nav.catalog.get(i).directory)
            && nav.location.selection.selected.len() == 1;
        let zip = write::format_for(&self.sheet.view.path) == Some("zip");
        tool("editing", IconName::Pencil, "编辑归档")
            .label("编辑")
            .dropdown_menu(move |mut menu, window, cx| {
                macro_rules! action {
                    ($when:expr,$title:expr,$callback:expr) => {
                        if $when {
                            let weak = target.clone();
                            menu = menu.item(PopupMenuItem::new($title).on_click(
                                move |_, window, cx| {
                                    let _ =
                                        weak.update(cx, |this, cx| ($callback)(this, window, cx));
                                },
                            ));
                        }
                    };
                }
                action!(true, "添加文件或目录…", |t: &mut Self, _, cx| t
                    .choose_input(false, write::UpdateMode::AddOrReplace, cx));
                let weak = target.clone();
                menu = menu.submenu("按规则更新", window, cx, move |mut menu, _, _| {
                    use write::UpdateMode::*;
                    for (label, mode) in [
                        ("添加新项并替换同名文件…", AddOrReplace),
                        ("添加新项，只替换较旧文件…", Newer),
                        ("只更新已有文件…", ExistingOnly),
                        ("只添加新文件…", NewOnly),
                    ] {
                        let handle = weak.clone();
                        menu = menu.item(PopupMenuItem::new(label).on_click(move |_, _, cx| {
                            let _ = handle.update(cx, |s, cx| s.choose_input(false, mode, cx));
                        }));
                    }
                    menu
                });
                action!(true, "粘贴文件", |t: &mut Self, _, cx| t.paste(cx));
                action!(true, "新建目录…", |t: &mut Self, w, cx| t.field(
                    Field::Mkdir,
                    w,
                    cx
                ));
                if selected {
                    menu = menu.separator()
                }
                action!(selected, "重命名…    F2", |t: &mut Self, w, cx| t
                    .field(Field::Rename, w, cx));
                action!(selected, "移动到…", |t: &mut Self, w, cx| t.field(
                    Field::Move,
                    w,
                    cx
                ));
                action!(selected, "复制到…", |t: &mut Self, w, cx| t.field(
                    Field::Copy,
                    w,
                    cx
                ));
                action!(file, "替换文件…", |t: &mut Self, _, cx| t
                    .choose_input(true, write::UpdateMode::AddOrReplace, cx));
                action!(file, "外部编辑…", |t: &mut Self, _, cx| t
                    .open_external(cx));
                action!(selected, "删除", |t: &mut Self, _, cx| t.delete(cx));
                menu = menu.separator();
                action!(
                    true,
                    "外部工作副本",
                    |t: &mut Self, _, cx: &mut Context<Self>| {
                        t.show_copies = true;
                        t.copies = working_copy::list().unwrap_or_default();
                        cx.notify()
                    }
                );
                action!(zip, "查看或编辑注释…", |t: &mut Self, w, cx| t
                    .field(Field::Comment, w, cx));
                action!(
                    true,
                    "另存、重压缩或修改密码…",
                    |t: &mut Self, w, cx| t.save(true, w, cx)
                );
                menu
            })
    }
}
