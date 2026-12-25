//! The source list and the destination stay in view while changing options.
use super::*;
use crate::runtime::operations::{Creation, Tools};
use codec::{choose, row, text, Codec};
use gpui::{component::menu::PopupMenuItem, AnyElement};
use smartzip_config::{PresetAction, PresetGroup};
use smartzip_engine::integrity::Algorithm;
use std::path::Path;

pub(super) const GROUPS: [PresetGroup; 3] = [
    PresetGroup::Together,
    PresetGroup::Separate,
    PresetGroup::ByDirectory,
];
pub(super) const GROUP_NAMES: [&str; 3] = ["合并到一个包", "分别压缩", "按所在目录分组"];
const TOOLS: [TaskOperation; 8] = [
    TaskOperation::Check,
    TaskOperation::Recover,
    TaskOperation::Digest,
    TaskOperation::Manifest,
    TaskOperation::VerifyManifest,
    TaskOperation::Detect,
    TaskOperation::List,
    TaskOperation::Extract,
];

pub(super) struct Composer {
    shared: Entity<Workspace>,
    paths: Vec<PathBuf>,
    operation: TaskOperation,
    codec: Entity<Codec>,
    group: PresetGroup,
    template: Entity<InputState>,
    preset_name: Entity<InputState>,
    save_preset: bool,
    destination: Option<PathBuf>,
    tools: Tools,
    secret: Entity<InputState>,
    error: String,
    _subscriptions: Vec<Subscription>,
}
fn base(path: &Path) -> String {
    path.file_name()
        .unwrap_or_else(|| path.as_os_str())
        .to_string_lossy()
        .into_owned()
}
fn parent(path: &Path) -> String {
    path.parent().unwrap_or(Path::new("")).display().to_string()
}

