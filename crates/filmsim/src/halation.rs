//! Halation: light that passes through the emulsion, reflects off the back of the film base and exposes the layers
//! again around its source. It is light, so it adds to the layer exposures *before* the characteristic curves: it
//! shows against dark surroundings and disappears where the film is already well exposed.
//!
//! Each layer gets its own light back. The red-sensitive layer lies nearest the base and gets the most, the
//! blue-sensitive one, behind the yellow filter layer, almost none: hence the red-orange glow. The characteristic
//! curves were measured on evenly lit patches, which include the light their own surroundings scatter back, so an
//! evenly lit area keeps its exposure ([`Halation::expose`]) and only the neighbourhood of a contrast changes.
//!
//! The strengths and radii are our own estimates, tuned by eye: data sheets don't publish them. Which stocks have a
//! strong anti-halation layer comes from the stock data.

/// How well a stock's anti-halation layer absorbs the light that reaches the base.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AntiHalation {
    /// Professional films: a faint glow round the brightest lights only.
    #[default]
    Strong,
    /// Consumer films: a visible glow.
    Weak,
    /// No absorbing layer at all.
    None,
}

/// Red, green and blue layers' returned light as a fraction of their direct light, for a weak anti-halation layer.
const WEAK: [f32; 3] = [0.12, 0.028, 0.003];
/// Stops over mid grey where the highlight boost starts, and where it is complete.
pub const BOOST_FROM: f32 = 2.0;
pub const BOOST_FULL: f32 = 4.0;
/// Share of bright neighbourhood where the boost starts to fade, and where it is gone.
pub const CROWD_FROM: f32 = 0.12;
pub const CROWD_FULL: f32 = 0.5;
/// Standard deviation of that neighbourhood on the film, µm.
pub const AROUND_UM: f32 = 900.0;

/// The spread of the returned light, as Gaussians: (standard deviation on the film in µm, weight). Fitted to 70 % of a
/// smooth glow and 30 % of the ring that total internal reflection in a 120 µm base makes (from 2·120·tan 41.8° ≈
/// 215 µm out), chosen by eye: a full ring draws circles around small lights. The fit misplaces 3 % of the light.
pub const SPREAD: [(f32, f32); 3] = [(64.0, 0.14), (198.0, 0.615), (450.0, 0.245)];
/// Long edge of the simulated frame (35 mm film), µm.
pub const FRAME_LONG_UM: f32 = 36_000.0;

fn smooth(a: f32, b: f32, x: f32) -> f32 {
    let t = ((x - a) / (b - a)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// A stock's halation at the edit's strength.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Halation {
    strength: [f32; 3],
    boost: f32,
}

impl Halation {
    /// `amount`: 1 = the stock's own. `boost`: stops added to the brightest light before it spreads. `None` when off.
    pub(crate) fn new(film: AntiHalation, amount: f64, boost: f64) -> Option<Halation> {
        let finite = |v: f64, max: f64| if v.is_finite() { v.clamp(0.0, max) as f32 } else { 0.0 };
        let k = finite(amount, 4.0)
            * match film {
                AntiHalation::Strong => 0.2,
                AntiHalation::Weak => 1.0,
                AntiHalation::None => 2.5,
            };
        (k > 0.0).then(|| Halation { strength: WEAK.map(|v| v * k), boost: finite(boost, 6.0) })
    }

    /// Each layer's share of returned light, and the boost in stops (for the GPU's copy).
    pub fn parts(&self) -> ([f32; 3], f32) {
        (self.strength, self.boost)
    }

    /// How likely `e` is a clipped light, 0..1: what the boost works from.
    pub fn bright(&self, e: [f32; 3]) -> f32 {
        let mx = e[0].max(e[1]).max(e[2]);
        if self.boost == 0.0 || mx <= BOOST_FROM.exp2() { 0.0 } else { smooth(BOOST_FROM, BOOST_FULL, mx.log2()) }
    }

    /// The light a pixel sends into the film base. A sensor clips light sources that film would still see as many
    /// stops brighter; the boost estimates that lost light, for the glow only. `around` is the mean of
    /// [`Halation::bright`] over the neighbourhood ([`AROUND_UM`]): a small clipped spot is a lamp or a flame, a large
    /// one a window or the sky, which is hardly brighter than the sensor recorded.
    pub fn source(&self, e: [f32; 3], around: f32) -> [f32; 3] {
        let t = self.bright(e);
        if t == 0.0 {
            return e;
        }
        let g = (self.boost * t * (1.0 - smooth(CROWD_FROM, CROWD_FULL, around))).exp2();
        e.map(|v| v * g)
    }

    /// Layer exposures `e` with the returned light `spread` ([`Halation::source`] blurred by [`SPREAD`]).
    pub fn expose(&self, e: [f32; 3], spread: [f32; 3]) -> [f32; 3] {
        std::array::from_fn(|l| (e[l] + self.strength[l] * spread[l].max(0.0)) / (1.0 + self.strength[l]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_even_area_keeps_its_exposure_whatever_its_colour() {
        let h = Halation::new(AntiHalation::Weak, 1.0, 4.0).unwrap();
        for e in [[1.0, 1.0, 1.0], [2.0, 0.3, 0.01], [0.0, 0.0, 0.0]] {
            let out = h.expose(e, h.source(e, 0.0));
            for l in 0..3 {
                assert!((out[l] - e[l]).abs() < 1e-5, "{e:?} -> {out:?}");
            }
        }
    }

    #[test]
    fn white_light_glows_red_and_the_base_layer_decides_how_much() {
        let dark = [0.01; 3];
        let glow = |a| Halation::new(a, 1.0, 0.0).unwrap().expose(dark, [10.0; 3]);
        let (strong, weak, none) = (glow(AntiHalation::Strong), glow(AntiHalation::Weak), glow(AntiHalation::None));
        assert!(weak[0] > 3.0 * weak[1] && weak[1] > 3.0 * weak[2], "{weak:?}");
        assert!(none[0] > weak[0] && weak[0] > 3.0 * strong[0], "{strong:?} {weak:?} {none:?}");
    }

    #[test]
    fn the_boost_only_lifts_bright_light_and_never_reorders_it() {
        let h = Halation::new(AntiHalation::Weak, 1.0, 4.0).unwrap();
        assert_eq!(h.source([3.9, 1.0, 0.5], 0.0), [3.9, 1.0, 0.5]);
        let mut last = 0.0;
        for i in 0..400 {
            let v = h.source([i as f32 * 0.1; 3], 0.0)[0];
            assert!(v >= last);
            last = v;
        }
        assert!((h.source([16.0; 3], 0.0)[0] - 256.0).abs() < 0.1);
        // a window, not a lamp
        assert_eq!(h.source([16.0; 3], 0.6), [16.0; 3]);
    }

    #[test]
    fn off_and_hostile_amounts_are_none() {
        for a in [0.0, -1.0, f64::NAN, f64::NEG_INFINITY] {
            assert!(Halation::new(AntiHalation::Weak, a, 4.0).is_none());
        }
        assert!(Halation::new(AntiHalation::Weak, 1.0, f64::NAN).unwrap().source([50.0; 3], 0.0) == [50.0; 3]);
    }

    #[test]
    fn the_spread_keeps_the_light() {
        assert!((SPREAD.iter().map(|s| s.1).sum::<f32>() - 1.0).abs() < 1e-6);
    }
}
