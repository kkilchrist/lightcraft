//! Where a bucket is and how to sign for it: [`Provider`], [`Capabilities`], [`Profile`],
//! [`Credentials`] (with a [`Secret`] that never prints) and the credentials file.

use std::path::{Path, PathBuf};

use crate::Error;

/// The service behind a bucket.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Provider {
    /// Amazon S3.
    S3,
    /// Cloudflare R2.
    R2,
    /// Backblaze B2, through its S3-compatible API.
    B2,
    /// Any other S3-compatible server (MinIO, a test server…).
    Other,
}

/// What a provider can do, as data (for choosing a strategy and for reports).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capabilities {
    /// `PUT` with `If-None-Match: *` refuses to overwrite an existing object (HTTP 412).
    pub conditional_put: bool,
    /// A key can be limited to writing (no read, no list), so an uploading machine cannot read the library.
    pub write_only_key: bool,
    /// The scheme used to show a location to people, such as `s3://`.
    pub display_scheme: &'static str,
    /// What reading data out costs, for reports only (never for decisions: prices change).
    pub egress_note: &'static str,
    /// `HEAD` and `GET` may carry `x-amz-checksum-mode: ENABLED`, and then answer with the object's
    /// `x-amz-checksum-sha256` when it has one.
    pub checksum_mode: bool,
    /// `PUT` may carry `x-amz-checksum-sha256`: the service checks the body against it and keeps it with the object.
    pub checksum_sha256_put: bool,
}

impl Provider {
    /// The provider named in a credentials file (`s3`, `r2`, `b2`, `other`), in any case.
    pub fn parse(s: &str) -> Option<Provider> {
        match s.trim().to_ascii_lowercase().as_str() {
            "s3" | "aws" => Some(Provider::S3),
            "r2" => Some(Provider::R2),
            "b2" => Some(Provider::B2),
            "other" => Some(Provider::Other),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Provider::S3 => "s3",
            Provider::R2 => "r2",
            Provider::B2 => "b2",
            Provider::Other => "other",
        }
    }

    pub fn capabilities(self) -> Capabilities {
        match self {
            Provider::S3 => Capabilities {
                conditional_put: true,
                write_only_key: true,
                display_scheme: "s3://",
                egress_note: "AWS S3: about $0.09/GB out to the internet (first 100 GB a month free)",
                // measured (live probe, 2026-12-07): accepted on upload, a wrong one refused (400 BadDigest, no
                // object), answered by `HEAD` with `x-amz-checksum-type: FULL_OBJECT`
                checksum_mode: true,
                checksum_sha256_put: true,
            },
            Provider::R2 => Capabilities {
                // measured (live smoke test, Dec 2026): 412 PreconditionFailed
                conditional_put: true,
                // assumption: R2's API token permissions are read-only or read and write, no write-only one
                // (the smoke test's write token could also read)
                write_only_key: false,
                display_scheme: "r2://",
                // assumption: from Cloudflare's published pricing at the time of writing
                egress_note: "Cloudflare R2: no egress fees",
                // measured (live probe, 2026-12-07): accepted on upload, a wrong one refused (400 BadDigest, no
                // object), answered by `HEAD` without an `x-amz-checksum-type` header
                checksum_mode: true,
                checksum_sha256_put: true,
            },
            Provider::B2 => Capabilities {
                // measured (live smoke test, Dec 2026): B2 answers `If-None-Match: *` with 501 NotImplemented
                conditional_put: false,
                // B2 application keys take separate capabilities (writeFiles without readFiles/listFiles)
                write_only_key: true,
                display_scheme: "b2://",
                // assumption: from Backblaze's published pricing at the time of writing
                egress_note: "Backblaze B2: free up to 3x the data stored each month, then about $0.01/GB",
                // measured (live probe, 2026-12-07; Backblaze's documentation says otherwise): an upload with
                // `x-amz-checksum-sha256` is accepted and a wrong one refused (400 BadDigest, no object); `HEAD` with
                // `x-amz-checksum-mode` answers it with `x-amz-checksum-type: FULL_OBJECT`
                checksum_mode: true,
                checksum_sha256_put: true,
            },
            Provider::Other => Capabilities {
                conditional_put: false,
                write_only_key: false,
                display_scheme: "s3://",
                egress_note: "unknown provider: egress price unknown",
                // (unknown: never sent)
                checksum_mode: false,
                checksum_sha256_put: false,
            },
        }
    }
}

