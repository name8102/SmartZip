//! Tabs own navigation and content focus. Opening an archive is not a trip
//! through the task page. Only a task requiring a decision interrupts it.
mod actions;
mod drag;
mod editor;
mod names;
use crate::draft;
use editor::Field;
mod pane;
mod view;
use super::*;
use crate::{
    archive_browser::ArchiveView,
    member_preview::{self, Cache, Content, Issue},
    runtime::{io_runtime, JobDetail},
};
use gpui::component::menu::PopupMenuItem;
use gpui::{
    AnyElement, ClickEvent, FocusHandle, Focusable, KeyDownEvent, ScrollStrategy,
    UniformListScrollHandle,
};
use smartzip_archive::session::ArchiveSession;
use smartzip_files::{size_label, Column, Navigation, NodeId, PreviewKind, RowStyle, ROOT};
use std::{sync::Arc, time::Instant};
use tokio_util::sync::CancellationToken;

fn tool(id: impl Into<gpui::ElementId>, icon: IconName, label: &'static str) -> Button {
    Button::new(id)
        .ghost()
        .small()
        .icon(icon)
        .tooltip(label)
        .accessibility_label(label)
}

struct Sheet {
    view: Arc<ArchiveView>,
    session: Option<Arc<ArchiveSession>>,
    nav: Navigation,
    base: Arc<smartzip_files::Catalog>,
    draft: draft::Draft,
    conflicts: usize,
    names: Option<names::Panel>,
    scroll: UniformListScrollHandle,
    cache: Cache,
    prepared: Option<editor::transfer::Prepared>,
}
impl Sheet {
    fn new(view: Arc<ArchiveView>) -> Self {
        Self {
            session: view.session.clone(),
            base: view.catalog.clone(),
            draft: Default::default(),
            conflicts: 0,
            names: None,
            nav: Navigation::new(view.catalog.clone()),
            view,
            scroll: UniformListScrollHandle::new(),
            cache: Cache::default(),
            prepared: None,
        }
    }
}

enum NestedUnlock {
    Member,
    Header(Arc<crate::archive_browser::NestedFile>),
}

pub(super) struct ArchivePane {
    shared: Entity<Workspace>,
    tab: u64,
    sheet: Sheet,
    parents: Vec<Sheet>,
    nested_unlock: Option<NestedUnlock>,
    focus: FocusHandle,
    search: Entity<InputState>,
    password: Entity<InputState>,
    edit_input: Entity<InputState>,
    editing: Option<Field>,
    repack: Option<editor::Repack>,
    show_copies: bool,
    report: Option<Vec<String>>,
    allow_password: bool,
    status: String,
    issue: Option<Issue>,
    busy: bool,
    preview: bool,
    tree: bool,
    grid: bool,
    columns: usize,
    zoom: f32,
    expanded: bool,
    fullscreen_owned: bool,
    cancel: CancellationToken,
    generation: u64,
    action: Option<(String, CancellationToken)>,
    playback: Option<crate::media::Playback>,
    player_id: Option<tokio::task::Id>,
    copies: Vec<crate::working_copy::WorkingCopy>,
    latest_output: Option<PathBuf>,
    wheel: Option<Instant>,
    visible: Option<(u64, std::ops::Range<usize>, CancellationToken)>,
    _subscriptions: Vec<Subscription>,
}
impl Drop for ArchivePane {
    fn drop(&mut self) {
        if let Some((_, token)) = self.action.take() {
            token.cancel()
        }
        self.cancel.cancel();
    }
}

