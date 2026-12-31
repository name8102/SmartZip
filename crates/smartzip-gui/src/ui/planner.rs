//! A projection of the engine's plan, not a second path resolver.
mod view;
use super::codec::text;
use super::*;
use crate::runtime::plans::{self, Preview};
use gpui::component::input::InputEvent;
use smartzip_config::{Conflict, Destination};
use smartzip_engine::{
    layout::OutputLayoutPolicy as Layout,
    planning::{DestinationIntent, PlanAction, PlanOptions, PlannedPath},
};
use std::path::Path;
use tokio_util::sync::CancellationToken;

pub(super) struct Start {
    job: JobRequest,
    origin: Page,
    pending: Option<(u64, u64)>,
    relative: Option<PathBuf>,
}

impl Workspace {
    pub(super) fn plan(
        &mut self,
        mut job: JobRequest,
        pending: Option<(u64, u64)>,
        relative: Option<PathBuf>,
        origin: Page,
    ) {
        let Some(config) = job.resolved.as_ref().map(|r| &r.values) else {
            self.message = "配置尚未加载，请稍后再试。".into();
            return;
        };
        let output = &config.extraction.output;
        if job.settings.output.is_none() {
            job.settings.output = (output.destination == Destination::Directory)
                .then(|| output.directory.clone())
                .flatten()
                .or_else(|| {
                    job.paths
                        .first()
                        .and_then(|p| p.parent())
                        .map(Path::to_owned)
                });
        }
        if job.settings.plan.is_none() {
            let mut plan = PlanOptions::from_config(config);
            if let Some(smart) = job.settings.smart_layout {
                plan.layout = Some(if smart {
                    Layout::Smart
                } else {
                    Layout::Conservative
                });
            }
            job.settings.plan = Some(plan);
        }
        // A fresh run after restart must not silently replace files approved
        // against a different set of output objects.
        if let Some(options) = &mut job.settings.plan {
            if options.conflict == Some(Conflict::Overwrite) {
                options.conflict = Some(Conflict::Ask);
            }
        }
        self.requested_plan = Some(Start {
            job,
            origin,
            pending,
            relative,
        });
        self.requested_mode = Some(false);
        self.requested_page = Some(Page::Plan);
    }
}

