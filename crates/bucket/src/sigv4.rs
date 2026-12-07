//! AWS Signature Version 4, header form, as S3 uses it: the canonical request, the string to sign,
//! the signing key and the `Authorization` header.
//!
//! S3 differs from the generic algorithm in one way that matters here: the path is URI-encoded
//! once (each segment; `/` kept), not twice, and is not normalised (`a//b` and `./` stay as they
//! are, since they are part of the key).

use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::Secret;

/// SHA-256 of nothing, the payload hash of a request without a body.
pub const EMPTY_SHA256: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
/// The payload hash that leaves the body unsigned.
pub const UNSIGNED_PAYLOAD: &str = "UNSIGNED-PAYLOAD";
const ALGORITHM: &str = "AWS4-HMAC-SHA256";

/// URI-encode `s` as SigV4 asks: every byte except `A-Z a-z 0-9 - . _ ~` becomes `%XX` (upper-case
/// hex) of its UTF-8, so a space is `%20` and `+` is `%2B`; `/` is kept when `keep_slash` (a path).
pub fn uri_encode(s: &str, keep_slash: bool) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') || (keep_slash && b == b'/') {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The canonical query string (also what goes on the request line): each name and value encoded,
/// sorted by name then value, `name=value` joined with `&` (a bare name is `name=`).
pub fn canonical_query(query: &[(String, String)]) -> String {
    let mut q: Vec<(String, String)> = query.iter().map(|(k, v)| (uri_encode(k, false), uri_encode(v, false))).collect();
    q.sort();
    q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&")
}

/// Hex SHA-256 of `data`.
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

fn hmac(key: &[u8], data: &[u8]) -> Vec<u8> {
    // HMAC takes a key of any length, so `new_from_slice` cannot fail; an empty MAC would only
    // make the signature wrong, never panic
    match Hmac::<Sha256>::new_from_slice(key) {
        Ok(mut m) => {
            m.update(data);
            m.finalize().into_bytes().to_vec()
        }
        Err(_) => Vec::new(),
    }
}

/// What is signed.
#[derive(Clone, Debug)]
pub struct Request<'a> {
    pub method: &'a str,
    /// The path as sent, already encoded with [`uri_encode`] (`keep_slash`).
    pub path: &'a str,
    /// Query parameters, not encoded.
    pub query: &'a [(String, String)],
    /// The headers to sign (any case); `host` and `x-amz-date` must be among them.
    pub headers: &'a [(String, String)],
    /// Hex SHA-256 of the body, [`EMPTY_SHA256`] or [`UNSIGNED_PAYLOAD`].
    pub payload_hash: &'a str,
}

/// Who signs, where and when.
#[derive(Clone, Debug)]
pub struct Scope<'a> {
    pub region: &'a str,
    /// `s3` for object storage.
    pub service: &'a str,
    /// `YYYYMMDD'T'HHMMSS'Z'`, the same as the `x-amz-date` header.
    pub amz_date: &'a str,
}

impl Scope<'_> {
    fn date(&self) -> &str {
        self.amz_date.get(..8).unwrap_or(self.amz_date)
    }

    fn credential_scope(&self) -> String {
        format!("{}/{}/{}/aws4_request", self.date(), self.region, self.service)
    }
}

/// Signed header names, lower-case, sorted, `;`-joined; and the canonical header lines.
fn canonical_headers(headers: &[(String, String)]) -> (String, String) {
    let mut h: Vec<(String, String)> =
        headers.iter().map(|(k, v)| (k.trim().to_ascii_lowercase(), v.split_whitespace().collect::<Vec<_>>().join(" "))).collect();
    h.sort();
    let names = h.iter().map(|(k, _)| k.as_str()).collect::<Vec<_>>().join(";");
    let lines = h.iter().map(|(k, v)| format!("{k}:{v}\n")).collect::<String>();
    (names, lines)
}

/// The canonical request.
pub fn canonical_request(r: &Request) -> String {
    let (names, lines) = canonical_headers(r.headers);
    format!("{}\n{}\n{}\n{}\n{}\n{}", r.method, r.path, canonical_query(r.query), lines, names, r.payload_hash)
}

/// The string to sign.
pub fn string_to_sign(r: &Request, s: &Scope) -> String {
    format!("{ALGORITHM}\n{}\n{}\n{}", s.amz_date, s.credential_scope(), sha256_hex(canonical_request(r).as_bytes()))
}

fn signing_key(secret: &Secret, s: &Scope) -> Vec<u8> {
    let k = hmac(format!("AWS4{}", secret.expose()).as_bytes(), s.date().as_bytes());
    let k = hmac(&k, s.region.as_bytes());
    let k = hmac(&k, s.service.as_bytes());
    hmac(&k, b"aws4_request")
}

/// The hex signature.
pub fn signature(r: &Request, s: &Scope, secret: &Secret) -> String {
    hex(&hmac(&signing_key(secret, s), string_to_sign(r, s).as_bytes()))
}

/// The `Authorization` header's value.
pub fn authorization(r: &Request, s: &Scope, key_id: &str, secret: &Secret) -> String {
    let (names, _) = canonical_headers(r.headers);
    format!("{ALGORITHM} Credential={key_id}/{}, SignedHeaders={names}, Signature={}", s.credential_scope(), signature(r, s, secret))
}