impl Composer {
    pub(super) fn new(
        shared: Entity<Workspace>,
        operation: TaskOperation,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let codec = cx.new(|cx| Codec::new(Creation::default(), false, window, cx));
        let template = text("{name}.{format}", "", window, cx);
        Self {
            shared,
            paths: vec![],
            operation,
            group: PresetGroup::Together,
            save_preset: false,
            _subscriptions: vec![
                cx.observe(&codec, |_, _, cx| cx.notify()),
                cx.observe(&template, |_, _, cx| cx.notify()),
            ],
            codec,
            template,
            destination: None,
            tools: Tools::default(),
            secret: cx.new(|cx| {
                InputState::new(window, cx)
                    .masked(true)
                    .placeholder("已知密码，仅用于本次任务")
            }),
            preset_name: text("预设名", "", window, cx),
            error: String::new(),
        }
    }
    fn single(&self) -> bool {
        matches!(
            self.operation,
            TaskOperation::Manifest
                | TaskOperation::VerifyManifest
                | TaskOperation::List
                | TaskOperation::Extract
                | TaskOperation::Recover
        )
    }
    fn manifest(&self) -> bool {
        matches!(
            self.operation,
            TaskOperation::Manifest | TaskOperation::VerifyManifest
        )
    }
    pub(super) fn add(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        if paths.is_empty() {
            return;
        }
        self.error.clear();
        if self.single() {
            if paths.len() != 1 {
                self.error = "这项操作一次只选择一个输入，后续分卷请用「添加分卷」。".into();
                cx.notify();
                return;
            }
            self.paths.clear();
            self.tools.volumes.clear();
            self.tools.members.clear();
            self.destination = None;
        }
        let mut known = self
            .paths
            .iter()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        self.paths
            .extend(paths.into_iter().filter(|p| known.insert(p.clone())));
        cx.notify();
    }
    pub(super) fn apply(&mut self, p: Creation, window: &mut Window, cx: &mut Context<Self>) {
        self.group = p.group;
        self.template
            .update(cx, |v, cx| v.set_value(p.template.clone(), window, cx));
        self.codec = cx.new(|cx| Codec::new(p, false, window, cx));
        self._subscriptions[0] = cx.observe(&self.codec, |_, _, cx| cx.notify());
        self.error.clear();
        cx.notify();
    }
    pub(super) fn setup(&mut self, job: JobRequest, window: &mut Window, cx: &mut Context<Self>) {
        self.paths = job.paths;
        self.operation = job.operation;
        self.tools = job.settings.tools;
        self.destination = job.settings.output;
        if let Some(p) = job.settings.creation {
            self.apply(p, window, cx);
        }
        self.secret.update(cx, |s, cx| s.set_value("", window, cx));
        self.error.clear();
        cx.notify();
    }
    fn pick(&mut self, volumes: bool, cx: &mut Context<Self>) {
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: volumes || !self.manifest(),
            directories: !volumes && (self.manifest() || self.operation == TaskOperation::Create),
            multiple: volumes || !self.single(),
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = receiver.await {
                let _ = weak.update(cx, |t, cx| {
                    if !volumes {
                        t.add(paths, cx);
                        return;
                    }
                    for p in paths {
                        if !t.tools.volumes.contains(&p) && !t.paths.contains(&p) {
                            t.tools.volumes.push(p);
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn pick_dest(&mut self, cx: &mut Context<Self>) {
        if self.operation == TaskOperation::Manifest {
            let root = self
                .paths
                .first()
                .and_then(|p| p.parent())
                .unwrap_or(Path::new("."));
            let receiver = cx.prompt_for_new_path(root, Some("checksums.txt"));
            cx.spawn(async move |weak, cx| {
                if let Ok(Ok(Some(path))) = receiver.await {
                    let _ = weak.update(cx, |t, cx| {
                        t.destination = Some(path);
                        cx.notify();
                    });
                }
            })
            .detach();
            return;
        }
        let file = self.operation == TaskOperation::VerifyManifest;
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: file,
            directories: !file,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(mut dest))) = receiver.await {
                let _ = weak.update(cx, |t, cx| {
                    t.destination = dest.pop();
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn values(&self, cx: &App) -> Result<Creation, String> {
        let mut p = self.codec.read(cx).read_options(cx)?;
        p.group = self.group;
        p.template = self.template.read(cx).value().trim().to_owned();
        Ok(p)
    }
    fn write_preset(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        let name = self.preset_name.read(cx).value().trim().to_string();
        let p = self.values(cx)?;
        let item = p.preset(name.clone());
        item.validate(&name).map_err(|e| e.to_string())?;
        self.shared
            .update(cx, |s, cx| s.save_preset(name, Some(item), false, cx))?;
        self.preset_name
            .update(cx, |v, cx| v.set_value("", window, cx));
        self.save_preset = false;
        self.error.clear();
        Ok(())
    }
    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<(), String> {
        if self.paths.is_empty() {
            return Err("请先选取文件或目录".into());
        }
        let config = self.shared.read(cx).config.as_ref().ok_or("配置尚未载入")?;
        let mut settings = TaskSettings {
            output: self.destination.clone(),
            tools: self.tools.clone(),
            ..Default::default()
        };
        let creating = self.operation == TaskOperation::Create;
        if creating {
            let p = self.values(cx)?;
            let password = self.codec.read(cx).password(cx);
            p.options(password.clone()).map_err(|e| e.to_string())?;
            p.output_name(&self.paths).map_err(|e| e.to_string())?;
            settings.creation = Some(p);
            settings.passwords = password.into_iter().collect();
        } else {
            if self.manifest() && self.destination.is_none() {
                return Err("请选择校验清单".into());
            }
            if self.operation == TaskOperation::Recover && self.destination.is_none() {
                settings.output =
                    Some(self.paths[0].with_file_name(format!("{}-恢复", base(&self.paths[0]))));
            }
            let password = self.secret.read(cx).value().to_string();
            if !password.is_empty() {
                settings.passwords.push(password);
            }
            if !settings.tools.volumes.is_empty() && self.paths.len() != 1 {
                return Err("手动指定分卷时，请只保留首卷作为主输入。".into());
            }
        }
        settings.temporary_passwords = !settings.passwords.is_empty();
        let request = JobRequest {
            operation: self.operation,
            paths: self.paths.clone(),
            settings,
            resolved: Some(config.resolved.clone()),
        };
        self.shared.update(cx, |s, cx| {
            s.submit(request);
            cx.notify();
        });
        self.codec.update(cx, |c, cx| c.clear_secret(window, cx));
        self.secret.update(cx, |v, cx| v.set_value("", window, cx));
        self.paths.clear();
        self.tools.volumes.clear();
        self.tools.members.clear();
        self.error.clear();
        if !creating {
            self.destination = None;
        }
        Ok(())
    }
    pub(super) fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.start(window, cx) {
            self.error = e;
        }
        cx.notify();
    }
    fn files(&self, cx: &mut Context<Self>) -> AnyElement {
        let label = if self.manifest() {
            "选择目录…"
        } else if self.single() && !self.paths.is_empty() {
            "更换…"
        } else {
            "添加…"
        };
        let mut panel = div().flex().flex_col().flex_1().min_w_0().min_h_0().child(
            div()
                .flex()
                .items_center()
                .px_3()
                .h(px(44.))
                .flex_shrink_0()
                .gap_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(
                    div()
                        .flex_1()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_sm()
                        .child(format!("输入  ·  {}", self.paths.len())),
                )
                .child(
                    Button::new("add")
                        .ghost()
                        .icon(IconName::Plus)
                        .label(label)
                        .on_click(cx.listener(|t, _, _, cx| t.pick(false, cx))),
                )
                .when(!self.paths.is_empty(), |e| {
                    e.child(Button::new("clear").ghost().small().label("清空").on_click(
                        cx.listener(|t, _, _, cx| {
                            t.paths.clear();
                            t.tools.members.clear();
                            t.tools.volumes.clear();
                            cx.notify();
                        }),
                    ))
                }),
        );
        if self.paths.is_empty() {
            panel = panel.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .justify_center()
                    .items_center()
                    .gap_3()
                    .child(crate::glyphs::folder(45.))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(if self.operation == TaskOperation::Create {
                                "拖入文件或文件夹"
                            } else if self.manifest() {
                                "拖入要校验的目录"
                            } else {
                                "拖入文件"
                            }),
                    )
                    .child(
                        Button::new("choose-inputs")
                            .outline()
                            .label("选择…")
                            .on_click(cx.listener(|t, _, _, cx| t.pick(false, cx))),
                    ),
            );
        } else {
            panel = panel.child(
                gpui::uniform_list(
                    "compose-files",
                    self.paths.len(),
                    cx.processor(|t, range: std::ops::Range<usize>, _, cx| {
                        range
                            .map(|i| {
                                let p = &t.paths[i];
                                let reveal = p.clone();
                                div()
                                    .id(("compose-input", i))
                                    .flex()
                                    .h(px(49.))
                                    .items_center()
                                    .w_full()
                                    .gap_2()
                                    .px_3()
                                    .when(i % 2 == 1, |e| e.bg(cx.theme().sidebar.opacity(0.56)))
                                    .child(
                                        Icon::new(if t.manifest() {
                                            IconName::Folder
                                        } else {
                                            IconName::File
                                        })
                                        .size(px(18.))
                                        .text_color(cx.theme().muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .id(("source", i))
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .cursor_pointer()
                                            .on_click(move |_, _, cx| cx.reveal_path(&reveal))
                                            .child(div().text_ellipsis().child(base(p)))
                                            .child(
                                                div()
                                                    .text_xs()
                                                    .text_ellipsis()
                                                    .text_color(cx.theme().muted_foreground)
                                                    .child(parent(p)),
                                            ),
                                    )
                                    .child(
                                        Button::new(("remove", i))
                                            .ghost()
                                            .small()
                                            .icon(IconName::X)
                                            .tooltip("从列表移除")
                                            .on_click(cx.listener(move |t, _, _, cx| {
                                                if i < t.paths.len() {
                                                    t.paths.remove(i);
                                                    t.tools.members.clear();
                                                    if t.paths.is_empty() {
                                                        t.tools.volumes.clear();
                                                    }
                                                    cx.notify();
                                                }
                                            })),
                                    )
                            })
                            .collect()
                    }),
                )
                .flex_1()
                .min_h_0(),
            );
        }
        panel.into_any_element()
    }
    fn preset_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let all = self
            .shared
            .read(cx)
            .config
            .as_ref()
            .map(|c| c.resolved.values.available_presets())
            .unwrap_or_default();
        Button::new("create-preset")
            .outline()
            .icon(IconName::ChevronDown)
            .label("套用预设")
            .dropdown_menu(move |mut menu, _, _| {
                for (name, p) in all.iter().filter(|(_, p)| p.action == PresetAction::Create) {
                    let Ok(creation) = Creation::from_preset(p.clone()) else {
                        continue;
                    };
                    let weak = weak.clone();
                    let label = if p.label.is_empty() {
                        name.clone()
                    } else {
                        p.label.clone()
                    };
                    menu = menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                        let _ = weak.update(cx, |t, cx| t.apply(creation.clone(), window, cx));
                    }));
                }
                menu
            })
            .into_any_element()
    }
    fn destination(&self, cx: &mut Context<Self>) -> AnyElement {
        let label = if self.manifest() {
            "清单文件"
        } else {
            "保存到"
        };
        let dest = self
            .destination
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|| match self.operation {
                TaskOperation::Recover => self
                    .paths
                    .first()
                    .map(|p| format!("{}-恢复", p.display()))
                    .unwrap_or_else(|| "源文件旁新建恢复目录".into()),
                TaskOperation::Manifest | TaskOperation::VerifyManifest => "选择清单…".into(),
                _ => self
                    .paths
                    .first()
                    .map(|p| parent(p))
                    .unwrap_or_else(|| "首个输入所在目录".into()),
            });
        row(
            label,
            div()
                .flex()
                .gap_1()
                .items_center()
                .min_w_0()
                .child(
                    div()
                        .id("output")
                        .text_sm()
                        .cursor_pointer()
                        .flex_1()
                        .min_w_0()
                        .text_ellipsis()
                        .child(dest.clone())
                        .on_click(cx.listener(|t, _, _, cx| t.pick_dest(cx))),
                )
                .when(self.destination.is_some(), |e| {
                    e.child(
                        Button::new("reset-dest")
                            .ghost()
                            .small()
                            .icon(IconName::X)
                            .tooltip("恢复默认位置")
                            .on_click(cx.listener(|t, _, _, cx| {
                                t.destination = None;
                                cx.notify();
                            })),
                    )
                })
                .child(
                    Button::new("pick-dest")
                        .ghost()
                        .icon(IconName::FolderOpen)
                        .tooltip(dest)
                        .on_click(cx.listener(|t, _, _, cx| t.pick_dest(cx))),
                ),
            cx,
        )
        .into_any_element()
    }
    fn create_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let i = GROUPS
            .iter()
            .position(|g| *g == self.group)
            .unwrap_or_default();
        let name = if self.group == PresetGroup::Together {
            "归档名称"
        } else {
            "名称模板"
        };
        let mut panel = div().flex().flex_col().gap_2().child(row(
            "预设",
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(self.preset_menu(cx))
                .child(
                    Button::new("preset-save")
                        .ghost()
                        .small()
                        .label("存为预设…")
                        .on_click(cx.listener(|t, _, _, cx| {
                            t.save_preset = !t.save_preset;
                            cx.notify();
                        })),
                ),
            cx,
        ));
        if self.save_preset {
            panel=panel.child(row("预设名",div().flex().items_center().gap_1().child(div().flex_1().min_w_0().child(Input::new(&self.preset_name)))
                .child(Button::new("write-preset").primary().label("保存").on_click(cx.listener(|t,_,w,cx|{if let Err(e)=t.write_preset(w,cx){t.error=e;}cx.notify();}))),cx))
                .child(div().text_xs().text_color(cx.theme().muted_foreground).child("保存格式、分组、名称模板、筛选及加密要求。密码使用时再填，注释、包内位置和完成后动作不保存。"));
        }
        panel = panel
            .child(row(
                "分组",
                choose(
                    "group",
                    GROUP_NAMES[i],
                    GROUP_NAMES.iter().map(|s| s.to_string()).collect(),
                    Some(i),
                    cx,
                    |s, i, _, _| s.group = GROUPS[i],
                ),
                cx,
            ))
            .child(self.destination(cx))
            .child(row(name, Input::new(&self.template), cx));
        if self.group != PresetGroup::Together {
            panel = panel.child(
                div()
                    .pl(px(86.))
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child("{name} 名称 · {index} 序号 · {format} 格式"),
            );
        }
        panel.child(self.codec.clone()).into_any_element()
    }
    fn tool_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        use TaskOperation::*;
        let i = TOOLS.iter().position(|o| *o == self.operation);
        let labels = vec![
            "校验归档",
            "抢救文件",
            "计算摘要",
            "生成校验清单",
            "核对校验清单",
            "检测内嵌归档",
            "按顺序打开分卷",
            "按顺序解压分卷",
        ];
        let mut p = div().flex().flex_col().gap_3().child(row(
            "操作",
            choose(
                "tool",
                labels[i.unwrap_or(0)],
                labels.iter().map(|s| s.to_string()).collect(),
                i,
                cx,
                |s, i, window, cx| {
                    s.operation = TOOLS[i];
                    s.destination = None;
                    s.error.clear();
                    s.secret.update(cx, |v, cx| v.set_value("", window, cx));
                    if !matches!(s.operation, Check | Recover | Extract | List) {
                        s.tools.volumes.clear();
                    }
                    if !matches!(s.operation, Check | Recover) {
                        s.tools.members.clear();
                    }
                    if s.single() && s.paths.len() > 1 {
                        s.paths.clear();
                    }
                },
            ),
            cx,
        ));
        if matches!(
            self.operation,
            Recover | Manifest | VerifyManifest | Extract
        ) {
            p = p.child(self.destination(cx));
        }
        if matches!(self.operation, Manifest | Digest) {
            let list = [Algorithm::Sha256, Algorithm::Blake3, Algorithm::Crc32];
            let i = list
                .iter()
                .position(|a| *a == self.tools.algorithm)
                .unwrap();
            let names = ["SHA-256", "BLAKE3", "CRC32"];
            p = p.child(row(
                "算法",
                choose(
                    "digest",
                    names[i],
                    names.iter().map(|s| s.to_string()).collect(),
                    Some(i),
                    cx,
                    |s, i, _, _| {
                        s.tools.algorithm =
                            [Algorithm::Sha256, Algorithm::Blake3, Algorithm::Crc32][i]
                    },
                ),
                cx,
            ));
        }
        if self.operation == Check {
            let names = ["完整校验", "快速检查目录", "递归校验"];
            let i = if self.tools.recursive {
                2
            } else {
                usize::from(self.tools.quick)
            };
            p = p.child(row(
                "范围",
                choose(
                    "check",
                    names[i],
                    names.iter().map(|s| s.to_string()).collect(),
                    Some(i),
                    cx,
                    |s, i, _, _| {
                        s.tools.recursive = i == 2;
                        s.tools.quick = i == 1;
                    },
                ),
                cx,
            ));
        }
        if self.operation == Recover {
            p = p
                .child(
                    Switch::new("retry-recovery")
                        .checked(self.tools.retry)
                        .label("补卷后续接已有恢复目录")
                        .on_change(cx.listener(|s, v: &bool, _, cx| {
                            s.tools.retry = *v;
                            cx.notify();
                        })),
                )
                .child(
                    Switch::new("salvage")
                        .checked(self.tools.keep_incomplete)
                        .label("隔离保留未完整恢复的文件")
                        .on_change(cx.listener(|s, v: &bool, _, cx| {
                            s.tools.keep_incomplete = *v;
                            cx.notify();
                        })),
                );
        }
        if matches!(self.operation, Check | Recover | List | Extract) {
            if !self.tools.members.is_empty() {
                p = p.child(row(
                    "成员",
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(format!("已选择 {} 项", self.tools.members.len()))
                        .child(
                            Button::new("all")
                                .small()
                                .ghost()
                                .label("改为全部")
                                .on_click(cx.listener(|s, _, _, cx| {
                                    s.tools.members.clear();
                                    cx.notify();
                                })),
                        ),
                    cx,
                ));
            }
            p = p
                .child(row("密码", Input::new(&self.secret), cx))
                .child(row(
                    "后续卷",
                    Button::new("parts")
                        .outline()
                        .label("添加分卷…")
                        .on_click(cx.listener(|s, _, _, cx| s.pick(true, cx))),
                    cx,
                ));
            if self.tools.volumes.is_empty() {
                p = p.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(
                        "常规分卷只需选择首卷。文件改过名或不在同一目录时，按实际顺序补齐后续卷。",
                    ),
                );
            }
            for (i, path) in self.tools.volumes.iter().enumerate() {
                p = p.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(div().min_w_0().flex_1().text_ellipsis().child(format!(
                            "{}. {}",
                            i + 2,
                            base(path)
                        )))
                        .child(
                            Button::new(("up", i))
                                .small()
                                .ghost()
                                .icon(IconName::ArrowUp)
                                .disabled(i == 0)
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if i > 0 && i < s.tools.volumes.len() {
                                        s.tools.volumes.swap(i, i - 1);
                                    }
                                    cx.notify();
                                })),
                        )
                        .child(
                            Button::new(("delete", i))
                                .small()
                                .ghost()
                                .icon(IconName::X)
                                .on_click(cx.listener(move |s, _, _, cx| {
                                    if i < s.tools.volumes.len() {
                                        s.tools.volumes.remove(i);
                                    }
                                    cx.notify();
                                })),
                        ),
                );
            }
        }
        p.into_any_element()
    }
}
impl Render for Composer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let create = self.operation == TaskOperation::Create;
        let compact = window.viewport_size().width < px(765.);
        let title = if create {
            "压缩设置"
        } else {
            "校验与恢复"
        };
        let mut target = String::new();
        if create && !self.paths.is_empty() {
            let mut p = self.codec.read(cx).options.clone();
            p.template = self.template.read(cx).value().to_string();
            target = if self.group == PresetGroup::Together {
                p.output_name(&self.paths).unwrap_or_default()
            } else {
                format!(
                    "{} · {}",
                    GROUP_NAMES[if self.group == PresetGroup::Separate {
                        1
                    } else {
                        2
                    }],
                    p.codec.format.to_ascii_uppercase()
                )
            };
        }
        div()
            .id("compose")
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .when(compact, |el| el.flex_col())
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add(paths.paths().to_vec(), cx)
            }))
            .child(self.files(cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .min_h_0()
                    .min_w_0()
                    .when(compact, |el| el.h(gpui::relative(0.67)).border_t_1())
                    .when(!compact, |el| {
                        el.w(px(if window.viewport_size().width > px(1160.) {
                            453.
                        } else {
                            379.
                        }))
                        .border_l_1()
                    })
                    .border_color(cx.theme().border)
                    .child(
                        div()
                            .px_4()
                            .flex()
                            .h(px(44.))
                            .flex_shrink_0()
                            .items_center()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(title),
                    )
                    .child(
                        div()
                            .id("options")
                            .p_4()
                            .overflow_y_scroll()
                            .flex_1()
                            .min_h_0()
                            .child(if create {
                                self.create_settings(cx)
                            } else {
                                self.tool_settings(cx)
                            }),
                    )
                    .when(!self.error.is_empty(), |e| {
                        e.child(
                            div()
                                .text_sm()
                                .px_4()
                                .pb_2()
                                .text_color(cx.theme().danger)
                                .child(self.error.clone()),
                        )
                    })
                    .child(
                        div()
                            .h(px(54.))
                            .flex_shrink_0()
                            .border_t_1()
                            .border_color(cx.theme().border)
                            .flex()
                            .items_center()
                            .px_3()
                            .gap_2()
                            .child(
                                div()
                                    .text_sm()
                                    .min_w_0()
                                    .flex_1()
                                    .text_ellipsis()
                                    .child(target),
                            )
                            .child(
                                Button::new("start")
                                    .primary()
                                    .disabled(self.paths.is_empty())
                                    .label(if create {
                                        "开始压缩"
                                    } else {
                                        self.operation.label()
                                    })
                                    .on_click(cx.listener(|s, _, w, cx| s.run(w, cx))),
                            ),
                    ),
            )
    }
}
