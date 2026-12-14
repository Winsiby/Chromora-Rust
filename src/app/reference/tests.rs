use super::*;

fn sample() -> (tempfile::TempDir, AppState) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("private-source.png");
    RgbImage::from_fn(32, 24, |x, y| {
        image::Rgb([(x * 7) as u8, (y * 9) as u8, 137])
    })
    .save(&path)
    .unwrap();
    let mut doc = core::open_image(&path).unwrap();
    let mut settings = doc.settings.clone();
    settings.exposure = 0.3;
    settings.geometry.quarter_turns = 1;
    settings.masks.push(LocalMask::default());
    core::set_settings(&mut doc, settings).unwrap();
    let mut app = AppState::default();
    app.documents.push(doc);
    app.reference.switch_photo();
    (dir, app)
}

fn request(s: &State, action: &str) -> Value {
    let mut req =
        json!({"action":action,"workspace_id":"ws_1","photo_id":s.photo,"base_revision":s.base});
    if let Some(d) = &s.draft {
        req["draft_id"] = json!(d.id);
        req["draft_revision"] = json!(d.revision);
    }
    req
}

#[test]
fn no_implicit_permissions_or_private_metadata() {
    let (_dir, mut app) = sample();
    let s = &mut app.reference;
    let context = request(s, "get_context");
    assert!(!s.active() && s.folder.is_none());
    assert_eq!(
        s.check_request(&context, "ws_1").unwrap_err()["code"],
        "PERMISSION_DENIED"
    );
    s.permissions.read = true;
    assert!(s.check_request(&context, "ws_1").is_ok());
    assert!(s.check_request(&context, "ws_2").is_err());
    for a in [
        "get_preview",
        "match_reference",
        "patch_draft",
        "apply_draft",
        "register_reference",
    ] {
        assert_eq!(
            s.check_request(&request(s, a), "ws_1").unwrap_err()["code"],
            "PERMISSION_DENIED"
        );
    }
    let safe = s.context(&app.documents[0], "ws_1");
    assert!(!safe.to_string().contains("private-source"));
    assert!(safe["settings"].get("masks").is_none());
    assert!(safe["settings"].get("skinRegion").is_none());
    assert!(
        safe["fields"]
            .as_array()
            .unwrap()
            .iter()
            .all(|f| f["writable"] == false)
    );
    assert!(s.needs_confirmation(true));
}

#[test]
fn concurrent_clients_cannot_overwrite_a_hand_edit() {
    let (_dir, mut app) = sample();
    let s = &mut app.reference;
    s.permissions.read = true;
    s.permissions.draft = true;
    let original = request(s, "patch_draft");
    assert!(s.check_request(&original, "ws_1").is_ok());
    let mut d = Draft::empty(&app.documents[0].settings, None);
    d.patch(&json!({"set":{"blueSat":-12}})).unwrap();
    s.draft = Some(d);
    // A concurrent create cannot replace the first draft, even if the base hasn't changed.
    assert_eq!(
        s.check_request(&original, "ws_1").unwrap_err()["code"],
        "REVISION_CONFLICT"
    );
    let stale = request(s, "patch_draft");
    let d = s.draft.as_mut().unwrap();
    let mut edited = d.shown.clone();
    edited.set_value("blueSat", -15.).unwrap();
    d.update_manual(edited).unwrap();
    let conflict = s.check_request(&stale, "ws_1").unwrap_err();
    assert_eq!(conflict["code"], "REVISION_CONFLICT");
    assert_eq!(conflict["draft_revision"], 2);
    assert_eq!(conflict["locked"], json!(["blueSat"]));
    assert!(s.needs_confirmation(false));
    assert!(s.check_request(&request(s, "patch_draft"), "ws_1").is_ok());
    let d = s.draft.as_mut().unwrap();
    assert_eq!(
        d.patch(&json!({"set":{"contrast":30},"add":{"blueSat":-8}})),
        Err("FIELD_LOCKED")
    );
    assert_eq!(d.revision, 2);
    assert_eq!(d.shown.contrast, 0.);
    d.patch(&json!({"add":{"shadows":18}})).unwrap();
    d.patch(&json!({"add":{"shadows":-8}})).unwrap();
    assert_eq!(d.shown.shadows, 10.);
    assert_eq!(d.shown.value("blueSat"), Some(-15.));
    assert_eq!(d.changes()["blueSat"], json!({"before":0.0,"after":-15.0}));
    d.set_strength(0.).unwrap();
    assert_eq!(d.shown.value("blueSat"), Some(-15.));
    assert_eq!(d.shown.shadows, 0.);
    assert_eq!(d.shown.geometry, d.base.geometry);
    assert_eq!(d.shown.masks, d.base.masks);
    d.restore("blueSat").unwrap();
    assert_eq!(d.shown.value("blueSat"), Some(0.));
    assert!(d.locks.contains("blueSat"));
    d.toggle_lock("blueSat".into());
    d.patch(&json!({"add":{"blueSat":-8}})).unwrap();
    assert_eq!(d.shown.value("blueSat"), Some(-8.));
}

