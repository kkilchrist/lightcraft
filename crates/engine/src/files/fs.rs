use super::load::{load_vec, load_vec_pair, load_vec_reduced};
use super::preview::{fit_box, fs_preview_loader, preview_orientation};
use super::probe::probe_bytes;
use super::{Arc, DenoiseSpec, FileLoader, FileProbe, Filter, HeaderProbe, PairLoader, RangeFile, RangeOpener, ReducedLoader, fit};
use crate::media::RawDecode;

/// The file's first [`lightcraft_raw::PREVIEW_PREFIX`] bytes (or the whole file when it is shorter),
/// which is what every format [`lightcraft_raw::bounded_preview`] covers keeps its pointer in.
pub(super) fn read_prefix(file: &mut dyn RangeFile, path: &str, total: u64) -> Result<Vec<u8>, String> {
    let len = lightcraft_raw::PREVIEW_PREFIX.min(usize::try_from(total).unwrap_or(usize::MAX));
    read_prefix_at(file, path, len as u64)
}

/// The file's first `len` bytes, read from the start.
pub(super) fn read_prefix_at(file: &mut dyn RangeFile, path: &str, len: u64) -> Result<Vec<u8>, String> {
    let len = usize::try_from(len).map_err(|_| format!("{path}: file too large"))?;
    let mut prefix = vec![0u8; len];
    file.read_at(0, &mut prefix).map_err(|e| format!("{path}: {e}"))?;
    Ok(prefix)
}

/// The whole of `file`, at most `max` bytes: what [`crate::read_file::read_open`] is to a local file, for a file
/// opened by a [`RangeOpener`].
pub fn read_whole(file: &mut dyn RangeFile, max: u64) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, ErrorKind};
    let len = file.len();
    if len > max {
        return Err(Error::new(ErrorKind::InvalidData, format!("{len} bytes is more than the {max} allowed")));
    }
    let mut bytes = vec![0u8; usize::try_from(len).map_err(|_| Error::new(ErrorKind::InvalidData, format!("{len} bytes is too large")))?];
    file.read_at(0, &mut bytes)?;
    Ok(bytes)
}

/// A regular file on the local file system, opened for ranged reads ([`fs_range_opener`]).
struct FsRangeFile {
    file: std::fs::File,
    meta: std::fs::Metadata,
}

impl RangeFile for FsRangeFile {
    fn len(&self) -> u64 {
        self.meta.len()
    }

    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        use std::io::{Read, Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(offset))?;
        self.file.read_exact(buf)
    }

    fn modified(&self) -> Option<String> {
        modified_iso(&self.meta)
    }
}

