//! The random field of film grain (`lightcraft_filmsim::grain`), fixed to the film: a periodic tile of noise with the dye
//! clouds' spectrum, averaged over an output pixel's footprint and read back bilinearly.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use lightcraft_filmsim::FRAME_LONG_UM;
use lightcraft_filmsim::grain::{APERTURE_UM, CLUMP_UM, CLUMP_WEIGHT, FINE_UM, SHARED};
use lightcraft_raster::par_rows;

/// Tile side (cells) and a cell's side on the film (µm): the tile repeats every 6 mm.
const N: usize = 1024;
const CELL_UM: f32 = 6.0;
/// A pixel's box average as a Gaussian: its standard deviation in pixel sides.
const BOX_SIGMA: f32 = 0.2887;
/// Where the shared field and each layer's own field start in the tile, far enough apart to be independent.
const OFFSETS: [(f32, f32); 4] = [(0.0, 0.0), (389.0, 211.0), (727.0, 547.0), (131.0, 829.0)];

/// White Gaussian noise, one value per cell.
fn white() -> &'static [f32] {
    static W: OnceLock<Vec<f32>> = OnceLock::new();
    W.get_or_init(|| {
        // SplitMix64, and Box–Muller for the normal distribution
        let mut s = 0x9e37_79b9_7f4a_7c15u64;
        let mut unit = || {
            s = s.wrapping_add(0x9e37_79b9_7f4a_7c15);
            let mut z = s;
            z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
            ((z ^ (z >> 31)) >> 40) as f32 / (1u64 << 24) as f32
        };
        (0..N * N).map(|_| (-2.0 * (1.0 - unit()).ln()).sqrt() * (std::f32::consts::TAU * unit()).cos()).collect()
    })
}

/// Gaussian blur of a tile that wraps around, `sigma` in cells.
fn blur(src: &[f32], sigma: f32) -> Vec<f32> {
    let r = ((3.5 * sigma).ceil() as usize).clamp(1, N / 2 - 1);
    let mut k: Vec<f32> = (0..=2 * r).map(|i| (-0.5 * ((i as f32 - r as f32) / sigma.max(1e-3)).powi(2)).exp()).collect();
    let sum: f32 = k.iter().sum();
    k.iter_mut().for_each(|v| *v /= sum);
    let mut h = vec![0.0f32; N * N];
    par_rows(&mut h, N, |y, row| {
        let s = &src[y * N..(y + 1) * N];
        for (x, o) in row.iter_mut().enumerate() {
            *o = k.iter().enumerate().map(|(i, w)| w * s[(x + N + i - r) % N]).sum();
        }
    });
    let mut v = vec![0.0f32; N * N];
    par_rows(&mut v, N, |y, row| {
        for (i, w) in k.iter().enumerate() {
            let s = &h[((y + N + i - r) % N) * N..][..N];
            for (o, a) in row.iter_mut().zip(s) {
                *o += w * a;
            }
        }
    });
    v
}

/// The grain averaged by a Gaussian of `extra_um` on top of its own spread.
fn field(extra_um: f32) -> Vec<f32> {
    let s = |um: f32| um.hypot(extra_um) / CELL_UM;
    let mut a = blur(white(), s(FINE_UM));
    for (a, b) in a.iter_mut().zip(blur(white(), s(CLUMP_UM))) {
        *a = *a * (1.0 - CLUMP_WEIGHT) + b * CLUMP_WEIGHT;
    }
    a
}

fn deviation(v: &[f32]) -> f32 {
    (v.iter().map(|x| f64::from(x * x)).sum::<f64>() / v.len().max(1) as f64).sqrt() as f32
}

/// The grain field of one render, in units of its deviation through a 48 µm aperture.
pub(crate) struct GrainField {
    tile: Arc<Vec<f32>>,
    /// Output pixel → cells.
    step: f32,
    origin: (f32, f32),
}

