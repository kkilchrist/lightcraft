//! Film simulation in the per-pixel stage (issue #988).

use lightcraft_develop::{DevelopSettings, Film, Treatment};
use lightcraft_raster::Rgb32f;

use crate::{DeepSamples, OutputDepth, RenderRequest, SourceInfo, render};

fn sunset() -> Rgb32f {
    let lib = lightcraft_scenes::demo_library();
    let s = lib.iter().find(|s| s.kind == lightcraft_scenes::Kind::OceanSunset).map(|s| s.render(240, 160));
    s.unwrap_or_else(|| lib[0].render(240, 160))
}

fn raw() -> SourceInfo {
    SourceInfo { raw: true, ..Default::default() }
}

fn film(stock: &str) -> DevelopSettings {
    DevelopSettings { film: Film { enabled: true, stock: stock.into(), ..Film::default() }, ..Default::default() }
}

#[test]
fn film_changes_the_render_and_off_is_untouched() {
    let src = sunset();
    let req = RenderRequest::fit(240, 240);
    let plain = render(&src, &raw(), &DevelopSettings::default(), &req);
    // settings that name a stock but are off: pixel-identical to no film at all
    let mut off = film("kodak_portra_400");
    off.film.enabled = false;
    assert_eq!(render(&src, &raw(), &off, &req).image.data, plain.image.data);
    let on = render(&src, &raw(), &film("kodak_portra_400"), &req);
    assert_ne!(on.image.data, plain.image.data);
    let slide = render(&src, &raw(), &film("fujifilm_velvia_100"), &req);
    assert_ne!(slide.image.data, on.image.data);
}

/// With film on, Light ▸ Contrast, Whites and Blacks still act (on the light before the film), and a lab scan and a
/// print are different renders.
#[test]
fn light_sliders_shape_the_film_and_scan_differs_from_print() {
    let src = sunset();
    let req = RenderRequest::fit(240, 240);
    let base = film("kodak_portra_400");
    let plain = render(&src, &raw(), &base, &req).image.data;
    for (k, v) in [("contrast", -60.0), ("whites", 50.0), ("blacks", 50.0)] {
        let mut s = base.clone();
        match k {
            "contrast" => s.light.contrast = v,
            "whites" => s.light.whites = v,
            _ => s.light.blacks = v,
        }
        assert_ne!(render(&src, &raw(), &s, &req).image.data, plain, "Light ▸ {k} does nothing with film on");
    }
    let mut print = base.clone();
    print.film.output = lightcraft_develop::FilmOutput::Print;
    assert_ne!(render(&src, &raw(), &print, &req).image.data, plain);
}

#[test]
fn a_grey_card_prints_grey() {
    let src = Rgb32f::filled(64, 64, [0.184, 0.184, 0.184]);
    let r = render(&src, &raw(), &film("kodak_portra_400"), &RenderRequest::fit(64, 64));
    let (w, h) = (r.image.width, r.image.height);
    let px = r.image.data[(h / 2) * w + w / 2];
    let spread = px[0].max(px[1]).max(px[2]) - px[0].min(px[1]).min(px[2]);
    assert!(spread <= 3, "{px:?}");
}

#[test]
fn the_film_eye_switches_it_off() {
    let src = sunset();
    let req = RenderRequest::fit(240, 240);
    let mut s = film("kodak_gold_200");
    s.disabled_sections.push("film".into());
    assert_eq!(render(&src, &raw(), &s, &req).image.data, render(&src, &raw(), &DevelopSettings::default(), &req).image.data);
}

#[test]
fn an_unknown_stock_renders_without_film() {
    let src = sunset();
    let req = RenderRequest::fit(240, 240);
    let plain = render(&src, &raw(), &DevelopSettings::default(), &req);
    for stock in ["kodak_tri_x", "kodak_portra_endura", ""] {
        assert_eq!(render(&src, &raw(), &film(stock), &req).image.data, plain.image.data, "{stock}");
    }
}

