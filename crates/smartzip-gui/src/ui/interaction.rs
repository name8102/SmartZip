use super::*;

impl View {
    pub(super) fn selected_prompt(&self, cx: &App) -> Option<(bool, u64, u64)> {
        let state = self.shared.read(cx);
        let all = || {
            [(false, &state.queue), (true, &state.previews)]
                .into_iter()
                .flat_map(|(preview, q)| {
                    q.jobs
                        .iter()
                        .filter(|j| j.prompt.is_some())
                        .map(move |j| (preview, j.id, j.prompt_revision))
                })
        };
        self.pending_selection
            .and_then(|(preview, id)| all().find(|p| p.0 == preview && p.1 == id))
            .or_else(|| all().next())
    }
    fn payloads(
        &self,
        preview: bool,
        id: u64,
        revision: u64,
        count: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        gpui::uniform_list(
            ("prompt-payloads", revision as usize),
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let state = this.shared.read(cx);
                let queue = if preview {
                    &state.previews
                } else {
                    &state.queue
                };
                let Some(job) = queue
                    .jobs
                    .iter()
                    .find(|j| j.id == id && j.prompt_revision == revision)
                else {
                    return vec![];
                };
                let Some(InteractionRequest::Embedded { decision, .. }) = &job.prompt else {
                    return vec![];
                };
                range
                    .filter_map(|index| {
                        let item = decision.findings_summary.get(index)?;
                        let size = item
                            .size
                            .map(size_label)
                            .unwrap_or_else(|| "大小未知".into());
                        let label = format!(
                            "{} · {} · {} · 偏移 {}",
                            index + 1,
                            item.format,
                            size,
                            item.offset
                        );
                        let action = if job.request.operation == TaskOperation::List {
                            "浏览"
                        } else {
                            "提取此项"
                        };
                        Some(
                            div()
                                .h(px(38.))
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    control(("choose-payload", index))
                                        .outline()
                                        .label(action)
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            this.shared.update(cx, |s, cx| {
                                                let q = if preview {
                                                    &mut s.previews
                                                } else {
                                                    &mut s.queue
                                                };
                                                let Some(job) = q.jobs.iter_mut().find(|j| {
                                                    j.id == id && j.prompt_revision == revision
                                                }) else {
                                                    return;
                                                };
                                                if let Some(InteractionRequest::Embedded {
                                                    respond,
                                                    ..
                                                }) = job.prompt.take()
                                                {
                                                    let _ = respond.send(
                                                    smartzip_engine::EmbeddedSelectionChoice::Index(
                                                        index,
                                                    ),
                                                );
                                                    job.phase = Phase::Running;
                                                    job.stage = "继续处理".into();
                                                    cx.notify();
                                                }
                                            });
                                        })),
                                )
                                .child(div().text_sm().child(label))
                                .when(decision.selected_index == Some(index) && count > 1, |row| {
                                    row.child(
                                        div()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child("最大"),
                                    )
                                }),
                        )
                    })
                    .collect()
            }),
        )
        .w_full()
        .h(px(38. * count.min(3) as f32))
        .flex_shrink_0()
    }

    pub(super) fn prompt(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some((is_preview, id, revision)) = self.selected_prompt(cx) else {
            return div().into_any_element();
        };
        let state = self.shared.read(cx);
        let pending: Vec<_> = [(false, &state.queue), (true, &state.previews)]
            .into_iter()
            .flat_map(|(preview, q)| {
                q.jobs
                    .iter()
                    .filter(|j| j.prompt.is_some())
                    .map(move |j| (preview, j.id, j.name()))
            })
            .collect();
        let job = (if is_preview {
            &state.previews
        } else {
            &state.queue
        })
        .jobs
        .iter()
        .find(|j| j.id == id)
        .unwrap();
        let mut encodings = vec![];
        let mut payload_count = 0;
        let browsing = job.request.operation == TaskOperation::List;
        let (title, kind, details) = match job.prompt.as_ref().unwrap() {
            InteractionRequest::Duplicate { duplicate, .. } => (
                "这个归档以前解压过",
                4,
                format!(
                    "{}\n{} · {}\n当时的位置：{}",
                    duplicate
                        .path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy(),
                    history::device_name(duplicate.remote_device.as_deref()),
                    history::local_time(&duplicate.last_success_at),
                    duplicate
                        .output
                        .as_deref()
                        .map_or_else(|| "未知".into(), |p| p.display().to_string())
                ),
            ),
            InteractionRequest::Password { path, remember, .. } => {
                let note = if *remember {
                    "输入的密码将加入密码库"
                } else {
                    "本次输入不加入密码库"
                };
                ("需要归档密码", 0, format!("{}\n{note}", path.display()))
            }
            InteractionRequest::Output { path, output, .. } => (
                "输出位置已存在",
                1,
                format!(
                    "来源：{}\n目标：{}\n选择仅作用于此冲突，覆盖将替换目标内容。",
                    path.display(),
                    output.display()
                ),
            ),
            InteractionRequest::Embedded { path, decision, .. } => {
                payload_count = decision.findings_summary.len();
                (
                    if browsing {
                        "选择要浏览的归档"
                    } else {
                        "选择要提取的归档"
                    },
                    2,
                    format!("{} · 共 {} 项", path.display(), payload_count),
                )
            }
            InteractionRequest::Encoding { path, context, .. } => {
                encodings = context
                    .detected
                    .candidates
                    .iter()
                    .map(|c| c.name.clone())
                    .collect();
                for name in ["utf-8", "gb18030", "big5", "shift_jis", "euc-kr"] {
                    if !encodings.iter().any(|e| e == name) {
                        encodings.push(name.into());
                    }
                }
                (
                    "确认文件名编码",
                    3,
                    format!(
                        "{}\n检测可信度 {:.0}%\n当前文件名：\n{}\n{}",
                        path.display(),
                        context.detected.confidence * 100.,
                        context.preview_names.join("\n"),
                        context.suspicious_reasons.join("；")
                    ),
                )
            }
        };
        let choices: Vec<(String, u8)> = match kind {
            0 => vec![("解锁".into(), 0), ("跳过归档".into(), 1)],
            1 => vec![
                ("自动重命名".into(), 0),
                ("覆盖此项".into(), 1),
                ("跳过".into(), 2),
            ],
            2 if browsing => vec![("取消".into(), 2)],
            2 if payload_count == 1 => vec![("跳过".into(), 2)],
            2 => vec![("全部提取".into(), 1), ("跳过".into(), 2)],
            4 => vec![
                ("重新解压".into(), 0),
                ("跳过".into(), 1),
                ("全部重新解压".into(), 2),
                ("全部跳过".into(), 3),
            ],
            _ => vec![("接受检测结果".into(), 0), ("跳过归档".into(), 1)],
        };
        let view = cx.entity();
        let encoding_menu = control("prompt-encoding-menu").label("其他编码")
            .dropdown_menu(move |mut menu, _, _| {
                for encoding in &encodings {
                    let encoding = encoding.clone();
                    let view = view.clone();
                    menu = menu.item(gpui::component::menu::PopupMenuItem::new(encoding.clone())
                        .on_click(move |_, _, cx| view.update(cx, |this, cx| {
                            this.shared.update(cx, |state, cx| {
                                let queue = if is_preview { &mut state.previews } else { &mut state.queue };
                                let Some(job) = queue.jobs.iter_mut().find(|job| job.id == id && job.prompt_revision == revision) else { return; };
                                if let Some(InteractionRequest::Encoding { respond, .. }) = job.prompt.take() {
                                    let _ = respond.send(smartzip_engine::EncodingConfirmationChoice::Override(encoding.clone()));
                                    job.phase = Phase::Running; job.stage = "继续处理".into();
                                }
                                cx.notify();
                            });
                        })));
                }
                menu
            });
        div().id("pending-interaction").flex_shrink_0().max_h(px(300.)).overflow_y_scroll().border_b_1().border_color(cx.theme().primary).px_5().py_4().flex().flex_col().gap_3()
            .child(div().flex().items_center().justify_between().child(div().text_base().font_weight(gpui::FontWeight::SEMIBOLD).child(format!("待处理 {} · {title}",pending.len())))
                .child(control("locate-prompt").label("定位任务").on_click(cx.listener(move|this,_,_,cx|{this.page=if is_preview{Page::Preview}else{Page::Tasks};this.selected_file=None;this.shared.update(cx,|s,cx|{(if is_preview{&mut s.previews}else{&mut s.queue}).selected=Some(id);cx.notify();});}))))
            .when(pending.len()>1,|el|el.child(div().flex().gap_2().flex_wrap().children(pending.into_iter().enumerate().map(|(i,(preview,job,name))|control(("pending",i)).label(format!("{} · {name}",if preview{"预览"}else{"解压"})).when((preview,job)==(is_preview,id),|b|b.primary()).on_click(cx.listener(move|this,_,_,cx|{this.pending_selection=Some((preview,job));cx.notify();}))))))
            .child(div().id("prompt-evidence").max_h(px(180.)).overflow_y_scroll().text_base().child(details))
            .when(payload_count > 0, |el| el.child(self.payloads(is_preview, id, revision, payload_count, cx)))
            .when(kind==0,|el|el.child(div().flex().items_center().gap_2()
                .child(div().min_w_0().flex_1().child(Input::new(&self.prompt_secret).mask_toggle()))
                .when(self.page!=Page::Passwords,|row|row.child(Button::new("choose-known").ghost().icon(IconName::KeyRound).label("从密码库选择")
                    .on_click(cx.listener(|t,_,_,cx|t.page(Page::Passwords,cx)))))))
            .child(div().flex().gap_2().flex_wrap().when(kind == 3, |el| el.child(encoding_menu)).children(choices.into_iter().enumerate().map(|(index,(label,choice))|{

                control(("prompt-choice",index)).label(label).when(choice==0,|b|b.primary()).on_click(cx.listener(move|this,_,window,cx|{
                    let password=this.prompt_secret.read(cx).value().to_string();
                    if kind==0&&choice==0&&password.is_empty(){return;}
                    this.prompt_secret.update(cx,|input,cx|input.set_value("",window,cx));
                    this.shared.update(cx,|s,cx|{
                        let q=if is_preview{&mut s.previews}else{&mut s.queue};
                        let Some(job)=q.jobs.iter_mut().find(|j|j.id==id&&j.prompt_revision==revision)else{return;};
                        if let Some(prompt)=job.prompt.take(){match prompt{
                            InteractionRequest::Duplicate{respond,..}=>{
                                use smartzip_engine::DuplicateChoice;
                                let _=respond.send(match choice{0=>DuplicateChoice::Extract,2=>DuplicateChoice::ExtractAll,3=>DuplicateChoice::SkipAll,_=>DuplicateChoice::Skip});
                            },
                            InteractionRequest::Password{respond,..}=>{let _=respond.send(if choice==0{Some(password)}else{None});},
                            InteractionRequest::Output{respond,..}=>{let _=respond.send(match choice{0=>smartzip_engine::OutputCollisionStrategy::Rename,1=>smartzip_engine::OutputCollisionStrategy::Overwrite,_=>smartzip_engine::OutputCollisionStrategy::Skip});},
                            InteractionRequest::Embedded{respond,..}=>{let _=respond.send(if choice == 1 && !browsing {smartzip_engine::EmbeddedSelectionChoice::ExtractAll} else {smartzip_engine::EmbeddedSelectionChoice::Skip});},
                            InteractionRequest::Encoding{respond,..}=>{let _=respond.send(match choice{0=>smartzip_engine::EncodingConfirmationChoice::AcceptDetected,1=>smartzip_engine::EncodingConfirmationChoice::SkipArchive,_=>smartzip_engine::EncodingConfirmationChoice::SkipArchive});},
                        }job.phase=Phase::Running;job.stage="继续处理".into();}cx.notify();
                    });
                }))
            }))).into_any_element()
    }
}
