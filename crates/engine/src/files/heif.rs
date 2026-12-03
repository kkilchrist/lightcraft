//! Browsing a folder of HEIF files (Sony's and Canon's `.HIF`, an iPhone's `.HEIC`) without reading
//! each file whole: a camera HIF keeps everything that describes it (`ftyp`, `meta`, its Exif and
//! XMP items) in a few small ranges, and its picture data, about 10 MB, needs no read to list it.
//!
//! Only a browse (Local) reads this way, and it leaves the photo without a content hash, which
//! needs every byte. A browsed photo is known by its path; it is hashed when it joins the library
//! (`library.import` of it, Add to My Photos), where duplicates are looked for by content. Every
//! other probe (imports, copies, backups, reloads) reads the whole file and hashes it as before.

use super::ProbeInfo;
use super::probe::{probe_bytes, probe_bytes_hashed};

/// Whether `name` is named like a HEIF file. Only such files are tried in ranges; a HEIF under
/// another name is read whole, as everything else is.
pub(super) fn is_heif_name(name: &str) -> bool {
    let ext = std::path::Path::new(name).extension().map(|e| e.to_string_lossy().to_ascii_lowercase());
    matches!(ext.as_deref(), Some("heic" | "heif" | "hif"))
}

/// [`probe_bytes`] for browsing, of a file of `len` bytes read through `read_at(offset, buf)`. A
/// HEIF that [`lightcraft_codecs::read_heif_header`] can describe from ranges is described from
/// what they hold, exactly as [`probe_bytes`] describes the whole file, but with no content hash.
/// Anything else is read whole and hashed, as [`probe_bytes`] does.
pub(crate) fn browse_probe(name: &str, len: u64, read_at: lightcraft_codecs::ReadAt<'_>) -> Result<ProbeInfo, String> {
    if is_heif_name(name)
        && let Some(info) = described_from_header(name, len, read_at)
    {
        return info;
    }
    let mut bytes = vec![0u8; usize::try_from(len).map_err(|_| format!("{name}: file too large"))?];
    read_at(0, &mut bytes).map_err(|e| format!("{name}: {e}"))?;
    probe_bytes(name, &bytes)
}

/// The probe of a HEIF from the ranges its header read takes: a buffer of the file's length that
/// holds what those reads returned, zeros elsewhere, is what [`probe_bytes_hashed`] looks at (the
/// codec guarantees it gives the whole file's answer). `None` when the file has to be read whole,
/// a read failing included (the whole read then reports it).
fn described_from_header(name: &str, len: u64, read_at: lightcraft_codecs::ReadAt<'_>) -> Option<Result<ProbeInfo, String>> {
    let mut kept = vec![0u8; usize::try_from(len).ok()?];
    let read = {
        let mut keep = |offset: u64, buf: &mut [u8]| -> std::io::Result<()> {
            read_at(offset, buf)?;
            let at = usize::try_from(offset).map_err(std::io::Error::other)?;
            let to = at.checked_add(buf.len()).and_then(|end| kept.get_mut(at..end));
            to.ok_or_else(|| std::io::Error::from(std::io::ErrorKind::UnexpectedEof))?.copy_from_slice(buf);
            Ok(())
        };
        lightcraft_codecs::read_heif_header(len, &mut keep).ok()?
    };
    match read.result {
        Ok(()) => {
            log::debug!("browse {name}: HEIF header from {} of {len} bytes in {} reads", read.bytes_read, read.reads);
            Some(probe_bytes_hashed(name, &kept, None))
        }
        Err(why) => {
            log::debug!("browse {name}: read whole ({why})");
            None
        }
    }
}
