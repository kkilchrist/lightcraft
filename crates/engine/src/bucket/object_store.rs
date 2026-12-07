//! What the store asks of a bucket ([`ObjectStore`]), implemented by [`lightcraft_bucket::Client`] (and by an
//! in-memory fake in tests), and how a [`BucketRef`] becomes one ([`Connector`], [`default_connector`]: the
//! per-machine credentials file).

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use lightcraft_bucket::{Client, Counters, Error, ListPage, ObjectMeta, PutResult};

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
    /// The whole object into `dest` (through `<dest>.partial`, removed on failure or cancel).
    fn get_to_file(&self, key: &str, dest: &Path, progress: &mut dyn FnMut(u64, Option<u64>), cancel: &AtomicBool) -> Result<ObjectMeta, Error>;
    /// Upload `src` as `key` (for the uploader; see [`Client::put_file`]).
    fn put_file(&self, key: &str, src: &Path, content_type: &str, metadata: &[(String, String)], if_none_match: bool) -> Result<PutResult, Error>;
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

    fn get_to_file(&self, key: &str, dest: &Path, progress: &mut dyn FnMut(u64, Option<u64>), cancel: &AtomicBool) -> Result<ObjectMeta, Error> {
        Client::get_to_file(self, key, dest, progress, cancel)
    }

    fn put_file(&self, key: &str, src: &Path, content_type: &str, metadata: &[(String, String)], if_none_match: bool) -> Result<PutResult, Error> {
        Client::put_file(self, key, src, content_type, metadata, if_none_match)
    }
}

/// Makes the [`ObjectStore`] of a reference, counting its requests in the counters given. Errors are for people and
/// never hold a secret.
pub type Connector = Arc<dyn Fn(&BucketRef, &Arc<Counters>) -> Result<Arc<dyn ObjectStore>, String> + Send + Sync>;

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

/// The profile `name` of the credentials file, with what the reference says about the bucket taking precedence
/// (provider, endpoint, region, bucket). The profile's own prefix is dropped: locations hold full keys.
pub(crate) fn profile_for(r: &BucketRef, name: &str, file: Option<&Path>) -> Result<lightcraft_bucket::Profile, String> {
    let file = file.map(Path::to_path_buf).or_else(credentials_path).ok_or("no credentials file: set LIGHTCRAFT_BUCKET_CREDENTIALS")?;
    // (the error names the file and the profile, never a line of it)
    let mut p = lightcraft_bucket::load_profile(Some(&file), name).map_err(|e| format!("credentials: {e}"))?;
    if !r.provider.trim().is_empty() {
        let provider =
            lightcraft_bucket::Provider::parse(&r.provider).ok_or_else(|| format!("unknown provider `{}` (s3|r2|b2|other)", r.provider))?;
        if provider != p.provider {
            // another service than the profile's: its addressing and region defaults
            let fresh = lightcraft_bucket::Profile::new(provider, p.endpoint.clone(), &p.region, &p.bucket, p.credentials.clone());
            p = fresh;
        }
    }
    if let Some(e) = r.endpoint.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        p.endpoint = Some(e.to_string());
    }
    if let Some(region) = r.region.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        p.region = region.to_string();
    }
    if !r.bucket.trim().is_empty() {
        p.bucket = r.bucket.trim().to_string();
    }
    p.prefix = None;
    p.endpoint_url().map_err(|e| e.to_string())?;
    Ok(p)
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
