//! HEIF / HEIC (the iPhone and Mac photo format), read-only.
//!
//! Decoding lives in the optional `craft-heif` crate (heic-rs, a pure-Rust HEVC
//! still-picture decoder, plus a libheif-matching colour conversion), enabled by this crate's
//! `heif` feature — off by default because HEVC is patent-encumbered and whether a build carries
//! an HEVC decoder is the distributor's call (the same policy as the sibling PhotoCraft). Without
//! the feature, HEIF files are still detected and opening one is an [`Error::Unsupported`] error
//! saying so, never a panic.
//!
//! HEIF records orientation in the container (`irot`/`imir`, plus a `clap` crop), not in EXIF,
//! so the decoder applies them and `orientation` is reported as 1: the EXIF Orientation tag only
//! mirrors what the container says, and applying it as well would turn the photo twice.
//! The samples come back as 16-bit RGB in the container's own primaries, with its ICC profile
//! (iPhones: Display P3) or, without one, its `nclx` / VUI colour description; like every decoder
//! here, the colour interpretation happens in [`crate::convert::finish`].

#[cfg(feature = "heif")]
use crate::convert::{Buf, Meta, Model, Raw, finish};
use crate::{DecodeOptions, Decoded, Error, Format, Result};

const F: Format = Format::Heif;

/// The reason given when this build has no HEIF decoder.
#[cfg(not(feature = "heif"))]
pub(crate) const NOT_IN_BUILD: &str = "HEIC/HEIF support isn't included in this build of LightCraft";

#[cfg(not(feature = "heif"))]
pub(crate) fn decode(_bytes: &[u8], _opts: &DecodeOptions) -> Result<Decoded> {
    Err(Error::Unsupported(F, NOT_IN_BUILD))
}

#[cfg(not(feature = "heif"))]
pub(crate) fn header(_bytes: &[u8]) -> Result<(u32, u32, u16)> {
    Err(Error::Unsupported(F, NOT_IN_BUILD))
}

#[cfg(feature = "heif")]
fn err(e: craft_heif::Error) -> Error {
    match e {
        craft_heif::Error::Unsupported(why) => Error::Unsupported(F, why),
        craft_heif::Error::Limit(m) | craft_heif::Error::Malformed(m) => Error::Malformed(F, m),
    }
}

/// The displayed size (container transforms applied, so orientation 1), from the container
/// alone: no picture is decoded.
#[cfg(feature = "heif")]
pub(crate) fn header(bytes: &[u8]) -> Result<(u32, u32, u16)> {
    let info = craft_heif::probe(bytes).map_err(err)?;
    Ok((info.width, info.height, 1))
}

#[cfg(feature = "heif")]
pub(crate) fn decode(bytes: &[u8], opts: &DecodeOptions) -> Result<Decoded> {
    // The container alone: the declared size is checked before any pixel is decoded.
    let info = craft_heif::probe(bytes).map_err(err)?;
    if too_large(&info, opts) {
        return Err(Error::TooLarge(info.width as u64, info.height as u64));
    }
    let options = heif_options(opts);
    // A small decode (a thumbnail or a cataloguing probe) uses the file's own thumbnail image when
    // it is at least as large as asked: iPhones store one of 320 × 240, and decoding it is a
    // hundredth of the work of the 12 MP photo.
    let thumb = thumbnail_edge(&info, opts)
        .and_then(|edge| craft_heif::decode_thumbnail(bytes, edge, &options).ok().flatten().filter(|t| same_picture(t, &info)));
    let decoded = match thumb {
        Some(t) => t,
        None => craft_heif::decode(bytes, &options).map_err(err)?,
    };
    finish_heif(decoded, &info, opts)
}

#[cfg(feature = "heif")]
fn too_large(info: &craft_heif::Info, opts: &DecodeOptions) -> bool {
    (info.width as u64).saturating_mul(info.height as u64) > opts.max_pixels
}

#[cfg(feature = "heif")]
fn heif_options(opts: &DecodeOptions) -> craft_heif::Options {
    craft_heif::Options { max_pixels: opts.max_pixels, apply_transforms: true, ..Default::default() }
}