#[test]
fn film_with_hdr_and_bw_stays_in_range() {
    let src = sunset();
    let mut s = film("kodak_portra_400");
    s.hdr.enabled = true;
    s.hdr.max_ev = 3.0;
    s.light.exposure = 5.0;
    let req = RenderRequest { depth: OutputDepth::F32Hdr, ..RenderRequest::fit(120, 120) };
    let r = render(&src, &raw(), &s, &req);
    match r.deep.map(|d| d.samples) {
        Some(DeepSamples::F32(v)) => {
            let mx = v.iter().copied().fold(0.0f32, f32::max);
            let n = v.iter().filter(|c| **c > 1.0 + 1e-4).count();
            assert!(v.iter().all(|c| c.is_finite() && *c <= 1.0 + 1e-4), "film output stays at most SDR white: max {mx}, {n} of {}", v.len());
        }
        other => panic!("expected float samples, got {other:?}"),
    }
    let mut bw = film("kodak_portra_400");
    bw.treatment = Treatment::Bw;
    let r = render(&src, &raw(), &bw, &RenderRequest::fit(120, 120));
    let (w, h) = (r.image.width, r.image.height);
    let px = r.image.data[(h / 2) * w + w / 2];
    // (8-bit rounding of an exact grey leaves some pixels one level apart, with or without film)
    let spread = px[0].max(px[1]).max(px[2]) - px[0].min(px[1]).min(px[2]);
    assert!(spread <= 1, "B&W still converts: {px:?}");
}

/// A small lamp on a nearly black wall.
fn lamp() -> Rgb32f {
    Rgb32f::from_fn(720, 480, |x, y| if (x as i32 - 360).pow(2) + (y as i32 - 240).pow(2) < 100 { [6.0; 3] } else { [0.004; 3] })
}

fn gold(halation: f64) -> DevelopSettings {
    let mut s = film("kodak_gold_200");
    s.film.output = lightcraft_develop::FilmOutput::Print;
    s.film.halation = halation;
    s
}

#[test]
fn a_lamp_glows_red_on_the_wall_and_far_from_it_nothing_changes() {
    let src = lamp();
    let req = RenderRequest::fit(720, 720);
    let at = |s: &DevelopSettings, x: usize| render(&src, &raw(), s, &req).image.data[240 * 720 + x];
    let (off, on) = (at(&gold(0.0), 376), at(&gold(100.0), 376));
    assert!(on[0] > off[0] + 20 && on[0] > on[1] + 10 && on[1] >= on[2], "{off:?} -> {on:?}");
    let (off, on) = (at(&gold(0.0), 30), at(&gold(100.0), 30));
    assert!((0..3).all(|k| on[k].abs_diff(off[k]) <= 1), "{off:?} -> {on:?}");
    // a professional film glows less
    let mut portra = gold(100.0);
    portra.film.stock = "kodak_portra_400".into();
    assert!(at(&portra, 376)[0] < at(&gold(100.0), 376)[0]);
}

#[test]
fn a_window_glows_like_the_whole_render_even_when_the_lamp_is_outside_it() {
    let src = lamp();
    let s = gold(200.0);
    let whole = render(&src, &raw(), &s, &RenderRequest::fit(720, 720)).image;
    let win = crate::PixelWindow { x: 376, y: 200, w: 120, h: 80 };
    let part = render(&src, &raw(), &s, &RenderRequest { window: Some(win), ..RenderRequest::fit(720, 720) }).image;
    let mut worst = 0;
    for y in 0..80 {
        for x in 0..120 {
            let (a, b) = (whole.data[(200 + y) * 720 + 376 + x], part.data[y * 120 + x]);
            worst = worst.max((0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap_or(0));
        }
    }
    assert!(worst <= 2, "{worst}");
}

#[test]
fn grain_stays_on_the_photo_in_a_window_and_its_slider_switches_it_off() {
    let src = sunset();
    let with = |grain: f64| {
        let mut s = film("kodak_gold_200");
        s.film.grain = grain;
        s
    };
    let req = RenderRequest::fit(720, 720);
    let off = render(&src, &raw(), &with(0.0), &req).image;
    let whole = render(&src, &raw(), &with(400.0), &req).image;
    let win = crate::PixelWindow { x: 200, y: 150, w: 120, h: 80 };
    let part = render(&src, &raw(), &with(400.0), &RenderRequest { window: Some(win), ..req }).image;
    let (mut worst, mut grain) = (0, 0u64);
    for y in 0..80 {
        for x in 0..120 {
            let i = (150 + y) * whole.width + 200 + x;
            let (a, b) = (whole.data[i], part.data[y * 120 + x]);
            worst = worst.max((0..3).map(|k| a[k].abs_diff(b[k])).max().unwrap_or(0));
            grain += u64::from(a[1].abs_diff(off.data[i][1]));
        }
    }
    let mean = grain as f64 / 9600.0;
    assert!(mean > 1.5, "grain shows: {mean}");
    assert!(worst <= 2, "{worst}");
}