/// The local file system's [`RangeOpener`]: one open ([`crate::read_file::open_for_read`], which does not wait on a
/// FIFO) and its metadata; anything but a regular file is refused, as [`crate::read_file::read_open`] refuses it.
pub fn fs_range_opener() -> RangeOpener {
    Arc::new(|path: &str| {
        let file = crate::read_file::open_for_read(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() {
            return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
        }
        Ok(Box::new(FsRangeFile { file, meta }) as Box<dyn RangeFile>)
    })
}

/// The end of a Fuji RAF's preview block, from the two big-endian u32s every RAF header carries at
/// 84 (offset) and 88 (length) — the same fields `lightcraft_raw`'s RAF reader uses, read here
/// without the rest of the file so the prefix can be made big enough first.
pub(super) fn raf_preview_extent(prefix: &[u8]) -> Option<u64> {
    if !prefix.starts_with(b"FUJIFILMCCD-RAW") {
        return None;
    }
    let u32_at = |at: usize| prefix.get(at..at + 4).map(|s| u32::from_be_bytes([s[0], s[1], s[2], s[3]])).map(u64::from);
    let (offset, len) = (u32_at(84)?, u32_at(88)?);
    (offset > 0 && len > 0).then(|| offset.checked_add(len)).flatten()
}

/// The display-ready preview of a raw whose embedded JPEG was already located: the counterpart of
/// [`embedded_preview_srgb`] for [`preview_window`], which does not re-read the container.
/// `adobe_rgb`: the container declares the preview Adobe RGB ([`PreviewRead::adobe_rgb`]), applied
/// as [`decode_raw_preview`] applies it. `None` when the bytes are not a decodable image.
pub(super) fn quick_image_srgb(header: &[u8], window: &[u8], adobe_rgb: bool, max_edge: usize) -> Option<lightcraft_raster::Rgba8> {
    // a plain sRGB camera JPEG (nearly all of them) straight to 8-bit (PERF-CULL-3: 45 MP preview
    // of an EOS R5 C fitted to 2560 px, 194 → ~110 ms); anything else takes the general decode
    let edge = u32::try_from(max_edge).unwrap_or(u32::MAX);
    if !adobe_rgb && let Ok(Some((image, orientation))) = lightcraft_codecs::decode_jpeg_srgb8_fit(window, edge, edge) {
        return Some(image.oriented(preview_orientation(header, orientation)));
    }
    let decoded = if adobe_rgb && window.starts_with(&[0xff, 0xd8]) {
        lightcraft_codecs::decode_jpeg_with_fallback(window, fit_box(max_edge), lightcraft_codecs::NamedSpace::AdobeRgb)
    } else {
        lightcraft_codecs::decode(window, fit_box(max_edge))
    };
    let mut d = decoded.ok()?;
    if d.image.width.max(d.image.height) > max_edge {
        d.image = fit(&d.image, max_edge, max_edge, Filter::Box);
        d.alpha = None;
    }
    // The JPEG's own EXIF orientation, else the raw's (from its header), as the whole-file path does
    Some(d.to_srgb8().oriented(preview_orientation(header, d.orientation)))
}

/// The filesystem-backed [`PairLoader`]: the file is read and decoded once, and developed as usual and from the photo's
/// denoised picture. It holds two pictures at once, so it counts for more at the memory gate than a plain load.
pub fn fs_pair_loader() -> PairLoader {
    Arc::new(|path: &str, max_edge: usize, spec: &DenoiseSpec, with: RawDecode<'_>| {
        let len = std::fs::metadata(path).map(|m| m.len() as usize).unwrap_or(0);
        let weight = len * if max_edge <= crate::media::SourceLevel::Thumb.max_edge() { 4 } else { 10 };
        let gate = crate::memory::work_gate();
        let _permit = if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) };
        let bytes = crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
        let r = load_vec_pair(bytes, max_edge, spec, with);
        crate::memory::release();
        r
    })
}

/// Filesystem-backed hooks (native). On the web the host installs bytes-based hooks instead.
///
/// Their working memory is bounded by [`crate::memory::work_gate`]: background loads (grid
/// thumbnails, neighbour prefetch: [`crate::memory::in_background`]) and import probes wait while
/// too much is in flight, each counting its file's size times the expansion of decoding it;
/// interactive loads (the loupe, exports) never wait — they are counted, so background work
/// yields to them.
pub fn fs_hooks() -> (FileLoader, FileProbe) {
    let loader: FileLoader =
        Arc::new(|path: &str, max_edge: usize, with: RawDecode<'_>| fs_load(path, max_edge, |bytes| load_vec(bytes, max_edge, with)));
    let probe: FileProbe = Arc::new(|path: &str| {
        // one open, then everything from the open file: its size and modification time are not
        // round trips of their own (on a network share each of them is one)
        let file = crate::read_file::open_for_read(path).map_err(|e| format!("{path}: {e}"))?;
        let meta = file.metadata().ok();
        let len = meta.as_ref().map_or(0, |m| usize::try_from(m.len()).unwrap_or(usize::MAX));
        let _permit = crate::memory::work_gate().acquire(len);
        let bytes = crate::read_file::read_open(file, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
        let mut info = probe_bytes(path, &bytes)?;
        info.file_modified = meta.as_ref().and_then(modified_iso);
        Ok(info)
    });
    (loader, probe)
}

/// The filesystem header probe for browsing a folder (Local, [`crate::media::MediaCache::header_probe`]):
/// [`header_probe_over`] the local file system.
pub fn fs_header_probe() -> HeaderProbe {
    header_probe_over(fs_range_opener())
}

/// The header probe over files `opener` opens: [`super::heif::header_probe`] of the file, which describes a HEIF from
/// the few ranges that describe it and leaves it unhashed. `None` for anything else, and for a file the whole read
/// would refuse.
pub fn header_probe_over(opener: RangeOpener) -> HeaderProbe {
    Arc::new(move |path: &str| {
        if !super::heif::is_heif_name(path) {
            return None;
        }
        let mut file = opener(path).ok()?;
        let len = file.len();
        if len > crate::read_file::MAX_MEDIA_BYTES {
            return None;
        }
        // waits at the memory gate for the file's length, as `fs_hooks`' probe does: the ranged read and the probe each
        // hold a buffer of the file's length (untouched pages are never written, but they are counted the same)
        let _permit = crate::memory::work_gate().acquire(usize::try_from(len).unwrap_or(usize::MAX));
        let r = super::heif::header_probe(path, len, &mut |offset, buf| file.read_at(offset, buf))?;
        Some(r.map(|mut info| {
            info.file_modified = file.modified();
            info
        }))
    })
}

/// The filesystem [`ReducedLoader`]: [`reduced_loader_over`] the local file system.
pub fn fs_reduced_loader() -> ReducedLoader {
    reduced_loader_over(fs_range_opener())
}

/// The [`ReducedLoader`] over files `opener` opens: [`load_vec_reduced`] of the file, gated like [`fs_hooks`]' loader.
/// A HEIF is read in the ranges its own thumbnail takes ([`super::heif::reduced`]); anything else is read whole.
pub fn reduced_loader_over(opener: RangeOpener) -> ReducedLoader {
    Arc::new(move |path: &str, max_edge: usize, with: RawDecode<'_>| {
        let mut file = opener(path).map_err(|e| format!("{path}: {e}"))?;
        let len = file.len();
        let gate = crate::memory::work_gate();
        let weight = usize::try_from(len).unwrap_or(usize::MAX).saturating_mul(load_weight(max_edge));
        let _permit = if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) };
        let r = if super::heif::is_heif_name(path) && len <= crate::read_file::MAX_MEDIA_BYTES {
            // a HEIF: its own thumbnail, read from the ranges it takes
            super::heif::reduced(path, len, max_edge, with, &mut |offset, buf| file.read_at(offset, buf))
        } else {
            let bytes = read_whole(&mut *file, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
            load_vec_reduced(bytes, max_edge, with)
        };
        // the file, the samples and the intermediate images are gone: give their pages back
        crate::memory::release();
        r
    })
}

