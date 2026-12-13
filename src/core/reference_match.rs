//! Reference matching never mutates the original document, writes a file, or
//! creates a render layer. Both the 100% fit and its scaled result are ordinary
//! native settings. Callers must check their document revision before applying.
use super::{
    AdjustmentSettings, ColorPipeline, CoreError, CoreResult, EXPOSURE_STEP_EV,
    MAX_WORKSPACE_PHOTOS, PhotoDocument, RenderCancellation,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{collections::BTreeSet, fs::File, io::Read, path::Path};

mod fit;
mod metrics;
mod registration;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MatchMode {
    #[default]
    Auto,
    Paired,
    Style,
    Copy,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct MatchOptions {
    pub mode: MatchMode,
    pub strength: f32,
    pub locked: Vec<String>,
    pub fields: Vec<String>,
    pub protect_skin: bool,
}

impl Default for MatchOptions {
    fn default() -> Self {
        Self {
            mode: MatchMode::Auto,
            strength: 1.,
            locked: Vec::new(),
            fields: Vec::new(),
            protect_skin: false,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct MatchResult {
    pub mode: MatchMode,
    pub settings: AdjustmentSettings,
    pub full_settings: AdjustmentSettings,
    pub diagnostics: Value,
}

fn invalid(msg: impl Into<String>) -> CoreError {
    CoreError::InvalidProject(msg.into())
}

/// Explicit allow-list: future controls need an intentional decision here.
pub fn is_match_field(key: &str) -> bool {
    matches!(
        key,
        "exposure"
            | "temperature"
            | "tint"
            | "highlights"
            | "shadows"
            | "whites"
            | "blacks"
            | "contrast"
            | "saturation"
            | "vibrance"
            | "colorBalance"
            | "curves"
            | "shadowHue"
            | "shadowSat"
            | "midtoneHue"
            | "midtoneSat"
            | "highlightHue"
            | "highlightSat"
    ) || metrics::HUES
        .iter()
        .any(|name| matches!(key.strip_prefix(name), Some("Hue" | "Sat" | "Lum")))
}

fn check_fields(fields: &[String]) -> CoreResult<()> {
    let mut seen = BTreeSet::new();
    for f in fields {
        if !is_match_field(f) || !seen.insert(f) {
            return Err(invalid(format!("调色字段无效或重复：{f}")));
        }
    }
    Ok(())
}

fn check_strength(t: f32) -> CoreResult<()> {
    if !t.is_finite() || !(0.0..=1.0).contains(&t) {
        return Err(invalid("强度须在 0 到 1 之间"));
    }
    Ok(())
}

fn check_settings(s: &AdjustmentSettings) -> CoreResult<()> {
    s.validate()?;
    super::image::validate_exposure(s.exposure)
}

impl MatchOptions {
    pub fn validate(&self) -> CoreResult<()> {
        check_strength(self.strength)?;
        check_fields(&self.locked)?;
        check_fields(&self.fields)?;
        if self.mode == MatchMode::Copy && self.strength != 1.0 {
            return Err(invalid("精确复制的强度必须为 1"));
        }
        if self.mode != MatchMode::Copy && !self.fields.is_empty() {
            return Err(invalid("只有精确复制可指定 fields"));
        }
        Ok(())
    }
    fn unlocked(&self, key: &str) -> bool {
        !self.locked.iter().any(|x| x == key)
    }
}

fn quantize_ev(ev: f32) -> f32 {
    ((ev / EXPOSURE_STEP_EV).round() * EXPOSURE_STEP_EV).clamp(-3., 3.)
}

fn eval_curve(points: Option<&Vec<[f32; 2]>>, x: f32) -> f32 {
    if let Some(pts) = points {
        for pair in pts.windows(2) {
            let [[x0, y0], [x1, y1]] = [pair[0], pair[1]];
            if x <= x1 {
                return y0 + (x - x0) / (x1 - x0) * (y1 - y0);
            }
        }
    }
    x
}

fn mix_curve(base: Option<&Vec<[f32; 2]>>, full: Option<&Vec<[f32; 2]>>, t: f32) -> Vec<[f32; 2]> {
    // The exact linear combination is piecewise linear over the union of
    // breakpoints. Simplify only if the union exceeds the core's 12-point cap.
    let mut xs = base
        .into_iter()
        .chain(full)
        .flatten()
        .map(|p| p[0])
        .collect::<Vec<_>>();
    xs.sort_unstable_by(f32::total_cmp);
    xs.dedup();
    let mut pts = xs
        .into_iter()
        .map(|x| {
            let a = eval_curve(base, x);
            [x, (a + t * (eval_curve(full, x) - a)).clamp(0., 1.)]
        })
        .collect::<Vec<_>>();
    while pts.len() > 12 {
        let deviation = |i: usize| {
            let [[x0, y0], [x, y], [x1, y1]] = [pts[i - 1], pts[i], pts[i + 1]];
            (y - (y0 + (x - x0) * (y1 - y0) / (x1 - x0))).abs()
        };
        let remove = (1..pts.len() - 1)
            .min_by(|&i, &j| deviation(i).total_cmp(&deviation(j)))
            .unwrap();
        pts.remove(remove);
    }
    pts
}

/// Locks stay at the value in base. A manually overridden field can therefore
/// be set on a copy of base and included in locked, even at 0% strength.
pub fn blend_settings(
    base: &AdjustmentSettings,
    full: &AdjustmentSettings,
    strength: f32,
    locked: &[String],
) -> CoreResult<AdjustmentSettings> {
    check_strength(strength)?;
    check_fields(locked)?;
    check_settings(base)?;
    check_settings(full)?;
    let mut result = base.clone();
    if strength == 0.0 {
        return Ok(result);
    }
    let allowed = |key: &str| is_match_field(key) && !locked.iter().any(|k| k == key);
    for &(key, lo, hi) in AdjustmentSettings::CONTROLS {
        if !allowed(key) {
            continue;
        }
        let (a, b) = (base.value(key).unwrap(), full.value(key).unwrap());
        if a == b {
            continue;
        }
        let v = if strength == 1. {
            b
        } else if key == "exposure" {
            quantize_ev(a + (b - a) * strength)
        } else if hi == 360. {
            (a + ((b - a + 180.).rem_euclid(360.) - 180.) * strength).rem_euclid(360.)
        } else {
            a + (b - a) * strength
        };
        result.set_value(key, v.clamp(lo, hi))?;
    }
    if allowed("curves") && base.curves != full.curves {
        if strength == 1.0 {
            result.curves = full.curves.clone();
        } else {
            for name in ["rgb", "red", "green", "blue"] {
                let (a, b) = (base.curves.get(name), full.curves.get(name));
                if a != b {
                    result.curves.insert(name.into(), mix_curve(a, b, strength));
                }
            }
        }
    }
    check_settings(&result)?;
    Ok(result)
}

const META: &str = "__chromora_meta";

fn validate_source(source: &Value) -> CoreResult<()> {
    let fields = source
        .as_object()
        .ok_or_else(|| invalid("调色参数应为 JSON 对象"))?;
    if !fields.keys().any(|key| is_match_field(key)) {
        return Err(invalid("没有可复制的调色字段"));
    }
    for key in fields.keys() {
        if key != META
            && !matches!(key.as_str(), "curves" | "geometry" | "masks" | "skinRegion")
            && !AdjustmentSettings::CONTROLS
                .iter()
                .any(|(k, _, _)| *k == key)
        {
            return Err(invalid(format!("未知调色字段：{key}")));
        }
    }
    let parsed: AdjustmentSettings = serde_json::from_value(source.clone())?;
    check_settings(&parsed)
}

/// Extract only explicitly saved controls. Never open a project-supplied source,
/// cache or LUT path; the controller is responsible for authorizing path itself.
/// For a multiple-photo workspace, p_1 selects its first photo, p_2 the second.
pub fn load_copy_source(path: &Path, source_photo_id: Option<&str>) -> CoreResult<Value> {
    let file = File::open(path)?;
    let size = file.metadata()?;
    const MAX: u64 = 64 * 1024 * 1024;
    if !size.is_file() || size.len() > MAX {
        return Err(invalid("复制源不是普通文件或超过 64 MiB"));
    }
    let mut bytes = Vec::new();
    file.take(MAX + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX {
        return Err(invalid("复制源超过 64 MiB"));
    }
    let value: Value =
        serde_json::from_slice(bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(&bytes))?;
    let mut metadata = None;
    let mut source = if let Some(schema) = value.get("schema_version") {
        let version = schema.as_u64().ok_or_else(|| invalid("工程版本无效"))?;
        if !(1..=u64::from(super::SCHEMA_VERSION)).contains(&version) {
            return Err(invalid("不支持的工程版本"));
        }
        if version == 1 {
            if source_photo_id.is_some_and(|id| id != "p_1") {
                return Err(invalid("源照片不存在"));
            }
            metadata = Some(json!({"pipeline":"legacy_srgb","legacy_renderer":true}));
            json!({"exposure":value["exposure_ev"]})
        } else {
            let photos = value["photos"]
                .as_array()
                .filter(|p| !p.is_empty() && p.len() <= MAX_WORKSPACE_PHOTOS)
                .ok_or_else(|| invalid("工程照片列表无效"))?;
            let idx = match source_photo_id {
                None if photos.len() == 1 => 0,
                Some(id) => id
                    .strip_prefix("p_")
                    .and_then(|s| s.parse::<usize>().ok())
                    .and_then(|n| n.checked_sub(1))
                    .ok_or_else(|| invalid("源照片 ID 格式应为 p_1、p_2 等"))?,
                _ => return Err(invalid("多照片工程必须指定 source_photo_id")),
            };
            let photo = photos.get(idx).ok_or_else(|| invalid("源照片不存在"))?;
            let pipeline = if version < 5 {
                ColorPipeline::LegacySrgb
            } else {
                serde_json::from_value(photo["color_pipeline"].clone())?
            };
            let render_version = value["render_version"]
                .as_str()
                .ok_or_else(|| invalid("源工程缺少处理版本"))?;
            let lut = photo["lut_sha256"].as_str();
            if lut.is_some_and(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
                || lut.is_none() != photo["lut_path"].is_null()
            {
                return Err(invalid("源工程 LUT 依赖不完整"));
            }
            metadata = Some(
                json!({"pipeline":pipeline, "legacy_renderer":render_version!="chromora-0.8-srgb-v4",
                "lut_sha256":lut}),
            );
            photo["settings"].clone()
        }
    } else {
        if source_photo_id.is_some() {
            return Err(invalid("只有工程可指定 source_photo_id"));
        }
        if let Some(version) = value.get("chromoraPreset") {
            if version != 1
                || value["group"] != "landscape"
                || bytes.len() > 1024 * 1024
                || value.as_object().is_none_or(|m| m.len() != 3)
            {
                return Err(invalid("需要有效的 v1 调色预设（不超过 1 MiB）"));
            }
            value["values"].clone()
        } else if value.get("settings").is_some() {
            value["settings"].clone()
        } else if value.get("adjustments").is_some() {
            value["adjustments"].clone()
        } else {
            value
        }
    };
    if source.get(META).is_some() {
        return Err(invalid("复制源包含保留字段"));
    }
    validate_source(&source)?;
    if let Some(meta) = metadata {
        source[META] = meta;
    }
    Ok(source)
}

pub fn copy_reference(
    target: &PhotoDocument,
    source: &Value,
    options: &MatchOptions,
) -> CoreResult<MatchResult> {
    options.validate()?;
    if options.mode != MatchMode::Copy {
        return Err(invalid("参数素材须使用 copy 模式"));
    }
    validate_source(source)?;
    check_settings(&target.settings)?;
    let explicit = source.as_object().unwrap();
    let requested: Vec<&str> = if options.fields.is_empty() {
        explicit
            .keys()
            .filter(|f| is_match_field(f))
            .map(String::as_str)
            .collect()
    } else {
        options.fields.iter().map(String::as_str).collect()
    };
    let skipped = explicit
        .keys()
        .filter(|f| *f != META && !is_match_field(f))
        .collect::<Vec<_>>();
    let (mut copied, mut missing, mut locked) = (vec![], vec![], vec![]);
    let mut result = target.settings.clone();
    let input: AdjustmentSettings = serde_json::from_value(source.clone())?;
    for k in requested {
        if !options.unlocked(k) {
            locked.push(k);
        } else if !explicit.contains_key(k) {
            missing.push(k);
        } else {
            if k == "curves" {
                result.curves = input.curves.clone();
            } else {
                result.set_value(k, input.value(k).ok_or_else(|| invalid("调色字段无效"))?)?;
            }
            copied.push(k);
        }
    }
    check_settings(&result)?;
    let mut differences = Vec::new();
    if let Some(m) = source.get(META) {
        if m["pipeline"] != serde_json::to_value(target.color_pipeline())?
            || m["legacy_renderer"] == true
        {
            differences.push("处理版本不同，参数值一致不代表渲染一致");
        }
        if m["lut_sha256"].as_str() != target.lut.as_ref().map(|l| l.sha256.as_str()) {
            differences.push("LUT 依赖不同，保留当前照片的 LUT");
        }
    }
    Ok(MatchResult {
        mode: MatchMode::Copy,
        settings: result.clone(),
        full_settings: result,
        diagnostics: json!({"copied":copied, "missing":missing, "locked":locked,
            "excluded":skipped,"warnings":differences}),
    })
}

/// For raster inputs only. Parameter sources must pass through copy_reference
/// so that an absent field cannot accidentally be replaced by its default.
pub fn match_reference(
    target: &PhotoDocument,
    reference: &PhotoDocument,
    options: &MatchOptions,
    cancel: &RenderCancellation,
) -> CoreResult<MatchResult> {
    cancel.check()?;
    options.validate()?;
    check_settings(&target.settings)?;
    check_settings(&reference.settings)?;
    if options.mode == MatchMode::Copy {
        return Err(invalid("copy 需要显式保存的工程或配方，不能从图片猜测参数"));
    }
    fit::run(target, reference, options, cancel)
}

#[cfg(test)]
mod tests;
