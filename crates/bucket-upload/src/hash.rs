//! One read of a file for its size and SHA-256 (its object name), and, only when an object can be told by nothing
//! else, one more for its MD5 (what a simple upload's ETag is: [`md5_file`]).

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::Digest;

use crate::UploadError;

/// A file's size and SHA-256 (lower-case hex).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hashed {
    pub size: u64,
    pub sha256: String,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read `path` once for [`Hashed`]. Stops with [`UploadError::Cancelled`] once `cancel` is raised.
pub fn hash_file(path: &Path, cancel: &AtomicBool) -> Result<Hashed, UploadError> {
    let io = |e: std::io::Error| UploadError::Read(format!("{}: {e}", path.display()));
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut sha = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UploadError::Cancelled);
        }
        let n = f.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).unwrap_or_default();
        sha.update(chunk);
        size += n as u64;
    }
    Ok(Hashed { size, sha256: hex(&sha.finalize()) })
}

/// The MD5 (lower-case hex) of the file at `path`, which must still be the content `sha256` names: both are taken from
/// the one read, and a file that hashes otherwise now is an error ([`UploadError::Read`]), never an MD5 of other
/// bytes. Only for comparing with an ETag where nothing better says what an object holds.
pub fn md5_file(path: &Path, sha256: &str, cancel: &AtomicBool) -> Result<String, UploadError> {
    let io = |e: std::io::Error| UploadError::Read(format!("{}: {e}", path.display()));
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut sha = sha2::Sha256::new();
    let mut md5 = md5::Md5::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UploadError::Cancelled);
        }
        let n = f.read(&mut buf).map_err(io)?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).unwrap_or_default();
        sha.update(chunk);
        md5.update(chunk);
    }
    if !hex(&sha.finalize()).eq_ignore_ascii_case(sha256) {
        return Err(UploadError::Read(format!("{}: the file changed since it was hashed", path.display())));
    }
    Ok(hex(&md5.finalize()))
}

/// Copy `src` into the new file `dest` (created, never an existing one), hashing the bytes as they are read: the
/// copy's size and SHA-256, from the one read, whatever happens to `src` meanwhile. Synced before it returns. `progress` is told
/// the bytes copied so far. A cancel stops with [`UploadError::Cancelled`] (the caller removes `dest`).
pub fn copy_hashing(src: &Path, dest: &Path, cancel: &AtomicBool, progress: &dyn Fn(u64)) -> Result<Hashed, UploadError> {
    use std::io::Write;
    let io_src = |e: std::io::Error| UploadError::Read(format!("{}: {e}", src.display()));
    let io_dest = |e: std::io::Error| UploadError::Read(format!("{}: {e}", dest.display()));
    if !std::fs::metadata(src).map_err(io_src)?.is_file() {
        return Err(UploadError::Read(format!("{}: not a file", src.display())));
    }
    let mut from = std::fs::File::open(src).map_err(io_src)?;
    let mut to = std::fs::OpenOptions::new().write(true).create_new(true).open(dest).map_err(io_dest)?;
    let mut sha = sha2::Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    let mut size = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(UploadError::Cancelled);
        }
        let n = from.read(&mut buf).map_err(io_src)?;
        if n == 0 {
            break;
        }
        let chunk = buf.get(..n).unwrap_or_default();
        sha.update(chunk);
        to.write_all(chunk).map_err(io_dest)?;
        size += n as u64;
        progress(size);
    }
    to.sync_all().map_err(io_dest)?;
    Ok(Hashed { size, sha256: hex(&sha.finalize()) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests_are_those_of_the_bytes() {
        let dir = std::env::temp_dir().join(format!("lc-upload-hash-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("abc");
        std::fs::write(&p, b"abc").unwrap();
        let h = hash_file(&p, &AtomicBool::new(false)).unwrap();
        assert_eq!(h.size, 3);
        assert_eq!(h.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(md5_file(&p, &h.sha256, &AtomicBool::new(false)).as_deref(), Ok("900150983cd24fb0d6963f7d28e17f72"));
        assert!(matches!(md5_file(&p, &"0".repeat(64), &AtomicBool::new(false)), Err(UploadError::Read(_))), "other content than was hashed");
        assert_eq!(hash_file(&p, &AtomicBool::new(true)), Err(UploadError::Cancelled));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
