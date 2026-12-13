use image::{Rgb, Rgb32FImage};
use serde_json::{Value, json};

use super::metrics::{Color, Features, HUES, clipped, delta_e00, distance, lab, luma, percentile};
use super::registration::{self, Alignment, sample};
use super::{
    MatchMode, MatchOptions, MatchResult, blend_settings, eval_curve, invalid, quantize_ev,
};
use crate::core::{
    AdjustmentSettings, CoreResult, PhotoDocument, RenderCancellation, output_to_source,
    render_rgb_f32_cancellable, set_settings, thumbnail_document,
};

#[derive(Clone)]
struct Sample {
    x: u32,
    y: u32,
    before: Color,
    before_lab: Color,
    reference: Option<Color>,
    holdout: bool,
    protected: bool,
}

fn positions(w: u32, h: u32, edge: u32) -> impl Iterator<Item = (u32, u32)> {
    let step = w.max(h).div_ceil(edge).max(1) as usize;
    ((step as u32 / 2).min(h - 1)..h)
        .step_by(step)
        .flat_map(move |y| {
            ((step as u32 / 2).min(w - 1)..w)
                .step_by(step)
                .map(move |x| (x, y))
        })
}

fn collect_samples(
    doc: &PhotoDocument,
    before: &Rgb32FImage,
    reference: &Rgb32FImage,
    align: Option<Alignment>,
    edge: u32,
    protect: bool,
) -> (Vec<Sample>, usize) {
    let (w, h) = before.dimensions();
    let (mut points, mut count) = (vec![], 0);
    for (x, y) in positions(w, h, edge) {
        count += 1;
        let xy = [(x as f32 + 0.5) / w as f32, (y as f32 + 0.5) / h as f32];
        let rgb = before.get_pixel(x, y).0;
        let before_lab = lab(rgb);
        let point = output_to_source(xy, doc.width(), doc.height(), &doc.settings.geometry);
        let protected = protect
            && doc.settings.skin_region.is_some_and(|s| {
                s.width > 0.
                    && s.height > 0.
                    && point[0] >= s.x
                    && point[0] <= s.x + s.width
                    && point[1] >= s.y
                    && point[1] <= s.y + s.height
            });
        let mut s = Sample {
            x,
            y,
            before: rgb,
            before_lab,
            reference: None,
            holdout: false,
            protected,
        };
        if let Some(t) = align {
            let Some(mapped) = t.map(xy) else {
                continue;
            };
            let r = sample(reference, mapped);
            // Remove borders and severe shadow/highlight clipping from the fit.
            if [xy, mapped]
                .iter()
                .flatten()
                .any(|v| !(0.02..=0.98).contains(v))
                || [rgb, r].iter().any(|p| !(0.015..0.985).contains(&luma(*p)))
            {
                continue;
            }
            s.reference = Some(lab(r));
            // Entire tiles are held back, not alternating adjacent pixels.
            s.holdout = (x * 8 / w + 3 * (y * 8 / h)) % 5 == 0;
        }
        points.push(s);
    }
    if align.is_some() && points.len() > 16 {
        // Robust rejection of large, isolated edits (text/watermarks, retouching).
        // Estimate the threshold on training tiles only.
        let mut ds = points
            .iter()
            .filter(|p| !p.holdout)
            .map(|p| distance(p.before_lab, p.reference.unwrap()))
            .collect::<Vec<_>>();
        if !ds.is_empty() {
            ds.sort_unstable_by(f32::total_cmp);
            let median = percentile(&ds, 0.5);
            for d in &mut ds {
                *d = (*d - median).abs();
            }
            ds.sort_unstable_by(f32::total_cmp);
            let threshold = median + (4. * percentile(&ds, 0.5)).max(12.);
            points.retain(|p| distance(p.before_lab, p.reference.unwrap()) <= threshold);
        }
    }
    (points, count)
}

