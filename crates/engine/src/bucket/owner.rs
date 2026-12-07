//! Whether the process that made a temporary file is still running, without asking the system about processes: each
//! process holds an advisory lock on `<dir>/<token>.owner` for as long as it runs (the system releases it when the
//! process ends, however it ends), and names its temporary files in `dir` after its token. A file whose owner's lock
//! can be taken belongs to a process that is gone; one whose owner file is missing is judged by its age alone.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

/// This process's token: `<pid>-<start, ns since 1970>` (a pid used again later has another start).
pub(crate) fn token() -> &'static str {
    static T: OnceLock<String> = OnceLock::new();
    T.get_or_init(|| {
        let ns = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
        format!("{}-{ns}", std::process::id())
    })
}

/// The owner files this process holds, by folder (kept open, so locked, until the process ends).
fn held() -> &'static Mutex<HashMap<PathBuf, std::fs::File>> {
    static H: OnceLock<Mutex<HashMap<PathBuf, std::fs::File>>> = OnceLock::new();
    H.get_or_init(Default::default)
}

/// Hold this process's owner file in `dir` (made when missing): this process's token, for naming its temporary files
/// there. An error when the file can't be made or locked (the caller then names nothing after it).
pub(crate) fn hold(dir: &Path) -> Result<&'static str, String> {
    let mut h = held().lock().unwrap_or_else(PoisonError::into_inner);
    let path = dir.join(format!("{}.owner", token()));
    if let Some(f) = h.get(dir) {
        // (still ours: the file may have been removed by hand meanwhile; made again then)
        if same_file(f, &path) {
            return Ok(token());
        }
    }
    let f = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.try_lock().map_err(|e| format!("{}: {e}", path.display()))?;
    h.insert(dir.to_path_buf(), f);
    Ok(token())
}

/// Whether the owner `token` of a temporary file in `dir` is running: `Some(false)` when its owner file is there and
/// unlocked (removed then: it is gone for good), `None` when there is no owner file.
pub(crate) fn alive(dir: &Path, token: &str) -> Option<bool> {
    let path = dir.join(format!("{token}.owner"));
    let f = std::fs::OpenOptions::new().write(true).open(&path).ok()?;
    match f.try_lock() {
        Ok(()) => {
            let _ = std::fs::remove_file(&path);
            let _ = f.unlock();
            Some(false)
        }
        Err(std::fs::TryLockError::WouldBlock) => Some(true),
        // (can't tell: taken as running, nothing is removed)
        Err(std::fs::TryLockError::Error(_)) => Some(true),
    }
}

/// The token at the start of a temporary file's name `<pid>-<ns>-…` (`None` for a name of another form).
pub(crate) fn token_of(name: &str) -> Option<&str> {
    let mut parts = name.splitn(3, '-');
    let (pid, ns) = (parts.next()?, parts.next()?);
    let ok = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    (ok(pid) && ok(ns)).then(|| &name[..pid.len() + 1 + ns.len()])
}

/// Whether the open file `f` is the file at `path` now (not one removed and made again under that name).
pub(crate) fn same_file(f: &std::fs::File, path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (f.metadata(), std::fs::metadata(path)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        // (an open file can't be removed there)
        let _ = f;
        path.exists()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_running_owner_is_alive_and_a_gone_one_is_not() {
        let d = std::env::temp_dir().join(format!("lc-owner-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let t = hold(&d).unwrap();
        assert_eq!(alive(&d, t), Some(true), "this process holds its own");
        assert_eq!(token_of(&format!("{t}-7.partial")), Some(t));
        assert_eq!(token_of("adopt-1-2.partial"), None);
        // a process that ended: its file is there, unlocked
        std::fs::write(d.join("1-2.owner"), b"").unwrap();
        assert_eq!(alive(&d, "1-2"), Some(false));
        assert!(!d.join("1-2.owner").exists());
        assert_eq!(alive(&d, "3-4"), None, "no owner file: can't tell");
        let _ = std::fs::remove_dir_all(&d);
    }
}