#[test]
fn strength_endpoints_restore_base_and_full_settings() {
    let mut base = AdjustmentSettings::default();
    base.set_value("exposure", 0.1).unwrap();
    base.set_value("contrast", 5.).unwrap();
    let mut full = base.clone();
    full.set_value("exposure", 0.4).unwrap();
    full.set_value("contrast", 25.).unwrap();
    full.set_value("blueSat", -20.).unwrap();
    full.curves.insert("rgb".into(), vec![[0., 0.], [0.5, 0.65], [1., 1.]]);
    let mut d = Draft::empty(&base, None);
    d.full = full.clone();
    d.set_strength(0.).unwrap();
    assert_eq!(d.shown, base);
    assert_eq!(d.strength, 0.);
    d.set_strength(1.).unwrap();
    assert_eq!(d.shown, full);
    assert_eq!(d.strength, 1.);
    d.set_strength(0.).unwrap();
    assert_eq!(d.shown, base);
}

#[test]
fn patch_rejects_invalid_values_atomically() {
    let mut d = Draft::empty(&AdjustmentSettings::default(), None);
    for patch in [
        json!({"set":{"contrast":8,"exposure":0.023}}),
        json!({"set":{"geometry":1}}),
        json!({"set":{"temperature":70},"add":{"temperature":1}}),
        json!({"add":{"tint":125}}),
        json!({"set":{"curves":{"rgb":[[0,0],[0,1]]}}}),
        json!({"add":{"curves":1}}),
    ] {
        assert!(d.patch(&patch).is_err(), "{patch}");
        assert_eq!(d.revision, 0);
        assert_eq!(d.shown, d.base);
    }
}

#[test]
fn cancelling_and_switching_photo_invalidate_late_callbacks() {
    let (_dir, mut app) = sample();
    let s = &mut app.reference;
    let token = s.revision();
    let c = core::RenderCancellation::new();
    s.pending = Some(("old".into(), c.clone()));
    assert!(s.accepts_job("old", &token));
    s.cancel();
    assert!(c.check().is_err());
    assert!(!s.accepts_job("old", &token));
    let c = core::RenderCancellation::new();
    s.pending = Some(("new".into(), c.clone()));
    assert!(!s.accepts_job("old", &token));
    assert!(s.accepts_job("new", &token));
    s.permissions.read = true;
    s.switch_photo();
    assert!(!s.permissions.read);
    assert!(c.check().is_err());
    assert_ne!(s.photo, token.photo);
    assert!(!s.accepts_job("new", &token));
    // Even when settings are restored later, old version IDs cannot match.
    s.pending = Some(("new".into(), core::RenderCancellation::new()));
    assert!(!s.accepts_job("new", &token));
    assert!(s.draft.is_none());
}