fn sufficient(points: &[Sample], count: usize) -> bool {
    points.len() >= 16
        && points.len() * 4 >= count
        && points.iter().filter(|s| s.holdout).count() >= 3
        && points.iter().filter(|s| !s.holdout).count() >= 8
}

struct Stage {
    document: PhotoDocument,
    points: Vec<Sample>,
    source: Features,
    goal: Features,
    common: [bool; 8],
    paired: bool,
    total: usize,
}

fn regularize(base: &AdjustmentSettings, s: &AdjustmentSettings) -> f32 {
    let mut cost = 0.;
    for &(key, lo, hi) in AdjustmentSettings::CONTROLS {
        let d = (s.value(key).unwrap() - base.value(key).unwrap()).abs();
        if d > 0. {
            cost += 0.006 + 0.16 * (d / (hi - lo)).powi(2);
        }
    }
    if s.curves != base.curves {
        cost += 0.01;
        for (channel, curve) in &s.curves {
            // Penalize added bends but don't penalize a user's existing curve.
            let residual = |p: [f32; 2]| p[1] - eval_curve(base.curves.get(channel), p[0]);
            for window in curve.windows(3) {
                cost += 0.65
                    * (residual(window[0]) - 2. * residual(window[1]) + residual(window[2])).abs();
            }
        }
    }
    cost
}

struct Evaluation {
    loss: f32,
    clipping: f32,
    skin_change: Option<f32>,
    validation: Vec<f32>,
}
impl Evaluation {
    fn metrics(&self) -> Value {
        if self.validation.is_empty() {
            return Value::Null;
        }
        json!({"median":percentile(&self.validation,0.5),"p95":percentile(&self.validation,0.95)})
    }
    fn accept(&self, new: &Self) -> bool {
        if new.loss + 0.001 >= self.loss {
            return false;
        }
        if self.validation.is_empty() {
            return true;
        }
        let q = |v: &Self, t| percentile(&v.validation, t);
        q(new, 0.5) <= q(self, 0.5) + 0.01
            && q(new, 0.95) <= q(self, 0.95) + 0.1
            && new.validation.iter().sum::<f32>() < self.validation.iter().sum::<f32>()
    }
}

impl Stage {
    fn make(
        mut document: PhotoDocument,
        before: &Rgb32FImage,
        reference: &Rgb32FImage,
        align: Option<Alignment>,
        edge: u32,
        protect: bool,
        optimize: bool,
    ) -> CoreResult<Self> {
        let (mut points, total) =
            collect_samples(&document, before, reference, align, edge, protect);
        let paired = align.is_some();
        if paired && !sufficient(&points, total) {
            return Err(invalid(
                "PAIRED_INSUFFICIENT_COVERAGE：可验证图块不足，请选择风格匹配",
            ));
        }
        if points.is_empty() {
            return Err(invalid("没有可比较的像素"));
        }
        let source = Features::from_pixels(points.iter().filter(|p| !p.holdout).map(|s| s.before));
        let goal = if let Some(t) = align {
            Features::from_pixels(points.iter().filter(|p| !p.holdout).map(|s| {
                let xy = [
                    (s.x as f32 + 0.5) / before.width() as f32,
                    (s.y as f32 + 0.5) / before.height() as f32,
                ];
                sample(reference, t.map(xy).unwrap())
            }))
        } else {
            Features::from_pixels(
                positions(reference.width(), reference.height(), edge)
                    .map(|(x, y)| reference.get_pixel(x, y).0),
            )
        };
        let common = source.common_hues(&goal);
        let s = &document.settings;
        // When all operations are pointwise, the native renderer can work on
        // exactly the sampled pixels of the 384/768px copy. Spatial filters,
        // masks, geometry or a selected region always keep their 2D context.
        if optimize
            && s.geometry == Default::default()
            && s.masks.is_empty()
            && s.skin_region.is_none()
            && s.clarity == 0.
            && s.denoise == 0.
            && s.sharpening == 0.
            && s.dehaze == 0.
        {
            let probes = Rgb32FImage::from_fn(points.len() as u32, 1, |i, _| {
                let p = &points[i as usize];
                Rgb(document.working_image().pixels.get_pixel(p.x, p.y).0)
            });
            document.restore_pixels(probes);
            for (i, s) in points.iter_mut().enumerate() {
                s.x = i as u32;
                s.y = 0;
            }
        }
        Ok(Self {
            document,
            points,
            source,
            goal,
            common,
            paired,
            total,
        })
    }