/// `x-amz-date` for a time.
pub fn amz_date(t: std::time::SystemTime) -> String {
    chrono::DateTime::<chrono::Utc>::from(t).format("%Y%m%dT%H%M%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    // The worked examples in AWS's "Signature Calculations for the Authorization Header" (S3 API
    // reference), with its published example key; reproduced from the documented inputs.
    const KEY_ID: &str = "AKIAIOSFODNN7EXAMPLE";
    const SECRET: &str = "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY";
    const DATE: &str = "20130524T000000Z";

    fn h(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    fn scope() -> Scope<'static> {
        Scope { region: "us-east-1", service: "s3", amz_date: DATE }
    }

    #[test]
    fn aws_example_get_object_with_range() {
        let headers =
            h(&[("Host", "examplebucket.s3.amazonaws.com"), ("Range", "bytes=0-9"), ("x-amz-content-sha256", EMPTY_SHA256), ("x-amz-date", DATE)]);
        let r = Request { method: "GET", path: "/test.txt", query: &[], headers: &headers, payload_hash: EMPTY_SHA256 };
        assert_eq!(sha256_hex(canonical_request(&r).as_bytes()), "7344ae5b7ee6c3e7e6b0fe0640412a37625d1fbfff95c48bbb2dc43964946972");
        let auth = authorization(&r, &scope(), KEY_ID, &Secret::new(SECRET));
        assert_eq!(
            auth,
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20130524/us-east-1/s3/aws4_request, \
             SignedHeaders=host;range;x-amz-content-sha256;x-amz-date, \
             Signature=f0e8bdb87c964420e857bd35b5d6ed310bd44f0170aba48dd91039c6036bdb41"
        );
    }

    #[test]
    fn aws_example_put_object_with_an_encoded_key() {
        let body = sha256_hex(b"Welcome to Amazon S3.");
        let headers = h(&[
            ("Date", "Fri, 24 May 2013 00:00:00 GMT"),
            ("Host", "examplebucket.s3.amazonaws.com"),
            ("x-amz-date", DATE),
            ("x-amz-storage-class", "REDUCED_REDUNDANCY"),
            ("x-amz-content-sha256", &body),
        ]);
        let path = format!("/{}", uri_encode("test$file.text", true));
        let r = Request { method: "PUT", path: &path, query: &[], headers: &headers, payload_hash: &body };
        assert_eq!(signature(&r, &scope(), &Secret::new(SECRET)), "98ad721746da40c64f1a55b78f14c238d841ea1380cd77a1b5971af0ece108bd");
    }

    #[test]
    fn aws_example_get_bucket_lifecycle_and_list_with_query() {
        let headers = h(&[("Host", "examplebucket.s3.amazonaws.com"), ("x-amz-date", DATE), ("x-amz-content-sha256", EMPTY_SHA256)]);
        let q = [("lifecycle".to_string(), String::new())];
        let r = Request { method: "GET", path: "/", query: &q, headers: &headers, payload_hash: EMPTY_SHA256 };
        assert_eq!(signature(&r, &scope(), &Secret::new(SECRET)), "fea454ca298b7da1c68078a5d1bdbfbbe0d65c699e0f91ac7a200a0136783543");
        // query parameters are sorted, whatever order they are given in
        let q = [("prefix".to_string(), "J".to_string()), ("max-keys".to_string(), "2".to_string())];
        let r = Request { query: &q, ..r };
        assert_eq!(signature(&r, &scope(), &Secret::new(SECRET)), "34b48302e7b5fa45bde8084f4b7868a86f0a534bc59db6670ed5711ef69dc6f7");
    }

    #[test]
    fn sigv4_test_suite_get_vanilla() {
        // the generic SigV4 test suite's `get-vanilla` (service `service`, its own example secret)
        let headers = h(&[("Host", "example.amazonaws.com"), ("X-Amz-Date", "20150830T123600Z")]);
        let r = Request { method: "GET", path: "/", query: &[], headers: &headers, payload_hash: EMPTY_SHA256 };
        let s = Scope { region: "us-east-1", service: "service", amz_date: "20150830T123600Z" };
        assert_eq!(
            signature(&r, &s, &Secret::new("wJalrXUtnFEMI/K7MDENG+bPxRfiCYEXAMPLEKEY")),
            "5fa00fa31553b73ebf1942676e86291e8372ff2a2260956d9b8aae1d763fbf31"
        );
    }

    #[test]
    fn keys_with_spaces_unicode_and_plus_are_encoded_once() {
        assert_eq!(uri_encode("photos/2024 trip/a+b é.jpg", true), "photos/2024%20trip/a%2Bb%20%C3%A9.jpg");
        assert_eq!(uri_encode("a/b~c_d-e.f", false), "a%2Fb~c_d-e.f");
        // an already-encoded-looking key is encoded again: `%` is part of the key
        assert_eq!(uri_encode("100%", true), "100%25");
        // query values encode `/`, `=` and `&` so they can't split the query
        assert_eq!(
            canonical_query(&[("prefix".into(), "a/b c".into()), ("continuation-token".into(), "x=&y".into())]),
            "continuation-token=x%3D%26y&prefix=a%2Fb%20c"
        );
    }

    #[test]
    fn header_values_are_trimmed_and_inner_spaces_collapsed() {
        let a = h(&[("Host", "h"), ("X-Amz-Meta-Note", "  two   words ")]);
        let b = h(&[("host", "h"), ("x-amz-meta-note", "two words")]);
        let req = |headers| canonical_request(&Request { method: "GET", path: "/", query: &[], headers, payload_hash: EMPTY_SHA256 });
        assert_eq!(req(&a), req(&b));
    }

    #[test]
    fn amz_date_is_utc_basic_format() {
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_369_353_600);
        assert_eq!(amz_date(t), DATE);
    }
}
