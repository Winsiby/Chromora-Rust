//! Local opt-in workspace bridge. The editor, not the adapter, owns permissions,
//! document revisions and the draft. There is deliberately no file-mode fallback.
use crate::core::{AdjustmentSettings, is_raw_path, reference_match::is_match_field};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
#[cfg(any(windows, test))]
use sha2::{Digest, Sha256};
#[cfg(any(windows, test))]
use std::collections::HashMap;
use std::{
    collections::BTreeSet,
    io::{self, Cursor},
    path::{Component, Path, PathBuf},
    sync::mpsc,
    time::Instant,
};

#[cfg(windows)]
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

pub mod mcp;
#[cfg(windows)]
mod windows;

pub const MAX_REQUEST: usize = 1024 * 1024;
#[cfg(windows)]
const MAX_RESPONSE: usize = 2 * 1024 * 1024;

pub fn error(code: &str, message: &str) -> Value {
    json!({"status":"error","code":code,"message":message})
}

pub fn is_error(value: &Value) -> bool {
    value.get("code").is_some_and(Value::is_string)
        || value["status"] == "error"
        || value["success"] == false
}

pub fn field_schema() -> Value {
    let mut schema:Vec<_> = AdjustmentSettings::CONTROLS.iter().filter_map(|&(name,min,max)| {
        if !is_match_field(name) { return None; }
        let (group,unit,step) = match name {
            "exposure" => ("basic","EV",0.05),
            "temperature" | "tint" => ("white_balance","offset",1.),
            "shadowHue" | "midtoneHue" | "highlightHue" => ("grading","degrees",1.),
            "shadowSat" | "midtoneSat" | "highlightSat" | "colorBalance" => ("grading","points",1.),
            n if n.ends_with("Hue") || n.ends_with("Sat") || n.ends_with("Lum") => ("hsl","points",1.),
            _ => ("basic","points",1.)
        };
        Some(json!({"name":name,"group":group,"unit":unit,"step":step,"min":min,"max":max,"writable":true}))
    }).collect();
    schema.push(
        json!({"name":"curves","group":"curves","unit":"normalized","min":0,"max":1,"step":null,
        "writable":true,"channels":["rgb","red","green","blue"],"max_points":12}),
    );
    Value::Array(schema)
}

const DENIED: &str = "REFERENCE_DENIED";

fn reject_link(path: &Path) -> Result<(), &'static str> {
    let meta = path.symlink_metadata().map_err(|_| DENIED)?;
    if meta.is_symlink() {
        return Err(DENIED);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(DENIED);
        }
    }
    Ok(())
}

fn reference_limits(path: &Path) -> Result<(String, u64), &'static str> {
    let extension = path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or(DENIED)?
        .to_ascii_lowercase();
    let max = match extension.as_str() {
        "json" | "chromora" => 8 * 1024 * 1024,
        "jpg" | "jpeg" | "png" | "tif" | "tiff" => 128 * 1024 * 1024,
        _ if is_raw_path(path) => 128 * 1024 * 1024,
        _ => return Err("UNSUPPORTED_REFERENCE"),
    };
    Ok((extension, max))
}

/// `root` is the canonical directory saved when the user authorized the folder.
/// Re-resolving it to a new location would silently transfer the original grant.
/// Check components before following any symlink/reparse point, then compare real paths.
pub fn validate_reference_path(root: &Path, relative: &str) -> Result<PathBuf, &'static str> {
    if relative.is_empty()
        || relative.len() > 4096
        || relative.contains(['\0', ':'])
        || relative
            .split(['\\', '/'])
            .any(|s| s.is_empty() || s == "." || s == ".." || s.ends_with([' ', '.']))
        || Path::new(relative)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err(DENIED);
    }
    #[cfg(windows)]
    if !windows::local_drive(root) {
        return Err(DENIED);
    }
    if !root.is_absolute() {
        return Err(DENIED);
    }
    for ancestor in root.ancestors().collect::<Vec<_>>().into_iter().rev() {
        if ancestor.file_name().is_some() {
            reject_link(ancestor)?;
        }
    }
    if !root.is_dir() || root.canonicalize().map_err(|_| DENIED)? != root {
        return Err(DENIED);
    }
    let mut current = root.to_path_buf();
    for part in Path::new(relative).components() {
        current.push(part);
        reject_link(&current)?;
    }
    let path = current.canonicalize().map_err(|_| DENIED)?;
    if !path.starts_with(root) {
        return Err(DENIED);
    }
    let (_, max) = reference_limits(&path)?;
    let meta = path.metadata().map_err(|_| DENIED)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max {
        return Err(DENIED);
    }
    Ok(path)
}

