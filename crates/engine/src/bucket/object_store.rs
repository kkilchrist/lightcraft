//! What the store asks of a bucket ([`ObjectStore`]), implemented by [`lightcraft_bucket::Client`] (and by an
//! in-memory fake in tests), and how a [`BucketRef`] becomes one ([`Connector`], [`default_connector`]: the
//! per-machine credentials file).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use lightcraft_bucket::{Client, Counters, Error, GetOptions, ListPage, ObjectMeta, PutOptions, PutResult};

use super::BucketRef;

/// The operations the engine uses on a bucket. Keys are full object keys.
pub trait ObjectStore: Send + Sync {
    /// One page of a listing (see [`Client::list`]).
    fn list(&self, prefix: &str, delimiter: Option<char>, continuation: Option<&str>) -> Result<ListPage, Error>;
    /// The object's size and ETag, `None` when there is no such object.
    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error>;
    /// Bytes `[offset, offset + len)` of the object version `etag` ([`Error::PreconditionFailed`] once it changed).
    fn get_range_if_match(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error>;
    /// Bytes `[offset, offset + len)` of whatever the object is now (for an object whose ETag the service didn't give).
    fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error>;
    /// The whole object into `dest` (through `<dest>.partial`, removed on failure or cancel), under `opts`' conditions
    /// (see [`Client::get_to_file_with`]).
    fn get_to_file(
        &self,
        key: &str,
        dest: &Path,
        opts: &GetOptions<'_>,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &AtomicBool,
    ) -> Result<ObjectMeta, Error>;
    /// Where requests go, as this computer's credentials resolved them (provider, normalised endpoint, bucket): no
    /// request is made.
    fn destination(&self) -> Result<super::Destination, Error>;
    /// Upload `src` as `key`, with progress and a cancel flag (for the uploader; see [`Client::put_file_with`]).
    fn put_file(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error>;
}

impl ObjectStore for Client {
    fn list(&self, prefix: &str, delimiter: Option<char>, continuation: Option<&str>) -> Result<ListPage, Error> {
        Client::list(self, prefix, delimiter, continuation)
    }

    fn head(&self, key: &str) -> Result<Option<ObjectMeta>, Error> {
        Client::head(self, key)
    }

    fn get_range_if_match(&self, key: &str, etag: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        Client::get_range_if_match(self, key, etag, offset, len)
    }

    fn get_range(&self, key: &str, offset: u64, len: u64) -> Result<Vec<u8>, Error> {
        Client::get_range(self, key, offset, len)
    }

    fn get_to_file(
        &self,
        key: &str,
        dest: &Path,
        opts: &GetOptions<'_>,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &AtomicBool,
    ) -> Result<ObjectMeta, Error> {
        Client::get_to_file_with(self, key, dest, opts, progress, cancel)
    }

    fn put_file(&self, key: &str, src: &Path, opts: &PutOptions) -> Result<PutResult, Error> {
        Client::put_file_with(self, key, src, opts)
    }

    fn destination(&self) -> Result<super::Destination, Error> {
        let p = self.profile();
        Ok(super::Destination { provider: p.provider.name().to_string(), endpoint: normal_endpoint(&p.endpoint_url()?), bucket: p.bucket.clone() })
    }
}

/// Makes the [`ObjectStore`] of a reference, counting its requests in the counters given. Errors are for people and
/// never hold a secret.
pub type Connector = Arc<dyn Fn(&BucketRef, &Arc<Counters>) -> Result<Arc<dyn ObjectStore>, String> + Send + Sync>;

/// Makes the [`ObjectStore`] of a profile that is not in the credentials file yet (credentials a person typed, to be
/// checked before they are saved), counting its requests in the counters given. Errors are for people and never hold
/// a secret.
pub type ProfileConnector = Arc<dyn Fn(&lightcraft_bucket::Profile, &Arc<Counters>) -> Result<Arc<dyn ObjectStore>, String> + Send + Sync>;

/// The [`ProfileConnector`] of a real session: a [`lightcraft_bucket::Client`] with default timeouts.
pub fn default_profile_connector() -> ProfileConnector {
    Arc::new(|profile: &lightcraft_bucket::Profile, counters: &Arc<Counters>| {
        let client = Client::with_config(profile.clone(), lightcraft_bucket::Config::default(), counters.clone()).map_err(|e| e.to_string())?;
        Ok(Arc::new(client) as Arc<dyn ObjectStore>)
    })
}

/// The environment variable naming the credentials file.
pub const CREDENTIALS_ENV: &str = "LIGHTCRAFT_BUCKET_CREDENTIALS";

/// The per-machine credentials file: `$LIGHTCRAFT_BUCKET_CREDENTIALS`, else `bucket-credentials` in the config folder
/// ([`crate::config::config_dir`]). Never in a library.
pub fn credentials_path() -> Option<PathBuf> {
    match std::env::var_os(CREDENTIALS_ENV).filter(|v| !v.is_empty()) {
        Some(p) => Some(PathBuf::from(p)),
        None => crate::config::config_dir().map(|d| d.join("bucket-credentials")),
    }
}

/// `endpoint` compared as an address: trimmed, scheme and host in lower case, no trailing `/`.
pub(crate) fn normal_endpoint(endpoint: &str) -> String {
    let e = endpoint.trim().trim_end_matches('/');
    match e.split_once("://") {
        Some((scheme, rest)) => {
            let (host, path) = rest.split_once('/').map_or((rest, ""), |(h, p)| (h, p));
            let path = if path.is_empty() { String::new() } else { format!("/{path}") };
            format!("{}://{}{path}", scheme.to_ascii_lowercase(), host.to_ascii_lowercase())
        }
        None => e.to_ascii_lowercase(),
    }
}

/// The profile `name` of the credentials file, used as it is: the credentials file on this computer is the only
/// authority on where requests signed with it go (provider, endpoint, region, bucket). A library is a folder that is
/// copied and shared, so what its reference records about the bucket is only checked against the profile: a provider,
/// endpoint or bucket that differs refuses the reference before any request. The profile's own prefix is dropped:
/// locations hold full keys.
pub(crate) fn profile_for(r: &BucketRef, name: &str, file: Option<&Path>) -> Result<lightcraft_bucket::Profile, String> {
    let file = file.map(Path::to_path_buf).or_else(credentials_path).ok_or("no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS")?;
    // (the error names the file and the profile, never a line of it)
    let mut p = lightcraft_bucket::load_profile(Some(&file), name).map_err(|e| format!("credentials: {e}"))?;
    p.prefix = None;
    profile_matches(r, name, &p)?;
    Ok(p)
}

/// Whether profile `p` (the section `name` of the credentials file, or credentials a person typed to be saved as it)
/// reaches the bucket reference `r` records: the reason when it doesn't. No request is made.
pub fn profile_matches(r: &BucketRef, name: &str, p: &lightcraft_bucket::Profile) -> Result<(), String> {
    // a reference always records where it expects the bucket (bucket.connect does): one that doesn't is refused,
    // never matched against whatever the profile says
    if r.provider.trim().is_empty() || r.bucket.trim().is_empty() {
        return Err(format!("bucket reference '{}' records no provider or bucket: connect it again on this computer (bucket.connect)", r.id));
    }
    let actual = normal_endpoint(&p.endpoint_url().map_err(|e| e.to_string())?);
    let mismatch = |what: &str| format!("bucket reference '{}' doesn't match the credentials profile '{name}' on this computer ({what})", r.id);
    let provider = lightcraft_bucket::Provider::parse(r.provider.trim()).ok_or_else(|| mismatch("provider"))?;
    if provider != p.provider {
        return Err(mismatch("provider"));
    }
    if r.bucket.trim() != p.bucket {
        return Err(mismatch("bucket"));
    }
    // a recorded endpoint is compared as an address; none recorded stands for the provider's default one
    let expected = match r.endpoint.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        Some(e) => normal_endpoint(e),
        None if p.endpoint.is_none() => actual.clone(),
        None => {
            let default = lightcraft_bucket::Profile::new(p.provider, None, &p.region, &p.bucket, p.credentials.clone());
            default.endpoint_url().map(|u| normal_endpoint(&u)).unwrap_or_default()
        }
    };
    if expected != actual {
        return Err(mismatch("endpoint"));
    }
    Ok(())
}

/// Why this computer has no keys for a reference: nothing is wrong with the reference or the bucket, the credentials
/// were never put on this computer (a library opened on a second computer).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub enum NoKeys {
    /// There is no credentials file.
    NoFile,
    /// The credentials file has no section of the profile's name.
    NoSection,
}

