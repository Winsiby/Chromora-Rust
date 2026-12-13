//! Color distances use encoded sRGB input, linear XYZ and Lab relative to D65.
//! CIEDE2000 notation and reference pairs: Sharma, Wu & Dalal (2005), doi:10.1002/col.20070.
pub(super) type Color = [f32; 3];
pub(super) const HUES: [&str; 8] = [
    "red", "orange", "yellow", "green", "aqua", "blue", "purple", "magenta",
];

pub(super) fn linear(x: f32) -> f32 {
    if x <= 0.04045 {
        x / 12.92
    } else {
        ((x + 0.055) / 1.055).powf(2.4)
    }
}

pub(super) fn lab(rgb: Color) -> Color {
    let [r, g, b] = rgb.map(linear);
    let f = |v: f32| {
        if v > 216. / 24389. {
            v.cbrt()
        } else {
            (24389. / 27. * v + 16.) / 116.
        }
    };
    let x = f((0.4124564 * r + 0.3575761 * g + 0.1804375 * b) / 0.95047);
    let y = f(0.2126729 * r + 0.7151522 * g + 0.072175 * b);
    let z = f((0.0193339 * r + 0.119192 * g + 0.9503041 * b) / 1.08883);
    [116. * y - 16., 500. * (x - y), 200. * (y - z)]
}

pub(super) fn delta_e00(c1: Color, c2: Color) -> f32 {
    let [l1, a1, b1] = c1.map(f64::from);
    let [l2, a2, b2] = c2.map(f64::from);
    let root = |c: f64| (c.powi(7) / (c.powi(7) + 25f64.powi(7))).sqrt();
    let g = 0.5 * (1. - root((a1.hypot(b1) + a2.hypot(b2)) * 0.5));
    let polar = |a: f64, b: f64| {
        let ap = a * (1. + g);
        let c = ap.hypot(b);
        let h = if c == 0. {
            0.
        } else {
            b.atan2(ap).to_degrees().rem_euclid(360.)
        };
        (c, h)
    };
    let (c1, h1) = polar(a1, b1);
    let (c2, h2) = polar(a2, b2);
    let cp = (c1 + c2) * 0.5;
    let lp = (l1 + l2) * 0.5;
    let diff = h2 - h1;
    let (dh, hp) = if c1 * c2 == 0. {
        (0., h1 + h2)
    } else if diff.abs() <= 180. {
        (diff, (h1 + h2) * 0.5)
    } else {
        (
            diff - 360. * diff.signum(),
            (h1 + h2 + if h1 + h2 < 360. { 360. } else { -360. }) * 0.5,
        )
    };
    let cos = |x: f64| x.to_radians().cos();
    let t = 1. - 0.17 * cos(hp - 30.) + 0.24 * cos(2. * hp) + 0.32 * cos(3. * hp + 6.)
        - 0.20 * cos(4. * hp - 63.);
    let rt = -2.
        * root(cp)
        * (60. * (-((hp - 275.) / 25.).powi(2)).exp())
            .to_radians()
            .sin();
    let sl = 1. + 0.015 * (lp - 50.).powi(2) / (20. + (lp - 50.).powi(2)).sqrt();
    let dl = (l2 - l1) / sl;
    let dc = (c2 - c1) / (1. + 0.045 * cp);
    let d_h = 2. * (c1 * c2).sqrt() * (dh * 0.5).to_radians().sin() / (1. + 0.015 * cp * t);
    (dl * dl + dc * dc + d_h * d_h + rt * dc * d_h)
        .max(0.)
        .sqrt() as f32
}

pub(super) fn distance(a: Color, b: Color) -> f32 {
    ((a[0] - b[0]).powi(2) + (a[1] - b[1]).powi(2) + (a[2] - b[2]).powi(2)).sqrt()
}

pub(super) fn luma([r, g, b]: Color) -> f32 {
    0.2126 * r + 0.7152 * g + 0.0722 * b
}

pub(super) fn clipped(p: Color) -> bool {
    p.iter().any(|&v| !(0.001..0.999).contains(&v))
}

pub(super) fn percentile(sorted: &[f32], q: f32) -> f32 {
    let x = q * (sorted.len() - 1) as f32;
    let lo = x.floor() as usize;
    let hi = x.ceil() as usize;
    sorted[lo] + (sorted[hi] - sorted[lo]) * (x - lo as f32)
}

