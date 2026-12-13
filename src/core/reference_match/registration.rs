//! Bounded geometric registration. A failed search is NOT a permission to
//! manufacture a paired score. No geometry here is written to the target.
use super::metrics::{Color, luma};
use crate::core::{CoreResult, RenderCancellation};
use image::Rgb32FImage;

#[derive(Clone, Copy, Debug)]
pub(super) struct Alignment {
    pub quarter_turns: usize,
    pub scale: [f32; 2],
    pub offset: [f32; 2],
}

impl Alignment {
    pub const IDENTITY: Self = Self {
        quarter_turns: 0,
        scale: [1., 1.],
        offset: [0., 0.],
    };
    pub fn map(self, [x, y]: [f32; 2]) -> Option<[f32; 2]> {
        let [u, v] = [
            x * self.scale[0] + self.offset[0],
            y * self.scale[1] + self.offset[1],
        ];
        if !(0.0..=1.0).contains(&u) || !(0.0..=1.0).contains(&v) {
            return None;
        }
        Some(match self.quarter_turns {
            1 => [1. - v, u],
            2 => [1. - u, 1. - v],
            3 => [v, 1. - u],
            _ => [u, v],
        })
    }
    fn bounds(self) -> [f32; 4] {
        [
            (-self.offset[0] / self.scale[0]).max(0.),
            (-self.offset[1] / self.scale[1]).max(0.),
            ((1. - self.offset[0]) / self.scale[0]).min(1.),
            ((1. - self.offset[1]) / self.scale[1]).min(1.),
        ]
    }
}

pub(super) fn sample(im: &Rgb32FImage, [u, v]: [f32; 2]) -> Color {
    let x = (u * im.width() as f32 - 0.5).clamp(0., (im.width() - 1) as f32);
    let y = (v * im.height() as f32 - 0.5).clamp(0., (im.height() - 1) as f32);
    let (x0, y0) = (x as u32, y as u32);
    let (x1, y1) = ((x0 + 1).min(im.width() - 1), (y0 + 1).min(im.height() - 1));
    let (fx, fy) = (x - x0 as f32, y - y0 as f32);
    let (a, b, c, d) = (
        im.get_pixel(x0, y0),
        im.get_pixel(x1, y0),
        im.get_pixel(x0, y1),
        im.get_pixel(x1, y1),
    );
    std::array::from_fn(|i| {
        (a[i] * (1. - fx) + b[i] * fx) * (1. - fy) + (c[i] * (1. - fx) + d[i] * fx) * fy
    })
}

#[derive(Default)]
struct Correlation {
    n: f64,
    x: f64,
    y: f64,
    xx: f64,
    yy: f64,
    xy: f64,
}
impl Correlation {
    fn add(&mut self, x: f32, y: f32) {
        let (x, y) = (f64::from(x), f64::from(y));
        self.n += 1.;
        self.x += x;
        self.y += y;
        self.xx += x * x;
        self.yy += y * y;
        self.xy += x * y;
    }
    fn score(&self) -> Option<f32> {
        let vx = self.n * self.xx - self.x * self.x;
        let vy = self.n * self.yy - self.y * self.y;
        if self.n < 8. || vx.min(vy) < self.n.powi(2) * 1e-6 {
            return None;
        }
        Some(((self.n * self.xy - self.x * self.y) / (vx * vy).sqrt()).clamp(-1., 1.) as f32)
    }
}

