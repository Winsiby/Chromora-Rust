//! One temporary card shares the inspector's normal controls and numerical input.
use super::*;
use crate::app::reference::{Action as Ref, Comparison, Permission};
use chromora::core::reference_match::MatchMode;

fn row() -> gpui::Div {
    div().flex().flex_wrap().items_center().gap(px(6.))
}
fn hint(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .text_size(px(11.))
        .text_color(theme::muted())
        .child(text.into())
}

fn field_name(key: &str) -> String {
    let label = match key {
        "exposure" => "曝光",
        "temperature" => "色温偏移",
        "tint" => "色调",
        "contrast" => "对比度",
        "highlights" => "高光",
        "shadows" => "阴影",
        "whites" => "白色色阶",
        "blacks" => "黑色色阶",
        "vibrance" => "自然饱和度",
        "saturation" => "饱和度",
        "curves" => "曲线",
        "colorBalance" => "分级平衡",
        "clarity" => "清晰度",
        "sharpening" => "锐化",
        "dehaze" => "去雾",
        "denoise" => "降噪",
        "skinTone" => "均匀肤色",
        "smoothing" => "平滑皮肤",
        "blemishes" => "弱化瑕疵",
        "texture" => "保留纹理",
        _ => {
            for (band, name) in HSL_BANDS.iter().copied().chain([
                ("shadow", "阴影"),
                ("midtone", "中间调"),
                ("highlight", "高光"),
            ]) {
                if let Some(suffix) = key.strip_prefix(band) {
                    let component = match suffix {
                        "Hue" => "色相",
                        "Sat" => "饱和度",
                        "Lum" => "明亮度",
                        _ => continue,
                    };
                    return format!("{name}·{component}");
                }
            }
            key
        }
    };
    label.to_owned()
}

impl Workbench {
    /// A request racing an inline edit must not displace the user's input.
    pub(crate) fn has_uncommitted_input(&self) -> bool {
        self.tools.input.is_some()
            || !self.tools.committed_inputs.is_empty()
            || self.slider_drags.borrow().values().any(|d| d.get())
            || self.curve_dragging
            || self.editing_region
            || self.tools.mask_draft.is_some()
            || self.tools.mask_draw.is_some()
    }

    fn ref_button(
        &self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        enabled: bool,
        selected: bool,
        action: Ref,
    ) -> AnyElement {
        action_button(
            id,
            label,
            enabled,
            selected,
            AppAction::Reference(action),
            self.on_action.clone(),
        )
        .into_any_element()
    }

