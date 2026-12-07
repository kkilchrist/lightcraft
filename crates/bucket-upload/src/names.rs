//! Object names, metadata and content types.

/// Where originals go, under the reference's prefix.
pub const ORIGINALS: &str = "originals/";
/// Where the manifests go, under the reference's prefix.
pub const MANIFESTS: &str = "manifests/";

/// The longest extension kept in an object name.
const MAX_EXT: usize = 16;
/// The longest metadata value sent for the original name (S3 allows 2 KB of user metadata in all).
const MAX_NAME: usize = 1024;
/// The longest capture date sent.
const MAX_DATE: usize = 64;

/// `name`'s extension in lower case, when it has one of ASCII letters and digits only (at most 16).
pub fn extension_of(name: &str) -> Option<String> {
    let file = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let (stem, ext) = file.rsplit_once('.')?;
    (!stem.is_empty() && !ext.is_empty() && ext.len() <= MAX_EXT && ext.bytes().all(|b| b.is_ascii_alphanumeric())).then(|| ext.to_ascii_lowercase())
}

/// The object name of a file whose SHA-256 is `sha256` (lower-case hex) and whose name is `file_name`:
/// `<prefix>originals/<first 2 hex>/<sha256>.<extension>` (no `.<extension>` when the name has none usable).
/// `prefix` is used as it is: empty, or ending in `/`.
pub fn object_key(prefix: &str, sha256: &str, file_name: &str) -> String {
    let shard = sha256.get(..2).unwrap_or("00");
    match extension_of(file_name) {
        Some(ext) => format!("{prefix}{ORIGINALS}{shard}/{sha256}.{ext}"),
        None => format!("{prefix}{ORIGINALS}{shard}/{sha256}"),
    }
}

/// The SHA-256 (lower-case hex) that `key` says its object holds, when it is named as [`object_key`] names one:
/// `…originals/<first 2 hex>/<64 hex>[.<extension>]`, the folder being the hash's first two digits. The name is its
/// writer's word, not proof.
pub fn sha256_of_key(key: &str) -> Option<String> {
    let (folders, file) = key.rsplit_once('/')?;
    let (rest, shard) = folders.rsplit_once('/')?;
    let sha256 = file.split_once('.').map_or(file, |(stem, _)| stem);
    let named = lightcraft_bucket::is_sha256_hex(sha256) && sha256.bytes().all(|b| !b.is_ascii_uppercase());
    // (the same name `object_key` gives that hash under that prefix, extension and all)
    let prefix = rest.strip_suffix(ORIGINALS.trim_end_matches('/'))?;
    (named && sha256.get(..2) == Some(shard) && (prefix.is_empty() || prefix.ends_with('/')) && object_key(prefix, sha256, file) == key)
        .then(|| sha256.to_string())
}

/// `s` with every byte outside printable ASCII, and `%` itself, written `%XX` (UTF-8 bytes): what S3 metadata can
/// carry. Decoding gives `s` back.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if (0x20..0x7f).contains(&b) && b != b'%' {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `encoded` cut to at most `max` bytes without splitting a `%XX`.
fn cut(encoded: String, max: usize) -> String {
    if encoded.len() <= max {
        return encoded;
    }
    let mut end = max;
    // a `%` in the last two places would start a cut escape
    if let Some(at) = encoded.get(..end).and_then(|s| s.get(s.len().saturating_sub(2)..)).and_then(|t| t.find('%')) {
        end = end - 2 + at;
    }
    encoded.get(..end).unwrap_or_default().to_string()
}

/// The object's user metadata (`x-amz-meta-*`): `original-name` (percent-encoded, at most 1 KB), `capture-date`
/// when known, `content-sha256`. Printable ASCII only, as S3 requires.
pub fn object_metadata(name: &str, captured: Option<&str>, sha256: &str) -> Vec<(String, String)> {
    let mut m = vec![("original-name".to_string(), cut(percent_encode(name.trim()), MAX_NAME))];
    if let Some(c) = captured.map(str::trim).filter(|c| !c.is_empty()) {
        m.push(("capture-date".into(), cut(percent_encode(c), MAX_DATE)));
    }
    m.push(("content-sha256".into(), sha256.to_string()));
    m
}