/// How the bucket appears in a request's URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AddressingStyle {
    /// `https://<bucket>.<endpoint host>/<key>`.
    VirtualHosted,
    /// `https://<endpoint host>/<bucket>/<key>`.
    Path,
}

/// A secret access key. It never prints (`Debug` shows `Secret(…)`, there is no `Display`) and is
/// only read by the signer and by the writer of the credentials file. A form that takes one from a person edits it
/// in place ([`Secret::edit`]); nothing outside this crate reads it back.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(s: impl Into<String>) -> Secret {
        Secret(s.into())
    }

    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// Whether nothing has been typed.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Let a masked text field type into the secret: `f` gets the text for as long as it runs. For the field that
    /// takes a secret from a person, and nothing else.
    pub fn edit<R>(&mut self, f: impl FnOnce(&mut String) -> R) -> R {
        f(&mut self.0)
    }

    /// Drop the white space a paste brought around the secret.
    pub fn trim(&mut self) {
        if self.0.trim().len() != self.0.len() {
            let kept = self.0.trim().to_string();
            self.clear();
            self.0 = kept;
        }
    }

    /// Forget the secret: its bytes are overwritten before they are freed (as far as safe code can: a copy the
    /// allocator moved earlier is not reached).
    pub fn clear(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
    }
}

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Secret(…)")
    }
}

/// An access key: its id and secret. Neither prints: `Debug` shows `Credentials { key_id: …, secret: … }` (a key
/// id names an account and a key, so it is kept out of logs too).
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub key_id: String,
    pub secret: Secret,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Credentials { key_id: …, secret: … }")
    }
}

/// One bucket and how to reach it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Profile {
    pub provider: Provider,
    /// `https://host[:port]` (or `http://` for a server on this computer: a client refuses plain `http://` to any other
    /// host). `None` only for S3, which derives
    /// `https://s3.<region>.amazonaws.com`.
    pub endpoint: Option<String>,
    /// The signing region (`auto` for R2).
    pub region: String,
    pub bucket: String,
    /// Put in front of every key this client reads or writes, and taken off the keys it lists.
    pub prefix: Option<String>,
    pub addressing: AddressingStyle,
    pub credentials: Credentials,
}

impl Profile {
    /// A profile with the provider's defaults: virtual-hosted addressing for S3, path-style for the
    /// rest; region `auto` for R2 when `region` is empty.
    pub fn new(provider: Provider, endpoint: Option<String>, region: &str, bucket: &str, credentials: Credentials) -> Profile {
        let region = if region.trim().is_empty() && provider == Provider::R2 { "auto".to_string() } else { region.trim().to_string() };
        Profile {
            provider,
            endpoint,
            region,
            bucket: bucket.to_string(),
            prefix: None,
            addressing: if provider == Provider::S3 { AddressingStyle::VirtualHosted } else { AddressingStyle::Path },
            credentials,
        }
    }

    /// The endpoint in use: the configured one, or S3's regional endpoint.
    pub fn endpoint_url(&self) -> Result<String, Error> {
        match (&self.endpoint, self.provider) {
            (Some(e), _) => Ok(e.trim().trim_end_matches('/').to_string()),
            (None, Provider::S3) if !self.region.is_empty() => Ok(format!("https://s3.{}.amazonaws.com", self.region)),
            (None, _) => Err(Error::Config(format!("profile for bucket {} has no endpoint", self.bucket))),
        }
    }

    /// The bucket as people see it, such as `b2://my-bucket/prefix/`.
    pub fn display(&self) -> String {
        format!("{}{}/{}", self.provider.capabilities().display_scheme, self.bucket, self.prefix.as_deref().unwrap_or(""))
    }
}