    fn evaluate(
        &self,
        s: &AdjustmentSettings,
        cancel: &RenderCancellation,
        verify: bool,
    ) -> CoreResult<Evaluation> {
        cancel.check()?;
        let mut doc = self.document.clone();
        set_settings(&mut doc, s.clone())?;
        let im = render_rgb_f32_cancellable(&doc, None, cancel)?;
        let mut validation = Vec::new();
        let (mut count, mut excess, mut clip, mut protected, mut skin) = (0, 0, 0, 0, 0.);
        let mut loss = 0.;
        let mut colors = Vec::new();
        for p in &self.points {
            if !verify && p.holdout {
                continue;
            }
            let rgb = im.get_pixel(p.x, p.y).0;
            if clipped(rgb) {
                clip += 1;
                if !clipped(p.before) {
                    excess += 1;
                }
            }
            if p.protected {
                protected += 1;
                skin += delta_e00(p.before_lab, lab(rgb));
            }
            if let Some(goal) = p.reference {
                let c = lab(rgb);
                if p.holdout {
                    validation.push(delta_e00(c, goal));
                } else {
                    loss += distance(c, goal).min(35.);
                    count += 1;
                }
            } else {
                colors.push(rgb);
            }
        }
        if self.paired {
            loss /= count.max(1) as f32;
        } else {
            loss =
                Features::from_pixels(colors.into_iter()).style_distance(&self.goal, &self.common);
        }
        let n = if self.paired {
            count + validation.len()
        } else {
            self.points.len()
        };
        let skin_change = (protected > 0).then(|| skin / protected as f32);
        loss += skin_change.unwrap_or(0.) * 1.6 + 24. * excess as f32 / n.max(1) as f32;
        loss += regularize(&self.document.settings, s);
        if !loss.is_finite() {
            return Err(invalid("参考图比较出现非有限数值"));
        }
        validation.sort_unstable_by(f32::total_cmp);
        Ok(Evaluation {
            loss,
            clipping: clip as f32 / n.max(1) as f32,
            skin_change,
            validation,
        })
    }
}

struct Search<'a> {
    stage: &'a Stage,
    options: &'a MatchOptions,
    cancel: &'a RenderCancellation,
    best: AdjustmentSettings,
    loss: f32,
}

