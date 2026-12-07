//! `bucket://<reference>/<key>`: where a photo whose original is in a bucket is, as the catalog stores it, and the
//! bucket reference a library keeps for each bucket it reads (`prefs.json` `buckets`).
//!
//! This is the one place that knows the form: everything else asks [`Location::parse`], [`is_bucket_path`] and
//! [`Location::to_path`]. (The catalog crate keeps its own copy of the prefix for `Photo::library_file`, which cannot
//! depend on the engine: `lightcraft_catalog::REMOTE_PREFIX`.)

use serde::{Deserialize, Serialize};

/// What every bucket location starts with.
pub const SCHEME: &str = "bucket://";

/// The longest reference id.
pub const MAX_REF_ID: usize = 32;

/// A photo's original in a bucket: which of the library's bucket references, and the object key in that bucket.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Location {
    /// The id of a [`BucketRef`] of this library.
    pub reference: String,
    /// The object key, exactly as the bucket names it (no percent-encoding: `/`, spaces, unicode, `#`, `?` are kept).
    pub key: String,
}

impl Location {
    pub fn new(reference: &str, key: &str) -> Location {
        Location { reference: reference.to_string(), key: key.to_string() }
    }

    /// `bucket://<reference>/<key>`, or `None` for anything else (a local path, a reference id that isn't one, an
    /// empty key). Everything after the reference's `/` is the key, whatever it looks like.
    pub fn parse(path: &str) -> Option<Location> {
        let rest = path.strip_prefix(SCHEME)?;
        let (reference, key) = rest.split_once('/')?;
        (valid_ref_id(reference) && !key.is_empty()).then(|| Location::new(reference, key))
    }

    /// The catalog path: `bucket://<reference>/<key>`.
    pub fn to_path(&self) -> String {
        format!("{SCHEME}{}/{}", self.reference, self.key)
    }

    /// The key's file name: what follows its last `/`.
    pub fn file_name(&self) -> &str {
        self.key.rsplit('/').next().unwrap_or(&self.key)
    }

    /// The key's extension, lower case (`arw`, `hif`), or empty.
    pub fn extension(&self) -> String {
        let name = self.file_name();
        match name.rsplit_once('.') {
            Some((stem, ext)) if !stem.is_empty() && !ext.is_empty() => ext.to_ascii_lowercase(),
            _ => String::new(),
        }
    }
}

/// Whether `path` is a bucket location ([`Location::parse`] would read it).
pub fn is_bucket_path(path: &str) -> bool {
    Location::parse(path).is_some()
}

/// A reference id: 1 to [`MAX_REF_ID`] of `a`–`z`, `0`–`9` and `-`.
pub fn valid_ref_id(id: &str) -> bool {
    (1..=MAX_REF_ID).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// Whether `prefix` may be a reference's prefix: empty, or a key prefix with no leading `/`, no `.` or `..` segment
/// and no control character.
pub fn valid_prefix(prefix: &str) -> bool {
    !prefix.starts_with('/') && !prefix.chars().any(char::is_control) && !prefix.split('/').any(|seg| seg == ".." || seg == ".")
}

/// One bucket a library reads originals from, as `prefs.json` keeps it. It names the credentials it signs with
/// (sections of the per-machine credentials file) and never holds one.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct BucketRef {
    /// The reference's id: the `<reference>` of its photos' locations ([`valid_ref_id`]).
    pub id: String,
    /// `s3`, `r2`, `b2` or `other`.
    pub provider: String,
    /// `https://host[:port]`; `None` for AWS S3 (the region's endpoint) or to take the credentials profile's.
    pub endpoint: Option<String>,
    /// The signing region; `None` to take the credentials profile's (R2: `auto`).
    pub region: Option<String>,
    /// The bucket's name.
    pub bucket: String,
    /// Where this library's photos are in the bucket (`photos/`, or empty for the whole bucket): where listing starts,
    /// and later where uploads go. Locations keep the full key, prefix included.
    pub prefix: String,
    /// The credentials profile that reads (list, head, get).
    pub read_profile: String,
    /// The credentials profile that writes (uploads); `None`: this library never writes to the bucket.
    pub write_profile: Option<String>,
}

impl BucketRef {
    /// The scheme people see for this provider (`s3://`, `r2://`, `b2://`). The same table as
    /// `lightcraft_bucket::Capabilities::display_scheme`, kept here because this module builds on the web too.
    pub fn display_scheme(&self) -> &'static str {
        match self.provider.to_ascii_lowercase().as_str() {
            "r2" => "r2://",
            "b2" => "b2://",
            _ => "s3://",
        }
    }

    /// `key` as people see it: `s3://bucket/key`. Never a URL, never anything signed.
    pub fn display(&self, key: &str) -> String {
        format!("{}{}/{key}", self.display_scheme(), self.bucket)
    }
}

/// `path` as people see it, when it is a location of one of `refs`; else `path` itself.
pub fn display_path(refs: &[BucketRef], path: &str) -> String {
    match Location::parse(path) {
        Some(l) => match refs.iter().find(|r| r.id == l.reference) {
            Some(r) => r.display(&l.key),
            None => path.to_string(),
        },
        None => path.to_string(),
    }
}