/// Cloudflare R2's endpoint from what its dashboard shows: the 32-character account ID, or the bucket's S3 API address
/// pasted whole (`https://<account id>.r2.cloudflarestorage.com/<bucket>`, with a jurisdiction such as `.eu` kept).
/// The reason, for people, when it is neither.
pub fn r2_endpoint(typed: &str) -> Result<String, &'static str> {
    const WHY: &str = "Enter the 32-character account ID, or the S3 API address from the bucket's settings";
    let (_, host, _) = split_address(typed);
    let host = host.to_ascii_lowercase();
    let account = |s: &str| s.len() == 32 && s.bytes().all(|b| b.is_ascii_hexdigit());
    if account(&host) {
        return Ok(format!("https://{host}.r2.cloudflarestorage.com"));
    }
    let Some(sub) = host.strip_suffix(".r2.cloudflarestorage.com") else { return Err(WHY) };
    let mut labels = sub.split('.');
    let id = labels.next().unwrap_or_default();
    let jurisdiction = labels.next();
    let label = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if !account(id) || labels.next().is_some() || jurisdiction.is_some_and(|j| !label(j)) {
        return Err(WHY);
    }
    Ok(format!("https://{host}"))
}

/// Backblaze B2's endpoint and signing region from the Endpoint its bucket page shows (`s3.us-west-004.backblazeb2.com`,
/// with or without `https://`): `(https://s3.us-west-004.backblazeb2.com, us-west-004)`. The reason, for people, when
/// it is something else.
pub fn b2_endpoint(typed: &str) -> Result<(String, String), &'static str> {
    const WHY: &str = "Enter the Endpoint from the bucket's page, like s3.us-west-004.backblazeb2.com";
    let (scheme, host, path) = split_address(typed);
    let host = host.to_ascii_lowercase();
    if scheme.is_some_and(|s| !s.eq_ignore_ascii_case("https")) || !path.is_empty() {
        return Err(WHY);
    }
    let region = host.strip_prefix("s3.").and_then(|h| h.strip_suffix(".backblazeb2.com")).ok_or(WHY)?;
    if region.is_empty() || !region.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-') {
        return Err(WHY);
    }
    Ok((format!("https://{host}"), region.to_string()))
}

/// Another S3-compatible server's endpoint as typed: `https://` is put in front when no scheme was given, and a
/// trailing `/` dropped. The reason, for people, when it is empty, has a path, or names another scheme. Whether plain
/// `http://` may be used is [`crate::check_profile`]'s to say (only to this computer).
pub fn typed_endpoint(typed: &str) -> Result<String, &'static str> {
    let (scheme, host, path) = split_address(typed);
    if host.is_empty() || host.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err("Enter the server's address, like https://storage.example.com");
    }
    if !path.is_empty() {
        return Err("Enter the address without anything after the host: the bucket has its own field");
    }
    match scheme.map(str::to_ascii_lowercase).as_deref() {
        None | Some("https") => Ok(format!("https://{host}")),
        Some("http") => Ok(format!("http://{host}")),
        Some(_) => Err("The address must start with https://"),
    }
}

/// An address as typed, in three parts: its scheme (when one was written), its host and port, and what follows the
/// first `/` after them (without that `/` or a trailing one).
fn split_address(typed: &str) -> (Option<&str>, &str, &str) {
    let t = typed.trim();
    let (scheme, rest) = match t.split_once("://") {
        Some((s, r)) => (Some(s), r),
        None => (None, t),
    };
    let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
    (scheme, host, path.trim_end_matches('/'))
}

/// The default credentials file, under the home folder.
pub const DEFAULT_CREDENTIALS_PATH: &str = ".config/lightcraft-proto/credentials";

/// `~/.config/lightcraft-proto/credentials`, when the home folder is known.
pub fn default_credentials_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE"))?;
    Some(Path::new(&home).join(DEFAULT_CREDENTIALS_PATH))
}

