# Film simulation

A photo exposed on a virtual film stock, then lab-scanned, printed on paper or (slides) viewed on a light box. It
takes the place of the tone map. It is off by default, and a photo without it renders as before.

| What | Where |
|---|---|
| Film model: stocks, curves, print, scan, halation and grain maths | `crates/filmsim` (`lightcraft-filmsim`) |
| Spatial parts on the CPU: the halation field, the grain tile | `crates/pipeline/src/{halation,grain}.rs` |
| Per-pixel stage on the CPU (the reference) | `crates/pipeline/src/finish.rs` |
| GPU version | `crates/gpu/src/film.rs`, `wgsl/film.wgsl`, `film*` functions in `wgsl/finish.wgsl` |
| Settings and sliders | `Film` in `crates/develop/src/settings.rs`, `film.*` in `controls.rs` |
| Stock data and its licence | `assets/film/spektrafilm/` |

`lightcraft-film` is a different crate: it converts scanned negatives. The base model (stocks, scan, print) was written
by mattsivak for issue #988. Halation, grain, the neutral black point and the GPU version were added on top.

## Using it

```sh
lightcraft-cli run --import photo.dng \
  develop.film '{"enabled":true,"stock":"kodak_gold_200","output":"print"}' \
  develop.set '{"values":{"film.grain":60}}' \
  app.export '{"path":"/tmp/out.jpg","longEdge":4032}'
```

| Stock id | Kind | Anti-halation layer | RMS granularity × 1000 |
|---|---|---|---|
| `kodak_gold_200` | negative | weak (visible glow) | 8.75 |
| `kodak_portra_400` | negative | strong | 7.0 |
| `kodak_ektar_100` | negative | strong | 4.0 |
| `fujifilm_velvia_100` | slide | strong | 8.0 |

The one paper is `kodak_portra_endura`. `develop.filmStocks` lists stocks and papers.

| Control | Range (default) | Effect |
|---|---|---|
| `film.halation` | 0–400 % (100) | Glow round lights, relative to the stock's own |
| `film.highlightBoost` | 0–6 stops (4) | Light added to clipped highlights, for the glow only |
| `film.grain` | 0–400 % (100) | Grain, relative to the stock's own |
| `film.exposure` | −3–3 stops (0) | Push or pull development: contrast. Mid grey keeps its brightness |
| `film.printExposure` | −1–1 EV (0) | More is a darker print |
| `film.printMagenta`, `film.printYellow` | −30–30 CC (0) | Enlarger filters. Brightness is compensated |

Light ▸ Contrast, Whites and Blacks act on the finished scan or print. The calibrated Contrast and Blacks of the
normal tone map are off while film is on, so they don't count twice. The Effects panel's Grain is separate from film
grain: with both on, a photo gets both.

## The model, in order

1. **Exposure.** Scene-linear Rec.2020 → light on the red-, green- and blue-sensitive layers, by a 3×3 matrix from the
   stock's spectral sensitivities. Components below 0 count as 0. Mid grey (0.184) exposes every layer to 1.
2. **Halation.** Each layer gets some of its own light back, spread out.
3. **Density.** Each layer's characteristic curve, then grain, then push or pull contrast.
4. **Print:** enlarger light through the negative → paper exposure → paper curves → colour under D50 → neutral blacks.
   **Scan or slide:** densities → colour in one step.
5. **Contrast, Whites, Blacks**, then a clamp to 0..1.

The spectral work is baked per film and paper into 33³ grids and 1024-sample curves, and kept for the last 6 pairs.
Moving a slider never rebakes.

### Halation

Light passes through the emulsion, reflects off the back of the film base and exposes the layers again. It is added
to the exposure before the film's curve, so it shows against dark surroundings and vanishes in bright ones.

- **Colour.** The red-sensitive layer lies nearest the base and gets most back (red 0.12, green 0.028, blue 0.003 of
  the direct light for a weak anti-halation layer; × 0.2 for a strong one, × 2.5 for none). Hence the orange-red glow.
- **Even areas keep their exposure.** The stocks' curves were measured on even patches, which already include this light.
- **Shape.** Light past the critical angle (41.8°) reflects completely, which makes a ring about 215 µm out on a 120 µm
  base. A full ring draws visible circles round small lights, so we use 30 % ring and 70 % smooth glow, chosen by eye.
  Three Gaussians stand in for that mix and misplace about 3 % of the light.
- **Highlight boost.** A sensor clips lamps that film sees as many stops brighter. Light from 2 to 4 stops over mid grey
  is raised for the glow only. The boost fades where bright pixels fill 12–50 % of the neighbourhood; without that,
  daylight windows got a sunset-coloured edge.
- **Resolution.** Computed on a copy of at most 1536 px and read back bilinearly. The boost is applied before the
  reduction, so small lights keep their light.

### Grain

Density varies from place to place because dye clouds form at random. We add that variation to the densities, so the
print's contrast shapes it: strongest in the mid tones, quiet in clear blacks and whites.