/// The long edge of the file's own thumbnail a decode with `opts` looks for: `Some` for a small
/// decode, one asking for less than the photo's long edge.
#[cfg(feature = "heif")]
fn thumbnail_edge(info: &craft_heif::Info, opts: &DecodeOptions) -> Option<u32> {
    match opts.max_size {
        Some((mw, mh)) if mw > 0 && mh > 0 && mw.max(mh) < info.width.max(info.height) => Some(mw.max(mh)),
        _ => None,
    }
}

/// Only a thumbnail of the same picture stands in for it: same orientation and aspect within 1 %.
#[cfg(feature = "heif")]
fn same_picture(t: &craft_heif::Decoded, info: &craft_heif::Info) -> bool {
    let aspect = |w: u32, h: u32| w as f64 / h.max(1) as f64;
    (aspect(t.width, t.height) / aspect(info.width, info.height) - 1.0).abs() < 0.01
}

#[cfg(feature = "heif")]
fn finish_heif(mut decoded: craft_heif::Decoded, info: &craft_heif::Info, opts: &DecodeOptions) -> Result<Decoded> {
    let raw = Raw {
        width: decoded.width as usize,
        height: decoded.height as usize,
        model: Model::Rgb,
        alpha: decoded.has_alpha,
        premultiplied: false,
        buf: Buf::U16(std::mem::take(&mut decoded.data)),
        bit_depth: decoded.bit_depth,
    };
    let c = decoded.colour;
    let meta = Meta {
        icc: decoded.icc,
        exif: decoded.exif,
        xmp: decoded.xmp,
        orientation: Some(1),
        // Used when there is no (usable) ICC profile.
        hint: crate::space::SourceSpace::from_cicp(c.primaries, c.transfer),
        ..Default::default()
    };
    finish(F, raw, meta, (info.width, info.height), opts)
}

/// What a read of part of a HEIF file came to ([`crate::read_heif_header`],
/// [`crate::decode_heif_thumbnail`]), and what it cost.
#[derive(Debug)]
pub struct Ranged<T> {
    /// The result, or why the file has to be read whole instead (this is no error: the whole-file
    /// path then gives the answer, or the error, it always gave).
    pub result: std::result::Result<T, &'static str>,
    /// Bytes read from the file.
    pub bytes_read: u64,
    /// Calls of the reader.
    pub reads: u32,
}

impl<T> Ranged<T> {
    pub(crate) fn whole(why: &'static str) -> Self {
        Ranged { result: Err(why), bytes_read: 0, reads: 0 }
    }
}

/// Fills its buffer with the file's bytes at the offset given.
pub type ReadAt<'a> = &'a mut dyn FnMut(u64, &mut [u8]) -> std::io::Result<()>;

#[cfg(not(feature = "heif"))]
pub(crate) fn read_header_ranges(_len: u64, _read_at: ReadAt<'_>) -> std::io::Result<Ranged<()>> {
    Ok(Ranged::whole(NOT_IN_BUILD))
}

#[cfg(not(feature = "heif"))]
pub(crate) fn decode_thumbnail_ranges(_len: u64, _opts: &DecodeOptions, _read_at: ReadAt<'_>) -> std::io::Result<Ranged<Decoded>> {
    Ok(Ranged::whole(NOT_IN_BUILD))
}

/// `craft_heif::read_probe`: `Ok(())` when the reads made through `read_at` are all that
/// [`header`] and the metadata reader look at.
#[cfg(feature = "heif")]
pub(crate) fn read_header_ranges(len: u64, read_at: ReadAt<'_>) -> std::io::Result<Ranged<()>> {
    let r = craft_heif::read_probe(len, read_at)?;
    let result = match r.probe {
        craft_heif::Probed::Read { .. } => Ok(()),
        craft_heif::Probed::WholeFile(why) => Err(why),
    };
    Ok(Ranged { result, bytes_read: r.bytes_read, reads: r.reads })
}

