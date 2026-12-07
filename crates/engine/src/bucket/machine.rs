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