/// Return only a bounded, freshly encoded, metadata-free RGB thumbnail.
pub fn encode_preview(image: &image::RgbImage) -> Result<String, &'static str> {
    if image.width() == 0 || image.height() == 0 || image.width().max(image.height()) > 640 {
        return Err("PREVIEW_SIZE");
    }
    let mut data = Cursor::new(Vec::new());
    image
        .write_to(&mut data, image::ImageFormat::Png)
        .map_err(|_| "PREVIEW_FAILED")?;
    Ok(STANDARD.encode(data.into_inner()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    Context,
    Register,
    Match,
    GetJob,
    Cancel,
    Patch,
    Preview,
    Apply,
    Discard,
}
impl Action {
    pub(crate) const ALL: [(Self, &'static str, &'static str); 9] = [
        (
            Self::Context,
            "get_context",
            "Read the authorized workspace, photo revision, parameter ranges and draft.",
        ),
        (
            Self::Register,
            "register_reference",
            "Register a relative file inside the user-approved local directory.",
        ),
        (
            Self::Match,
            "match_reference",
            "Start reference matching into a temporary editable draft.",
        ),
        (
            Self::GetJob,
            "get_job",
            "Query matching progress and diagnostics.",
        ),
        (
            Self::Cancel,
            "cancel_job",
            "Cancel a matching job without applying its result.",
        ),
        (
            Self::Patch,
            "patch_draft",
            "Set or increment unlocked values on the current editable draft.",
        ),
        (
            Self::Preview,
            "get_preview",
            "Read a low-resolution PNG when preview access is granted.",
        ),
        (
            Self::Apply,
            "apply_draft",
            "Request applying a specific draft revision as a single edit.",
        ),
        (
            Self::Discard,
            "discard_draft",
            "Request discarding a specific draft revision, preserving manual edits.",
        ),
    ];
    pub(crate) fn parse(name: &str) -> Option<Self> {
        Self::ALL
            .iter()
            .find(|(_, key, _)| *key == name)
            .map(|&(action, _, _)| action)
    }
    fn keys(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Self::Context => (&[], &[]),
            Self::Register => (&["path"], &["source_photo_id"]),
            Self::Match => (
                &["reference_id", "mode"],
                &[
                    "fields",
                    "locked",
                    "strength",
                    "protect_skin",
                    "source_photo_id",
                    "draft_id",
                    "draft_revision",
                ],
            ),
            Self::GetJob | Self::Cancel => (&["job_id"], &[]),
            Self::Patch => (&[], &["draft_id", "draft_revision", "set", "add"]),
            Self::Preview => (&[], &["draft_id", "draft_revision"]),
            Self::Apply | Self::Discard => (&["draft_id", "draft_revision"], &[]),
        }
    }
    pub(crate) fn fields(self) -> (Vec<&'static str>, Vec<&'static str>) {
        let mut required = vec!["request_id", "workspace_id"];
        if self != Self::Context {
            required.extend(["photo_id", "base_revision"]);
        }
        let (extra, optional) = self.keys();
        required.extend_from_slice(extra);
        (required, optional.to_vec())
    }
    #[cfg(any(windows, test))]
    fn mutates(self) -> bool {
        !matches!(self, Self::Context | Self::GetJob | Self::Preview)
    }
}

fn id_ok(v: &Value) -> bool {
    v.as_str().is_some_and(|s| {
        !s.is_empty()
            && s.len() <= 128
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
    })
}
fn field_list(v: &Value) -> bool {
    let Some(values) = v.as_array() else {
        return false;
    };
    let mut seen = BTreeSet::new();
    values.iter().all(|v| {
        v.as_str()
            .is_some_and(|s| is_match_field(s) && seen.insert(s))
    })
}