/// [`decode`] of a file of `len` bytes, when it is a small decode the file's own thumbnail
/// answers: read through `read_at` with `craft_heif::read_thumbnail`, so only the container, the
/// thumbnail and the metadata are read. Anything else (the photo itself is to be decoded, or the
/// thumbnail fails or is not the same picture) is left to the whole file.
#[cfg(feature = "heif")]
pub(crate) fn decode_thumbnail_ranges(len: u64, opts: &DecodeOptions, read_at: ReadAt<'_>) -> std::io::Result<Ranged<Decoded>> {
    const PHOTO: &str = "the decode needs the photo itself, not its thumbnail";
    let Some((mw, mh)) = opts.max_size.filter(|&(w, h)| w > 0 && h > 0) else { return Ok(Ranged::whole(PHOTO)) };
    let r = craft_heif::read_thumbnail(len, mw.max(mh), &heif_options(opts), read_at)?;
    let result = match r.thumbnail {
        craft_heif::Ranged::WholeFile(why) => Err(why),
        craft_heif::Ranged::Read { info: Ok(info), thumbnail: Ok(Some(t)) }
            if !too_large(&info, opts) && thumbnail_edge(&info, opts).is_some() && same_picture(&t, &info) =>
        {
            finish_heif(t, &info, opts).map_err(|_| PHOTO)
        }
        craft_heif::Ranged::Read { .. } => Err(PHOTO),
    };
    Ok(Ranged { result, bytes_read: r.bytes_read, reads: r.reads })
}

#[cfg(test)]
mod tests {
    use crate::{Format, sniff};

    /// The container header both builds recognise, whatever the feature says.
    const HEIC_HEADER: &[u8] = b"\0\0\0\x18ftypheic\0\0\0\0mif1heic";

    #[test]
    fn heif_is_always_recognised() {
        assert_eq!(sniff(HEIC_HEADER), Some(Format::Heif));
    }

    #[test]
    fn can_decode_follows_the_feature() {
        assert_eq!(Format::Heif.can_decode(), cfg!(feature = "heif"));
    }

    #[cfg(not(feature = "heif"))]
    #[test]
    fn without_the_feature_heif_is_a_clear_unsupported_error() {
        let r = crate::decode(HEIC_HEADER, crate::DecodeOptions::default());
        assert!(matches!(&r, Err(crate::Error::Unsupported(Format::Heif, why)) if why.contains("isn't included in this build")), "{r:?}");
        let h = crate::read_header(HEIC_HEADER);
        assert!(matches!(&h, Err(crate::Error::Unsupported(Format::Heif, why)) if why.contains("isn't included in this build")), "{h:?}");
    }

    /// Found by PhotoCraft's `decode_heif` fuzz target: a malformed box makes heic-rs 0.1.1 slice
    /// out of range (`boxes.rs:130`). It must be an error, not a crash.
    #[cfg(feature = "heif")]
    const HEIC_RS_BOX_PANIC: [u8; 72] = [
        0x00, 0x00, 0x00, 0x24, 0x66, 0x74, 0x79, 0x70, 0x68, 0x65, 0x69, 0x63, 0x00, 0x00, 0x00, 0x00, 0x6d, 0x69, 0x66, 0x31, 0x4d, 0x69, 0x50,
        0x72, 0x6d, 0x69, 0x61, 0x66, 0x4d, 0x69, 0x48, 0x42, 0x72, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x6d, 0x65, 0x74, 0x61, 0x00, 0x00,
        0x00, 0x00, 0x00, 0x00, 0x00, 0x10, 0x75, 0x75, 0x69, 0x64, 0x00, 0x00, 0x00, 0x00, 0x03, 0x08, 0x08, 0x08, 0x00, 0x03, 0x01, 0x03, 0x70,
        0x00, 0xa8, 0x00,
    ];

    #[cfg(feature = "heif")]
    #[test]
    fn a_heic_rs_panic_is_a_malformed_error() {
        let r = crate::decode(&HEIC_RS_BOX_PANIC, crate::DecodeOptions::default());
        assert!(matches!(&r, Err(crate::Error::Malformed(Format::Heif, _))), "{r:?}");
        assert!(crate::read_header(&HEIC_RS_BOX_PANIC).is_err());
    }

    #[cfg(feature = "heif")]
    #[test]
    fn an_image_sequence_is_unsupported() {
        // An ftyp with no meta box: a video track, not a still.
        let r = crate::decode(b"\0\0\0\x18ftypmsf1\0\0\0\0msf1hevc", crate::DecodeOptions::default());
        assert!(matches!(&r, Err(crate::Error::Unsupported(Format::Heif, why)) if why.contains("sequence")), "{r:?}");
    }
}