impl Search<'_> {
    fn offer(&mut self, proposal: AdjustmentSettings) -> CoreResult<()> {
        if proposal == self.best {
            return Ok(());
        }
        let v = self.stage.evaluate(&proposal, self.cancel, false)?;
        if v.loss + 0.003 < self.loss {
            self.loss = v.loss;
            self.best = proposal;
        }
        Ok(())
    }
    fn adjust(&self, s: &mut AdjustmentSettings, key: &str, value: f32) -> CoreResult<()> {
        if !self.options.unlocked(key) {
            return Ok(());
        }
        let &(_, lo, hi) = AdjustmentSettings::CONTROLS
            .iter()
            .find(|(k, _, _)| *k == key)
            .ok_or_else(|| invalid("未知匹配字段"))?;
        let base = self.stage.document.settings.value(key).unwrap();
        let mut v = value.clamp(lo, hi);
        if !self.stage.paired && hi != 360. {
            let max_delta = if key == "exposure" { 0.75 } else { 32. };
            let conservative = if self.stage.common.contains(&true) {
                1.
            } else {
                0.5
            };
            let bound = max_delta * conservative;
            v = v.clamp(base - bound, base + bound);
        }
        if key == "exposure" {
            v = quantize_ev(v);
        }
        s.set_value(key, v)
    }
    fn scalar(&mut self, key: &str, delta: f32) -> CoreResult<()> {
        if !self.options.unlocked(key) {
            return Ok(());
        }
        let original = self.best.clone();
        let v = original.value(key).ok_or_else(|| invalid("未知匹配字段"))?;
        for dv in [-delta, delta] {
            let mut trial = original.clone();
            self.adjust(&mut trial, key, v + dv)?;
            self.offer(trial)?;
        }
        Ok(())
    }
    fn seed(&mut self) -> CoreResult<()> {
        let s = &self.stage.source;
        let r = &self.stage.goal;
        // L* is proportional to the cube root of linear luminance outside
        // the near-black toe. Estimate exposure from the median, not the mean.
        let inverse = |l: f32| {
            if l > 8. {
                ((l + 16.) / 116.).powi(3)
            } else {
                l / 903.3
            }
        };
        let ev = (inverse(r.quantiles[2]).max(1e-4) / inverse(s.quantiles[2]).max(1e-4)).log2();
        let mut trial = self.best.clone();
        let old = trial.exposure;
        self.adjust(&mut trial, "exposure", old + ev)?;
        self.offer(trial)?;
        let (source, goal) = (s.tones[1], r.tones[1]);
        if source.n.min(goal.n) > 1. {
            let mut wb = self.best.clone();
            let temp = wb.temperature + (goal.mean[2] - source.mean[2]) * 2.8;
            let tint = wb.tint + (goal.mean[1] - source.mean[1]) * 0.7;
            self.adjust(&mut wb, "temperature", temp)?;
            self.adjust(&mut wb, "tint", tint)?;
            self.offer(wb)?;
        }
        Ok(())
    }
    fn curves(&mut self, step: f32) -> CoreResult<()> {
        if !self.options.unlocked("curves") {
            return Ok(());
        }
        let key = "rgb";
        let original = self.best.clone();
        let mut proposal = original.clone();
        let points = original.curves.get(key);
        let mut pts = points.cloned().unwrap_or_else(|| vec![[0., 0.], [1., 1.]]);
        for x in [0.25, 0.5, 0.75] {
            if pts.len() == 12 || pts.iter().any(|p| (p[0] - x).abs() < 0.02) {
                continue;
            }
            pts.push([x, eval_curve(points, x)]);
        }
        pts.sort_unstable_by(|a, b| a[0].total_cmp(&b[0]));
        for x in [0.25, 0.5, 0.75] {
            let index = (1..pts.len() - 1)
                .min_by(|&a, &b| (pts[a][0] - x).abs().total_cmp(&(pts[b][0] - x).abs()))
                .unwrap();
            let before = pts[index][1];
            for d in [-step, step] {
                let value = (before + d).clamp(0., 1.);
                // Don't create local reversals in a monotone section.
                if value < pts[index - 1][1] || value > pts[index + 1][1] {
                    continue;
                }
                let mut test = pts.clone();
                test[index][1] = value;
                proposal.curves.insert(key.into(), test.clone());
                let old_loss = self.loss;
                self.offer(proposal.clone())?;
                if self.loss < old_loss {
                    pts = test;
                }
            }
        }
        Ok(())
    }
    fn selective(&mut self) -> CoreResult<()> {
        for (i, prefix) in HUES.iter().enumerate() {
            if !self.stage.common[i] {
                continue;
            }
            let (a, b) = (self.stage.source.hues[i].mean, self.stage.goal.hues[i].mean);
            for (suffix, delta) in [
                ("Hue", (b[0] - a[0]) / 0.30),
                ("Sat", (b[1] - a[1]) * 100.),
                ("Lum", (b[2] - a[2]) * 140.),
            ] {
                if delta.abs() < 1. {
                    continue;
                }
                let key = format!("{prefix}{suffix}");
                if !self.options.unlocked(&key) {
                    continue;
                }
                let mut trial = self.best.clone();
                let v = trial.value(&key).ok_or_else(|| invalid("未知 HSL 字段"))?;
                self.adjust(&mut trial, &key, v + delta.clamp(-24., 24.))?;
                self.offer(trial)?;
            }
        }
        for (i, tone) in ["shadow", "midtone", "highlight"].iter().enumerate() {
            let (a, b) = (self.stage.source.tones[i], self.stage.goal.tones[i]);
            if a.n.min(b.n) < 2. {
                continue;
            }
            let (da, db) = (b.mean[1] - a.mean[1], b.mean[2] - a.mean[2]);
            if da.hypot(db) < 0.8 {
                continue;
            }
            // Lab hue and the engine's HSV hue have different red origins.
            // Use a candidate direction, then let the native renderer decide.
            let hue = (db.atan2(da).to_degrees() - 35.).rem_euclid(360.);
            let hue_key = format!("{tone}Hue");
            let sat_key = format!("{tone}Sat");
            let mut trial = self.best.clone();
            self.adjust(&mut trial, &hue_key, hue)?;
            self.adjust(&mut trial, &sat_key, (da.hypot(db) * 2.).clamp(2., 30.))?;
            self.offer(trial)?;
            if self.best.value(&sat_key).unwrap() > 0. {
                self.scalar(&sat_key, 4.)?;
                self.scalar(&hue_key, 12.)?;
            }
        }
        Ok(())
    }
}