/// The sections of a credentials file, in order: `(name, [(key, value)])`.
pub(crate) type Sections = Vec<(String, Vec<(String, String)>)>;

/// Parse the INI-like text: `[name]` sections of `key = value` lines; `#` and `;` start comment
/// lines; keys are case-insensitive. Values are taken as written (trimmed), never unquoted, so a
/// secret with `#` in it survives.
pub(crate) fn sections(text: &str) -> Result<Sections, Error> {
    let mut out: Sections = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(name) = line.strip_prefix('[').and_then(|l| l.strip_suffix(']')) {
            out.push((name.trim().to_string(), Vec::new()));
            continue;
        }
        // (the line's text is never in the message: it may be a secret)
        let Some((k, v)) = line.split_once('=') else {
            return Err(Error::Config(format!("credentials file line {}: expected `key = value`", n + 1)));
        };
        let Some((_, entries)) = out.last_mut() else {
            return Err(Error::Config(format!("credentials file line {}: a setting before any [section]", n + 1)));
        };
        entries.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    Ok(out)
}

/// The section names of a credentials file's text.
pub fn profile_names(text: &str) -> Result<Vec<String>, Error> {
    Ok(sections(text)?.into_iter().map(|(n, _)| n).collect())
}

/// Profile `name` from a credentials file's text. Keys: `provider` (`s3`, `r2`, `b2`, `other`),
/// `endpoint` (optional for S3), `region` (optional for R2), `bucket`, `prefix` (optional),
/// `addressing` (`path` or `virtual`, optional), `key_id`, `secret`.
pub fn parse_credentials(text: &str, name: &str) -> Result<Profile, Error> {
    let all = sections(text)?;
    let Some((_, entries)) = all.iter().find(|(n, _)| n == name) else {
        return Err(Error::Config(format!("no profile [{name}] in the credentials file")));
    };
    let get = |k: &str| entries.iter().rev().find(|(key, _)| key == k).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty());
    let need = |k: &str| get(k).ok_or_else(|| Error::Config(format!("profile [{name}] has no `{k}`")));
    let provider = Provider::parse(need("provider")?).ok_or_else(|| Error::Config(format!("profile [{name}]: unknown provider")))?;
    let credentials = Credentials { key_id: need("key_id")?.to_string(), secret: Secret::new(need("secret")?) };
    let mut p = Profile::new(provider, get("endpoint").map(str::to_string), get("region").unwrap_or(""), need("bucket")?, credentials);
    if p.region.is_empty() {
        return Err(Error::Config(format!("profile [{name}] has no `region`")));
    }
    p.prefix = get("prefix").map(|s| s.trim_start_matches('/').to_string()).filter(|s| !s.is_empty());
    match get("addressing").map(str::to_ascii_lowercase).as_deref() {
        None => {}
        Some("path") => p.addressing = AddressingStyle::Path,
        Some("virtual") | Some("virtual-hosted") => p.addressing = AddressingStyle::VirtualHosted,
        Some(_) => return Err(Error::Config(format!("profile [{name}]: `addressing` must be `path` or `virtual`"))),
    }
    if !crate::valid_bucket_name(&p.bucket) {
        return Err(Error::Config(format!(
            "profile [{name}]: the bucket name must be 3 to 63 lower-case letters, digits, `-` and `.` (labels start and end with a letter or digit; not an IP address)"
        )));
    }
    p.endpoint_url()?;
    Ok(p)
}