/// How many times its file's size a load to `max_edge` counts for at the memory gate.
fn load_weight(max_edge: usize) -> usize {
    if max_edge <= crate::media::SourceLevel::Thumb.max_edge() { 3 } else { 6 }
}

/// Read `path` and `load` it, waiting on [`crate::memory::work_gate`] as [`fs_hooks`] explains.
fn fs_load<T>(path: &str, max_edge: usize, load: impl FnOnce(Vec<u8>) -> Result<T, String>) -> Result<T, String> {
    let len = std::fs::metadata(path).map(|m| usize::try_from(m.len()).unwrap_or(usize::MAX)).unwrap_or(0);
    let weight = len.saturating_mul(load_weight(max_edge));
    let gate = crate::memory::work_gate();
    let _permit = if crate::memory::is_background() { gate.acquire(weight) } else { gate.acquire_urgent(weight) };
    let bytes = crate::read_file::read_regular(path, crate::read_file::MAX_MEDIA_BYTES).map_err(|e| format!("{path}: {e}"))?;
    let r = load(bytes);
    // the file, the samples and the intermediate images are gone: give their pages back
    crate::memory::release();
    r
}

/// The modification time in `meta` as ISO 8601 (see [`ProbeInfo::file_modified`]); `None` when the
/// filesystem doesn't say or the time is before 1970. In the host's time zone, like every date the
/// catalog stores: this is the capture date of a file that carries none of its own.
fn modified_iso(meta: &std::fs::Metadata) -> Option<String> {
    let t = meta.modified().ok()?;
    let secs = i64::try_from(t.duration_since(std::time::UNIX_EPOCH).ok()?.as_secs()).ok()?;
    Some(crate::import::local_civil(secs))
}

impl crate::Session {
    /// Install the filesystem file hooks (desktop, CLI, MCP headless), and on macOS the Apple Photos
    /// runner ([`crate::apple_photos::osascript`]; installed, not run).
    pub fn with_fs(mut self) -> Self {
        let (l, p) = fs_hooks();
        self.media.file_loader = Some(l);
        self.media.reduced_loader = Some(fs_reduced_loader());
        self.media.file_probe = Some(p);
        self.media.header_probe = Some(fs_header_probe());
        self.media.preview_loader = Some(fs_preview_loader());
        self.media.range_opener = Some(fs_range_opener());
        self.media.denoise.loader = Some(fs_pair_loader());
        #[cfg(target_os = "macos")]
        {
            self.apple_photos = Some(crate::apple_photos::osascript());
        }
        self
    }
}