- **Size.** Clouds of 6 µm plus clumps of 16 µm (standard deviations), averaged over each output pixel. A smaller render
  shows less grain, as a smaller print does.
- **Mostly neutral.** Real layers vary independently, which looks like digital colour noise on a screen. 93 % of the
  variance is shared by the three layers, and their strengths are kept close (0.9 : 1 : 1.1).
- **Fixed to the photo.** A 1024² tile, starting at a place set by the photo's grain seed. Zooming or panning doesn't
  make it crawl. The tile repeats about every 6 mm of a 36 mm frame.
- **Not simulated: single crystals.** They are far smaller than a pixel, and simulating them costs much time for detail
  a render can't show.

### Neutral print blacks

Portra Endura's three dyes end at different densities, so its deepest black is purple whatever the negative. On a
screen that looks like a colour cast. Greys from 3.5 stops under mid grey down come out neutral at their own luminance,
fading to no change at 1.5 stops under. Mid tones and highlights keep the stock's and paper's colour. Scans are not
affected.

## What is measured and what is our judgement

- **From the stock data:** spectral sensitivities, dye densities, characteristic curves, and which films have a strong
  anti-halation layer.
- **Published:** Velvia 100's RMS granularity.
- **Our estimates, tuned by eye:** halation strengths and spread, the highlight boost, cloud and clump sizes, the neutral
  share of the grain, the black point's range, and the conversion of Kodak's Print Grain Index to RMS granularity
  (`4 + (PGI − 25) / 4`).

A 35 mm frame (36 mm long edge) is assumed. After a crop, grain and halation keep their size on the film.

## On the GPU

The CPU is the reference; keep the two in step. `Look::tables` packs a look into one array (its doc comment lists every
position), and `film.rs` appends that, the grain tile and the halation field to the `finish` kernel's `aux` buffer. No
extra storage binding is used. The grain tile stays on the device between renders. Halation runs in `film.wgsl`, which
computes exposures while it reduces the image, so no full-size copy is made.

When changing the model:
- A constant shared with the shader comes from Rust through `ctx.rs::constants`. Don't type it into the WGSL.
- A new value in the look's header needs a free position below `TABLES_HEADER` (64). 57–59 hold the grain's step and
  origin, 60–61 the halation field's size, filled in by `film.rs`.
- Test with noise and saturated colours. Colour noise reduction can leave components below 0, and a missing clamp for
  that once put bright reds up to 24 levels off on a real photo while a clean synthetic scene still matched.

### Tests

```sh
cargo test -p lightcraft-filmsim
cargo test -p lightcraft-pipeline film
cargo test -p lightcraft-gpu --test it film_matches -- --nocapture
cargo test --release -p lightcraft-gpu --test it bench_film -- --ignored --nocapture
```

`film_matches` compares 13 settings, each as a whole frame, a frame larger than halation's reduced copy, a zoomed window
and a float render. It allows no CPU fallback.

### Measurements (Apple M4 Pro, Metal, 2026-12-22)

- **Match:** at most 1 level of 255 in every `film_matches` case and on two real photos (5.6 and 12 MP, Gold 200 print).
- **Repeated 12 MP render** (new edit each time, median of 10, with readback): no film 16.7 ms, colour 19.2 ms, colour and
  grain 18.7 ms, colour and halation 26.2 ms, everything 25.2 ms. Differences of a millisecond or two are noise.
- **First render:** the film step took about 70 ms in a fresh process.
- **iPhone:** `lightcraft-gpu` compiles for `aarch64-apple-ios`. It has not been run there: no speed or memory figures.

Halation is recomputed on every render. Caching it was planned, and left out because it costs only about 7 ms here.

## Limits and open items

- **Standard range only.** With film on, an HDR render peaks at SDR white. Letting only lamps and their glow go brighter
  is an idea, not built.
- **Zoomed windows** take halation from a reduced copy of the whole frame that has white balance but no spot removal,
  defringe or noise reduction, and that is reduced before the boost. The glow can differ slightly from the whole
  frame's. The CPU and the GPU do the same.
- **Judged by eye:** Gold 200 prints only, on two photos. Portra and Ektar had their blacks checked on grey ramps. The
  glow has not been checked on small isolated lights, such as street lamps at night.
- **Grain size doesn't depend on brightness.** On real film it is coarser in shadows. Proposed, not tried.
- **Credits have no place in the interface on this branch.** The stock data is CC BY-SA 4.0 and
  `lightcraft_filmsim::CREDITS` must be visible in any app that ships it, StackCam included.
- **StackCam** doesn't use this yet.

## Licences

The stock data are spektrafilm profiles by Andrea Volpato, CC BY-SA 4.0, unmodified (`assets/film/spektrafilm/README.md`,
`assets/ATTRIBUTION.md`). spektrafilm's code is GPL-3.0: don't copy from it. The model here is LightCraft's own.
