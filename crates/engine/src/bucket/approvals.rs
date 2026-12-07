//! The references this computer approved: a library is a folder that is copied and shared, so a reference found in
//! its `prefs.json` is only a request to read a bucket with this computer's credentials. Until `bucket.connect` (or
//! `bucket.approve`) is run for it on this computer, it makes no request (`bucket.references` lists it with
//! `needsApproval`).
//!
//! `bucket-approvals.json` in the machine folder ([`super::machine::machine_dir`]) lists what was approved: the library
//! (its folder), the reference's id, its profiles, and where it said the bucket is. A reference that differs in any of
//! them from its approval (a library edited to name another profile, say) needs approving again.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::BucketRef;
use super::object_store::normal_endpoint;

/// The file's name in the machine folder.
pub const FILE: &str = "bucket-approvals.json";

/// One approved reference.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Approval {
    /// The library's folder, as [`library_key`] spells it.
    pub library: String,
    pub reference: String,
    pub read_profile: String,
    pub write_profile: Option<String>,
    pub provider: String,
    pub bucket: String,
    /// Normalised ([`normal_endpoint`]); empty for none.
    pub endpoint: String,
    pub prefix: String,
    /// When (UTC, RFC 3339).
    pub approved: String,
}

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct ApprovalsFile {
    format: String,
    version: u32,
    approvals: Vec<Approval>,
}

const FORMAT: &str = "lightcraft-bucket-approvals";

/// How a library is named in an approval: its folder, made absolute and resolved. `None` for a library not on disk
/// (or none): it has no name another session could share, so its approvals are kept in the session only, never in the
/// file (an approval given to one such library must never let in another's references).
pub fn library_key(s: &crate::Session) -> Option<String> {
    s.library.as_ref().filter(|l| l.on_disk).map(|l| std::fs::canonicalize(&l.dir).unwrap_or_else(|_| l.dir.clone()).to_string_lossy().into_owned())
}

fn endpoint_of(r: &BucketRef) -> String {
    r.endpoint.as_deref().map(str::trim).filter(|e| !e.is_empty()).map(normal_endpoint).unwrap_or_default()
}

fn matches(a: &Approval, library: &str, r: &BucketRef) -> bool {
    a.library == library
        && a.reference == r.id
        && a.read_profile == r.read_profile
        && a.write_profile == r.write_profile
        && a.provider.eq_ignore_ascii_case(r.provider.trim())
        && a.bucket == r.bucket.trim()
        && a.endpoint == endpoint_of(r)
        && a.prefix == r.prefix
}

/// The approvals file in the machine folder `dir`.
pub fn file_in(dir: &Path) -> PathBuf {
    dir.join(FILE)
}

fn read(file: &Path) -> Vec<Approval> {
    match std::fs::read(file) {
        Ok(b) => match serde_json::from_slice::<ApprovalsFile>(&b) {
            Ok(f) => f.approvals,
            Err(e) => {
                // (unreadable: nothing counts as approved; the file is left as it is for a person to look at)
                log::warn!("{}: unreadable ({e}); no bucket reference counts as approved", file.display());
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    }
}

fn write(file: &Path, approvals: Vec<Approval>) -> Result<(), String> {
    if let Some(d) = file.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let f = ApprovalsFile { format: FORMAT.into(), version: 1, approvals };
    let bytes = serde_json::to_vec_pretty(&f).map_err(|e| e.to_string())?;
    lightcraft_catalog::safe_file::write_atomic(file, &bytes).map_err(|e| format!("{}: {e}", file.display()))
}

/// Whether `r` of `library` was approved on this computer as it is now.
pub fn is_approved(file: &Path, library: &str, r: &BucketRef) -> bool {
    read(file).iter().any(|a| matches(a, library, r))
}

/// Record `r` of `library` as approved (replacing any approval of that library's reference of the same id).
pub fn approve(file: &Path, library: &str, r: &BucketRef) -> Result<(), String> {
    let mut all = read(file);
    all.retain(|a| !(a.library == library && a.reference == r.id));
    all.push(Approval {
        library: library.to_string(),
        reference: r.id.clone(),
        read_profile: r.read_profile.clone(),
        write_profile: r.write_profile.clone(),
        provider: r.provider.trim().to_ascii_lowercase(),
        bucket: r.bucket.trim().to_string(),
        endpoint: endpoint_of(r),
        prefix: r.prefix.clone(),
        approved: chrono::DateTime::<chrono::Utc>::from(std::time::SystemTime::now()).to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
    });
    write(file, all)
}

/// Forget the approval of `library`'s reference `id` (it was disconnected).
pub fn forget(file: &Path, library: &str, id: &str) -> Result<(), String> {
    let mut all = read(file);
    let before = all.len();
    all.retain(|a| !(a.library == library && a.reference == id));
    if all.len() == before { Ok(()) } else { write(file, all) }
}
