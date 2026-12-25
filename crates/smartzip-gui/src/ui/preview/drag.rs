//! A drag never extracts on mouse-down. Internal drops are draft commands;
//! only an explicit copy can provide local files for a native outbound drag.
use super::*;
use editor::transfer::Selection;
use gpui::{Div, Stateful};
use std::cell::RefCell;

struct Members {
    tab: u64,
    selection: RefCell<Option<Selection>>,
}
impl Members {
    fn matches(&self, pane: &ArchivePane) -> bool {
        pane.tab == self.tab
            && self
                .selection
                .borrow()
                .as_ref()
                .is_some_and(|s| s.matches(&pane.sheet.nav))
    }
}

struct Badge(String);
impl Render for Badge {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .bg(cx.theme().background)
            .text_color(cx.theme().foreground)
            .border_1()
            .border_color(cx.theme().primary)
            .rounded_md()
            .shadow_sm()
            .text_sm()
            .max_w(px(260.))
            .text_ellipsis()
            .px_2()
            .py_1()
            .child(self.0.clone())
    }
}

pub(super) fn row(
    el: Stateful<Div>,
    tab: u64,
    row: usize,
    id: NodeId,
    directory: bool,
    cx: &Context<ArchivePane>,
) -> Stateful<Div> {
    let pane = cx.weak_entity();
    let native = pane.clone();
    el.on_drag(
        Members {
            tab,
            selection: RefCell::default(),
        },
        move |drag, _, window, cx| {
            let label = pane
                .update(cx, |pane, cx| {
                    if pane.sheet.nav.rows.get(row) != Some(&id) {
                        return String::new();
                    }
                    pane.focus(window, cx);
                    if !pane.sheet.nav.location.selection.selected.contains(&id) {
                        pane.sheet.nav.pick(row, false, false);
                        pane.selected(false, cx);
                    }
                    let nav = &pane.sheet.nav;
                    let n = nav.location.selection.selected.len();
                    *drag.selection.borrow_mut() = Some(Selection::from_nav(nav));
                    if n == 1 {
                        nav.catalog.get(id).name.to_string()
                    } else {
                        format!("{n} 项")
                    }
                })
                .unwrap_or_default();
            cx.new(|_| Badge(label))
        },
    )
    .external_drag_payload(move |drag: &Members, _, cx| {
        native
            .update(cx, |pane, cx| {
                if !drag.matches(pane) {
                    return None;
                }
                // GPUI needs real paths synchronously. Never block the pointer
                // while extracting, nor publish paths that do not exist yet.
                let payload = pane
                    .sheet
                    .prepared
                    .as_mut()
                    .and_then(|p| p.native(&pane.sheet.nav));
                if payload.is_none() {
                    pane.status = "请先点「复制文件」，准备好后可拖出或在文件管理器中粘贴".into();
                    cx.notify();
                }
                payload
            })
            .ok()
            .flatten()
    })
    .when(directory, |el| folder(el, id, cx))
}

pub(super) fn folder(el: Stateful<Div>, id: NodeId, cx: &Context<ArchivePane>) -> Stateful<Div> {
    el.drag_over::<Members>(move |s, drag, _, cx| {
        if drag
            .selection
            .borrow()
            .as_ref()
            .is_some_and(|selection| selection.selected.contains(&id))
        {
            s
        } else {
            s.bg(cx.theme().accent)
                .border_1()
                .border_color(cx.theme().primary)
        }
    })
    .drag_over::<ExternalPaths>(|s, _, _, cx| {
        s.bg(cx.theme().accent)
            .border_1()
            .border_color(cx.theme().primary)
    })
    .on_drop(cx.listener(move |pane, paths: &ExternalPaths, _, cx| {
        cx.stop_propagation();
        pane.import_at(paths.paths().to_vec(), Default::default(), id, cx)
    }))
    .on_drop(cx.listener(move |pane, drag: &Members, _, cx| {
        cx.stop_propagation();
        if !drag.matches(pane) || !pane.writable(cx) {
            return;
        }
        let nav = &pane.sheet.nav;
        let selected = &nav.location.selection.selected;
        if selected.contains(&id)
            || selected
                .iter()
                .all(|&from| nav.catalog.get(from).parent == id)
        {
            return;
        }
        let path = nav.catalog.path(id);
        let result = pane.sheet.draft.rename(nav, draft::Naming::Move, &path);
        pane.edited(result, cx);
    }))
}

pub(super) fn tab(
    el: Stateful<Div>,
    tab: u64,
    active: Option<u64>,
    cx: &mut Context<View>,
) -> Stateful<Div> {
    if Some(tab) == active {
        return el;
    }
    el.drag_over::<Members>(|s, _, _, cx| {
        s.bg(cx.theme().accent)
            .border_b_2()
            .border_color(cx.theme().primary)
    })
    .on_drop(cx.listener(move |view, drag: &Members, window, cx| {
        cx.stop_propagation();
        if tab == drag.tab {
            return;
        }
        let Some(from) = view.panes.get(&drag.tab).cloned() else {
            return;
        };
        let Some(source) = from.update(cx, |pane, cx| {
            if drag.matches(pane) {
                pane.export(cx)
            } else {
                None
            }
        }) else {
            return;
        };
        if !view.panes.contains_key(&tab) {
            let job = view
                .shared
                .read(cx)
                .previews
                .jobs
                .iter()
                .find(|j| j.id == tab && !j.dismiss_requested);
            let ready = job.and_then(|job| match &job.result {
                JobDetail::Archive(archive) => Some((
                    archive.clone(),
                    job.request.resolved.as_ref().is_none_or(|r| {
                        r.values.passwords.mode != smartzip_config::PasswordMode::Off
                    }),
                )),
                _ => None,
            });
            let Some((archive, allow_password)) = ready else {
                from.update(cx, |pane, cx| {
                    pane.status = "请等待目标归档打开后重试".into();
                    cx.notify()
                });
                return;
            };
            let shared = view.shared.clone();
            view.panes.insert(
                tab,
                cx.new(|cx| ArchivePane::new(tab, archive, allow_password, shared, window, cx)),
            );
        }
        let target = &view.panes[&tab];
        let pane = target.read(cx);
        if !pane.can_edit() || pane.repack.is_some() || pane.action.is_some() {
            from.update(cx, |pane, cx| {
                pane.status = "目标归档只读或正在操作，请换一个标签或稍后再试".into();
                cx.notify()
            });
            return;
        }
        view.shared.update(cx, |s, cx| {
            s.previews.selected = Some(tab);
            cx.notify()
        });
        target.update(cx, |pane, cx| pane.receive(source, cx));
    }))
}