/// HSL partners: use nearest control center and ignore near-neutral chroma.
pub(super) fn hsl([r, g, b]: Color) -> (usize, f32, f32, f32) {
    let hi = r.max(g).max(b);
    let lo = r.min(g).min(b);
    let c = hi - lo;
    let l = 0.5 * (hi + lo);
    if c < 0.015 {
        return (0, 0., 0., l);
    }
    let h = (60.
        * if hi == r {
            (g - b) / c
        } else if hi == g {
            2. + (b - r) / c
        } else {
            4. + (r - g) / c
        })
    .rem_euclid(360.);
    let i = [15., 45., 90., 150., 210., 255., 285., 330.]
        .iter()
        .position(|&x| h < x)
        .unwrap_or(0);
    let s = c / (1. - (2. * l - 1.).abs()).max(1e-5);
    (i, if h > 330. { h - 360. } else { h }, s.clamp(0., 1.), l)
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Bin {
    pub n: f32,
    pub mean: Color,
}

impl Bin {
    fn add(&mut self, value: Color, weight: f32) {
        self.n += weight;
        for (x, v) in self.mean.iter_mut().zip(value) {
            *x += (v - *x) * weight / self.n;
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Features {
    pub quantiles: [f32; 5],
    pub chroma: [f32; 3],
    pub tones: [Bin; 3],
    pub hues: [Bin; 8],
    pub n: usize,
}

impl Features {
    pub fn from_pixels(rgb: impl Iterator<Item = Color>) -> Self {
        let mut result = Self::default();
        let mut ys = Vec::new();
        let mut cs = Vec::new();
        for p in rgb {
            let [l, a, b] = lab(p);
            let c = a.hypot(b);
            ys.push(l);
            cs.push(c);
            // Prefer near-neutral samples. Bounded contributions keep an expanse
            // of blue sky or grass from impersonating a global white balance.
            let w = 1. / (1. + (c / 12.).powi(2));
            let band = if l < 35. {
                0
            } else if l < 70. {
                1
            } else {
                2
            };
            result.tones[band].add([l, a.clamp(-20., 20.), b.clamp(-20., 20.)], w);
            let (i, h, s, light) = hsl(p);
            if s >= 0.08 && (0.05..=0.95).contains(&light) {
                result.hues[i].add([h, s, light], 1.);
            }
        }
        result.n = ys.len();
        if !ys.is_empty() {
            ys.sort_unstable_by(f32::total_cmp);
            cs.sort_unstable_by(f32::total_cmp);
            result.quantiles = [0.05, 0.25, 0.5, 0.75, 0.95].map(|q| percentile(&ys, q));
            result.chroma = [0.2, 0.5, 0.8].map(|q| percentile(&cs, q));
        }
        result
    }
    pub fn common_hues(&self, reference: &Self) -> [bool; 8] {
        std::array::from_fn(|i| {
            [self, reference]
                .iter()
                .all(|f| f.hues[i].n >= (0.01 * f.n as f32).max(3.))
        })
    }
    pub fn style_distance(&self, reference: &Self, shared: &[bool; 8]) -> f32 {
        let mut loss = 0.;
        for (a, b) in self.quantiles.iter().zip(&reference.quantiles) {
            loss += (a - b).abs() * 0.14;
        }
        for (a, b) in self.chroma.iter().zip(&reference.chroma) {
            loss += (a - b).abs() * 0.09;
        }
        for (a, b) in self.tones.iter().zip(&reference.tones) {
            let evidence =
                (a.n.min(b.n) / (0.025 * self.n.max(reference.n) as f32).max(1.)).min(1.);
            loss += 0.19 * evidence * (a.mean[1] - b.mean[1]).hypot(a.mean[2] - b.mean[2]);
        }
        for (i, &common) in shared.iter().enumerate() {
            if !common {
                continue;
            }
            let (a, b) = (self.hues[i], reference.hues[i]);
            let weight = (b.n / reference.n.max(1) as f32).sqrt().min(0.45);
            let delta = if a.n < 2. {
                18.
            } else {
                0.12 * (a.mean[0] - b.mean[0]).abs()
                    + 12. * (a.mean[1] - b.mean[1]).abs()
                    + 6. * (a.mean[2] - b.mean[2]).abs()
            };
            loss += weight * delta;
        }
        loss
    }
}
