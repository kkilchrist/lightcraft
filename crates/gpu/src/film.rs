//! Film simulation on the GPU: what the `finish` kernel needs of a film look, put behind its other tables, and the
//! halation field (`lightcraft_pipeline::halation`, the reference).

use std::sync::Arc;

use lightcraft_filmsim::{AROUND_UM, FRAME_LONG_UM, Halation, Look, SPREAD};
use lightcraft_pipeline::finish::FinishParams;
use lightcraft_pipeline::grain::GrainField;
use lightcraft_pipeline::halation::proxy_size;
use lightcraft_raster::Rgb32f;
use lightcraft_raster::resample::Filter;

use crate::ctx::{Buf, groups1, groups2};
use crate::render::{Cx, gaussian, resize_v, rgb_words, taps};

/// Positions in the look's header (`Look::tables` leaves them 0): the grain's step and origin, the halation field's size.
const H_GRAIN: usize = 57;
const H_HALO: usize = 60;

/// The spread layer exposures of `img` (`iw × ih`, before exposure `gain`), reduced, and their size.
fn spread(cx: &mut Cx<'_>, img: &Buf, (iw, ih): (usize, usize), matrix: &[f32], hal: &Halation, gain: f32, px_per_long: f64) -> (Buf, usize, usize) {
    let (w, h) = proxy_size(iw, ih);
    let px_per_um = px_per_long as f32 * w as f32 / iw as f32 / FRAME_LONG_UM;
    let mut p = vec![iw as u32, ih as u32, w as u32, h as u32, gain.to_bits()];
    p.extend(matrix.iter().map(|v| v.to_bits()));
    p.push(hal.parts().1.to_bits());
    let table = cx.gpu.upload(&taps(iw, w, Filter::Box));
    let groups = groups2(w, ih, [16, 16]);

    let tmp = cx.gpu.buffer(w * ih);
    cx.run("film_bright_h", &p, &[Some(img), Some(&table), None, Some(&tmp)], groups);
    let bright = resize_v(cx, &tmp, w, (ih, h), 1, Filter::Box);
    let around = gaussian(cx, &bright, w, h, 1, AROUND_UM * px_per_um);

    let tmp = cx.gpu.buffer(w * ih * 3);
    cx.run("film_source_h", &p, &[Some(img), Some(&table), Some(&around), Some(&tmp)], groups);
    let light = resize_v(cx, &tmp, w, (ih, h), 3, Filter::Box);

    let n = w * h * 3;
    let mut sum: Option<Buf> = None;
    for (um, weight) in SPREAD {
        let b = gaussian(cx, &light, w, h, 3, um * px_per_um);
        let out = cx.gpu.buffer(n);
        let keep = if sum.is_some() { 1.0f32 } else { 0.0 };
        cx.run("film_add", &[n as u32, weight.to_bits(), keep.to_bits()], &[Some(&b), None, sum.as_ref(), Some(&out)], groups1(n));
        sum = Some(out);
    }
    (sum.unwrap_or(light), w, h)
}

/// The finish kernel's `aux` with the film look's tables, grain and halation behind it; `p` learns where they are.
/// `lin`: the render's image (`fp.w × fp.h`); `halo_frame`: the whole frame, when the render is a window of it.
pub(crate) fn aux(cx: &mut Cx<'_>, aux: Buf, p: &mut [u32], look: &Look, fp: &FinishParams, lin: &Buf, halo_frame: Option<&(Rgb32f, f64)>) -> Buf {
    let mut words = look.tables();
    let matrix: Vec<f32> = words.get(1..10).map(<[f32]>::to_vec).unwrap_or_default();
    let grain = look.has_grain().then(|| GrainField::new(fp.px_per_long, fp.film_seed));
    let halo = look.halation().map(|hal| match halo_frame {
        Some((img, ppl)) => {
            let b = cx.gpu.upload(rgb_words(img));
            spread(cx, &b, (img.width, img.height), &matrix, &hal, fp.gain, *ppl)
        }
        None => spread(cx, lin, (fp.w, fp.h), &matrix, &hal, fp.gain, fp.px_per_long),
    });
    if let (Some(g), Some(slots)) = (&grain, words.get_mut(H_GRAIN..H_GRAIN + 3)) {
        slots.copy_from_slice(&[g.step, g.origin.0, g.origin.1]);
    }
    if let (Some((_, w, h)), Some(slots)) = (&halo, words.get_mut(H_HALO..H_HALO + 2)) {
        slots.copy_from_slice(&[*w as f32, *h as f32]);
    }
    let film_at = aux.len;
    let grain_at = film_at + words.len();
    let halo_at = grain_at + grain.as_ref().map_or(0, |g| g.tile.len());
    let out = cx.gpu.buffer(halo_at + halo.as_ref().map_or(0, |h| h.0.len));
    if crate::ctx::failed() {
        return out; // over the device's limit: the CPU renders the photo
    }
    cx.copy_into(&aux, &out, 0);
    let words = cx.gpu.upload(&words);
    cx.copy_into(&words, &out, film_at);
    let mut set = |name: &str, v: usize| {
        if let Some(slot) = crate::params::index(name).and_then(|i| p.get_mut(i)) {
            *slot = v as u32;
        }
    };
    set("FILM", 1);
    set("FILM_OFF", film_at);
    if let Some(g) = &grain {
        let tile: Arc<Buf> = cx.gpu.film_grain(&g.tile);
        cx.copy_into(&tile, &out, grain_at);
        cx.hold(tile);
        set("FILM_GRAIN", grain_at);
    }
    if let Some((b, ..)) = &halo {
        cx.copy_into(b, &out, halo_at);
        set("FILM_HALO", halo_at);
    }
    out
}