const BASIC: [&str; 10] = [
    "exposure",
    "temperature",
    "tint",
    "contrast",
    "highlights",
    "shadows",
    "whites",
    "blacks",
    "saturation",
    "vibrance",
];

fn optimize(
    stage: &Stage,
    initial: AdjustmentSettings,
    options: &MatchOptions,
    cancel: &RenderCancellation,
    refine: bool,
) -> CoreResult<AdjustmentSettings> {
    let baseline = &stage.document.settings;
    let loss = stage.evaluate(baseline, cancel, false)?.loss;
    let mut search = Search {
        stage,
        options,
        cancel,
        best: baseline.clone(),
        loss,
    };
    search.offer(initial)?;
    if search.loss < 0.03 {
        return Ok(search.best);
    }
    if !refine {
        search.seed()?;
        for (step, ev) in [(18., 0.35), (8., 0.15)] {
            for key in BASIC {
                search.scalar(key, if key == "exposure" { ev } else { step })?;
            }
        }
        search.curves(0.025)?;
        search.selective()?;
    } else {
        for key in BASIC {
            if !matches!(key, "exposure" | "temperature" | "tint" | "saturation")
                && search.best.value(key) == baseline.value(key)
            {
                continue;
            }
            search.scalar(key, if key == "exposure" { 0.05 } else { 3. })?;
        }
        if search.best.curves != baseline.curves {
            search.curves(0.01)?;
        }
    }
    Ok(search.best)
}

fn check_registration(
    before: &Rgb32FImage,
    reference: &Rgb32FImage,
    mode: MatchMode,
    cancel: &RenderCancellation,
) -> CoreResult<Option<Alignment>> {
    if mode == MatchMode::Style {
        return Ok(None);
    }
    let a = registration::find(before, reference, cancel)?;
    if a.is_none() && mode == MatchMode::Paired {
        return Err(invalid(
            "PAIRED_ALIGNMENT_FAILED：不能可靠对齐画面，请改用风格匹配",
        ));
    }
    Ok(a)
}