#[test]
fn revoke_preserves_local_draft_and_discard_makes_no_history() {
    let (dir, mut app) = sample();
    let before = app.current().unwrap().settings.clone();
    let mut draft = Draft::empty(&before, None);
    draft.patch(&json!({"set":{"contrast":27}})).unwrap();
    draft.source = Some(Source {
        id: "r1".into(),
        path: dir.path().join("ref.json"),
        relative: Some("ref.json".into()),
        photo: None,
    });
    app.reference.folder = Some(dir.path().to_owned());
    app.reference.draft = Some(draft);
    app.reference.permissions.read = true;
    app.reference.permissions.apply = true;
    app.reference.revoke();
    assert!(app.reference.folder.is_none());
    assert_eq!(app.reference.permissions, Permissions::default());
    assert!(app.reference.draft.as_ref().unwrap().source.is_none());
    assert_eq!(app.effective().unwrap().contrast, 27.);
    assert_eq!(app.snapshot().settings.contrast, 27.);
    assert_eq!(app.primary_for_preview().unwrap().settings.contrast, 27.);
    assert_eq!(app.current().unwrap().settings, before);
    let revision = app.reference.base;
    assert!(app.resolve_draft(false).unwrap());
    assert_eq!(app.effective().unwrap(), &before);
    assert!(app.reference.base > revision);
    assert!(app.histories.is_empty());
    assert!(!app.dirty);
}

#[test]
fn exact_copy_apply_undo_redo_and_reopen_need_no_reference() {
    let (dir, mut app) = sample();
    let before = app.current().unwrap().settings.clone();
    let path = dir.path().join("reference.json");
    std::fs::write(
        &path,
        br#"{"settings":{"exposure":1.0,"temperature":-12,"blueSat":-9}}"#,
    )
    .unwrap();
    let source = Source {
        id: "ref1".into(),
        path: live::validate_reference_path(
            &dir.path().canonicalize().unwrap(), "reference.json",
        ).unwrap(),
        relative: Some("reference.json".into()),
        photo: None,
    };
    let options = MatchOptions {
        mode: MatchMode::Copy,
        locked: vec!["exposure".into()],
        ..Default::default()
    };
    let doc = app.current().unwrap();
    let result = fit(
        doc,
        doc,
        &source,
        &options,
        &core::RenderCancellation::new(),
    )
    .unwrap()
    .result;
    let mut draft = Draft::empty(&before, None);
    draft.shown = result.settings;
    draft.full = result.full_settings;
    draft.mode = Some(result.mode);
    draft.source = Some(source);
    assert!(draft.set_strength(0.5).is_err());
    assert_eq!(draft.shown.exposure, before.exposure);
    assert_eq!(draft.shown.temperature, -12.);
    assert_eq!(draft.shown.geometry, before.geometry);
    assert_eq!(draft.shown.masks, before.masks);
    let mut edited = draft.shown.clone();
    edited.set_value("blueSat", -15.).unwrap();
    draft.update_manual(edited).unwrap();
    draft.patch(&json!({"add":{"shadows":20}})).unwrap();
    let after = draft.shown.clone();
    app.reference.draft = Some(draft);
    assert!(!app.dirty);
    assert_eq!(app.current().unwrap().settings, before);
    assert!(app.resolve_draft(true).unwrap());
    assert!(!app.has_draft());
    assert_eq!(app.current().unwrap().settings, after);
    assert!(app.dirty);
    assert_eq!(app.histories[0].to_project().undo.len(), 1);
    let doc = &mut app.documents[0];
    app.histories[0]
        .undo(EditState::capture(doc))
        .unwrap()
        .restore(doc);
    assert_eq!(doc.settings, before);
    assert!(!app.histories[0].can_undo());
    app.histories[0]
        .redo(EditState::capture(doc))
        .unwrap()
        .restore(doc);
    assert_eq!(doc.settings, after);
    let preview = core::render_preview(doc).unwrap();
    std::fs::remove_file(path).unwrap();
    let save = dir.path().join("edit.chromora");
    let workspace = WorkspaceDocument {
        name: "test".into(),
        photos: app.documents,
        current_index: 0,
    };
    core::save_workspace_with_history(&workspace, &[app.histories[0].to_project()], &save).unwrap();
    let loaded = core::load_workspace_with_history(&save).unwrap();
    let doc = &loaded.workspace.photos[0];
    assert_eq!(doc.settings, after);
    assert_eq!(core::render_preview(doc).unwrap(), preview);
    assert_eq!(loaded.histories[0].undo.len(), 1);
    assert_eq!(loaded.histories[0].undo[0].settings, before);
}
