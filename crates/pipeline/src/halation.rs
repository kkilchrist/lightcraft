//! The light film halation spreads over the frame (`lightcraft_filmsim::Halation`), computed on a reduced copy: the glow is
//! smooth, so it needs no more than [`EDGE`] pixels, and the per-pixel stage reads it back bilinearly.

use lightcraft_filmsim::{AROUND_UM, FRAME_LONG_UM, Halation, Look, SPREAD};
use lightcraft_raster::par_rows;
use lightcraft_raster::resample::{Filter, resize};
use lightcraft_raster::{Plane, Rgb32f, blur::gaussian};

/// Longest edge of the reduced copy.
pub(crate) const EDGE: usize = 1536;

/// `w × h` reduced to fit [`EDGE`].
pub(crate) fn proxy_size(w: usize, h: usize) -> (usize, usize) {
    let k = (EDGE as f64 / w.max(h).max(1) as f64).min(1.0);
    (((w as f64 * k).round() as usize).max(1), ((h as f64 * k).round() as usize).max(1))
}

/// The spread layer exposures of `img` (scene-linear Rec.2020 before exposure `gain`), the whole output frame.
/// `px_per_long`: its pixels per long edge of the uncropped photo, which is one 35 mm frame.
pub(crate) fn spread(img: &Rgb32f, look: &Look, hal: &Halation, gain: f32, px_per_long: f64) -> Rgb32f {
    let exposure = |c: [f32; 3]| look.exposure(c.map(|v| v * gain));
    let (iw, ih) = (img.width, img.height);
    let (w, h) = proxy_size(iw, ih);
    let px_per_um = px_per_long as f32 * w as f32 / iw as f32 / FRAME_LONG_UM;
    let bright: Plane = img.map(|c| hal.bright(exposure(c)));
    let around = gaussian(&if (w, h) == (iw, ih) { bright } else { resize(&bright, w, h, Filter::Box) }, AROUND_UM * px_per_um);
    // boosted before it is reduced, so a small light source keeps all of its light
    let mut light = Rgb32f::new(iw, ih);
    par_rows(&mut light.data, iw, |y, row| {
        let ay = (y * h / ih).min(h - 1);
        for (x, o) in row.iter_mut().enumerate() {
            let ax = (x * w / iw).min(w - 1);
            *o = hal.source(exposure(img.data[y * iw + x]), around.data[ay * w + ax]);
        }
    });
    let light = if (w, h) == (iw, ih) { light } else { resize(&light, w, h, Filter::Box) };
    let mut out = Rgb32f::new(w, h);
    for (um, weight) in SPREAD {
        let b = gaussian(&light, um * px_per_um);
        for (o, v) in out.data.iter_mut().zip(&b.data) {
            for k in 0..3 {
                o[k] += v[k] * weight;
            }
        }
    }
    out
}

/// `field` (the whole output frame) at output pixel (`x`, `y`) of a `full_w × full_h` output.
#[inline]
pub(crate) fn at(field: &Rgb32f, x: f32, y: f32, full_w: f32, full_h: f32) -> [f32; 3] {
    let fx = ((x + 0.5) * field.width as f32 / full_w - 0.5).clamp(0.0, (field.width - 1) as f32);
    let fy = ((y + 0.5) * field.height as f32 / full_h - 0.5).clamp(0.0, (field.height - 1) as f32);
    let (x0, y0) = (fx as usize, fy as usize);
    let (x1, y1) = ((x0 + 1).min(field.width - 1), (y0 + 1).min(field.height - 1));
    let (u, v) = (fx - x0 as f32, fy - y0 as f32);
    let p = |x: usize, y: usize| field.data[y * field.width + x];
    let (a, b, c, d) = (p(x0, y0), p(x1, y0), p(x0, y1), p(x1, y1));
    std::array::from_fn(|k| {
        let t = a[k] + (b[k] - a[k]) * u;
        t + (c[k] + (d[k] - c[k]) * u - t) * v
    })
}
