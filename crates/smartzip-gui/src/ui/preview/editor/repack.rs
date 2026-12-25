use super::*;
use crate::{
    runtime::operations::Creation,
    ui::codec::{self, Codec},
};
use smartzip_config::compression::{capabilities, CompressionPreset};

pub(in crate::ui::preview) struct Repack {
    codec: Entity<Codec>,
    name: Entity<InputState>,
    directory: PathBuf,
    original_key: Entity<InputState>,
    replace: bool,
    encrypted: bool,
    keep_key: bool,
    hidden: bool,
    _watch: Subscription,
}

fn original_stem(source: &Path) -> String {
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    let file = name.strip_suffix(".001").unwrap_or(&name);
    let stem = Path::new(file)
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy();
    if write::format_for(source).is_some_and(|f| f.starts_with("tar."))
        && stem.to_ascii_lowercase().ends_with(".tar")
    {
        return stem[..stem.len() - 4].to_owned();
    }
    stem.to_string()
}
impl ArchivePane {
    pub(super) fn encrypted_source(&self) -> bool {
        self.sheet.session.as_ref().is_some_and(|s| {
            let a = s.listing();
            a.header_password_verified
                || a.entries
                    .iter()
                    .any(|e| e.native.as_ref().is_some_and(|n| n.encrypted == Some(true)))
        })
    }
    pub(super) fn open_repack(
        &mut self,
        save_as: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = &self.sheet.view.path;
        let old = write::format_for(path);
        let encrypted = self.encrypted_source();
        let keep_key = self
            .sheet
            .session
            .as_ref()
            .is_some_and(|s| s.has_password());
        let hidden = self
            .sheet
            .session
            .as_ref()
            .is_some_and(|s| s.listing().header_password_verified);
        let format = old.unwrap_or("7z").to_owned();
        let copy = Creation {
            codec: CompressionPreset {
                format,
                ..Default::default()
            },
            comment: self.sheet.draft.comment.clone(),
            ..Default::default()
        };
        let codec = cx.new(|cx| {
            let mut c = Codec::new(copy, true, window, cx);
            c.protected = encrypted;
            c
        });
        let known = old.is_some()
            && self
                .sheet
                .view
                .original
                .as_ref()
                .is_some_and(|s| s.remaining_volumes.is_empty());
        let stem = original_stem(path);
        let name = if old.is_some() {
            format!("{stem} - 副本")
        } else {
            stem
        };
        let watch = cx.observe(&codec, |s, codec, cx| {
            // A conversion is never an in-place operation.
            if write::format_for(&s.sheet.view.path)
                != Some(codec.read(cx).options.codec.format.as_str())
            {
                if let Some(form) = &mut s.repack {
                    form.replace = false;
                }
            }
            cx.notify();
        });
        self.repack = Some(Repack {
            codec,
            name: codec::text("归档名称", name, window, cx),
            original_key: cx.new(|cx| {
                InputState::new(window, cx)
                    .placeholder(if keep_key {
                        "使用打开归档时的密码"
                    } else {
                        "请输入原密码"
                    })
                    .masked(true)
            }),
            directory: path.parent().unwrap_or(Path::new(".")).to_owned(),
            encrypted,
            keep_key,
            hidden,
            replace: known && !save_as,
            _watch: watch,
        });
        self.status.clear();
        self.focus(window, cx);
        cx.notify();
    }
    fn choose_directory(&self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            directories: true,
            files: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(mut dirs))) = rx.await {
                if let Some(dir) = dirs.pop() {
                    let _ = weak.update(cx, |s, cx| {
                        if let Some(form) = &mut s.repack {
                            form.directory = dir;
                            cx.notify();
                        }
                    });
                }
            }
        })
        .detach();
    }
    pub(in crate::ui::preview) fn close_repack(&mut self, w: &mut Window, cx: &mut Context<Self>) {
        if self.action.is_some() {
            return;
        }
        self.repack = None;
        self.status.clear();
        self.focus(w, cx);
        cx.notify();
    }
    fn repack_request(
        &self,
        cx: &App,
    ) -> Result<(PathBuf, bool, WriteOptions, Option<String>), String> {
        let form = self.repack.as_ref().ok_or("请先选择保存方式")?;
        let current = &self.sheet.view.path;
        let c = form.codec.read(cx);
        let options = c.read_options(cx)?;
        let format = options.codec.format.as_str();
        let old_key = form.original_key.read(cx).value().to_string();
        if form.encrypted && !form.keep_key && old_key.is_empty() {
            return Err("需要原归档密码才能读取文件。".into());
        }
        if form.encrypted && !c.decrypt && !capabilities(format).is_some_and(|c| c.encryption) {
            return Err("此格式不能加密。请换用 ZIP 或 7z，或明确移除原有加密。".into());
        }
        let mut params = options.options(c.password(cx)).map_err(|e| e.to_string())?;
        params.recompress = true;
        params.decrypt = c.decrypt;
        let output = if form.replace {
            if write::format_for(current) != Some(format) || params.volume_bytes.is_some() {
                return Err("更换格式或分卷时请另存，不覆盖原件。".into());
            }
            current.clone()
        } else {
            let name = form.name.read(cx).value();
            let name = name.trim();
            if name.is_empty() || matches!(name, "." | "..") || name.contains(['/', '\\', '\0']) {
                return Err("请输入不含路径分隔符的文件名".into());
            }
            let path = form.directory.join(format!("{name}.{format}"));
            if path == *current {
                return Err("请更改名称，或选择替换原件。".into());
            }
            path
        };
        Ok((
            output,
            form.replace,
            params,
            (!old_key.is_empty()).then_some(old_key),
        ))
    }
    pub(in crate::ui::preview) fn submit_repack(&mut self, cx: &mut Context<Self>) {
        if self.action.is_some() {
            return;
        }
        match self.repack_request(cx) {
            Ok((path, replace, options, key)) => self.commit(path, replace, options, key, cx),
            Err(e) => {
                self.status = e;
                cx.notify();
            }
        }
    }
    pub(in crate::ui::preview) fn repack_view(&self, cx: &mut Context<Self>) -> AnyElement {
        let form = self.repack.as_ref().unwrap();
        let format = &form.codec.read(cx).options.codec.format;
        let current = &self.sheet.view.path;
        let active = self.action.is_some();
        let can_replace = write::format_for(current) == Some(format.as_str())
            && self
                .sheet
                .view
                .original
                .as_ref()
                .is_some_and(|s| s.remaining_volumes.is_empty());
        let mut panel = div()
            .w_full()
            .flex()
            .flex_col()
            .gap_3()
            .max_w(px(680.))
            .mx_auto()
            .p_4()
            .child(
                div()
                    .text_lg()
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child("另存与重新压缩"),
            )
            .child(codec::row(
                "原件",
                div()
                    .min_w_0()
                    .text_sm()
                    .text_ellipsis()
                    .child(current.display().to_string()),
                cx,
            ));
        if form.encrypted {
            panel = panel.child(codec::row(
                "原密码",
                Input::new(&form.original_key).mask_toggle(),
                cx,
            ));
        }
        if can_replace {
            panel = panel.child(codec::row(
                "保存到",
                Switch::new("replace-current")
                    .small()
                    .checked(form.replace)
                    .label("替换原归档")
                    .on_change(cx.listener(|s, v: &bool, _, cx| {
                        if let Some(f) = &mut s.repack {
                            f.replace = *v;
                            cx.notify();
                        }
                    })),
                cx,
            ));
        }
        if !form.replace {
            panel = panel
                .child(codec::row(
                    "位置",
                    div()
                        .flex()
                        .gap_2()
                        .items_center()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .text_ellipsis()
                                .text_sm()
                                .child(form.directory.display().to_string()),
                        )
                        .child(
                            Button::new("pick-destination")
                                .outline()
                                .small()
                                .icon(IconName::FolderOpen)
                                .label("选择…")
                                .on_click(cx.listener(|s, _, _, cx| s.choose_directory(cx))),
                        ),
                    cx,
                ))
                .child(codec::row(
                    "名称",
                    div()
                        .flex()
                        .gap_1()
                        .items_center()
                        .child(div().flex_1().min_w_0().child(Input::new(&form.name)))
                        .child(div().text_sm().child(format!(".{format}"))),
                    cx,
                ));
        }
        panel = panel.child(form.codec.clone());
        if form.hidden && format != "7z" && !form.codec.read(cx).decrypt {
            panel = panel.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().danger)
                    .child("此格式不隐藏文件名。"),
            );
        }
        let mut bar = div()
            .flex()
            .p_3()
            .items_center()
            .gap_2()
            .border_t_1()
            .border_color(cx.theme().border)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .id("save-status")
                    .max_h(px(90.))
                    .overflow_y_scroll()
                    .when(!self.status.is_empty(), |e| e.text_color(cx.theme().danger))
                    .child(if let Some((label, _)) = &self.action {
                        label.clone()
                    } else {
                        self.status.clone()
                    }),
            );
        if let Some((_, cancel)) = &self.action {
            let cancel = cancel.clone();
            bar = bar.child(
                Button::new("stop-save")
                    .outline()
                    .label("取消")
                    .on_click(move |_, _, _| cancel.cancel()),
            );
        } else {
            bar = bar
                .child(
                    Button::new("cancel-repack")
                        .ghost()
                        .label("返回")
                        .on_click(cx.listener(|s, _, w, cx| s.close_repack(w, cx))),
                )
                .child(
                    Button::new("repack")
                        .primary()
                        .icon(IconName::Save)
                        .label(if form.replace {
                            "重新压缩并替换"
                        } else {
                            "另存为新归档"
                        })
                        .on_click(cx.listener(|s, _, _, cx| s.submit_repack(cx))),
                );
        }
        div()
            .size_full()
            .flex()
            .flex_col()
            .min_h_0()
            .child(
                div()
                    .id("repack-settings")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .when(active, |e| e.opacity(0.65))
                    .child(panel),
            )
            .child(bar)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn remove_the_entire_container_suffix_when_naming_a_conversion() {
        for (name, stem) in [
            ("旅行.tar.xz.001", "旅行"),
            ("a.b.7z.001", "a.b"),
            ("archive.TAR.GZ", "archive"),
            ("old.rar", "old"),
        ] {
            assert_eq!(original_stem(Path::new(name)), stem);
        }
    }
}