    pub(super) fn agent_panel(&self) -> AnyElement {
        let v = &self.snapshot.reference;
        let p = v.permissions;
        let active = v.active;
        let enabled = self.enabled() && !active;
        let mut grants = row();
        for (key, label, grant, allowed, selected) in [
            ("read", "读取参数", Permission::Read, true, p.read),
            ("draft", "生成草稿", Permission::Draft, p.read, p.draft),
            (
                "preview",
                "读取缩略图",
                Permission::Preview,
                p.read,
                p.preview,
            ),
            ("apply", "直接应用", Permission::Apply, p.draft, p.apply),
        ] {
            grants = grants.child(self.ref_button(
                format!("grant-{key}"),
                format!("{} {label}", if selected { "✓" } else { "○" }),
                enabled && allowed,
                selected,
                Ref::Permission(grant),
            ));
        }
        let mut panel = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme::edge())
            .pb(px(12.))
            .child(section_title(if active {
                "外部智能体 · 会话已开启"
            } else {
                "外部智能体"
            }))
            .child(hint(
                "仅授权当前照片，切图或关闭后失效。工作台 ID 只应交给可信的本机程序。",
            ))
            .child(grants)
            .child(hint(
                "缩略图可能由外部工具转发给模型。未授权直接应用时，须在调色面板确认。",
            ));
        if p.draft {
            panel = panel
                .child(hint("可选：允许读取指定目录内的参考图和参数文件。"))
                .child(
                    row()
                        .child(self.ref_button(
                            "grant-dir",
                            "选择参考目录…",
                            enabled,
                            false,
                            Ref::PickFolder,
                        ))
                        .child(self.ref_button(
                            "clear-dir",
                            "清除目录",
                            enabled && v.folder.is_some(),
                            false,
                            Ref::ClearFolder,
                        )),
                )
                .when_some(v.folder.clone(), |d, name| d.child(hint(name)));
        }
        panel
            .child(
                row()
                    .child(self.ref_button(
                        "toggle-live",
                        if active {
                            "撤销授权"
                        } else {
                            "开启本次会话"
                        },
                        active || (enabled && p.read),
                        !active && p.read,
                        Ref::ToggleSession,
                    ))
                    .when(active, |d| {
                        d.child(self.ref_button(
                            "copy-live",
                            "复制工作台 ID",
                            true,
                            true,
                            Ref::CopyWorkspace,
                        ))
                    }),
            )
            .into_any_element()
    }

    fn ref_compare_button(&self, wide: bool, cx: &mut Context<Self>) -> AnyElement {
        let v = &self.snapshot.reference;
        let en = self.enabled() && v.reference.is_some();
        if wide || !en {
            return self.ref_button(
                "ref-side",
                "参考图对照",
                en,
                v.comparison == Comparison::Reference,
                Ref::Compare(Comparison::Reference),
            );
        }
        div()
            .id("ref-hold")
            .flex_shrink_0()
            .py(px(8.))
            .px(px(9.))
            .rounded(px(5.))
            .bg(theme::elevated())
            .text_size(px(11.))
            .text_color(theme::text())
            .cursor_pointer()
            .child("按住看参考图")
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    this.dispatch(
                        AppAction::Reference(Ref::Compare(Comparison::Reference)),
                        w,
                        cx,
                    );
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    this.dispatch(AppAction::Reference(Ref::Compare(Comparison::Off)), w, cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, w, cx| {
                    if this.snapshot.reference.comparison == Comparison::Reference {
                        this.dispatch(AppAction::Reference(Ref::Compare(Comparison::Off)), w, cx);
                    }
                }),
            )
            .into_any_element()
    }

    pub(super) fn reference_card(&self, wide: bool, cx: &mut Context<Self>) -> AnyElement {
        let v = &self.snapshot.reference;
        let en = self.enabled();
        let mut card = div()
            .id("ref-card")
            .flex_shrink_0()
            .flex()
            .flex_col()
            .gap(px(8.))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, w, cx| {
                cx.stop_propagation();
                if let [p] = paths.paths() {
                    if this.enabled() {
                        this.dispatch(AppAction::Reference(Ref::Drop(p.clone())), w, cx);
                    }
                }
            }));
        if !v.pending && !v.draft {
            return card
                .child(self.ref_button("ref-open", "参考调色…", en, false, Ref::Pick))
                .into_any_element();
        }
        card = card
            .p(px(10.))
            .border_1()
            .border_color(theme::edge())
            .rounded(px(6.))
            .bg(theme::well());
        if v.pending {
            return card
                .child(
                    row()
                        .justify_between()
                        .child(section_title("参考调色 · 分析中"))
                        .child(self.ref_button("ref-stop", "取消匹配", en, false, Ref::CancelJob)),
                )
                .child(hint("可继续手调，旧的匹配结果不会覆盖修改。"))
                .into_any_element();
        }
        card = card
            .child(
                row()
                    .justify_between()
                    .child(section_title("参考调色 · 预览中"))
                    .child(self.ref_button("ref-discard", "取消", en, false, Ref::Discard)),
            )
            .child(
                row()
                    .when_some(v.reference.clone(), |d, image| {
                        d.child(
                            img(ImageSource::Render(image))
                                .w(px(62.))
                                .h(px(46.))
                                .object_fit(ObjectFit::Contain),
                        )
                    })
                    .child(div().flex_1().min_w_0().child(section_title(v.title)))
                    .child(self.ref_button("ref-swap", "更换参考", en, false, Ref::Pick)),
            )
            .child(hint(v.summary.clone()));
        if v.can_refit && !v.exact {
            card = card.child(
                row()
                    .child(self.ref_button(
                        "ref-auto",
                        "自动",
                        en,
                        false,
                        Ref::Match(MatchMode::Auto),
                    ))
                    .child(self.ref_button(
                        "ref-paired",
                        "同图",
                        en,
                        false,
                        Ref::Match(MatchMode::Paired),
                    ))
                    .child(self.ref_button(
                        "ref-style",
                        "风格",
                        en,
                        false,
                        Ref::Match(MatchMode::Style),
                    )),
            );
        }
        if !v.exact {
            card = card.child(self.numeric_control(
                "reference-strength",
                "强度 %",
                v.strength * 100.,
                0.,
                100.,
                1.,
                70.,
                en,
                InputTarget::ReferenceStrength,
                cx,
            ));
        }
        let locked = v.locks.contains("exposure");
        let mut options = row().child(self.ref_button(
            "ref-exposure",
            if locked {
                "✓ 锁定曝光"
            } else {
                "锁定曝光"
            },
            en,
            locked,
            if locked {
                Ref::ToggleLock("exposure".into())
            } else {
                Ref::Restore("exposure".into())
            },
        ));
        if v.can_refit && !v.exact {
            options = if self.snapshot.settings.skin_region.is_some() {
                options.child(self.ref_button(
                    "ref-skin",
                    "保护已选肤色区域",
                    en,
                    v.protect_skin,
                    Ref::ToggleSkin,
                ))
            } else {
                options.child(action_button(
                    "ref-select-skin",
                    "选择肤色区域",
                    en,
                    false,
                    AppAction::SetPanel("portrait"),
                    self.on_action.clone(),
                ))
            };
        }
        card = card
            .child(options)
            .child(
                row()
                    .child(self.ref_button(
                        "ref-before",
                        "匹配前",
                        en && v.before.is_some(),
                        v.comparison == Comparison::Before,
                        Ref::Compare(Comparison::Before),
                    ))
                    .when(v.reference.is_some(), |d| {
                        d.child(self.ref_compare_button(wide, cx))
                    }),
            )
            .child(
                row()
                    .justify_between()
                    .child(self.ref_button(
                        "ref-changes",
                        format!(
                            "已调整 {} 项 {}",
                            v.changed.len(),
                            if v.show_changes { "▴" } else { "▾" }
                        ),
                        en,
                        v.show_changes,
                        Ref::ToggleChanges,
                    ))
                    .child(self.ref_button("ref-apply", "应用", en, true, Ref::Apply)),
            );
        if v.show_changes {
            for key in v
                .changed
                .keys()
                .chain(v.locks.iter().filter(|k| !v.changed.contains_key(*k)))
            {
                let k = key.clone();
                let locked = v.locks.contains(key);
                card = card.child(
                    row()
                        .child(
                            div()
                                .id(SharedString::from(format!("ref-show-{key}")))
                                .flex_1()
                                .min_w_0()
                                .cursor_pointer()
                                .text_size(px(11.))
                                .text_color(theme::text())
                                .hover(|d| d.text_color(theme::accent()))
                                .child(div().child(field_name(key)))
                                .child(hint(
                                    v.changed
                                        .get(key)
                                        .cloned()
                                        .unwrap_or_else(|| "与原值相同".to_owned()),
                                ))
                                .on_click(
                                    cx.listener(move |this, _, w, cx| this.reveal_field(&k, w, cx)),
                                ),
                        )
                        .child(self.ref_button(
                            format!("ref-lock-{key}"),
                            if locked { "解锁" } else { "锁定" },
                            en,
                            locked,
                            Ref::ToggleLock(key.clone()),
                        ))
                        .child(self.ref_button(
                            format!("ref-reset-{key}"),
                            "恢复",
                            en && v.changed.contains_key(key),
                            false,
                            Ref::Restore(key.clone()),
                        )),
                );
            }
        }
        card.into_any_element()
    }

    pub(super) fn anchor_for(&self, key: &str) -> Option<gpui::ScrollAnchor> {
        self.reveal_target
            .as_ref()
            .filter(|(k, _)| k == key)
            .map(|(_, a)| a.clone())
    }

    fn reveal_field(&mut self, key: &str, w: &mut Window, cx: &mut Context<Self>) {
        if !self.commit_pending_input(w, cx) {
            return;
        }
        // Resolve the anchor only after the group has been expanded and the
        // requested HSL/grading band has replaced the previous sliders.
        let anchor = gpui::ScrollAnchor::for_handle(self.inspector_scroll.clone());
        self.reveal_target = Some((key.to_owned(), anchor.clone()));
        w.on_next_frame(move |w, cx| {
            anchor.scroll_to(w, cx);
            w.on_next_frame(|w, _| w.refresh());
        });
        let group = match key {
            "curves" => "curves",
            "clarity" | "highlights" | "shadows" => "base",
            "dehaze" | "sharpening" | "denoise" => "detail",
            "colorBalance" => "grade",
            "skinTone" | "smoothing" | "blemishes" | "texture" => {
                self.dispatch(AppAction::SetPanel("portrait"), w, cx);
                return;
            }
            _ => {
                if let Some(i) = HSL_BANDS.iter().position(|(band, _)| key.starts_with(band)) {
                    self.hsl_band = i;
                    "hsl"
                } else if let Some(i) = ["shadow", "midtone", "highlight"]
                    .iter()
                    .position(|band| key.starts_with(band))
                {
                    self.grade_band = i;
                    "grade"
                } else {
                    "base"
                }
            }
        };
        self.tools.groups.insert(group, true);
        let focus = self
            .slider_focus
            .borrow_mut()
            .entry(key.to_owned())
            .or_insert_with(|| cx.focus_handle())
            .clone();
        w.focus(&focus);
        self.dispatch(AppAction::Reference(Ref::ToggleChanges), w, cx);
        cx.notify();
    }

    pub(super) fn reference_overlay(
        &self,
        wide: bool,
        preview: Arc<gpui::RenderImage>,
    ) -> Option<gpui::Div> {
        if self.snapshot.peeking || self.snapshot.compare {
            return None;
        }
        let v = &self.snapshot.reference;
        let mut layer = div().absolute().size_full().flex().bg(theme::canvas());
        let tile = |img_data, label: &'static str| {
            div()
                .flex_1()
                .min_w_0()
                .h_full()
                .relative()
                .child(
                    img(ImageSource::Render(img_data))
                        .size_full()
                        .object_fit(ObjectFit::Contain),
                )
                .child(
                    div()
                        .absolute()
                        .top(px(8.))
                        .left(px(8.))
                        .bg(theme::well())
                        .text_size(px(11.))
                        .px(px(6.))
                        .py(px(4.))
                        .child(label),
                )
        };
        layer = match v.comparison {
            Comparison::Off => return None,
            Comparison::Before => layer.child(tile(v.before.clone()?, "匹配前")),
            Comparison::Reference => layer
                .child(tile(v.reference.clone()?, "参考图"))
                .when(wide, |d| d.child(tile(preview, "草稿"))),
        };
        Some(layer)
    }
}
