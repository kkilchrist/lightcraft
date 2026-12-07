//! What belongs to this computer rather than to a library: the folder for the bucket files that are this machine's
//! (its settings, the references it approved, the originals waiting for their upload) and the cache of originals'
//! size limit. A library is a folder that is copied and shared, so none of this is ever read from one.
//!
//! The folder ([`machine_dir`]) is LightCraft's settings folder ([`crate::config::config_dir`]) unless the host chose
//! another ([`crate::Session::bucket_machine_dir`]); a host that chose only the cache's folder
//! ([`crate::Session::bucket_cache_dir`]: tests, an embedding app) gets `bucket-machine` beside it, so it never
//! touches this computer's real files.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The environment variable that sets the cache of originals' limit on this machine, in MB (over its settings file).
pub const CACHE_MB_ENV: &str = "LIGHTCRAFT_BUCKET_CACHE_MB";

/// The settings file's name in the machine folder.
pub const SETTINGS: &str = "bucket-settings.json";

/// The machine folder, and whether a host chose it (then environment variables that would point elsewhere are
/// ignored: a test never reaches the machine's real folders).
pub fn machine_dir(host_machine: Option<&Path>, host_cache: Option<&Path>) -> (Option<PathBuf>, bool) {
    if let Some(d) = host_machine {
        return (Some(d.to_path_buf()), true);
    }
    if let Some(c) = host_cache {
        return (Some(c.parent().unwrap_or(c).join("bucket-machine")), true);
    }
    (crate::config::config_dir(), false)
}

/// What `bucket-settings.json` holds.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct Settings {
    /// The cache of originals' limit, in MB (`None`: the default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_mb: Option<u64>,
    /// The largest original a grid thumbnail may download whole, in MB (`None`: the default; 0: never).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_download_mb: Option<u64>,
    /// What grid thumbnails may download whole in one session, in MB (`None`: the default; 0: nothing).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thumbnail_budget_mb: Option<u64>,
}

/// What grid thumbnails may download whole in one session on this machine, in MB: the settings file's, else
/// [`super::store::DEFAULT_THUMBNAIL_BUDGET_MB`].
pub fn thumbnail_budget_mb(dir: Option<&Path>) -> (u64, LimitFrom) {
    match dir.map(read_settings).and_then(|s| s.thumbnail_budget_mb) {
        Some(mb) => (mb, LimitFrom::Settings),
        None => (super::store::DEFAULT_THUMBNAIL_BUDGET_MB, LimitFrom::Default),
    }
}

/// The largest original a grid thumbnail may download whole on this machine, in MB: the settings file's, else
/// [`super::store::DEFAULT_THUMBNAIL_DOWNLOAD_MB`].
pub fn thumbnail_download_mb(dir: Option<&Path>) -> (u64, LimitFrom) {
    match dir.map(read_settings).and_then(|s| s.thumbnail_download_mb) {
        Some(mb) => (mb, LimitFrom::Settings),
        None => (super::store::DEFAULT_THUMBNAIL_DOWNLOAD_MB, LimitFrom::Default),
    }
}

/// The settings in `dir` (a missing or unreadable file reads as none, logged).
pub fn read_settings(dir: &Path) -> Settings {
    let file = dir.join(SETTINGS);
    match std::fs::read(&file) {
        Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
            log::warn!("{}: unreadable ({e}); using the defaults", file.display());
            Settings::default()
        }),
        Err(_) => Settings::default(),
    }
}

/// Write `settings` into `dir` (created), atomically.
pub fn write_settings(dir: &Path, settings: &Settings) -> Result<(), String> {
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let bytes = serde_json::to_vec_pretty(settings).map_err(|e| e.to_string())?;
    lightcraft_catalog::safe_file::write_atomic(&dir.join(SETTINGS), &bytes).map_err(|e| format!("{}: {e}", dir.join(SETTINGS).display()))
}

/// Where the cache limit in effect comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum LimitFrom {
    /// `$LIGHTCRAFT_BUCKET_CACHE_MB`.
    Env,
    /// `bucket-settings.json` (`bucket.cache {limitMb}`).
    Settings,
    Default,
}

/// The cache limit on this machine, in MB, and where it comes from: `$LIGHTCRAFT_BUCKET_CACHE_MB` (unless the host
/// chose the machine folder), else the settings file, else [`super::cache::DEFAULT_LIMIT_MB`].
pub fn cache_limit_mb(dir: Option<&Path>, host: bool) -> (u64, LimitFrom) {
    let env = (!host).then(|| std::env::var(CACHE_MB_ENV).ok()).flatten().and_then(|v| v.trim().parse::<u64>().ok());
    if let Some(mb) = env {
        return (mb, LimitFrom::Env);
    }
    match dir.map(read_settings).and_then(|s| s.cache_mb) {
        Some(mb) => (mb, LimitFrom::Settings),
        None => (super::cache::DEFAULT_LIMIT_MB, LimitFrom::Default),
    }
}

/// Why `dir` (a folder this computer keeps bucket files in) must not be made now, when it doesn't exist: it is on a
/// drive that isn't connected. Making it would put a fresh, empty folder on the system disk at the drive's mount
/// point, and what the real folder holds would look gone. `None` when `dir` exists or its drive is there.
pub fn missing_volume(dir: &Path) -> Option<String> {
    if std::fs::symlink_metadata(dir).is_ok() {
        return None;
    }
    // the nearest folder that exists, and the first missing one under it
    let mut missing = dir;
    let mut at = dir.parent();
    while let Some(p) = at {
        if std::fs::symlink_metadata(p).is_ok() {
            break;
        }
        missing = p;
        at = p.parent();
    }
    let existing = at?;
    let mounts_under = |p: &Path| -> bool {
        let s = p.to_string_lossy();
        let s = s.trim_end_matches('/');
        // a folder whose children are drives (`/Volumes`, `/mnt`, `/media` and `/media/<user>`, `/run/media/<user>`)
        let depth = s.matches('/').count();
        matches!(s, "/Volumes" | "/media" | "/mnt" | "/run/media")
            || (s.starts_with("/media/") && depth == 2)
            || (s.starts_with("/run/media/") && depth == 3)
    };
    if mounts_under(existing) {
        return Some(format!("{}: the drive {} isn't connected", dir.display(), missing.display()));
    }
    #[cfg(windows)]
    {
        let root: PathBuf = dir.components().take(1).collect();
        if std::fs::metadata(&root).is_err() {
            return Some(format!("{}: the drive {} isn't connected", dir.display(), root.display()));
        }
    }
    None
}