fn valid_patch(req: &Value) -> bool {
    let mut any = false;
    let mut keys = BTreeSet::new();
    for kind in ["set", "add"] {
        let Some(map) = req.get(kind) else { continue };
        let Some(map) = map.as_object() else {
            return false;
        };
        for (key, val) in map {
            if !keys.insert(key) || !is_match_field(key) {
                return false;
            }
            if key == "curves" {
                if kind != "set" || !val.is_object() {
                    return false;
                }
                let Ok(settings) =
                    serde_json::from_value::<AdjustmentSettings>(json!({"curves":val}))
                else {
                    return false;
                };
                if settings.validate().is_err() {
                    return false;
                }
            } else {
                let Some(n) = val.as_f64() else {
                    return false;
                };
                if !(n as f32).is_finite()
                    || (kind == "set"
                        && AdjustmentSettings::default()
                            .set_value(key, n as f32)
                            .is_err())
                {
                    return false;
                }
            }
            any = true;
        }
    }
    any
}

/// Single schema boundary shared by CLI, MCP and the server. Never delegate parsing,
/// path access or executable names to an agent.
fn validate(req: &Value) -> Result<Action, Value> {
    let invalid = || {
        error(
            "INVALID_REQUEST",
            "Expected a version 2 request; check field names, types and ranges.",
        )
    };
    let obj = req.as_object().ok_or_else(invalid)?;
    let action = req["action"]
        .as_str()
        .and_then(Action::parse)
        .ok_or_else(invalid)?;
    let (required, optional) = action.fields();
    if req["version"] != 2
        || required.iter().any(|k| !obj.contains_key(*k))
        || obj.keys().any(|key| {
            !matches!(key.as_str(), "action" | "version")
                && !required.contains(&key.as_str())
                && !optional.contains(&key.as_str())
        })
    {
        return Err(invalid());
    }
    for (key, v) in obj {
        let ok = match key.as_str() {
            "action" | "version" => true,
            "path" => v
                .as_str()
                .is_some_and(|s| !s.is_empty() && s.len() <= 4096 && !s.contains('\0')),
            "base_revision" | "draft_revision" => v.is_u64(),
            "locked" | "fields" => field_list(v),
            "protect_skin" => v.is_boolean(),
            "mode" => matches!(v.as_str(), Some("copy" | "style" | "paired" | "auto")),
            "strength" => v.as_f64().is_some_and(|f| (0.0..=1.0).contains(&f)),
            "set" | "add" => v.is_object(),
            _ => id_ok(v),
        };
        if !ok {
            return Err(invalid());
        }
    }
    if obj.contains_key("draft_id") != obj.contains_key("draft_revision") {
        return Err(invalid());
    }
    if action == Action::Patch && !valid_patch(req) {
        return Err(invalid());
    }
    if action == Action::Match {
        if req["mode"] == "copy" && req["strength"].as_f64().is_some_and(|v| v != 1.) {
            return Err(invalid());
        }
        if req["mode"] != "copy"
            && (obj.contains_key("fields") || obj.contains_key("source_photo_id"))
        {
            return Err(invalid());
        }
    }
    Ok(action)
}

pub fn send(request: &Value) -> Value {
    if let Err(e) = validate(request) {
        return e;
    }
    if serde_json::to_vec(request).map_or(true, |v| v.len() > MAX_REQUEST) {
        return error("REQUEST_TOO_LARGE", "Request exceeds 1 MiB.");
    }
    #[cfg(windows)]
    {
        windows::send(request)
    }
    #[cfg(not(windows))]
    {
        error(
            "NO_WORKSPACE",
            "Live control requires an authorized Windows workspace.",
        )
    }
}

pub struct Incoming {
    pub request: Value,
    respond_to: mpsc::SyncSender<Value>,
    expires: Instant,
}
impl Incoming {
    pub fn respond(self, reply: Value) {
        let _ = self.respond_to.try_send(reply);
    }
}

/// A fresh session per opt-in; never serialize or persist the session capability.
/// The editor must replace the server when changing grants or authorized photos.
pub struct LiveServer {
    id: String,
    inbox: mpsc::Receiver<Incoming>,
    #[cfg(windows)]
    stop: Arc<AtomicBool>,
}
impl LiveServer {
    pub fn start() -> io::Result<Self> {
        #[cfg(windows)]
        {
            windows::start()
        }
        #[cfg(not(windows))]
        {
            Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "Local live control is available on Windows only",
            ))
        }
    }
    pub fn workspace_id(&self) -> &str {
        &self.id
    }
    pub fn try_recv(&self) -> Option<Incoming> {
        loop {
            let received = self.inbox.try_recv().ok()?;
            if Instant::now() >= received.expires {
                continue;
            }
            return Some(received);
        }
    }
}
#[cfg(windows)]
impl Drop for LiveServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
    }
}

