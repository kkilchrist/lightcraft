//! An object's SHA-256 as its bucket already holds it, so that nobody has to download the object to hash it.
//!
//! Three places can say it ([`Sha256Source`]): the provider's own checksum of the whole object
//! (`x-amz-checksum-sha256`, asked for with `x-amz-checksum-mode: ENABLED`), the `content-sha256` user metadata an
//! uploader set, and the object's name when an uploader names objects by their content. Only the first is the
//! service's word; the other two are whatever the object's writer put. [`content_sha256`] picks one.

use crate::ObjectMeta;

/// Request header: asks `HEAD` and `GET` for the object's checksums (value [`CHECKSUM_MODE_ENABLED`]).
pub const CHECKSUM_MODE: &str = "x-amz-checksum-mode";
pub const CHECKSUM_MODE_ENABLED: &str = "ENABLED";
/// Response header of `HEAD` and `GET`, and request header of `PUT`: the SHA-256 in base64.
pub const CHECKSUM_SHA256: &str = "x-amz-checksum-sha256";
/// Response header: `FULL_OBJECT` when the checksum is of the object's bytes, `COMPOSITE` when it is a checksum of
/// the checksums of a multipart upload's parts (then not the file's SHA-256).
pub const CHECKSUM_TYPE: &str = "x-amz-checksum-type";
/// The user metadata an uploader sets (`x-amz-meta-content-sha256`): the SHA-256 in hex.
pub const METADATA_SHA256: &str = "content-sha256";

/// Who says what an object's SHA-256 is, most trusted first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Sha256Source {
    /// The service computed it over the whole object.
    Provider,
    /// This computer hashed the whole object as it downloaded it.
    Download,
    /// The object's `content-sha256` metadata: its writer's word.
    Metadata,
    /// The object's name: its writer's word.
    Name,
}

impl Sha256Source {
    pub fn name(self) -> &'static str {
        match self {
            Sha256Source::Provider => "provider",
            Sha256Source::Download => "download",
            Sha256Source::Metadata => "metadata",
            Sha256Source::Name => "name",
        }
    }

    pub fn parse(s: &str) -> Option<Sha256Source> {
        [Sha256Source::Provider, Sha256Source::Download, Sha256Source::Metadata, Sha256Source::Name].into_iter().find(|v| v.name() == s)
    }
}

/// An object's SHA-256 (lower-case hex) and who says so.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContentSha256 {
    pub value: String,
    pub source: Sha256Source,
}

/// What [`content_sha256`] found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sha256Claim {
    pub sha256: Option<ContentSha256>,
    /// Why none is given although the bucket says some: for people, and never a header's value.
    pub warning: Option<String>,
}

/// Whether `s` is a SHA-256 in hex (64 digits, either case).
pub fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The SHA-256 of the object `meta` describes: the provider's when it gave one of the whole object, else its
/// `content-sha256` metadata (when that is 64 hex digits), else `name` (what the object's name says, when the caller's
/// naming scheme says one). When two of them are there and differ, none is used and `warning` says so.
pub fn content_sha256(meta: &ObjectMeta, name: Option<&str>) -> Sha256Claim {
    let metadata = meta.metadata.iter().find(|(n, _)| n.eq_ignore_ascii_case(METADATA_SHA256)).map(|(_, v)| v.trim()).filter(|v| is_sha256_hex(v));
    let said: Vec<ContentSha256> = [
        (meta.checksum_sha256.as_deref(), Sha256Source::Provider),
        (metadata, Sha256Source::Metadata),
        (name.filter(|n| is_sha256_hex(n)), Sha256Source::Name),
    ]
    .into_iter()
    .filter_map(|(v, source)| v.map(|v| ContentSha256 { value: v.to_ascii_lowercase(), source }))
    .collect();
    let Some(first) = said.first() else { return Sha256Claim::default() };
    match said.iter().find(|c| c.value != first.value) {
        Some(other) => Sha256Claim {
            sha256: None,
            warning: Some(format!("its SHA-256 by its {} and by its {} differ: neither is used", first.source.name(), other.source.name())),
        },
        None => Sha256Claim { sha256: Some(first.clone()), warning: None },
    }
}

