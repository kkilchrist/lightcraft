//! Film grain: each layer's density varies from place to place, because its dye clouds formed at random. The variation
//! is added to the negative's (or slide's) densities, so the print's contrast, shoulder and toe shape it as they do in
//! a darkroom: strongest in the mid tones, quiet in clear blacks and whites.
//!
//! Its strength is a stock's RMS granularity: the standard deviation of density seen through a 48 µm aperture. How it
//! looks at a pixel's size follows from the field's spectrum ([`FINE_UM`], [`CLUMP_UM`]), so a smaller render of the
//! same photo shows less grain, as a smaller print does.

/// Standard deviation of a dye cloud's spread on the film, µm.
pub const FINE_UM: f32 = 6.0;
/// The same for clumps of clouds, and their weight against the single clouds.
pub const CLUMP_UM: f32 = 16.0;
pub const CLUMP_WEIGHT: f32 = 0.45;
/// Gaussian standard deviation standing in for the densitometer's 48 µm round aperture (same noise bandwidth), µm.
pub const APERTURE_UM: f32 = 12.0;
/// Share of the variation common to all three layers. Real layers vary independently; the eye reads that as colour
/// noise at a digital print's sharpness, so most of it is kept neutral. Our choice, not a measurement.
pub const SHARED: f32 = 0.93;

/// Red, green and blue layers' granularity against the green layer's. Blue-sensitive layers are the coarsest (Vision3
/// 500T's sheet: 0.65 : 1 : 2.6); held closer together here for the same reason as [`SHARED`].
const LAYERS: [f32; 3] = [0.9, 1.0, 1.1];

/// RMS granularity (×1000, green layer at density 1) of a stock. Fuji publishes it for Velvia 100. Kodak gives still
/// negatives a Print Grain Index instead (Gold 200: 44, Portra 400: 37, Ektar 100: 25), converted by our own estimate
/// `4 + (PGI − 25) / 4`.
fn rms(stock: &str) -> f32 {
    match stock {
        "kodak_gold_200" => 8.75,
        "kodak_portra_400" => 7.0,
        "kodak_ektar_100" => 4.0,
        "fujifilm_velvia_100" => 8.0,
        _ => 7.0,
    }
}

/// Standard deviation of each layer's density at density 1 through a 48 µm aperture; `amount` 1 = the stock's own.
pub(crate) fn strength(stock: &str, amount: f64) -> [f32; 3] {
    let a = if amount.is_finite() { amount.clamp(0.0, 4.0) as f32 } else { 0.0 };
    LAYERS.map(|l| l * a * rms(stock) / 1000.0)
}

/// How the variation grows with a layer's density: like the square root of the number of dye clouds.
#[inline]
pub(crate) fn at_density(d: f32) -> f32 {
    (d.max(0.0) + 0.02).sqrt()
}