// Session-local replay protection. Keep fingerprints for the full lifetime of the
// session. Never evict a mutation then execute an old retry again.
#[cfg(any(windows, test))]
#[derive(Default)]
struct Ledger {
    seen: HashMap<String, ([u8; 32], Option<Value>)>,
    cached_bytes: usize,
}
#[cfg(any(windows, test))]
impl Ledger {
    fn execute(
        &mut self,
        workspace_id: &str,
        request: Value,
        process: impl FnOnce(Value) -> Value,
    ) -> Value {
        let action = match validate(&request) {
            Ok(a) => a,
            Err(e) => return e,
        };
        if request["workspace_id"] != workspace_id {
            return error("NO_WORKSPACE", "Workspace session expired.");
        }
        let id = request["request_id"].as_str().unwrap().to_owned();
        let hash: [u8; 32] = Sha256::digest(serde_json::to_vec(&request).unwrap()).into();
        if let Some((old, cached)) = self.seen.get(&id) {
            if *old != hash {
                return error(
                    "REQUEST_ID_CONFLICT",
                    "This request_id was already used with different input.",
                );
            }
            if let Some(reply) = cached {
                return reply.clone();
            }
        } else if self.seen.len() >= 16384 || self.cached_bytes >= 8 * 1024 * 1024 {
            return error(
                "SESSION_LIMIT",
                "Reauthorize the workspace to start a fresh session.",
            );
        }
        let result = process(request);
        // Reads are permission-checked again every time, and never cache images.
        let cache = if action.mutates() {
            self.cached_bytes += serde_json::to_vec(&result).map_or(0, |b| b.len());
            Some(result.clone())
        } else {
            None
        };
        self.seen.insert(id, (hash, cache));
        result
    }
}

