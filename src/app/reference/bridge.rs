//! Session grants and live dispatch run on the GPUI thread. The pipe and
//! background renderer cannot write the workspace, grant access, or apply stale jobs.
use super::*;

fn denied() -> Value {
    live::error("PERMISSION_DENIED", "请在项目面板授权此操作")
}
fn busy() -> Value {
    live::error("BUSY", "正在进行其他编辑，请稍后重读状态")
}

impl State {
    pub(super) fn context(&self, doc: &PhotoDocument, workspace: &str) -> Value {
        let d = self.draft.as_ref();
        let settings = d.map_or(&doc.settings, |d| &d.shown);
        let mut values = json!(settings);
        // Never expose file names, metadata, selection coordinates, or raw pixels here.
        if let Some(map) = values.as_object_mut() {
            map.retain(|k, _| is_match_field(k));
        }
        let mut fields = live::field_schema();
        if let Some(array) = fields.as_array_mut() {
            for field in array {
                field["writable"] = json!(
                    self.permissions.draft
                        && !d.is_some_and(|d| d
                            .locks
                            .contains(field["name"].as_str().unwrap_or("")))
                );
            }
        }
        let reference = d.and_then(|d| d.source.as_ref()).map(|s| &s.id);
        json!({
            "status":"ok","workspace_id":workspace,"photo_id":self.photo,
            "base_revision":self.base,"processing_version":doc.color_pipeline(),
            "settings":values,"fields":fields,"locked":d.map(|d|&d.locks).cloned().unwrap_or_default(),
            "draft_id":d.map(|d|&d.id),"draft_revision":d.map(|d|d.revision),
            "reference_id":reference,"reference_ids":self.references.keys().collect::<Vec<_>>(),
            "job_id":self.pending.as_ref().map(|(id,_)|id),"skin_region_selected":settings.skin_region.is_some(),
            "permissions":{"read":self.permissions.read,"draft":self.permissions.draft,
                "preview":self.permissions.preview,"apply":self.permissions.apply,
                "reference_directory":self.folder.is_some()}
        })
    }

    fn conflict(&self) -> Value {
        let mut v = live::error("REVISION_CONFLICT", "照片或草稿已更改，请重读状态");
        v["photo_id"] = json!(self.photo);
        v["base_revision"] = json!(self.base);
        if let Some(d) = self.draft.as_ref() {
            v["draft_id"] = json!(d.id);
            v["draft_revision"] = json!(d.revision);
            v["locked"] = json!(d.locks);
        }
        v
    }

    pub(super) fn check_request(&self, req: &Value, workspace: &str) -> Result<(), Value> {
        if req["workspace_id"] != workspace || !self.permissions.read {
            return Err(denied());
        }
        let action = req["action"].as_str().unwrap_or("");
        if action == "get_context" {
            return Ok(());
        }
        if req["photo_id"] != self.photo || req["base_revision"] != self.base {
            return Err(self.conflict());
        }
        if action == "get_preview" {
            if !self.permissions.preview {
                return Err(denied());
            }
        } else if !self.permissions.draft {
            return Err(denied());
        }
        if matches!(
            action,
            "get_preview" | "patch_draft" | "apply_draft" | "discard_draft" | "match_reference"
        ) {
            let valid = match &self.draft {
                Some(d) => req["draft_id"] == d.id && req["draft_revision"] == d.revision,
                None => {
                    req.get("draft_id").is_none()
                        && !matches!(action, "apply_draft" | "discard_draft")
                }
            };
            if !valid {
                return Err(self.conflict());
            }
        }
        Ok(())
    }
}