/// The SHA-256 of `bytes` as `x-amz-checksum-sha256` carries it (base64).
pub fn sha256_base64(bytes: &[u8]) -> String {
    use sha2::Digest;
    base64_encode(&sha2::Sha256::digest(bytes))
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Standard base64 with padding.
pub(crate) fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = chunk.iter().enumerate().fold(0u32, |n, (i, b)| n | (u32::from(*b) << (16 - 8 * i)));
        for i in 0..4 {
            if i <= chunk.len() {
                let at = ((n >> (18 - 6 * i)) & 63) as usize;
                out.push(ALPHABET.get(at).copied().map_or('=', char::from));
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// The bytes of standard base64 with padding; `None` for anything else.
pub(crate) fn base64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.as_bytes();
    if s.is_empty() || !s.len().is_multiple_of(4) {
        return None;
    }
    let pad = s.iter().rev().take_while(|b| **b == b'=').count();
    if pad > 2 {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 4 * 3);
    let (mut n, mut bits) = (0u32, 0u32);
    for b in s.get(..s.len() - pad)? {
        let v = ALPHABET.iter().position(|a| a == b)? as u32;
        n = (n << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((n >> bits) as u8);
            n &= (1 << bits) - 1;
        }
    }
    Some(out)
}

/// The bytes `hex` spells (two digits each); `None` when it isn't hex.
pub(crate) fn unhex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len() / 2).map(|i| hex.get(2 * i..2 * i + 2).and_then(|d| u8::from_str_radix(d, 16).ok())).collect()
}

/// The hex SHA-256 a `x-amz-checksum-sha256` header gives of the whole object: `None` when `kind`
/// (`x-amz-checksum-type`) says it is anything but `FULL_OBJECT`, or when the value isn't the base64 of 32 bytes (a
/// multipart upload's composite checksum ends `-<parts>`, which isn't base64).
pub(crate) fn provider_sha256(value: &str, kind: Option<&str>) -> Option<String> {
    if kind.is_some_and(|k| !k.trim().eq_ignore_ascii_case("FULL_OBJECT")) {
        return None;
    }
    let bytes = base64_decode(value.trim())?;
    (bytes.len() == 32).then(|| crate::sigv4::hex(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(provider: Option<&str>, metadata: Option<&str>) -> ObjectMeta {
        ObjectMeta {
            size: 1,
            etag: "e".into(),
            last_modified: None,
            content_type: None,
            metadata: metadata.map(|m| (METADATA_SHA256.to_string(), m.to_string())).into_iter().collect(),
            checksum_sha256: provider.map(str::to_string),
            body_sha256: None,
        }
    }

    /// The provider's word goes before the metadata's, and that before the name's; two that differ leave none, with
    /// a warning; metadata that isn't a SHA-256 says nothing.
    #[test]
    fn the_most_trusted_source_is_taken_and_a_disagreement_leaves_none() {
        let (a, b) = ("a".repeat(64), "b".repeat(64));
        let of = |p: Option<&str>, m: Option<&str>, n: Option<&str>| content_sha256(&meta(p, m), n);
        let source = |c: &Sha256Claim| c.sha256.as_ref().map(|s| s.source);
        assert_eq!(source(&of(Some(&a), Some(&a), Some(&a))), Some(Sha256Source::Provider));
        assert_eq!(source(&of(None, Some(&a.to_uppercase()), Some(&a))), Some(Sha256Source::Metadata));
        assert_eq!(source(&of(None, None, Some(&a))), Some(Sha256Source::Name));
        assert_eq!(of(None, None, None), Sha256Claim::default());
        assert_eq!(source(&of(None, Some("ff"), Some(&a))), Some(Sha256Source::Name), "metadata of another shape is no claim");
        for differing in [of(Some(&a), Some(&b), None), of(Some(&a), None, Some(&b)), of(None, Some(&a), Some(&b)), of(Some(&a), Some(&a), Some(&b))]
        {
            assert_eq!(differing.sha256, None);
            let warning = differing.warning.unwrap();
            assert!(!warning.contains(&a) && !warning.contains(&b), "{warning}");
        }
    }

    /// A checksum header is the object's SHA-256 only when it is of the whole object.
    #[test]
    fn a_composite_checksum_is_not_the_objects_sha256() {
        let digest: Vec<u8> = (0u8..32).collect();
        let b64 = base64_encode(&digest);
        assert_eq!(base64_decode(&b64).as_deref(), Some(digest.as_slice()));
        let hex = crate::sigv4::hex(&digest);
        assert_eq!(provider_sha256(&b64, Some("FULL_OBJECT")).as_deref(), Some(hex.as_str()));
        assert_eq!(provider_sha256(&b64, None).as_deref(), Some(hex.as_str()), "a service that names no type");
        assert_eq!(provider_sha256(&b64, Some("COMPOSITE")), None);
        assert_eq!(provider_sha256(&format!("{b64}-3"), None), None, "a multipart upload's checksum of checksums");
        assert_eq!(provider_sha256(&format!("{b64}-3"), Some("FULL_OBJECT")), None);
        assert_eq!(provider_sha256(&base64_encode(&digest[..20]), Some("FULL_OBJECT")), None, "not 32 bytes");
        assert_eq!(unhex(&hex).as_deref(), Some(digest.as_slice()));
        for n in 0..5 {
            assert_eq!(base64_decode(&base64_encode(&digest[..n])).as_deref(), if n == 0 { None } else { Some(&digest[..n]) });
        }
    }
}