/// Whether the credentials file `file` lacks the profile `name` altogether (no request, and no value of the file is
/// kept). `None` when the section is there, and for any other trouble (a file that can't be read or isn't a
/// credentials file): that is worded by whoever loads the profile.
pub fn missing_keys(file: &Path, name: &str) -> Option<NoKeys> {
    match std::fs::read_to_string(file) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(NoKeys::NoFile),
        Err(_) => None,
        Ok(text) => match lightcraft_bucket::profile_names(&text) {
            Ok(names) if !names.iter().any(|n| n == name) => Some(NoKeys::NoSection),
            _ => None,
        },
    }
}

/// What tells one state of the credentials file from the next without reading it: whether it is there, when it was
/// written and how long it is.
pub(crate) type FileStamp = Option<(std::time::SystemTime, u64)>;

pub(crate) fn file_stamp(file: &Path) -> FileStamp {
    let m = std::fs::metadata(file).ok()?;
    Some((m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len()))
}

/// Whether reference `r` matches its read profile in `file` (see [`profile_for`]): the reason when it doesn't.
pub fn check_against_profile(r: &BucketRef, file: &Path) -> Result<(), String> {
    profile_for(r, &r.read_profile, Some(file)).map(|_| ())
}

/// The connector of a real session: the reference's read profile from [`credentials_path`], a
/// [`lightcraft_bucket::Client`] with default timeouts.
pub fn default_connector() -> Connector {
    connector_with_file(None)
}

/// [`default_connector`] reading credentials from `file` (else [`credentials_path`]).
pub fn connector_with_file(file: Option<PathBuf>) -> Connector {
    Arc::new(move |r: &BucketRef, counters: &Arc<Counters>| {
        let profile = profile_for(r, &r.read_profile, file.as_deref())?;
        let client = Client::with_config(profile, lightcraft_bucket::Config::default(), counters.clone()).map_err(|e| e.to_string())?;
        Ok(Arc::new(client) as Arc<dyn ObjectStore>)
    })
}