impl AppRoot {
    pub(super) fn grant_action(&mut self, action: Action, cx: &mut Context<Self>) {
        let state = &mut self.state.reference;
        match action {
            Action::ToggleSession if state.server.is_some() => {
                state.revoke();
                self.state.status = "已撤销本次控制，现有草稿保留在工作台".into();
            }
            Action::CopyWorkspace => {
                if let Some(s) = &state.server {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(
                        s.workspace_id().to_owned(),
                    ));
                    self.state.status = "已复制工作台 ID，仅交给获准的本机智能体".into();
                }
            }
            _ if state.server.is_some() => return,
            Action::Permission(p) => {
                let grant = &mut state.permissions;
                match p {
                    Permission::Read => {
                        if grant.read {
                            *grant = Permissions::default()
                        } else {
                            grant.read = true
                        }
                    }
                    Permission::Draft if grant.read => {
                        grant.draft = !grant.draft;
                        if !grant.draft {
                            grant.apply = false;
                        }
                    }
                    Permission::Preview if grant.read => grant.preview = !grant.preview,
                    Permission::Apply if grant.draft => grant.apply = !grant.apply,
                    _ => return,
                }
            }
            Action::PickFolder => {
                self.choose_reference(true, cx);
                return;
            }
            Action::ClearFolder => state.folder = None,
            Action::ToggleSession if state.permissions.read && !self.state.documents.is_empty() => {
                match LiveServer::start() {
                    Ok(server) => {
                        let grant = server.workspace_id().to_string();
                        state.server = Some(server);
                        state.references.clear();
                        if let Some(source) = state.draft.as_ref().and_then(|d| d.source.clone()) {
                            state.references.insert(source.id.clone(), source);
                        }
                        self.state.error = None;
                        self.state.status = "外部智能体仅获准访问当前照片".into();
                        cx.spawn(async move |root, cx| {
                            loop {
                                cx.background_executor()
                                    .timer(Duration::from_millis(45))
                                    .await;
                                if !root
                                    .update(cx, |r, cx| r.poll_live(&grant, cx))
                                    .unwrap_or(false)
                                {
                                    break;
                                }
                            }
                        })
                        .detach();
                    }
                    Err(e) => self.state.error = Some(format!("本机工作台连接不可用：{e}")),
                }
            }
            _ => return,
        }
        self.sync_workbench(cx);
    }

    fn poll_live(&mut self, workspace: &str, cx: &mut Context<Self>) -> bool {
        for _ in 0..4 {
            let Some(server) = self
                .state
                .reference
                .server
                .as_ref()
                .filter(|s| s.workspace_id() == workspace)
            else {
                return false;
            };
            let Some(incoming) = server.try_recv() else {
                break;
            };
            let req = &incoming.request;
            if let Err(e) = self.state.reference.check_request(req, workspace) {
                incoming.respond(e);
                continue;
            }
            if self.state.busy
                || self.state.crop_editing
                || self.state.edit_dirty_before.is_some()
                || self.workbench.read(cx).has_uncommitted_input()
            {
                incoming.respond(busy());
                continue;
            }
            if req["action"] == "get_preview" {
                self.live_preview(incoming, cx);
                continue;
            }
            let answer = self.live_request(req, workspace, cx);
            incoming.respond(answer);
        }
        true
    }

    // Preview encoding is asynchronous. A new grant or edit invalidates even
    // an already-rendered thumbnail; never return pixels from a stale grant.
    fn live_preview(&mut self, incoming: live::Incoming, cx: &mut Context<Self>) {
        if self.state.reference.preview_pending {
            incoming.respond(busy());
            return;
        }
        let Some(doc) = self.state.primary_for_preview() else {
            incoming.respond(denied());
            return;
        };
        self.state.reference.preview_pending = true;
        let token = self.state.reference.revision();
        cx.spawn(async move|root,cx|{
            let png=cx.background_spawn(async move{
                core::render_preview_at(&doc,Some(512)).map_err(|_|"PREVIEW_FAILED").and_then(|rgb|live::encode_preview(&rgb))
            }).await;
            let _=root.update(cx,|r,_|{
                let state=&mut r.state.reference;
                if !state.server.as_ref().is_some_and(|s|incoming.request["workspace_id"]==s.workspace_id() && state.permissions.preview) {
                    incoming.respond(denied());return;
                }
                state.preview_pending=false;
                if token!=state.revision(){incoming.respond(state.conflict());return;}
                incoming.respond(match png {
                    Ok(data)=>json!({"status":"ok","photo_id":token.photo,"base_revision":token.base,"png_base64":data}),
                    Err(code)=>live::error(code,"预览生成失败"),
                });
            });
        }).detach();
    }

    fn live_request(&mut self, req: &Value, workspace: &str, cx: &mut Context<Self>) -> Value {
        let Some(doc) = self.state.current() else {
            return live::error("NO_PHOTO", "没有照片");
        };
        let state = &self.state.reference;
        match req["action"].as_str().unwrap_or("") {
            "get_context" => state.context(doc, workspace),
            "register_reference" => {
                if state.references.len() >= 64 {
                    return live::error("REFERENCE_LIMIT", "本次会话参考素材已满");
                }
                let Some(root) = state.folder.as_deref() else {
                    return denied();
                };
                let rel = req["path"].as_str().unwrap_or_default();
                let path = match live::validate_reference_path(root, rel) {
                    Ok(p) => p,
                    Err(code) => return live::error(code, "拒绝读取未授权或不兼容的素材"),
                };
                let source = Source {
                    id: id("ref"),
                    path,
                    relative: Some(rel.into()),
                    photo: req["source_photo_id"].as_str().map(str::to_owned),
                };
                let mut fields = vec![];
                let kind = if source.is_copy() {
                    // Parse only scalar settings. Never resolve data paths supplied by a project.
                    let Ok(file) = live::snapshot_reference(&source.path) else {
                        return denied();
                    };
                    let Ok(data) = matcher::load_copy_source(file.path(), source.photo.as_deref())
                    else {
                        return live::error(
                            "INVALID_REFERENCE",
                            "检查工程或预设；多张照片时请指定 source_photo_id（p_1、p_2…）",
                        );
                    };
                    if let Some(map) = data.as_object() {
                        fields.extend(map.keys().filter(|k| is_match_field(k)).cloned());
                    }
                    "settings"
                } else {
                    if source.photo.is_some() {
                        return live::error("INVALID_REFERENCE", "图片不接受源照片编号");
                    }
                    "image"
                };
                let reply = json!({"status":"registered","reference_id":source.id,"kind":kind,"fields":fields});
                self.state
                    .reference
                    .references
                    .insert(source.id.clone(), source);
                reply
            }
            "get_job" | "cancel_job" => {
                if state
                    .pending
                    .as_ref()
                    .is_some_and(|(id, _)| req["job_id"] == *id)
                {
                    if req["action"] == "cancel_job" {
                        self.state.reference.cancel();
                        self.sync_workbench(cx);
                        return json!({"status":"cancelled","job_id":req["job_id"]});
                    }
                    return json!({"status":"running","job_id":req["job_id"],"progress":"matching"});
                }
                if let Some(v) = &state.last_job {
                    if req["job_id"] == v["job_id"] {
                        return v.clone();
                    }
                }
                live::error("NO_JOB", "没有这个任务")
            }
            "match_reference" => {
                if state.pending.is_some() {
                    return busy();
                }
                let Some(mut source) = state
                    .references
                    .get(req["reference_id"].as_str().unwrap_or(""))
                    .cloned()
                else {
                    return live::error("NO_REFERENCE", "请先授权并登记参考素材");
                };
                if let Some(selected) = req["source_photo_id"].as_str() {
                    if source.photo.as_ref().is_some_and(|p| p != selected) {
                        return denied();
                    }
                    source.photo = Some(selected.into());
                }
                let Ok(mode) = serde_json::from_value(req["mode"].clone()) else {
                    return live::error("INVALID_MODE", "未知模式");
                };
                let options = MatchOptions {
                    mode,
                    strength: req["strength"].as_f64().unwrap_or(1.) as f32,
                    locked: serde_json::from_value(req["locked"].clone()).unwrap_or_default(),
                    fields: serde_json::from_value(req["fields"].clone()).unwrap_or_default(),
                    protect_skin: req["protect_skin"].as_bool().unwrap_or(false),
                };
                match self.start_match(source, options, cx) {
                    Ok(job) => json!({"status":"running","job_id":job}),
                    Err(code) => live::error(code, "无法启动匹配，请检查模式、授权与字段"),
                }
            }
            "patch_draft" => {
                let mut draft = state
                    .draft
                    .clone()
                    .unwrap_or_else(|| Draft::empty(&doc.settings, self.state.preview.clone()));
                if let Err(code) = draft.patch(req) {
                    return live::error(code, "参数未更改，请检查字段、锁定项与范围");
                }
                let reply = json!({"status":"draft_ready","photo_id":state.photo,"base_revision":state.base,
                    "draft_id":draft.id,"draft_revision":draft.revision,"changes":draft.changes(),
                    "locked":draft.locks,"applied":false});
                self.state.reference.cancel();
                self.state.reference.comparison = Comparison::Off;
                self.state.reference.draft = Some(draft);
                self.state.panel = "landscape";
                self.state.error = None;
                self.schedule_preview(true, cx);
                reply
            }
            "apply_draft" | "discard_draft" => {
                let apply = req["action"] == "apply_draft";
                if state.needs_confirmation(apply) {
                    self.state.panel = "landscape";
                    self.state.status = if apply {
                        "智能体请求应用，请在参考调色中确认"
                    } else {
                        "草稿含手调，请在参考调色中确认取消"
                    }
                    .into();
                    self.sync_workbench(cx);
                    return live::error("CONFIRMATION_REQUIRED", "请在工作台确认");
                }
                if !self.finish_draft(apply, cx) {
                    return self.state.reference.conflict();
                }
                json!({"status":if apply{"applied"}else{"discarded"},"applied":apply,
                    "photo_id":self.state.reference.photo,"base_revision":self.state.reference.base})
            }
            _ => live::error("INVALID_REQUEST", "未知操作"),
        }
    }
}