pub(super) fn run(
    target: &PhotoDocument,
    reference: &PhotoDocument,
    options: &MatchOptions,
    cancel: &RenderCancellation,
) -> CoreResult<MatchResult> {
    let mut full = target.settings.clone();
    let mut warnings = Vec::new();
    let mut align = None;
    for (edge, grid) in [(384, 48), (768, 64)] {
        cancel.check()?;
        let doc = thumbnail_document(target, edge)?;
        let before = render_rgb_f32_cancellable(&doc, None, cancel)?;
        let goal = render_rgb_f32_cancellable(reference, Some(edge), cancel)?;
        if edge == 384 {
            align = check_registration(&before, &goal, options.mode, cancel)?;
        }
        if align.is_some() && options.mode == MatchMode::Auto {
            let (points, total) = collect_samples(&doc, &before, &goal, align, grid, false);
            if !sufficient(&points, total) {
                align = None;
            }
        }
        let stage = Stage::make(doc, &before, &goal, align, grid, options.protect_skin, true)?;
        full = optimize(&stage, full, options, cancel, edge == 768)?;
    }
    cancel.check()?;
    let doc = thumbnail_document(target, 1440)?;
    let before = render_rgb_f32_cancellable(&doc, None, cancel)?;
    let goal = render_rgb_f32_cancellable(reference, Some(1440), cancel)?;
    let stage = Stage::make(doc, &before, &goal, align, 96, options.protect_skin, false)?;
    let base = &target.settings;
    let original = stage.evaluate(base, cancel, true)?;
    let candidate = stage.evaluate(&full, cancel, true)?;
    if !original.accept(&candidate) {
        if full != *base {
            warnings.push("候选未通过复核，保留原调色");
        }
        full = base.clone();
    }
    let mut settings = blend_settings(base, &full, options.strength, &options.locked)?;
    let mut after = stage.evaluate(&settings, cancel, true)?;
    if options.strength > 0. && settings != *base && !original.accept(&after) {
        warnings.push("当前强度未改善复核结果，保留原调色");
        full = base.clone();
        settings = base.clone();
        after = stage.evaluate(base, cancel, true)?;
    }
    if options.protect_skin && after.skin_change.is_none() {
        warnings.push("没有可用的肤色选区，未启用肤色保护");
    }
    let mut info = json!({
        "clipping_before":original.clipping,"clipping_after":after.clipping,
        "protected_region_delta_e00":after.skin_change,
        "locked":options.locked,"strength":options.strength,
    });
    let mode = if let Some(a) = align {
        info["validation_coverage"] = json!(after.validation.len() as f32 / stage.total as f32);
        info["validation_samples"] = json!(after.validation.len());
        info["delta_e00_before"] = original.metrics();
        info["delta_e00_after"] = after.metrics();
        info["alignment"] =
            json!({"quarter_turns":a.quarter_turns,"scale":a.scale,"offset":a.offset});
        MatchMode::Paired
    } else {
        let mut matched = Vec::new();
        let mut missing = Vec::new();
        for (i, h) in HUES.iter().enumerate() {
            if stage.common[i] {
                matched.push(*h);
            } else {
                missing.push(*h);
            }
        }
        if options.mode == MatchMode::Auto {
            warnings.push("无法可靠对齐或可比区域不足，已使用跨图风格匹配");
        }
        if matched.is_empty() {
            warnings.push("没有足够的共有颜色，已限制调节幅度");
        }
        if after.skin_change.is_none() && !options.protect_skin {
            warnings.push("未指定肤色选区，未单独保护人脸");
        }
        info["features"] = json!(["亮度分位数", "亮度分段色偏", "饱和度分布", "共有色相"]);
        info["shared_hues"] = json!(matched);
        info["uncertain_hues"] = json!(missing);
        MatchMode::Style
    };
    info["warnings"] = json!(warnings);
    cancel.check()?;
    Ok(MatchResult {
        mode,
        settings,
        full_settings: full,
        diagnostics: info,
    })
}