impl GrainField {
    /// `px_per_long`: output pixels per long edge of the uncropped photo (one 35 mm frame).
    pub(crate) fn new(px_per_long: f64, seed: u32) -> GrainField {
        static UNIT: OnceLock<f32> = OnceLock::new();
        type Cached = (u32, Arc<Vec<f32>>);
        static TILES: Mutex<Vec<Cached>> = Mutex::new(Vec::new());
        let px_um = FRAME_LONG_UM / (px_per_long as f32).max(1.0);
        let hit = TILES.lock().unwrap_or_else(PoisonError::into_inner).iter().find(|t| t.0 == px_um.to_bits()).map(|t| t.1.clone());
        let tile = hit.unwrap_or_else(|| {
            let unit = *UNIT.get_or_init(|| 1.0 / deviation(&field(APERTURE_UM)).max(1e-9));
            // (a footprint past a tenth of the tile averages the grain away)
            let t: Arc<Vec<f32>> = Arc::new(field((px_um * BOX_SIGMA).min(CELL_UM * N as f32 * 0.1)).iter().map(|v| v * unit).collect());
            let mut c = TILES.lock().unwrap_or_else(PoisonError::into_inner);
            if c.len() >= 4 {
                c.remove(0);
            }
            c.push((px_um.to_bits(), t.clone()));
            t
        });
        let s = seed.wrapping_mul(0x9e37_79b1);
        GrainField { tile, step: px_um / CELL_UM, origin: ((s & 1023) as f32, ((s >> 10) & 1023) as f32) }
    }

    #[inline]
    fn sample(&self, x: f32, y: f32) -> f32 {
        let (x0, y0) = (x.floor(), y.floor());
        let (u, v) = (x - x0, y - y0);
        let (i, j) = (x0 as usize % N, y0 as usize % N);
        let (i1, j1) = ((i + 1) % N, (j + 1) % N);
        let t = |i: usize, j: usize| self.tile[j * N + i];
        let a = t(i, j) + (t(i1, j) - t(i, j)) * u;
        let b = t(i, j1) + (t(i1, j1) - t(i, j1)) * u;
        a + (b - a) * v
    }

    /// The red-, green- and blue-sensitive layers' variation at output pixel (`x`, `y`) of the whole output.
    #[inline]
    pub(crate) fn at(&self, x: f32, y: f32) -> [f32; 3] {
        let (x, y) = (self.origin.0 + (x + 0.5) * self.step, self.origin.1 + (y + 0.5) * self.step);
        let [shared, r, g, b] = OFFSETS.map(|(ox, oy)| self.sample(x + ox, y + oy));
        let (s, o) = (SHARED.sqrt(), (1.0 - SHARED).sqrt());
        [r, g, b].map(|own| s * shared + o * own)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stats(px_per_long: f64) -> (f32, f32) {
        let g = GrainField::new(px_per_long, 0);
        let v: Vec<f32> = (0..200).flat_map(|y| (0..200).map(move |x| (x, y))).map(|(x, y)| g.at(x as f32, y as f32)[1]).collect();
        (v.iter().sum::<f32>() / v.len() as f32, deviation(&v))
    }

    #[test]
    fn a_smaller_render_shows_less_grain_and_none_shifts_the_mean() {
        let (m, large) = stats(4032.0);
        let (_, small) = stats(1000.0);
        assert!(m.abs() < 0.1 * large, "{m} {large}");
        // finer than the 48 µm aperture: more than its deviation; a 36 µm pixel: about its deviation
        assert!(large > 1.5 && (0.7..1.4).contains(&small), "{large} {small}");
    }

    #[test]
    fn grain_is_clumped_not_single_pixel_noise() {
        let g = GrainField::new(2728.0, 0);
        let (mut c, mut v) = (0.0, 0.0);
        for y in 0..200 {
            for x in 0..200 {
                let (a, b) = (g.at(x as f32, y as f32)[0], g.at(x as f32 + 1.0, y as f32)[0]);
                c += a * b;
                v += a * a;
            }
        }
        assert!((0.3..0.8).contains(&(c / v)), "{}", c / v);
    }
}