/// In addition to luma correlation, require local signed contrast to agree.
/// This rejects two similarly lit but otherwise unrelated shots.
fn quality(target: &Rgb32FImage, reference: &Rgb32FImage, t: Alignment, n: usize) -> f32 {
    let [x1, y1, x2, y2] = t.bounds();
    let area = (x2 - x1).max(0.) * (y2 - y1).max(0.);
    let overlap = area.min(area * t.scale[0] * t.scale[1]);
    if overlap < 0.35 {
        return -1.;
    }
    let mut global = Correlation::default();
    let mut local = Correlation::default();
    let mut prev = vec![[0., 0.]; n];
    for row in 0..n {
        let mut last = [0., 0.];
        for (col, above) in prev.iter_mut().enumerate() {
            let pt = [
                x1 + (x2 - x1) * (col as f32 + 0.5) / n as f32,
                y1 + (y2 - y1) * (row as f32 + 0.5) / n as f32,
            ];
            let Some(mapped) = t.map(pt) else {
                return -1.;
            };
            let a = luma(sample(target, pt));
            let b = luma(sample(reference, mapped));
            global.add(a, b);
            if col > 0 {
                local.add(a - last[0], b - last[1]);
            }
            if row > 0 {
                local.add(a - above[0], b - above[1]);
            }
            last = [a, b];
            *above = last;
        }
    }
    let Some(g) = global.score() else {
        return -1.;
    };
    let Some(l) = local.score() else {
        return -1.;
    };
    if g < 0.55 || l < 0.25 {
        return -1.;
    }
    0.55 * g + 0.45 * l - 0.05 * (1. - overlap)
}

pub(super) fn find(
    target: &Rgb32FImage,
    reference: &Rgb32FImage,
    cancel: &RenderCancellation,
) -> CoreResult<Option<Alignment>> {
    // Identical renders need no registration, including uniform frames.
    if target == reference {
        return Ok(Some(Alignment::IDENTITY));
    }
    let aspect = target.width() as f32 / target.height() as f32;
    let other = reference.width() as f32 / reference.height() as f32;
    let mut candidates = Vec::new();
    // Common case: full frame or a rescaled, quarter-turned photograph.
    for turn in 0..4 {
        cancel.check()?;
        let ratio = if turn % 2 == 0 {
            aspect / other
        } else {
            aspect * other
        };
        let identity = Alignment {
            quarter_turns: turn,
            ..Alignment::IDENTITY
        };
        if (0.95..=1.05).contains(&ratio) && quality(target, reference, identity, 29) > 0.93 {
            return Ok(Some(identity));
        }
        // A crop can be present either on the edited target or its reference.
        for s in [1., 0.95, 0.9, 0.85, 0.8, 0.75, 0.7, 0.65, 0.6] {
            for reverse in [false, true] {
                let scale = if reverse {
                    [ratio.max(1.) / s, (1. / ratio).max(1.) / s]
                } else {
                    [s * ratio.min(1.), s * (1. / ratio).min(1.)]
                };
                for ix in 0..=4 {
                    for iy in 0..=4 {
                        let t = Alignment {
                            quarter_turns: turn,
                            scale,
                            offset: [
                                (1. - scale[0]) * (ix as f32 / 4.),
                                (1. - scale[1]) * (iy as f32 / 4.),
                            ],
                        };
                        let q = quality(target, reference, t, 12);
                        if q > 0.5 {
                            candidates.push((q, t));
                        }
                    }
                }
            }
        }
    }
    candidates.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));
    let mut best = None;
    let mut best_q = 0.84;
    for (_, mut t) in candidates.into_iter().take(5) {
        cancel.check()?;
        let mut q = quality(target, reference, t, 21);
        // Refine center and crop extent using bounded, normalized coordinates.
        for step in [0.032, 0.016, 0.008, 0.004, 0.002] {
            for axis in 0..3 {
                let prev = t;
                for d in [-step, step] {
                    let mut test = prev;
                    if axis == 2 {
                        for i in 0..2 {
                            test.offset[i] -= test.scale[i] * d * 0.5;
                            test.scale[i] *= 1. + d;
                        }
                    } else {
                        test.offset[axis] += d;
                    }
                    let score = quality(target, reference, test, 21);
                    if score > q {
                        q = score;
                        t = test;
                    }
                }
            }
        }
        // Reject spurious coarse matches on an independent, denser grid.
        let check = quality(target, reference, t, 33);
        if check > best_q {
            best_q = check;
            best = Some(t);
        }
    }
    Ok(best)
}