impl View {
    fn ask_close(&mut self, tab: u64, w: &mut Window, cx: &mut Context<Self>) {
        let state = self.shared.read(cx);
        if let Some(cancel) = state.archive_work.get(&tab).cloned() {
            let response = confirm(
                w,
                "操作尚未结束",
                Some("可先取消，待文件清理完成后再关闭。"),
                &["继续操作", "取消操作"],
                cx,
            );
            cx.spawn(async move |_, _| {
                if response.await.ok() == Some(1) {
                    cancel.cancel()
                }
            })
            .detach();
            return;
        }
        if state.dirty_archives.contains(&tab) {
            let response = confirm(
                w,
                "归档有未保存的更改",
                Some("放弃编辑后不会修改原归档。外部文件的工作副本会保留。"),
                &["继续编辑", "放弃并关闭"],
                cx,
            );
            cx.spawn(async move |weak, cx| {
                if response.await.ok() == Some(1) {
                    let _ = weak.update(cx, |this, cx| this.close_tab(tab, cx));
                }
            })
            .detach();
            return;
        }
        self.close_tab(tab, cx);
    }
    fn close_tab(&mut self, tab: u64, cx: &mut Context<Self>) {
        self.panes.remove(&tab);
        self.shared.update(cx, |state, cx| {
            if state.expanded_preview == Some(tab) {
                state.expanded_preview = None
            }
            state.dirty_archives.remove(&tab);
            state.previews.close(tab);
            cx.notify();
        });
        cx.notify();
    }
    pub(super) fn preview(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let state = self.shared.read(cx);
        let selected = state.previews.selected();
        let id = selected.map(|j| j.id);
        let allow_password = selected
            .and_then(|j| j.request.resolved.as_ref())
            .is_none_or(|r| r.values.passwords.mode != smartzip_config::PasswordMode::Off);
        let archive = selected.and_then(|job| match &job.result {
            JobDetail::Archive(archive) => Some(archive.clone()),
            _ => None,
        });
        let ready = id.filter(|_| archive.is_some());
        let tabs: Vec<_> = state
            .previews
            .jobs
            .iter()
            .filter(|j| !j.dismiss_requested)
            .map(|j| {
                (
                    j.id,
                    if state.dirty_archives.contains(&j.id) {
                        format!("● {}", j.name())
                    } else {
                        j.name()
                    },
                )
            })
            .collect();
        let active = selected.is_some_and(|j| j.phase.active() || j.phase == Phase::Queued);
        let message = selected.map(|j| j.stage.clone()).unwrap_or_default();
        let expand = state.expanded_preview.is_some() && state.expanded_preview == ready;
        if self.active_pane != ready {
            if let Some(pane) = self.active_pane.take().and_then(|id| self.panes.get(&id)) {
                pane.update(cx, |pane, cx| pane.suspend(cx));
            }
            self.active_pane = ready;
            if let Some((tab, view)) = ready.zip(archive) {
                let shared = self.shared.clone();
                let pane = self.panes.entry(tab).or_insert_with(|| {
                    cx.new(|cx| ArchivePane::new(tab, view, allow_password, shared, window, cx))
                });
                pane.update(cx, |pane, cx| pane.resume(window, cx));
            }
        }
        let pane = ready.and_then(|id| self.panes.get(&id).cloned());
        let root = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .overflow_hidden();
        if tabs.is_empty() {
            return root
                .items_center()
                .justify_center()
                .gap_3()
                .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                    this.shared.update(cx, |s, cx| {
                        s.enqueue(paths.paths().to_vec(), TaskOperation::List);
                        cx.notify()
                    })
                }))
                .child(
                    Icon::new(IconName::FolderOpen)
                        .size(px(42.))
                        .text_color(cx.theme().primary),
                )
                .child(
                    Button::new("browse")
                        .primary()
                        .label("打开归档…")
                        .on_click(cx.listener(|this, _, _, cx| this.pick(TaskOperation::List, cx))),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("也可以把归档拖到这里"),
                )
                .into_any_element();
        }
        let strip = div()
            .h(px(35.))
            .w_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .bg(cx.theme().sidebar)
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .id("archive-tabs")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .overflow_x_scroll()
                    .children(tabs.into_iter().map(|(tab, name)| {
                        div()
                            .id(("tab", tab))
                            .map(|el| drag::tab(el, tab, id, cx))
                            .flex()
                            .items_center()
                            .gap_1()
                            .px_2()
                            .h(px(34.))
                            .border_r_1()
                            .border_color(cx.theme().border)
                            .min_w(px(112.))
                            .max_w(px(235.))
                            .flex_shrink_0()
                            .when(Some(tab) == id, |el| el.bg(cx.theme().background))
                            .when(Some(tab) != id, |el| el.hover(|s| s.bg(cx.theme().accent)))
                            .child(crate::glyphs::archive(17.))
                            .child(div().min_w_0().flex_1().text_ellipsis().child(name))
                            .child(tool(("close-tab", tab), IconName::X, "关闭归档").on_click(
                                cx.listener(move |this, _, w, cx| {
                                    cx.stop_propagation();
                                    this.ask_close(tab, w, cx);
                                }),
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.shared.update(cx, |s, cx| {
                                    s.previews.selected = Some(tab);
                                    cx.notify()
                                })
                            }))
                    })),
            )
            .child(
                tool("open-tab", IconName::Plus, "打开归档")
                    .on_click(cx.listener(|this, _, _, cx| this.pick(TaskOperation::List, cx))),
            );
        root.when(!expand, |el| el.child(strip))
            .map(|el| {
                if let Some(pane) = pane {
                    el.child(pane)
                } else {
                    el.child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .items_center()
                            .justify_center()
                            .gap_2()
                            .child(if active {
                                "正在读取归档…"
                            } else {
                                "无法打开归档"
                            })
                            .child(
                                div()
                                    .max_w(px(620.))
                                    .text_color(cx.theme().muted_foreground)
                                    .child(message),
                            )
                            .when_some(id, |el, id| {
                                el.child(
                                    Button::new("archive-retry")
                                        .label(if active { "取消" } else { "重新打开" })
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.shared.update(cx, |s, cx| {
                                                if active {
                                                    s.previews.cancel(id);
                                                } else if let Some(paths) = s
                                                    .previews
                                                    .selected()
                                                    .map(|j| j.request.paths.clone())
                                                {
                                                    s.previews.close(id);
                                                    s.enqueue(paths, TaskOperation::List);
                                                }
                                                cx.notify();
                                            })
                                        })),
                                )
                            }),
                    )
                }
            })
            .into_any_element()
    }
}