/// Load profile `name` from the credentials file at `path` (or the default one).
pub fn load_profile(path: Option<&Path>, name: &str) -> Result<Profile, Error> {
    let path = match path {
        Some(p) => p.to_path_buf(),
        None => default_credentials_path().ok_or_else(|| Error::Config("the home folder is unknown".into()))?,
    };
    let text = std::fs::read_to_string(&path).map_err(|e| Error::Config(format!("{}: {e}", path.display())))?;
    parse_credentials(&text, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILE: &str = "# test file\n[s3-read]\nprovider = s3\nregion = us-west-2\nbucket = bucket-1\nkey_id = AKIDEXAMPLE\nsecret = se#cr=et\n\n\
        [b2-read]\nprovider = B2\nendpoint = https://s3.us-west-004.backblazeb2.com/\nregion = us-west-004\nbucket = bucket-b2\nkey_id = k\nsecret = s\n\
        ; comment\n[r2]\nprovider = r2\nendpoint = https://acct.r2.cloudflarestorage.com\nbucket = bucket-r2\nprefix = /photos/\nkey_id = k\nsecret = s\n";

    #[test]
    fn reads_each_provider_with_its_defaults() {
        assert_eq!(profile_names(FILE).unwrap(), ["s3-read", "b2-read", "r2"]);
        let s3 = parse_credentials(FILE, "s3-read").unwrap();
        assert_eq!(s3.addressing, AddressingStyle::VirtualHosted);
        assert_eq!(s3.endpoint_url().unwrap(), "https://s3.us-west-2.amazonaws.com");
        // a secret is taken as written, `#` and `=` included
        assert_eq!(s3.credentials.secret.expose(), "se#cr=et");
        let b2 = parse_credentials(FILE, "b2-read").unwrap();
        assert_eq!((b2.provider, b2.addressing), (Provider::B2, AddressingStyle::Path));
        assert_eq!(b2.endpoint_url().unwrap(), "https://s3.us-west-004.backblazeb2.com");
        let r2 = parse_credentials(FILE, "r2").unwrap();
        assert_eq!((r2.region.as_str(), r2.prefix.as_deref()), ("auto", Some("photos/")));
    }

    #[test]
    fn missing_settings_and_profiles_are_errors_that_do_not_quote_the_file() {
        assert!(parse_credentials(FILE, "nope").is_err());
        assert!(parse_credentials("[a]\nprovider = s3\nregion = x\nbucket = bucket-b\nkey_id = k\n", "a").is_err());
        // B2 has no default endpoint
        assert!(parse_credentials("[a]\nprovider = b2\nregion = x\nbucket = bucket-b\nkey_id = k\nsecret = s\n", "a").is_err());
        let e = parse_credentials("[a]\nprovider = s3\nhunter2-secret-line\n", "a").unwrap_err();
        assert!(!e.to_string().contains("hunter2"), "{e}");
        assert!(parse_credentials("secret = x\n[a]\n", "a").is_err());
    }

    #[test]
    fn a_bucket_name_outside_the_dns_rules_is_refused_at_load() {
        let with = |b: &str| parse_credentials(&format!("[a]\nprovider = s3\nregion = x\nbucket = {b}\nkey_id = k\nsecret = s\n"), "a");
        assert!(with("my-photos.2026").is_ok());
        for bad in ["ab", "My-Photos", "a..b", "-ab", "ab-", "a.-b", "192.168.0.1", "evil.com:80#", "a_b", &"a".repeat(64)] {
            assert!(matches!(with(bad), Err(Error::Config(m)) if m.contains("bucket name")), "{bad}");
        }
    }

    #[test]
    fn an_r2_account_id_or_its_pasted_address_gives_the_endpoint() {
        let id = "0123456789abcdef0123456789abcdef";
        let plain = format!("https://{id}.r2.cloudflarestorage.com");
        assert_eq!(r2_endpoint(&format!("  {id}\n")).unwrap(), plain);
        assert_eq!(r2_endpoint(&id.to_uppercase()).unwrap(), plain, "an account ID is hex in either case");
        // the S3 API address as the bucket's settings show it, bucket and all
        assert_eq!(r2_endpoint(&format!("https://{id}.r2.cloudflarestorage.com/my-photos")).unwrap(), plain);
        assert_eq!(r2_endpoint(&format!("{id}.r2.cloudflarestorage.com/")).unwrap(), plain);
        // a jurisdiction is part of where the bucket is
        assert_eq!(r2_endpoint(&format!("https://{id}.eu.r2.cloudflarestorage.com")).unwrap(), format!("https://{id}.eu.r2.cloudflarestorage.com"));
        for bad in [
            "",
            "my-account",
            &id[1..],
            &format!("{id}0"),
            "https://example.com",
            &format!("https://{id}.r2.example.com"),
            &format!("x.{id}.eu.r2.cloudflarestorage.com"),
        ] {
            assert!(r2_endpoint(bad).is_err(), "{bad}");
        }
        // the defaults are the provider's own: nothing here repeats them
        let p = Profile::new(Provider::R2, Some(plain), "", "my-photos", Credentials { key_id: "k".into(), secret: Secret::new("s") });
        assert_eq!((p.region.as_str(), p.addressing), ("auto", AddressingStyle::Path));
        assert!(crate::check_profile(&p).is_ok());
    }

    #[test]
    fn a_b2_endpoint_gives_its_region_with_or_without_the_scheme() {
        let want = ("https://s3.us-west-004.backblazeb2.com".to_string(), "us-west-004".to_string());
        for typed in ["s3.us-west-004.backblazeb2.com", " https://s3.us-west-004.backblazeb2.com/ ", "S3.US-West-004.BackblazeB2.com"] {
            assert_eq!(b2_endpoint(typed).unwrap(), want, "{typed}");
        }
        assert_eq!(b2_endpoint("s3.eu-central-003.backblazeb2.com").unwrap().1, "eu-central-003");
        for bad in [
            "",
            "us-west-004",
            "http://s3.us-west-004.backblazeb2.com",
            "s3..backblazeb2.com",
            "s3.us-west-004.backblazeb2.com/my-bucket",
            "f004.backblazeb2.com",
            "s3.us-west-004.example.com",
        ] {
            assert!(b2_endpoint(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn another_servers_address_is_https_unless_it_says_otherwise_and_plain_http_is_for_this_computer() {
        assert_eq!(typed_endpoint(" storage.example.com/ ").unwrap(), "https://storage.example.com");
        assert_eq!(typed_endpoint("https://storage.example.com:9000").unwrap(), "https://storage.example.com:9000");
        for bad in ["", "   ", "https://", "ftp://storage.example.com", "https://storage.example.com/bucket", "storage example.com"] {
            assert!(typed_endpoint(bad).is_err(), "{bad}");
        }
        // plain http:// is typed as it is, and refused by the rule every client is made under
        let with = |endpoint: &str| {
            let endpoint = typed_endpoint(endpoint).unwrap();
            crate::check_profile(&Profile::new(
                Provider::Other,
                Some(endpoint),
                "us-east-1",
                "my-photos",
                Credentials { key_id: "k".into(), secret: Secret::new("s") },
            ))
        };
        assert!(with("http://127.0.0.1:9000").is_ok());
        assert!(with("http://localhost:9000").is_ok());
        assert!(matches!(with("http://storage.example.com"), Err(Error::Config(m)) if m.contains("https://")));
        assert!(with("https://storage.example.com").is_ok());
    }

    #[test]
    fn a_typed_secret_is_trimmed_and_cleared_and_never_printed() {
        let mut s = Secret::default();
        assert!(s.is_empty());
        s.edit(|text| text.push_str("  typed-not-a-secret\n"));
        assert!(!s.is_empty());
        s.trim();
        assert_eq!(s.expose(), "typed-not-a-secret");
        assert!(!format!("{s:?}").contains("typed"));
        s.clear();
        assert!(s.is_empty());
    }

    #[test]
    fn a_secret_never_shows_in_debug_output() {
        let p = parse_credentials(FILE, "s3-read").unwrap();
        let shown = format!("{p:?} {:#?}", p.credentials);
        assert!(!shown.contains("se#cr=et"), "{shown}");
        assert!(!shown.contains("AKIDEXAMPLE"), "the key id stays out too: {shown}");
        assert!(shown.contains("S3") && shown.contains("bucket-1"), "the rest of the profile still shows: {shown}");
    }
}
