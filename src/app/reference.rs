//! Drafts exist only in the workbench. Neither a preview nor a live request edits
//! the committed document. Applying a draft takes the ordinary edit/history path.
use super::*;
use chromora::core::reference_match::{
    self as matcher, MatchMode, MatchOptions, MatchResult, is_match_field,
};
use chromora::live::{self, LiveServer};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use uuid::Uuid;

mod bridge;
#[cfg(test)]
mod tests;

fn id(prefix: &str) -> String {
    format!("{prefix}_{}", Uuid::new_v4().simple())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Comparison {
    #[default]
    Off,
    Before,
    Reference,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Permissions {
    pub read: bool,
    pub draft: bool,
    pub preview: bool,
    pub apply: bool,
}
#[derive(Clone, Copy, Debug)]
pub enum Permission {
    Read,
    Draft,
    Preview,
    Apply,
}

#[derive(Clone, Debug)]
pub enum Action {
    Pick,
    Drop(PathBuf),
    Match(MatchMode),
    CancelJob,
    ToggleLock(String),
    Restore(String),
    ToggleChanges,
    ToggleSkin,
    Compare(Comparison),
    Apply,
    Discard,
    Permission(Permission),
    ToggleSession,
    CopyWorkspace,
    PickFolder,
    ClearFolder,
}

#[derive(Clone, Default)]
pub struct View {
    pub active: bool,
    pub folder: Option<String>,
    pub permissions: Permissions,
    pub pending: bool,
    pub draft: bool,
    pub reference: Option<Arc<RenderImage>>,
    pub before: Option<Arc<RenderImage>>,
    pub comparison: Comparison,
    pub strength: f32,
    pub title: &'static str,
    pub summary: String,
    pub locks: BTreeSet<String>,
    pub changed: BTreeMap<String, String>,
    pub show_changes: bool,
    pub protect_skin: bool,
    pub can_refit: bool,
    pub exact: bool,
}

#[derive(Clone)]
struct Source {
    id: String,
    path: PathBuf,
    photo: Option<String>,
    // Directory permissions are checked again when a queued reference is used.
    relative: Option<String>,
}

impl Source {
    fn is_copy(&self) -> bool {
        self.path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json") || e.eq_ignore_ascii_case("chromora"))
    }
}

#[derive(Clone)]
struct Draft {
    id: String,
    revision: u64,
    base: AdjustmentSettings,
    full: AdjustmentSettings,
    shown: AdjustmentSettings,
    strength: f32,
    locks: BTreeSet<String>,
    // Even after an unlock, an agent may not discard user work silently.
    manual: bool,
    mode: Option<MatchMode>,
    diagnostics: Value,
    before: Option<Arc<RenderImage>>,
    preview: Option<Arc<RenderImage>>,
    source: Option<Source>,
}

fn changed_fields(a: &AdjustmentSettings, b: &AdjustmentSettings) -> BTreeSet<String> {
    let mut fields: BTreeSet<_> = AdjustmentSettings::CONTROLS
        .iter()
        .filter(|(key, _, _)| a.value(key) != b.value(key))
        .map(|(key, _, _)| (*key).to_owned())
        .collect();
    if a.curves != b.curves {
        fields.insert("curves".into());
    }
    fields
}

fn copy_field(
    out: &mut AdjustmentSettings,
    from: &AdjustmentSettings,
    key: &str,
) -> CoreResult<()> {
    if key == "curves" {
        out.curves = from.curves.clone();
        return Ok(());
    }
    out.set_value(
        key,
        from.value(key)
            .ok_or_else(|| CoreError::InvalidProject("未知字段".into()))?,
    )
}

impl Draft {
    fn empty(base: &AdjustmentSettings, before: Option<Arc<RenderImage>>) -> Self {
        Self {
            id: id("d"),
            revision: 0,
            base: base.clone(),
            shown: base.clone(),
            full: base.clone(),
            strength: 1.,
            locks: BTreeSet::new(),
            manual: false,
            mode: None,
            diagnostics: Value::Null,
            before,
            preview: None,
            source: None,
        }
    }

    fn update_manual(&mut self, settings: AdjustmentSettings) -> CoreResult<()> {
        // Local changes are never passed to the auto fitter as free variables.
        let keys = changed_fields(&self.shown, &settings);
        if keys.is_empty() && self.shown == settings {
            return Ok(());
        }
        self.locks.extend(keys);
        self.manual = true;
        self.shown = settings;
        self.revision += 1;
        Ok(())
    }

    fn set_strength(&mut self, strength: f32) -> CoreResult<()> {
        if self.mode == Some(MatchMode::Copy) || !(0.0..=1.0).contains(&strength) {
            return Err(CoreError::InvalidProject("精确复制不支持混合强度".into()));
        }
        let locked = self
            .locks
            .iter()
            .filter(|k| is_match_field(k))
            .cloned()
            .collect::<Vec<_>>();
        let mut next = matcher::blend_settings(&self.base, &self.full, strength, &locked)?;
        for key in &self.locks {
            copy_field(&mut next, &self.shown, key)?;
        }
        next.skin_region = self.shown.skin_region;
        next.validate()?;
        self.shown = next;
        self.strength = strength;
        self.manual = true;
        self.revision += 1;
        Ok(())
    }

    fn toggle_lock(&mut self, key: String) {
        if !self.locks.remove(&key) {
            self.locks.insert(key);
        }
        self.revision += 1;
        self.manual = true;
    }

    fn restore(&mut self, key: &str) -> CoreResult<()> {
        copy_field(&mut self.shown, &self.base, key)?;
        self.locks.insert(key.to_owned());
        self.manual = true;
        self.revision += 1;
        Ok(())
    }

    fn changes(&self) -> Value {
        let start = json!(&self.base);
        let end = json!(&self.shown);
        let mut changes = json!({});
        for key in changed_fields(&self.base, &self.shown) {
            changes[&key] = json!({"before":start[&key],"after":end[&key]});
        }
        changes
    }

    // Validate and stage the entire patch before publishing any values.
    fn patch(&mut self, req: &Value) -> Result<(), &'static str> {
        let mut next = self.shown.clone();
        let mut touched = BTreeSet::new();
        for op in ["set", "add"] {
            if let Some(map) = req[op].as_object() {
                for (key, v) in map {
                    if !is_match_field(key) || !touched.insert(key.as_str()) {
                        return Err("INVALID_FIELD");
                    }
                    if self.locks.contains(key) {
                        return Err("FIELD_LOCKED");
                    }
                    if key == "curves" {
                        if op != "set" {
                            return Err("INVALID_FIELD");
                        }
                        next.curves =
                            serde_json::from_value(v.clone()).map_err(|_| "INVALID_VALUE")?;
                    } else {
                        let mut n = v.as_f64().ok_or("INVALID_VALUE")? as f32;
                        if op == "add" {
                            n += self.shown.value(key).ok_or("INVALID_FIELD")?;
                        }
                        next.set_value(key, n).map_err(|_| "INVALID_VALUE")?;
                    }
                }
            }
        }
        if touched.is_empty() {
            return Err("INVALID_FIELD");
        }
        next.validate().map_err(|_| "INVALID_VALUE")?;
        let quantized = (next.exposure / core::EXPOSURE_STEP_EV).round() * core::EXPOSURE_STEP_EV;
        if (quantized - next.exposure).abs() > 0.0001 {
            return Err("INVALID_VALUE");
        }
        // The patched values become the new 100% endpoint; relative edits use
        // the values visible on screen, never accumulated preview pixels.
        self.full = next.clone();
        self.strength = 1.;
        self.shown = next;
        self.revision += 1;
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Revision {
    photo: String,
    base: u64,
    draft: Option<(String, u64)>,
}

#[derive(Default)]
pub(super) struct State {
    photo: String,
    base: u64,
    draft: Option<Draft>,
    comparison: Comparison,
    show_changes: bool,
    protect_skin: bool,
    // Session is an explicit opt-in grant for exactly one active photo.
    server: Option<LiveServer>,
    permissions: Permissions,
    folder: Option<PathBuf>,
    references: BTreeMap<String, Source>,
    pending: Option<(String, core::RenderCancellation)>,
    last_job: Option<Value>,
    preview_pending: bool,
}

impl State {
    pub(super) fn active(&self) -> bool {
        self.server.is_some()
    }

    fn accepts_job(&self, job_id: &str, token: &Revision) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(j, c)| j == job_id && c.check().is_ok())
            && &self.revision() == token
    }

    fn needs_confirmation(&self, apply: bool) -> bool {
        if apply {
            !self.permissions.apply
        } else {
            self.draft.as_ref().is_some_and(|d| d.manual)
        }
    }

    pub(super) fn clear_comparison(&mut self) {
        self.comparison = Comparison::Off;
    }
    fn revision(&self) -> Revision {
        Revision {
            photo: self.photo.clone(),
            base: self.base,
            draft: self.draft.as_ref().map(|d| (d.id.clone(), d.revision)),
        }
    }

    pub(super) fn cancel(&mut self) {
        if let Some((job_id, cancel)) = self.pending.take() {
            cancel.cancel();
            self.last_job = Some(json!({"status":"cancelled","job_id":job_id}));
        }
    }

    pub(super) fn changed(&mut self) {
        self.cancel();
        self.base += 1;
    }

    fn revoke(&mut self) {
        self.cancel();
        self.server = None;
        self.permissions = Permissions::default();
        self.folder = None;
        self.references.clear();
        self.last_job = None;
        self.preview_pending = false;
        // A decoded draft remains locally usable after a client disconnect or
        // revoke, but a folder grant cannot be reused for another session.
        if let Some(d) = &mut self.draft {
            if d.source.as_ref().is_some_and(|s| s.relative.is_some()) {
                d.source = None;
            }
        }
    }

    pub(super) fn switch_photo(&mut self) {
        self.revoke();
        self.changed();
        self.photo = id("p");
        self.draft = None;
        self.comparison = Comparison::Off;
        self.protect_skin = false;
        self.show_changes = false;
    }

    pub(super) fn view(&self) -> View {
        let mut v = View {
            active: self.server.is_some(),
            permissions: self.permissions,
            folder: self.folder.as_ref().map(|p| p.display().to_string()),
            show_changes: self.show_changes,
            comparison: self.comparison,
            pending: self.pending.is_some(),
            protect_skin: self.protect_skin,
            ..Default::default()
        };
        if let Some(d) = &self.draft {
            v.draft = true;
            v.strength = d.strength;
            v.locks = d.locks.clone();
            v.reference = d.preview.clone();
            v.before = d.before.clone();
            v.can_refit = d.source.is_some();
            v.exact = d.mode == Some(MatchMode::Copy);
            v.title = match d.mode {
                Some(MatchMode::Copy) => "精确复制",
                Some(MatchMode::Paired) => "同图拟合",
                Some(MatchMode::Style) => "跨图风格",
                _ => "参数草稿",
            };
            for k in changed_fields(&d.base, &d.shown) {
                let description = match (d.base.value(&k), d.shown.value(&k)) {
                    (Some(a), Some(b)) => format!("{a:.2} → {b:.2}"),
                    _ => "曲线已修改".into(),
                };
                v.changed.insert(k, description);
            }
            v.summary = summary(d);
        }
        v
    }
}

fn summary(d: &Draft) -> String {
    if let Some(w) = d
        .diagnostics
        .get("warnings")
        .and_then(Value::as_array)
        .and_then(|a| a.first())
        .and_then(Value::as_str)
    {
        return w.chars().take(90).collect();
    }
    if d.mode == Some(MatchMode::Copy) {
        return "仅复制可用字段，保留当前构图和 LUT。".into();
    }
    if d.mode == Some(MatchMode::Style) {
        return "取参考图的影调与色彩，不复制画面。".into();
    }
    if d.mode == Some(MatchMode::Paired) {
        if let (Some(a), Some(b)) = (
            d.diagnostics["delta_e00_before"]["median"].as_f64(),
            d.diagnostics["delta_e00_after"]["median"].as_f64(),
        ) {
            return format!("拟合时验证区 ΔE00 中位数 {a:.2} → {b:.2}，不代表原配方。");
        }
        return "同图匹配使用留出区域检验，不推断原配方。".into();
    }
    "可直接调节原有滑块，手调项会自动锁定。".into()
}

struct Candidate {
    result: MatchResult,
    reference: Option<RgbImage>,
    before: RgbImage,
}

fn fit(
    doc: &PhotoDocument,
    base: &PhotoDocument,
    source: &Source,
    options: &MatchOptions,
    cancel: &core::RenderCancellation,
) -> CoreResult<Candidate> {
    cancel.check()?;
    let before = core::render_preview_at_cancellable(base, Some(1440), cancel)?;
    // Open remote resources only from verified handles. A changed directory
    // entry must never redirect a queued decoder to a different file.
    let snapshot = source
        .relative
        .as_ref()
        .map(|_| live::snapshot_reference(&source.path))
        .transpose()
        .map_err(|_| CoreError::InvalidProject("参考素材不可用，请重新授权".into()))?;
    let path = snapshot
        .as_ref()
        .map_or(source.path.as_path(), |temp| temp.path());
    cancel.check()?;
    let (result, reference) = if source.is_copy() {
        let settings = matcher::load_copy_source(path, source.photo.as_deref())?;
        (matcher::copy_reference(doc, &settings, options)?, None)
    } else {
        let reference = core::open_image(path)?;
        cancel.check()?;
        let result = matcher::match_reference(doc, &reference, options, cancel)?;
        (
            result,
            Some(core::render_preview_at_cancellable(
                &reference,
                Some(768),
                cancel,
            )?),
        )
    };
    cancel.check()?;
    Ok(Candidate {
        result,
        reference,
        before,
    })
}

impl AppState {
    /// Exactly one route writes native settings, whether the edit started as
    /// a slider change or as a complete draft. Invalid edits are atomic.
    pub(super) fn commit_settings(
        &mut self,
        edit: impl FnOnce(&mut AdjustmentSettings) -> CoreResult<()>,
    ) -> CoreResult<bool> {
        let Some(doc) = self.documents.get_mut(self.current_index) else {
            return Ok(false);
        };
        let before = EditState::capture(doc);
        let mut settings = doc.settings.clone();
        edit(&mut settings)?;
        core::set_settings(doc, settings)?;
        let current = EditState::capture(doc);
        if before == current {
            return Ok(false);
        }
        self.histories
            .resize_with(self.documents.len(), EditHistory::default);
        self.histories[self.current_index].changed(before, &current);
        self.reference.changed();
        self.selected_mask = self
            .selected_mask
            .filter(|i| *i < current.settings.masks.len());
        self.dirty = true;
        self.error = None;
        Ok(true)
    }

    fn resolve_draft(&mut self, apply: bool) -> CoreResult<bool> {
        self.reference.cancel();
        let Some(draft) = self.reference.draft.as_ref() else {
            return Ok(false);
        };
        if apply && self.current().is_none_or(|doc| doc.settings != draft.base) {
            return Err(CoreError::InvalidProject(
                "照片已更改，不能提交旧草稿".into(),
            ));
        }
        let shown = draft.shown.clone();
        if !apply
            || !self.commit_settings(move |s| {
                *s = shown;
                Ok(())
            })?
        {
            // Invalidate every request made before this draft (including a
            // discarded or no-op one), without creating an empty undo step.
            self.reference.changed();
        }
        self.reference.draft = None;
        self.reference.comparison = Comparison::Off;
        self.reference.show_changes = false;
        self.reference.protect_skin = false;
        self.reference.last_job = None;
        self.reset_notice = false;
        self.error = None;
        Ok(true)
    }

    pub(super) fn has_draft(&self) -> bool {
        self.reference.draft.is_some()
    }

    pub(super) fn effective(&self) -> Option<&AdjustmentSettings> {
        self.reference
            .draft
            .as_ref()
            .map(|d| &d.shown)
            .or_else(|| self.current().map(|p| &p.settings))
    }

    pub(super) fn primary_for_preview(&self) -> Option<PhotoDocument> {
        let mut doc = self.current()?.clone();
        if let Some(d) = &self.reference.draft {
            doc.settings = d.shown.clone();
            doc.exposure_ev = d.shown.exposure;
        }
        Some(doc)
    }
}

impl AppRoot {
    /// Enforce transaction boundaries before a dialog, navigation or another
    /// operation can observe a half-edited document. None means native close.
    pub(super) fn guard_reference(
        &mut self,
        next: Option<&AppAction>,
        w: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.state.busy
            && matches!(next, Some(AppAction::SetPanel("crop" | "masks")))
            && self.state.has_draft()
        {
            return true;
        }
        if self.state.reference.pending.is_none() && !self.state.has_draft() {
            return false;
        }
        use AppAction::*;
        let transition = matches!(
            next,
            None | Some(
                OpenImage
                    | OpenFolder
                    | ImportPaths(_)
                    | OpenProject
                    | SaveProject
                    | SaveProjectAs
                    | SelectPhoto(_)
                    | ClearPhotos
                    | Export(_)
                    | ExportAll
                    | SavePreset(_)
                    | OpenPreset(_)
                    | ApplyPreset(_, _)
                    | PasteColor
                    | ImportLut
                    | SelectLut(_)
                    | Reset
                    | SetPanel("crop" | "masks")
            )
        );
        if !transition {
            if self.state.has_draft()
                && matches!(
                    next,
                    Some(
                        Undo | Redo
                            | SetCrop(_)
                            | SetGeometry(_)
                            | ResetGeometry
                            | RotateGeometry(_)
                            | SetMasks(_)
                            | RenameMask(_, _)
                            | MaskCommand(_, _)
                            | SetCropEditing(true)
                    )
                )
            {
                self.state.error = Some("请先应用或取消参考调色草稿".into());
                self.sync_workbench(cx);
                return true;
            }
            return false;
        }
        self.state.reference.cancel();
        if !self.state.has_draft() {
            self.sync_workbench(cx);
            return false;
        }
        let next = next.cloned();
        let token = self.begin_operation("请处理参考调色草稿", cx);
        let receiver = w.prompt(
            PromptLevel::Warning,
            "是否应用参考调色草稿？",
            Some("应用后可一步撤销。放弃会恢复匹配前的参数，包括放弃草稿中的手调。"),
            &[
                PromptButton::ok("应用"),
                PromptButton::new("放弃"),
                PromptButton::cancel("返回"),
            ],
            cx,
        );
        let handle = self.window_handle;
        cx.spawn(async move |root, cx| {
            let answer = receiver.await;
            let _ = handle.update(cx, |_, w, app| {
                let _ = root.update(app, |r, cx| {
                    if token != r.operation_id {
                        return;
                    }
                    r.state.busy = false;
                    match answer {
                        Ok(0) => {
                            if !r.finish_draft(true, cx) {
                                return;
                            }
                        }
                        Ok(1) => {
                            r.finish_draft(false, cx);
                        }
                        _ => {
                            r.finish_cancelled("草稿已保留", cx);
                            return;
                        }
                    }
                    if let Some(action) = next {
                        r.handle_action(action, w, cx);
                    } else {
                        r.request_transition(PendingAction::Close, w, cx);
                    }
                });
            });
        })
        .detach();
        true
    }

    pub(super) fn manual_draft_edit(
        &mut self,
        edit: impl FnOnce(&mut AdjustmentSettings) -> CoreResult<()>,
        cx: &mut Context<Self>,
    ) {
        let Some(mut doc) = self.state.primary_for_preview() else {
            return;
        };
        let mut next = doc.settings.clone();
        if let Err(e) = edit(&mut next).and_then(|_| core::set_settings(&mut doc, next)) {
            self.state.error = Some(e.to_string());
            self.sync_workbench(cx);
            return;
        }
        self.state.reference.cancel();
        let Some(d) = &mut self.state.reference.draft else {
            return;
        };
        if d.shown.skin_region != doc.settings.skin_region {
            self.state.reference.protect_skin = false;
        }
        if let Err(e) = d.update_manual(doc.settings) {
            self.state.error = Some(e.to_string());
            self.sync_workbench(cx);
            return;
        }
        self.state.reference.comparison = Comparison::Off;
        self.state.error = None;
        self.schedule_preview(false, cx);
    }

    pub(super) fn ref_strength(&self) -> Option<f32> {
        self.state
            .reference
            .draft
            .as_ref()
            .map(|d| d.strength * 100.)
    }

    pub(super) fn set_ref_strength(&mut self, value: f32, cx: &mut Context<Self>) {
        self.change_draft(|d| d.set_strength(value / 100.), cx);
    }

    fn change_draft(
        &mut self,
        edit: impl FnOnce(&mut Draft) -> CoreResult<()>,
        cx: &mut Context<Self>,
    ) {
        self.state.reference.cancel();
        let Some(d) = &mut self.state.reference.draft else {
            return;
        };
        if let Err(e) = edit(d) {
            self.state.error = Some(e.to_string());
            self.sync_workbench(cx);
            return;
        }
        self.state.reference.comparison = Comparison::Off;
        self.state.error = None;
        self.schedule_preview(false, cx);
    }

    fn finish_draft(&mut self, apply: bool, cx: &mut Context<Self>) -> bool {
        match self.state.resolve_draft(apply) {
            Ok(true) => {
                self.schedule_preview(true, cx);
                true
            }
            Ok(false) => {
                self.sync_workbench(cx);
                false
            }
            Err(e) => {
                self.state.error = Some(e.to_string());
                self.sync_workbench(cx);
                false
            }
        }
    }

    fn choose_reference(&mut self, folder: bool, cx: &mut Context<Self>) {
        let token = self.begin_operation(
            if folder {
                "选择可供智能体读取的参考目录"
            } else {
                "选择参考照片、预设或工程"
            },
            cx,
        );
        let receiver = cx.prompt_for_paths(PathPromptOptions {
            files: !folder,
            directories: folder,
            multiple: false,
            prompt: Some(
                if folder {
                    "授权参考目录"
                } else {
                    "参考调色"
                }
                .into(),
            ),
        });
        cx.spawn(async move |root, cx| {
            let selection = receiver.await;
            let _ = root.update(cx, |r, cx| {
                if r.operation_id != token {
                    return;
                }
                r.state.busy = false;
                match selection {
                    Ok(Ok(Some(paths))) if !paths.is_empty() => {
                        let path = paths[0].clone();
                        if folder {
                            if r.state.reference.server.is_some() {
                                return;
                            }
                            match path.canonicalize() {
                                Ok(p) if p.is_dir() => {
                                    r.state.reference.folder = Some(p);
                                    r.state.status = "已选择参考目录".into();
                                    r.sync_workbench(cx);
                                }
                                _ => r.finish_error("参考目录不可用".into(), cx),
                            }
                        } else {
                            r.local_reference(path, cx);
                        }
                    }
                    Ok(Ok(_)) => r.finish_cancelled("未更改参考素材", cx),
                    Ok(Err(e)) => r.finish_error(e.to_string(), cx),
                    Err(e) => r.finish_error(e.to_string(), cx),
                }
            });
        })
        .detach();
    }

    fn local_reference(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let source = Source {
            id: id("ref"),
            path,
            photo: None,
            relative: None,
        };
        let mode = if source.is_copy() {
            MatchMode::Copy
        } else {
            MatchMode::Auto
        };
        if mode != MatchMode::Copy && !supported_path(&source.path) {
            self.state.error = Some("请选择照片、Chromora 工程或 JSON 参数".into());
            self.sync_workbench(cx);
            return;
        }
        self.refit(source, mode, self.state.reference.protect_skin, cx);
    }

    fn refit(&mut self, source: Source, mode: MatchMode, protect: bool, cx: &mut Context<Self>) {
        let strength = if mode == MatchMode::Copy {
            1.
        } else {
            self.state
                .reference
                .draft
                .as_ref()
                .map_or(0.7, |d| d.strength)
        };
        let options = MatchOptions {
            mode,
            strength,
            protect_skin: mode != MatchMode::Copy && protect,
            ..Default::default()
        };
        if let Err(message) = self.start_match(source, options, cx) {
            self.state.error = Some(message.into());
            self.sync_workbench(cx);
        }
    }

    fn start_match(
        &mut self,
        source: Source,
        mut options: MatchOptions,
        cx: &mut Context<Self>,
    ) -> Result<String, &'static str> {
        if self.state.busy || self.state.crop_editing || self.state.edit_dirty_before.is_some() {
            return Err("BUSY");
        }
        if source.is_copy() != (options.mode == MatchMode::Copy) {
            return Err("INVALID_REFERENCE");
        }
        let base = self.state.current().cloned().ok_or("NO_PHOTO")?;
        let mut target = base.clone();
        let state = &mut self.state.reference;
        if let Some(rel) = &source.relative {
            let root = state.folder.as_deref().ok_or("PERMISSION_DENIED")?;
            if live::validate_reference_path(root, rel).as_ref().ok() != Some(&source.path) {
                return Err("PERMISSION_DENIED");
            }
        }
        // Fit from committed settings plus manual/locked overrides, not a
        // previously rendered image or a repeatedly blended iteration.
        if let Some(d) = &state.draft {
            for key in &d.locks {
                if is_match_field(key) && !options.locked.contains(key) {
                    options.locked.push(key.clone());
                }
                copy_field(&mut target.settings, &d.shown, key).map_err(|_| "INVALID_FIELD")?;
            }
            for key in &options.locked {
                copy_field(&mut target.settings, &d.shown, key).map_err(|_| "INVALID_FIELD")?;
            }
            target.settings.skin_region = d.shown.skin_region;
            target.exposure_ev = target.settings.exposure;
        }
        options.validate().map_err(|_| "INVALID_VALUE")?;
        state.cancel();
        let token = state.revision();
        let job_id = id("j");
        let cancellation = core::RenderCancellation::new();
        state.pending = Some((job_id.clone(), cancellation.clone()));
        state.last_job = None;
        self.state.error = None;
        self.state.panel = "landscape";
        self.sync_workbench(cx);
        let queued = job_id.clone();
        cx.spawn(async move |root, cx| {
            let result = cx
                .background_spawn(async move {
                    let outcome = fit(&target, &base, &source, &options, &cancellation);
                    (outcome, options, source)
                })
                .await;
            let _ = root.update(cx, |r, cx| {
                let (result, options, source) = result;
                let editing = r.workbench.read(cx).has_uncommitted_input();
                let state = &mut r.state.reference;
                if !state.pending.as_ref().is_some_and(|(j, _)| *j == job_id) {
                    return;
                }
                if !state.accepts_job(&job_id, &token)
                    || editing
                    || r.state.busy
                    || r.state.edit_dirty_before.is_some()
                {
                    state.cancel();
                    r.state.status = "照片或参数已更改，已取消旧匹配".into();
                    r.sync_workbench(cx);
                    return;
                }
                state.pending = None;
                match result {
                    Ok(candidate) => {
                        let mut d = state.draft.take().unwrap_or_else(|| {
                            Draft::empty(&r.state.documents[r.state.current_index].settings, None)
                        });
                        d.revision += 1;
                        d.source = Some(source.clone());
                        d.locks.extend(options.locked);
                        d.strength = options.strength;
                        d.mode = Some(candidate.result.mode);
                        d.full = candidate.result.full_settings;
                        d.shown = candidate.result.settings;
                        d.diagnostics = candidate.result.diagnostics;
                        d.before = Some(to_render_image(candidate.before));
                        d.preview = candidate.reference.map(to_render_image);
                        state.protect_skin = options.protect_skin
                            && d.shown.skin_region.is_some()
                            && d.diagnostics["protected_region_delta_e00"].is_number();
                        state.comparison = Comparison::Off;
                        if state.active() {
                            state.references.insert(source.id.clone(), source);
                        }
                        state.last_job = Some(json!({"job_id":job_id,"status":"draft_ready",
                            "photo_id":token.photo,"base_revision":token.base,"draft_id":d.id,
                            "draft_revision":d.revision,"mode":d.mode,"changes":d.changes(),
                            "diagnostics":d.diagnostics,"locked":d.locks,"applied":false}));
                        state.draft = Some(d);
                        r.state.panel = "landscape";
                        r.state.error = None;
                        r.schedule_preview(true, cx);
                    }
                    Err(e) => {
                        state.last_job =
                            Some(json!({"status":"failed","job_id":job_id,"code":"MATCH_FAILED"}));
                        r.state.error = Some(format!("参考调色未完成：{e}"));
                        r.sync_workbench(cx);
                    }
                }
            });
        })
        .detach();
        Ok(queued)
    }

    pub(super) fn reference_action(&mut self, action: Action, cx: &mut Context<Self>) {
        match action {
            Action::Pick => self.choose_reference(false, cx),
            Action::Drop(p) => self.local_reference(p, cx),
            Action::Match(mode) => {
                if let Some(source) = self
                    .state
                    .reference
                    .draft
                    .as_ref()
                    .and_then(|d| d.source.clone())
                {
                    self.refit(source, mode, self.state.reference.protect_skin, cx);
                }
            }
            Action::CancelJob => {
                self.state.reference.cancel();
                self.sync_workbench(cx);
            }
            Action::ToggleLock(k) => self.change_draft(
                move |d| {
                    d.toggle_lock(k);
                    Ok(())
                },
                cx,
            ),
            Action::Restore(k) => self.change_draft(move |d| d.restore(&k), cx),
            Action::ToggleChanges => {
                self.state.reference.show_changes = !self.state.reference.show_changes;
                self.sync_workbench(cx);
            }
            Action::Compare(c) => {
                let s = &mut self.state.reference;
                s.comparison = if s.comparison == c {
                    Comparison::Off
                } else {
                    c
                };
                if s.comparison != Comparison::Off {
                    self.state.compare = false;
                }
                self.sync_workbench(cx);
            }
            Action::ToggleSkin => {
                let state = &mut self.state.reference;
                if let Some((source, mode)) = state
                    .draft
                    .as_ref()
                    .and_then(|d| Some((d.source.clone()?, d.mode?)))
                {
                    let protect = !state.protect_skin;
                    self.refit(source, mode, protect, cx);
                }
            }
            Action::Apply => {
                self.finish_draft(true, cx);
            }
            Action::Discard => {
                self.finish_draft(false, cx);
            }
            Action::Permission(_)
            | Action::ToggleSession
            | Action::CopyWorkspace
            | Action::PickFolder
            | Action::ClearFolder => self.grant_action(action, cx),
        }
    }
}