/// The content type an original is uploaded with, from its extension (lower case).
pub fn content_type(ext: &str) -> &'static str {
    match ext {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "tif" | "tiff" => "image/tiff",
        "heic" | "heif" | "hif" => "image/heif",
        "avif" => "image/avif",
        "webp" => "image/webp",
        "dng" => "image/x-adobe-dng",
        "arw" => "image/x-sony-arw",
        "cr2" => "image/x-canon-cr2",
        "cr3" => "image/x-canon-cr3",
        "nef" => "image/x-nikon-nef",
        "raf" => "image/x-fuji-raf",
        "orf" => "image/x-olympus-orf",
        "rw2" => "image/x-panasonic-rw2",
        "mp4" => "video/mp4",
        "mov" => "video/quicktime",
        _ => "application/octet-stream",
    }
}

/// Whether an ETag is an MD5 (32 hex digits): what S3, R2 and B2 answer for a simple upload. A multipart upload's
/// (`…-N`) or an encrypted object's isn't.
pub fn is_md5_etag(etag: &str) -> bool {
    etag.len() == 32 && etag.bytes().all(|b| b.is_ascii_hexdigit())
}

#[cfg(test)]
mod tests {
    use super::*;

    const SHA: &str = "ab12000000000000000000000000000000000000000000000000000000000000";

    #[test]
    fn names_come_from_the_content_and_a_clean_extension() {
        assert_eq!(object_key("", SHA, "DSC0001.ARW"), format!("originals/ab/{SHA}.arw"));
        assert_eq!(object_key("photos/", SHA, "/a/b/IMG 1.HIF"), format!("photos/originals/ab/{SHA}.hif"));
        // nothing of the name but a plain extension reaches the key
        for odd in ["noext", ".hidden", "a.b/c", "x.j pg", "x.ä", "x.", "../../etc/passwd", "x.abcdefghijklmnopq"] {
            assert_eq!(object_key("", SHA, odd), format!("originals/ab/{SHA}"), "{odd}");
        }
    }

    /// A key says a SHA-256 only when it is exactly a name this crate gives.
    #[test]
    fn a_key_names_its_content_only_in_the_uploaders_layout() {
        for prefix in ["", "photos/", "a/b/"] {
            for name in ["x.ARW", "noext"] {
                assert_eq!(sha256_of_key(&object_key(prefix, SHA, name)).as_deref(), Some(SHA), "{prefix} {name}");
            }
        }
        let upper = SHA.to_uppercase();
        for other in [
            format!("originals/cd/{SHA}.arw"),
            format!("ab/{SHA}.arw"),
            format!("myoriginals/ab/{SHA}.arw"),
            format!("originals/ab/{}.arw", &SHA[..63]),
            format!("originals/ab/{upper}.arw"),
            format!("originals/ab/{SHA}.tar.gz"),
            format!("originals/ab/{SHA}/x.arw"),
            format!("manifests/{SHA}.json"),
            SHA.to_string(),
        ] {
            assert_eq!(sha256_of_key(&other), None, "{other}");
        }
    }

    #[test]
    fn metadata_is_printable_ascii_and_bounded() {
        let long = "é".repeat(2000);
        for name in ["Ünïcødé 写真.ARW", "100%.jpg", "tab\there.jpg", long.as_str()] {
            let m = object_metadata(name, Some("2026-12-07T10:00:00"), SHA);
            for (k, v) in &m {
                assert!(v.bytes().all(|b| (0x20..0x7f).contains(&b)), "{k}={v}");
                assert!(v.len() <= MAX_NAME, "{k}");
                // no cut escape at the end
                assert!(!v.ends_with('%') && v.get(v.len() - 2..).is_none_or(|t| !t.starts_with('%')), "{v}");
            }
        }
        let m = object_metadata("100% é.jpg", None, SHA);
        assert_eq!(m[0].1, "100%25 %C3%A9.jpg");
        assert_eq!(m.len(), 2, "no capture date when none is known");
    }

    #[test]
    fn only_32_hex_digits_are_an_md5_etag() {
        assert!(is_md5_etag("900150983cd24fb0d6963f7d28e17f72"));
        assert!(!is_md5_etag("900150983cd24fb0d6963f7d28e17f72-2"));
        assert!(!is_md5_etag("etag00000001"));
    }
}
