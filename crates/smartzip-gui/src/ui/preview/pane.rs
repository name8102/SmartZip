use super::*;

impl ArchivePane {
    pub(super) fn new(
        tab: u64,
        view: Arc<ArchiveView>,
        allow_password: bool,
        shared: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("搜索归档"));
        let password = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("已知密码")
        });
        let edit_input = cx.new(|cx| InputState::new(window, cx));
        let commit = cx.subscribe_in(
            &edit_input,
            window,
            |this: &mut Self, _, event: &gpui::component::input::InputEvent, w, cx| {
                if matches!(event, gpui::component::input::InputEvent::PressEnter { .. }) {
                    this.apply_field(w, cx)
                }
            },
        );
        let unlock = cx.subscribe_in(
            &password,
            window,
            |this: &mut Self, _, event: &gpui::component::input::InputEvent, w, cx| {
                if matches!(event, gpui::component::input::InputEvent::PressEnter { .. }) {
                    this.unlock(w, cx)
                }
            },
        );
        let search_enter = cx.subscribe_in(
            &search,
            window,
            |this: &mut Self, _, event: &gpui::component::input::InputEvent, w, cx| {
                if matches!(event, gpui::component::input::InputEvent::PressEnter { .. }) {
                    this.focus(w, cx)
                }
            },
        );
        let change = cx.observe(&search, |this: &mut Self, input, cx| {
            let query = input.read(cx).value();
            if this.sheet.nav.location.query != query.as_ref() {
                this.sheet.nav.filter(query.as_ref());
                this.selected(false, cx);
            }
        });
        let activated = cx.observe_window_activation(window, |s: &mut Self, _, cx| {
            if s.show_copies {
                cx.notify();
            }
        });
        let release = cx.on_release(|this: &mut Self, cx| {
            this.sheet.cache.clear(cx);
            for sheet in &mut this.parents {
                sheet.cache.clear(cx)
            }
        });
        Self {
            tab,
            shared,
            sheet: Sheet::new(view),
            parents: vec![],
            nested_unlock: None,
            focus: cx.focus_handle(),
            search,
            password,
            allow_password,
            edit_input,
            editing: None,
            repack: None,
            show_copies: false,
            report: None,
            status: String::new(),
            issue: None,
            busy: false,
            preview: true,
            tree: true,
            grid: false,
            columns: 1,
            zoom: 1.,
            expanded: false,
            fullscreen_owned: false,
            cancel: CancellationToken::new(),
            generation: 0,
            action: None,
            playback: None,
            player_id: None,
            copies: crate::working_copy::list().unwrap_or_default(),
            latest_output: None,
            wheel: None,
            visible: None,
            _subscriptions: vec![change, release, commit, unlock, search_enter, activated],
        }
    }

    pub(in crate::ui) fn focus_search(&self, window: &mut Window, cx: &mut App) {
        self.search.focus_handle(cx).focus(window, cx)
    }
    pub(super) fn resume(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        window.focus(&self.focus, cx);
        self.selected(false, cx);
    }

    pub(in crate::ui) fn suspend(&mut self, cx: &mut Context<Self>) {
        self.nested_unlock = None;
        self.cancel.cancel();
        self.generation += 1;
        self.busy = false;
        self.expanded = false;
        if self.shared.read(cx).expanded_preview == Some(self.tab) {
            self.shared.update(cx, |s, cx| {
                s.expanded_preview = None;
                cx.notify()
            });
        }
        // Keep the selected row and scroll position; release memory, worker
        // and seekable media for a tab that is no longer being viewed.
        self.sheet.cache.clear(cx);
        if let (Some(session), Ok(runtime)) = (self.sheet.session.clone(), io_runtime()) {
            runtime.spawn(async move {
                session.release_idle().await;
            });
        }
    }

    pub(super) fn focus(&self, window: &mut Window, cx: &mut App) {
        window.focus(&self.focus, cx);
    }
    pub(super) fn selected(&mut self, held: bool, cx: &mut Context<Self>) {
        self.nested_unlock = None;
        self.cancel.cancel();
        self.generation += 1;
        self.cancel = CancellationToken::new();
        self.issue = None;
        self.busy = false;
        self.status.clear();
        self.zoom = 1.;
        let nav = &self.sheet.nav;
        self.sheet
            .cache
            .pin(nav.current().and_then(|id| nav.catalog.get(id).index()));
        if let Some(pos) = nav.position() {
            self.sheet
                .scroll
                .scroll_to_item(pos / self.columns, ScrollStrategy::Nearest);
        }
        cx.notify();
        if let Some(names) = self.sheet.names.as_mut() {
            names.follow(&self.sheet.nav)
        }
        if (!self.preview || self.sheet.names.is_some()) && !self.expanded && !self.grid {
            return;
        }
        let Some(id) = nav.current() else { return };
        let node = nav.catalog.get(id);
        let Some(index) = node.index().filter(|_| !node.directory) else {
            return;
        };
        if self.sheet.cache.touch(index) {
            self.prefetch(cx);
            return;
        }
        let Some(session) = self.sheet.session.clone() else {
            self.issue = Some(Issue::Message("当前格式只支持列表和解压".into()));
            return;
        };
        let name = node.name.to_string();
        self.start_preview(session, index, name, held, false, cx);
    }

    fn start_preview(
        &mut self,
        session: Arc<ArchiveSession>,
        index: u64,
        name: String,
        held: bool,
        replace_key: bool,
        cx: &mut Context<Self>,
    ) {
        let Ok(runtime) = io_runtime() else {
            self.issue = Some(Issue::Message("无法初始化归档运行时".into()));
            return;
        };
        let cancel = self.cancel.clone();
        let generation = self.generation;
        self.busy = true;
        let target = session.clone();
        let content = self.sheet.draft.content(index);
        let task=runtime.spawn(async move{
            if held {
                // Collapse auto-repeat bursts before starting another solid pass.
                tokio::select!{_=cancel.cancelled()=>return Err(Issue::Cancelled),_=tokio::time::sleep(Duration::from_millis(24))=>{}}
            }
            match content{
                Some(draft::Content::Archive(i))=>member_preview::load(&target,i,&name,cancel).await,
                Some(draft::Content::Disk(path,version))=>member_preview::load_local(path,version,name,cancel).await,
                _=>Err(Issue::Message("此项目没有可预览的内容".into())),
            }
        });
        cx.spawn(async move |weak, cx| {
            let result = task
                .await
                .unwrap_or_else(|e| Err(Issue::Message(e.to_string())));
            let _ = weak.update(cx, |this, cx| {
                if generation != this.generation {
                    return;
                }
                this.busy = false;
                match result {
                    Ok(content) => {
                        if replace_key {
                            this.sheet.cache.clear(cx);
                            this.sheet.session = Some(session);
                        }
                        this.sheet.cache.push(index, content, cx);
                        this.prefetch(cx);
                    }
                    Err(Issue::Cancelled) => {}
                    Err(issue) => this.issue = Some(issue),
                }
                cx.notify()
            });
        })
        .detach();
    }

    pub(super) fn unlock(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.allow_password {
            return;
        }
        let key = self.password.read(cx).value().to_string();
        self.password
            .update(cx, |v, cx| v.set_value("", window, cx));
        let Some(session) = &self.sheet.session else {
            return;
        };
        let Some(id) = self.sheet.nav.current() else {
            return;
        };
        let node = self.sheet.nav.catalog.get(id);
        let Some(index) = node.index() else { return };
        if self.nested_unlock.is_some() {
            if !key.is_empty() {
                self.enter_archive(index, Some(key), window, cx);
            }
            return;
        }
        let name = node.name.to_string();
        match session.with_data_password(key) {
            Ok(reader) => {
                self.cancel.cancel();
                self.generation += 1;
                self.cancel = CancellationToken::new();
                self.issue = None;
                self.start_preview(Arc::new(reader), index, name, false, true, cx);
            }
            Err(e) => self.issue = Some(e.into()),
        }
        self.focus(window, cx);
        cx.notify();
    }

    pub(super) fn tiles(&mut self, range: std::ops::Range<usize>, cx: &mut Context<Self>) {
        if range.is_empty() || self.expanded || !self.grid {
            return;
        }
        let range =
            range.start * self.columns..(range.end * self.columns).min(self.sheet.nav.rows.len());
        if self.visible.as_ref().is_some_and(|(rev, active, _)| {
            *rev == self.generation
                && (*active == range
                    || range.len() <= self.columns
                        && active.start <= range.start
                        && active.end >= range.end)
        }) {
            return;
        }
        if let Some((_, _, cancel)) = self.visible.take() {
            cancel.cancel()
        }
        let Some(session) = self.sheet.session.clone() else {
            return;
        };
        let Ok(runtime) = io_runtime() else { return };
        let cancel = self.cancel.child_token();
        self.visible = Some((self.generation, range.clone(), cancel.clone()));
        let nav = &self.sheet.nav;
        let entries = range
            .filter_map(|pos| {
                let node = nav.catalog.get(*nav.rows.get(pos)?);
                let id = node.index()?;
                if node.directory
                    || node.protected()
                    || self.sheet.draft.contains(id)
                    || self.sheet.cache.attempted(id)
                    || node.size()? > 16 * 1024 * 1024
                    || PreviewKind::for_name(&node.name) != PreviewKind::Image
                {
                    return None;
                }
                Some((id, node.name.to_string()))
            })
            .take(160)
            .collect::<Vec<_>>();
        if entries.is_empty() {
            return;
        }
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(75))
                .await;
            for (id, name) in entries {
                if cancel.is_cancelled() {
                    break;
                }
                let feed = session.clone();
                let stop = cancel.clone();
                let next = runtime
                    .spawn(async move {
                        match member_preview::load(&feed, id as u32, &name, stop).await {
                            Ok(Content::Picture { thumb, .. }) => Some(thumb),
                            _ => None,
                        }
                    })
                    .await
                    .unwrap_or(None);
                if cancel.is_cancelled() {
                    break;
                }
                if weak
                    .update(cx, |t, cx| {
                        t.sheet.cache.store_thumb(id, next, cx);
                        cx.notify()
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach()
    }
    fn prefetch(&self, cx: &mut Context<Self>) {
        let Some(pos) = self.sheet.nav.position() else {
            return;
        };
        let Some(session) = self.sheet.session.clone() else {
            return;
        };
        let Ok(runtime) = io_runtime() else { return };
        let nav = &self.sheet.nav;
        if self.grid && !self.expanded {
            return;
        }
        let limit = if self.expanded { 12 } else { 2 };
        let entries: Vec<_> = (1..=limit)
            .flat_map(|d| [pos.checked_add(d), pos.checked_sub(d)])
            .flatten()
            .filter_map(|i| {
                let node = nav.catalog.get(*nav.rows.get(i)?);
                let index = node.index()?;
                if self.sheet.draft.contains(index)
                    || node.protected()
                    || node.directory
                    || node.size()? > 16 * 1024 * 1024
                    || PreviewKind::for_name(&node.name) != PreviewKind::Image
                    || self.sheet.cache.get(index).is_some()
                {
                    return None;
                }
                Some((index, node.name.to_string()))
            })
            .enumerate()
            .filter(|(n, (key, _))| *n < 2 || !self.sheet.cache.attempted(*key))
            .map(|(_, pair)| pair)
            .take(limit)
            .collect();
        if entries.is_empty() {
            return;
        }
        let cancel = self.cancel.clone();
        let generation = self.generation;
        cx.spawn(async move |weak, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(75))
                .await;
            for (pos, (index, name)) in entries.into_iter().enumerate() {
                if cancel.is_cancelled() {
                    break;
                }
                let session = session.clone();
                let token = cancel.clone();
                let Ok(Ok(item)) = runtime
                    .spawn(async move {
                        member_preview::load(&session, index as u32, &name, token).await
                    })
                    .await
                else {
                    continue;
                };
                if weak
                    .update(cx, |this, cx| {
                        if generation != this.generation {
                            return false;
                        }
                        if pos >= 2 {
                            if let Content::Picture { thumb, .. } = item {
                                this.sheet.cache.store_thumb(index, Some(thumb), cx)
                            }
                        } else {
                            this.sheet.cache.push(index, item, cx)
                        }
                        if this.expanded || this.grid {
                            cx.notify()
                        }
                        true
                    })
                    .ok()
                    != Some(true)
                {
                    break;
                }
            }
        })
        .detach();
    }

    fn record_scroll(&mut self) {
        self.sheet.nav.location.first_visible = {
            let scroll = self.sheet.scroll.0.borrow();
            scroll.last_item_size.map_or(0, |v| {
                let height = f32::from(v.item.height).max(1.);
                (f32::from(-scroll.base_handle.offset().y) / height).floor() as usize
            })
        };
    }
    fn location_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.sheet.nav.location.query.clone();
        self.search
            .update(cx, |v, cx| v.set_value(query, window, cx));
        self.focus(window, cx);
        self.selected(false, cx);
        self.sheet
            .scroll
            .scroll_to_item_strict(self.sheet.nav.location.first_visible, ScrollStrategy::Top);
    }
    pub(super) fn visit(
        &mut self,
        id: NodeId,
        flat: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.record_scroll();
        self.sheet.nav.visit(id, flat);
        self.location_changed(window, cx);
    }
    pub(super) fn back(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.record_scroll();
        let moved = if forward {
            self.sheet.nav.forward()
        } else {
            self.sheet.nav.back()
        };
        if moved {
            self.location_changed(window, cx)
        } else if !forward {
            self.pop(window, cx)
        }
    }
    pub(super) fn parent(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.record_scroll();
        if self.sheet.nav.parent() {
            self.location_changed(window, cx)
        } else {
            self.pop(window, cx)
        }
    }
    pub(super) fn pop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(parent) = self.parents.pop() {
            self.sheet.cache.clear(cx);
            self.sheet = parent;
            self.location_changed(window, cx);
        }
    }

    pub(super) fn activate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.sheet.nav.current() else {
            return;
        };
        let n = self.sheet.nav.catalog.get(id);
        if n.directory {
            self.visit(id, false, window, cx);
            return;
        }
        let Some(index) = n.index() else { return };
        if self.sheet.draft.contains(index) {
            self.expand(true, window, cx);
            return;
        }
        if PreviewKind::for_name(&n.name) == PreviewKind::Media {
            if self.playback.is_some() {
                self.playback = None;
                cx.notify()
            } else {
                self.play(cx)
            }
            return;
        }
        if PreviewKind::for_name(&n.name) == PreviewKind::Archive
            || matches!(self.sheet.cache.get(index), Some(Content::Container))
        {
            self.enter_archive(index, None, window, cx);
        } else {
            self.expand(true, window, cx)
        }
    }

    fn enter_archive(
        &mut self,
        index: u64,
        password: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.action.is_some() {
            return;
        }
        if self.parents.len() >= 24 {
            self.status = "已达到嵌套深度上限".into();
            cx.notify();
            return;
        }
        let (Some(session), Ok(runtime)) = (self.sheet.session.clone(), io_runtime()) else {
            return;
        };
        self.record_scroll();
        self.cancel.cancel();
        self.generation += 1;
        self.cancel = CancellationToken::new();
        let cancel = self.cancel.clone();
        let generation = self.generation;
        self.busy = true;
        self.status = "正在打开内层归档…".into();
        cx.notify();
        self.issue = None;
        let input = self.nested_unlock.take();
        let task = runtime.spawn(async move {
            let (child, key) = match input {
                Some(NestedUnlock::Header(child)) => (child, password),
                _ => {
                    let reader = match password {
                        Some(key) => match session.with_data_password(key) {
                            Ok(s) => Arc::new(s),
                            Err(e) => return (Err(Issue::from(e)), None, NestedUnlock::Member),
                        },
                        None => session,
                    };
                    let file = crate::archive_browser::NestedFile::prepare(
                        &reader,
                        index as u32,
                        cancel.clone(),
                    )
                    .await;
                    return match file {
                        Err(e) => (Err(e), None, NestedUnlock::Member),
                        Ok(child) => (
                            child.open(None, cancel).await,
                            Some(reader),
                            NestedUnlock::Header(child),
                        ),
                    };
                }
            };
            (
                child.open(key, cancel).await,
                None,
                NestedUnlock::Header(child),
            )
        });
        cx.spawn_in(window, async move |weak, cx| {
            let (result, reader, next) = task.await.unwrap_or_else(|e| {
                (
                    Err(Issue::Message(e.to_string())),
                    None,
                    NestedUnlock::Member,
                )
            });
            let _ = weak.update_in(cx, |s, w, cx| {
                if generation != s.generation {
                    return;
                }
                s.busy = false;
                s.status.clear();
                if let Some(source) = reader {
                    s.sheet.session = Some(source);
                }
                match result {
                    Ok(view) => {
                        s.sheet.cache.clear(cx);
                        let parent = std::mem::replace(&mut s.sheet, Sheet::new(Arc::new(view)));
                        s.parents.push(parent);
                        s.expand(false, w, cx);
                        s.location_changed(w, cx);
                    }
                    Err(Issue::Password) => {
                        s.nested_unlock = Some(next);
                        s.issue = Some(Issue::Password);
                        s.preview = true;
                        if s.allow_password {
                            s.password.update(cx, |i, cx| {
                                i.set_value("", w, cx);
                                i.focus(w, cx);
                            });
                        }
                    }
                    Err(Issue::Message(e)) => s.status = e,
                    Err(Issue::Cancelled) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }
    pub(super) fn expand(&mut self, expand: bool, window: &mut Window, cx: &mut Context<Self>) {
        if expand
            && self
                .sheet
                .nav
                .current()
                .is_some_and(|id| self.sheet.nav.catalog.get(id).directory)
        {
            self.activate(window, cx);
            return;
        }
        self.expanded = expand;
        if !expand && self.fullscreen_owned {
            if window.is_fullscreen() {
                window.toggle_fullscreen();
            }
            self.fullscreen_owned = false;
        }
        self.shared.update(cx, |s, cx| {
            s.expanded_preview = expand.then_some(self.tab);
            cx.notify()
        });
        self.focus(window, cx);
        self.selected(false, cx);
    }
    pub(super) fn full(&mut self, window: &mut Window) {
        self.fullscreen_owned = !window.is_fullscreen();
        window.toggle_fullscreen();
    }

    pub(super) fn step(&mut self, delta: isize, range: bool, held: bool, cx: &mut Context<Self>) {
        if self.sheet.nav.advance(delta, range, self.expanded) {
            self.selected(held, cx)
        }
    }
    pub(super) fn click(
        &mut self,
        row: usize,
        e: &ClickEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = e.modifiers();
        self.focus(window, cx);
        self.sheet.nav.pick(row, m.secondary(cx), m.shift);
        self.selected(false, cx);
        if e.click_count() == 2 {
            self.activate(window, cx)
        }
    }
    pub(super) fn key(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.repack.is_some() {
            match event.keystroke.key.as_str() {
                "escape" => self.close_repack(window, cx),
                "enter" | "s" if event.keystroke.modifiers.secondary(cx) && !event.is_held => {
                    self.submit_repack(cx)
                }
                _ => return,
            }
            cx.stop_propagation();
            return;
        }
        if self.editing.is_some() && event.keystroke.key.as_str() == "escape" {
            self.editing = None;
            self.focus(window, cx);
            cx.notify();
            cx.stop_propagation();
            return;
        }
        if !self.focus.is_focused(window) {
            return;
        }
        let key = event.keystroke.key.as_str();
        let m = event.keystroke.modifiers;
        let held = event.is_held;
        match key {
            "escape" if self.report.is_some() || self.show_copies => {
                self.report = None;
                self.show_copies = false;
                cx.notify()
            }
            "escape" if self.sheet.names.is_some() && !self.expanded => self.toggle_names(cx),
            "g" if m.secondary(cx) && !held => {
                self.grid = !self.grid;
                self.selected(false, cx)
            }
            "l" if m.secondary(cx) && self.can_decode() => self.toggle_names(cx),
            "s" if m.secondary(cx) && !held => self.save(m.shift, window, cx),
            "z" if m.secondary(cx) && !held => self.undo(m.shift, cx),
            "y" if m.secondary(cx) && !held => self.undo(true, cx),
            "c" if m.secondary(cx) && !held => {
                if m.shift {
                    self.copy_paths(cx)
                } else {
                    self.copy_files(cx)
                }
            }
            "v" if m.secondary(cx) && !held => self.paste(cx),
            "e" if m.secondary(cx) && !held => self.extract_selection(cx),
            "delete" if !held => self.delete(cx),
            "backspace" if m.secondary(cx) && !held => self.delete(cx),
            "f2" if !held => self.field(Field::Rename, window, cx),
            "n" if m.secondary(cx) && m.shift && !held => self.field(Field::Mkdir, window, cx),
            "space" if !held => self.expand(!self.expanded, window, cx),
            "escape" if self.expanded => self.expand(false, window, cx),
            "escape" if !self.sheet.nav.location.query.is_empty() => {
                self.search.update(cx, |v, cx| v.set_value("", window, cx))
            }
            "escape" | "backspace" if !held => self.parent(window, cx),
            "enter" if !held => self.activate(window, cx),
            "f11" if !held => {
                if !self.expanded {
                    self.expand(true, window, cx)
                }
                self.full(window);
            }
            "a" if m.secondary(cx) => {
                self.sheet.nav.location.selection.all(&self.sheet.nav.rows);
                cx.notify();
            }
            "left" if m.alt => self.back(false, window, cx),
            "right" if m.alt => self.back(true, window, cx),
            "left" if !self.grid && !self.expanded => self.parent(window, cx),
            "right" if !self.grid && !self.expanded => self.activate(window, cx),
            "left" => self.step(-1, m.shift, held, cx),
            "right" => self.step(1, m.shift, held, cx),
            "up" => self.step(-(self.columns as isize), m.shift, held, cx),
            "down" => self.step(self.columns as isize, m.shift, held, cx),
            "home" => self.step(isize::MIN, m.shift, held, cx),
            "end" => self.step(isize::MAX, m.shift, held, cx),
            "pageup" => self.step(-14, m.shift, held, cx),
            "pagedown" => self.step(14, m.shift, held, cx),
            "+" | "=" => {
                self.zoom = (self.zoom * 1.25).min(8.);
                cx.notify();
            }
            "-" => {
                self.zoom = (self.zoom / 1.25).max(1.);
                cx.notify();
            }
            "0" => {
                self.zoom = 1.;
                cx.notify();
            }
            _ => {
                cx.propagate();
                return;
            }
        }
        cx.stop_propagation();
    }
}