impl View {
    pub(super) fn pick_plan(&mut self, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: None,
        });
        let shared = self.shared.clone();
        cx.spawn(async move |_, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                if paths.is_empty() {
                    return;
                }
                shared.update(cx, |s, cx| {
                    let job = JobRequest {
                        operation: TaskOperation::Extract,
                        paths,
                        settings: s.settings.clone(),
                        resolved: s.config.as_ref().map(|v| v.resolved.clone()),
                    };
                    s.plan(job, None, None, Page::Tasks);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    pub(super) fn preview_task(&mut self, id: u64, cx: &mut Context<Self>) {
        self.shared.update(cx, |s, cx| {
            if let Some((job, rev)) = s.queue.preview(id) {
                s.plan(job, Some((id, rev)), None, Page::Tasks);
                cx.notify();
            }
        });
    }
}

#[derive(Default)]
struct Counts {
    write: usize,
    overwrite: usize,
    reuse: usize,
    ask: usize,
    skip: usize,
    reject: usize,
    conflicts: usize,
    pending: bool,
}
impl Counts {
    fn record(&mut self, row: &PlannedPath) {
        use PlanAction::*;
        match row.action {
            Directory | Write => self.write += 1,
            Overwrite => {
                self.write += 1;
                self.overwrite += 1;
            }
            Reuse => self.reuse += 1,
            Ask => self.ask += 1,
            Skip | SkipSize => self.skip += 1,
            Reject => self.reject += 1,
        }
        self.conflicts += usize::from(!row.conflicts.is_empty());
        self.pending |= row.nested_pending;
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Idle,
    Reading,
    Expanding,
    Publishing,
    Submitted,
}

pub(super) struct Planner {
    shared: Entity<Workspace>,
    start: Start,
    focus: gpui::FocusHandle,
    original_output: PathBuf,
    target: Entity<InputState>,
    name: Entity<InputState>,
    include: Entity<InputState>,
    exclude: Entity<InputState>,
    cleanup: Entity<InputState>,
    batch_root: Entity<InputState>,
    rename: Entity<InputState>,
    secret: Entity<InputState>,
    renaming: Option<u32>,
    show_secret: bool,
    show_options: bool,
    show_advanced: bool,
    show_skips: bool,
    only_conflicts: bool,
    preview: Option<Preview>,
    counts: Counts,
    rows: Vec<(usize, usize)>,
    selected: Option<(usize, usize)>,
    error: String,
    phase: Phase,
    cancel: CancellationToken,
    _subscriptions: Vec<Subscription>,
}

fn patterns(raw: &str) -> Vec<String> {
    raw.split([';', '；'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

impl Planner {
    pub(super) fn new(
        shared: Entity<Workspace>,
        start: Start,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let original_output = start.job.settings.output.clone().unwrap_or_default();
        let plan = start.job.settings.plan.as_ref().unwrap();
        let target = text(
            "输出目录",
            original_output.display().to_string(),
            window,
            cx,
        );
        let include = text(
            "例如 **/*.jpg; **/*.png",
            plan.include.join("; "),
            window,
            cx,
        );
        let exclude = text("例如 **/草稿/**", plan.exclude.join("; "), window, cx);
        let name = text(
            "自动判断",
            plan.name.clone().unwrap_or_default(),
            window,
            cx,
        );
        let cleanup = text("例如 **/*.tmp", plan.clean_patterns.join("; "), window, cx);
        let batch_root = text(
            "保留以下目录中的层次",
            plan.batch_root
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_default(),
            window,
            cx,
        );
        let rename = text("相对路径，不修改原件", "", window, cx);
        let secret = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("输入本次使用的已知密码")
        });
        let mut subscriptions: Vec<_> = [&target, &include, &exclude, &name, &cleanup, &batch_root]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |this: &mut Self, _, ev: &InputEvent, cx| {
                    if matches!(ev, InputEvent::Change) {
                        this.refresh(true, cx);
                    }
                })
            })
            .collect();
        subscriptions.push(cx.subscribe_in(
            &rename,
            window,
            |s: &mut Self, _, e: &InputEvent, w, cx| {
                if matches!(e, InputEvent::PressEnter { .. }) {
                    s.apply_rename(w, cx);
                }
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &secret,
            window,
            |s: &mut Self, _, e: &InputEvent, w, cx| {
                if matches!(e, InputEvent::PressEnter { .. }) {
                    s.use_secret(w, cx);
                }
            },
        ));
        let focus = cx.focus_handle();
        window.focus(&focus, cx);
        let show_options = window.viewport_size().width > px(820.);
        let show_advanced = plan.clean_empty
            || plan.clean_system
            || !plan.clean_patterns.is_empty()
            || plan.batch_root.is_some();
        let mut planner = Self {
            shared,
            start,
            original_output,
            target,
            include,
            exclude,
            name,
            batch_root,
            cleanup,
            rename,
            secret,
            focus,
            renaming: None,
            show_secret: false,
            show_options,
            show_advanced,
            show_skips: false,
            only_conflicts: false,
            preview: None,
            counts: Counts::default(),
            rows: vec![],
            selected: None,
            error: String::new(),
            phase: Phase::Idle,
            cancel: CancellationToken::new(),
            _subscriptions: subscriptions,
        };
        planner.refresh(false, cx);
        planner
    }
    fn selective(&self) -> bool {
        self.start.job.settings.selection.is_some()
    }
    fn options(&self) -> &PlanOptions {
        self.start.job.settings.plan.as_ref().unwrap()
    }
    fn edit(&mut self) -> &mut PlanOptions {
        self.start.job.settings.plan.as_mut().unwrap()
    }
    fn refresh(&mut self, delayed: bool, cx: &mut Context<Self>) {
        self.check(delayed, false, cx);
    }
    fn check(&mut self, delayed: bool, exact: bool, cx: &mut Context<Self>) {
        if matches!(self.phase, Phase::Publishing | Phase::Submitted) {
            return;
        }
        self.cancel.cancel();
        if self.preview.as_ref().is_some_and(|p| p.exact.is_some()) {
            let stale = self.preview.take();
            cx.background_executor()
                .spawn(async move { drop(stale) })
                .detach();
            self.rebuild();
        }
        self.cancel = CancellationToken::new();
        self.phase = Phase::Idle;
        self.error.clear();
        let output = self.target.read(cx).value();
        if output.is_empty() || !Path::new(output.as_str()).is_absolute() {
            self.error = "请选择输出目录或输入完整路径。".into();
            cx.notify();
            return;
        }
        self.start.job.settings.output = Some(
            if output.as_str() == self.original_output.to_string_lossy() {
                self.original_output.clone()
            } else {
                PathBuf::from(output.as_str())
            },
        );
        let name = self.name.read(cx).value().trim().to_string();
        let batch = self.batch_root.read(cx).value().to_string();
        let include = patterns(&self.include.read(cx).value());
        let exclude = patterns(&self.exclude.read(cx).value());
        let cleanup = patterns(&self.cleanup.read(cx).value());
        let plan = self.edit();
        plan.name = (matches!(
            plan.destination,
            DestinationIntent::Parent | DestinationIntent::Beside
        ) && !plan.flatten
            && !name.is_empty())
        .then_some(name);
        plan.batch_root = (!batch.is_empty()).then(|| PathBuf::from(batch));
        plan.include = include;
        plan.exclude = exclude;
        plan.clean_patterns = cleanup;
        self.phase = if exact {
            Phase::Expanding
        } else {
            Phase::Reading
        };
        cx.notify();
        let cancel = self.cancel.clone();
        let request = self.start.job.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |weak, cx| {
            if delayed {
                executor.timer(Duration::from_millis(230)).await;
            }
            if cancel.is_cancelled() {
                return;
            }
            let token = cancel.clone();
            let result = executor
                .spawn(async move {
                    if exact {
                        plans::preview_exact(&request, token)
                    } else {
                        plans::preview(&request, token)
                    }
                })
                .await;
            if cancel.is_cancelled() {
                return;
            }
            let _ = weak.update(cx, |s, cx| {
                s.phase = Phase::Idle;
                if exact {
                    s.only_conflicts = false;
                    s.selected = None;
                    s.show_options = false;
                }
                match result {
                    Ok(preview) => {
                        s.preview = Some(preview);
                        s.rebuild();
                    }
                    Err(e) => {
                        s.error = e;
                        s.rows.clear();
                        s.counts = Counts::default();
                        s.preview = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn rebuild(&mut self) {
        self.rows.clear();
        self.counts = Counts::default();
        let Some(p) = &self.preview else { return };
        for (group, plan) in p.plans.iter().enumerate() {
            for (i, row) in plan.paths.iter().enumerate() {
                // An unselected sibling is not a failed or skipped extraction.
                if row.target.is_none() && row.reason.is_none() && row.action == PlanAction::Skip {
                    continue;
                }
                self.counts.record(row);
                if self.only_conflicts && row.conflicts.is_empty() {
                    continue;
                }
                if !self.show_skips
                    && !self.only_conflicts
                    && row.action == PlanAction::Skip
                    && row.conflicts.is_empty()
                    && row.reason.as_deref() != Some("omitted")
                {
                    continue;
                }
                self.rows.push((group, i));
            }
        }
        if self.selected.is_some_and(|id| !self.rows.contains(&id)) {
            self.selected = None;
        }
    }
    fn row(&self, (g, i): (usize, usize)) -> Option<&PlannedPath> {
        self.preview.as_ref()?.plans.get(g)?.paths.get(i)
    }
    fn toggle(&mut self, group: usize, i: usize, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle || !self.selective() {
            return;
        }
        let Some(row) = self.row((group, i)) else {
            return;
        };
        let add = !self.options().omit_indices.contains(&row.index);
        let ids = if row.is_dir {
            self.preview.as_ref().unwrap().plans[group]
                .paths
                .iter()
                .filter(|child| child.source.starts_with(&row.source))
                .map(|e| e.index)
                .collect()
        } else {
            vec![row.index]
        };
        let skip = &mut self.edit().omit_indices;
        for id in ids {
            if add {
                skip.insert(id);
            } else {
                skip.remove(&id);
            }
        }
        self.refresh(false, cx);
    }
    fn begin_rename(&mut self, id: (usize, usize), window: &mut Window, cx: &mut Context<Self>) {
        if self.phase != Phase::Idle || !self.selective() {
            return;
        }
        let Some(row) = self.row(id) else {
            return;
        };
        let index = row.index;
        let value = self
            .options()
            .renames
            .get(&index)
            .unwrap_or(&row.source)
            .display()
            .to_string();
        self.renaming = Some(index);
        self.rename.update(cx, |s, cx| {
            s.set_value(value, window, cx);
            s.focus(window, cx);
            s.select_all(window, cx);
        });
        cx.notify();
    }
    fn apply_rename(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.renaming.take() else {
            return;
        };
        let name = self.rename.read(cx).value().to_string();
        if name.is_empty() {
            self.edit().renames.remove(&index);
        } else {
            self.edit().renames.insert(index, PathBuf::from(name));
        }
        w.focus(&self.focus, cx);
        self.refresh(false, cx);
    }
    fn use_secret(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        let value = self.secret.read(cx).value().to_string();
        self.start.job.settings.temporary_passwords = !value.is_empty();
        self.start.job.settings.passwords =
            (!value.is_empty()).then_some(value).into_iter().collect();
        if let Some(selection) = &mut self.start.job.settings.selection {
            selection.reset_approval();
        }
        self.secret.update(cx, |s, cx| s.set_value("", w, cx));
        self.show_secret = false;
        w.focus(&self.focus, cx);
        self.refresh(false, cx);
    }
    fn apply_preset(
        &mut self,
        name: &str,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        let mut resolved = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .ok_or("设置不可用")?
            .resolved
            .clone();
        resolved
            .apply_preset(name, smartzip_config::PresetAction::Extract)
            .map_err(|e| e.to_string())?;
        let base = PlanOptions::from_config(&resolved.values);
        let plan = self.edit();
        // Preserve explicit selection, member renames, filters and destination.
        plan.flatten = false;
        plan.layout = base.layout;
        plan.conflict = if base.conflict == Some(Conflict::Overwrite) {
            Some(Conflict::Ask)
        } else {
            base.conflict
        };
        plan.naming = base.naming;
        plan.incremental = base.incremental;
        plan.clean_empty = base.clean_empty;
        plan.clean_system = base.clean_system;
        plan.independent = base.independent;
        self.show_advanced =
            base.clean_empty || base.clean_system || !base.clean_patterns.is_empty();
        self.start.job.resolved = Some(resolved);
        let settings = &mut self.start.job.settings;
        settings.recursive = None;
        settings.delete_source = None;
        settings.auto_encoding = None;
        settings.smart_layout = None;
        self.cleanup.update(cx, |s, cx| {
            s.set_value(base.clean_patterns.join("; "), w, cx)
        });
        self.refresh(false, cx);
        Ok(())
    }

    fn extract_presets(&self, cx: &Context<Self>) -> gpui::AnyElement {
        let all = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.resolved.values.available_presets())
            .unwrap_or_default();
        let weak = cx.entity().downgrade();
        Button::new("plan-preset")
            .outline()
            .label("套用预设")
            .icon(IconName::ChevronDown)
            .dropdown_menu(move |mut menu, _, _| {
                for (key, preset) in all
                    .iter()
                    .filter(|(_, p)| p.action == smartzip_config::PresetAction::Extract)
                {
                    let weak = weak.clone();
                    let key = key.clone();
                    menu = menu.item(
                        gpui::component::menu::PopupMenuItem::new(preset.title(&key).to_owned())
                            .on_click(move |_, w, cx| {
                                let _ = weak.update(cx, |t, cx| {
                                    if let Err(e) = t.apply_preset(&key, w, cx) {
                                        t.error = e;
                                        cx.notify();
                                    }
                                });
                            }),
                    );
                }
                menu
            })
            .into_any_element()
    }
    fn folder(&mut self, batch: bool, window: &mut Window, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            directories: true,
            files: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(Some(mut paths))) = receiver.await {
                if let Some(path) = paths.pop() {
                    let _ = weak.update_in(cx, |s, w, cx| {
                        if !batch {
                            s.original_output = path.clone();
                        }
                        let input = if batch { &s.batch_root } else { &s.target };
                        input.update(cx, |state, cx| {
                            state.set_value(path.display().to_string(), w, cx)
                        });
                    });
                }
            }
        })
        .detach();
    }
    fn back(&mut self, cx: &mut Context<Self>) {
        self.cancel.cancel();
        self.shared.update(cx, |s, cx| {
            s.requested_page = Some(self.start.origin);
            cx.notify()
        });
    }
    fn publish(&mut self, exact: smartzip_engine::planning::ExactPreview, cx: &mut Context<Self>) {
        let options = self.options().clone();
        let parent = self.start.job.settings.output.clone().unwrap();
        let cancel = self.cancel.clone();
        self.phase = Phase::Publishing;
        cx.notify();
        let work = cx
            .background_executor()
            .spawn(async move { exact.publish(&options, &parent, &cancel) });
        cx.spawn(async move |weak, cx| {
            let result = work.await;
            let _ = weak.update(cx, |s, cx| {
                s.phase = Phase::Idle;
                s.preview = None;
                s.rebuild();
                match result {
                    Ok(output) => s.shared.update(cx, |w, cx| {
                        w.message = format!("已保存到 {}", output.display());
                        w.requested_page = Some(s.start.origin);
                        cx.notify();
                    }),
                    Err(error) => s.error = error.to_string(),
                }
                cx.notify();
            });
        })
        .detach();
    }
    fn can_start(&self) -> bool {
        self.phase == Phase::Idle
            && self.error.is_empty()
            && self.preview.is_some()
            && !self.show_secret
            && self.renaming.is_none()
            && (self.counts.write + self.counts.reuse + self.counts.ask > 0)
            && (!self.selective() || self.counts.ask == 0)
    }
    pub(super) fn run(&mut self, cx: &mut Context<Self>) {
        if !self.can_start() {
            return;
        }
        if let Some(exact) = self.preview.as_mut().and_then(|p| p.exact.take()) {
            self.publish(exact, cx);
            return;
        }
        let mut job = self.start.job.clone();
        if let Some(selection) = &mut job.settings.selection {
            selection.attach(self.preview.as_ref().unwrap());
        }
        let result = self.shared.update(cx, |s, cx| {
            if let Some((id, rev)) = self.start.pending {
                s.queue.apply_plan(id, rev, job)?;
                s.requested_page = Some(Page::Tasks);
            } else {
                s.submit(job);
            }
            cx.notify();
            Ok::<(), &str>(())
        });
        if let Err(e) = result {
            self.error = e.into();
            cx.notify();
        } else {
            self.phase = Phase::Submitted;
        }
    }
}
impl Drop for Planner {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}