/// An agent must not turn registration of a reference into a later arbitrary
/// file read. Use the validated, canonical PathBuf, then decode only this short-
/// lived private copy. Verify the opened handle (not a second path lookup).
pub fn snapshot_reference(authorized_path: &Path) -> Result<tempfile::NamedTempFile, &'static str> {
    use std::io::{Read, Write};
    let (extension, max) = reference_limits(authorized_path)?;
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
        };
        if !windows::local_drive(authorized_path) {
            return Err(DENIED);
        }
        options
            .share_mode(FILE_SHARE_READ)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(authorized_path).map_err(|_| DENIED)?;
    let meta = file.metadata().map_err(|_| DENIED)?;
    if !meta.is_file() || meta.len() == 0 || meta.len() > max {
        return Err(DENIED);
    }
    #[cfg(windows)]
    if !windows::matches_file(&file, authorized_path) {
        return Err(DENIED);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.nlink() != 1 {
            return Err(DENIED);
        }
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let real = std::fs::read_link(format!("/proc/self/fd/{}", file.as_raw_fd()))
            .map_err(|_| DENIED)?;
        if real != authorized_path {
            return Err(DENIED);
        }
    }
    let mut output = tempfile::Builder::new()
        .prefix("chromora-reference-")
        .suffix(&format!(".{extension}"))
        .tempfile()
        .map_err(|_| DENIED)?;
    let copied = io::copy(&mut file.take(max + 1), output.as_file_mut()).map_err(|_| DENIED)?;
    if copied != meta.len() {
        return Err(DENIED);
    }
    output.flush().map_err(|_| DENIED)?;
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn patch() -> Value {
        json!({"version":2,"action":"patch_draft","request_id":"req_105","workspace_id":"ws_1","photo_id":"p_23",
            "base_revision":17,"draft_id":"d_5","draft_revision":1,"add":{"blueSat":-8}})
    }

    #[test]
    fn writes_retry_once_reads_recheck_and_conflicting_ids_are_rejected() {
        let mut ledger = Ledger::default();
        let first = ledger.execute(
            "ws_1",
            patch(),
            |_| json!({"status":"draft_ready","draft_revision":2}),
        );
        let again = ledger.execute("ws_1", patch(), |_| panic!("replayed mutation"));
        assert_eq!(first, again);
        let mut changed = patch();
        changed["add"]["blueSat"] = json!(-5);
        assert_eq!(
            ledger.execute("ws_1", changed, |_| panic!())["code"],
            "REQUEST_ID_CONFLICT"
        );
        assert_eq!(
            ledger.execute("different", patch(), |_| panic!())["code"],
            "NO_WORKSPACE"
        );
        let read =
            json!({"version":2,"request_id":"read_1","workspace_id":"ws_1","action":"get_context"});
        ledger.execute("ws_1", read.clone(), |_| json!({"status":"ok"}));
        assert_eq!(
            ledger.execute("ws_1", read, |_| error("PERMISSION_DENIED", "revoked"))["code"],
            "PERMISSION_DENIED"
        );
    }

    #[test]
    fn strict_actions_no_path_escape_or_write_to_excluded_controls() {
        let mut invalid = patch();
        invalid["path"] = json!("a.png");
        assert!(validate(&invalid).is_err());
        for key in [
            "clarity",
            "geometry",
            "skinRegion",
            "masks",
            "lutStrength",
            "command",
            "curves",
            "constrast",
        ] {
            let mut req = patch();
            req["add"][key] = json!(1.);
            assert!(validate(&req).is_err(), "{key}");
        }
        let mut req = patch();
        req["set"] = json!({"blueSat":-3});
        assert!(validate(&req).is_err());
        req["set"] = json!({"curves":{"rgb":[[0,0],[1,1]]}});
        assert!(validate(&req).is_ok());
        req.as_object_mut().unwrap().remove("draft_revision");
        assert!(validate(&req).is_err());
        let mut copy = json!({"version":2,"action":"match_reference","mode":"copy","request_id":"req_2",
            "workspace_id":"ws","photo_id":"p_1","base_revision":1,"reference_id":"ref","strength":0.5});
        assert!(validate(&copy).is_err());
        copy["strength"] = json!(1.);
        assert!(validate(&copy).is_ok());
    }

    #[test]
    fn approved_directory_boundary_and_snapshot() {
        let directory = tempfile::tempdir().unwrap();
        let root = &directory.path().canonicalize().unwrap();
        std::fs::write(root.join("a.json"), b"{}").unwrap();
        let path = validate_reference_path(root, "a.json").unwrap();
        for forbidden in [
            "a.json:secret",
            "//remote/path",
            "../a.json",
            "./a.json",
            "C:\\a.json",
            "/a.json",
        ] {
            assert!(validate_reference_path(root, forbidden).is_err());
        }
        let snap = snapshot_reference(&path).unwrap();
        assert_eq!(snap.path().extension().unwrap(), "json");
        std::fs::write(&path, b"mutated").unwrap();
        assert_eq!(std::fs::read(snap.path()).unwrap(), b"{}");
        std::fs::hard_link(&path, root.join("link.json")).unwrap();
        assert!(snapshot_reference(&path).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&path, root.join("alias.json")).unwrap();
            assert!(validate_reference_path(root, "alias.json").is_err());
            let approved = root.join("approved");
            std::fs::create_dir(&approved).unwrap();
            std::fs::write(approved.join("a.json"), b"{}").unwrap();
            assert!(validate_reference_path(&approved, "a.json").is_ok());
            let replacement = tempfile::tempdir().unwrap();
            std::fs::write(replacement.path().join("a.json"), b"private").unwrap();
            std::fs::rename(&approved, root.join("moved")).unwrap();
            std::os::unix::fs::symlink(replacement.path(), &approved).unwrap();
            assert!(validate_reference_path(&approved, "a.json").is_err());
        }
    }

    #[test]
    fn thumbnail_only_and_no_metadata() {
        let source = image::RgbImage::from_pixel(20, 10, image::Rgb([15, 30, 45]));
        let encoded = encode_preview(&source).unwrap();
        let png = STANDARD.decode(encoded).unwrap();
        let image = image::load_from_memory(&png).unwrap();
        assert_eq!(image.to_rgb8(), source);
        assert!(encode_preview(&image::RgbImage::new(641, 1)).is_err());
    }
}
