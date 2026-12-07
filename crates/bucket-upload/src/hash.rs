//! One read of a file for its size, SHA-256 (its object name) and MD5 (what a simple upload's ETag is).

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::Digest;

use crate::UploadError;

/// A file's size and digests, in lower-case hex.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hashed {
    pub size: u64,
    pub sha256: String,
    pub md5: String,
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Read `path` once for [`Hashed`]. Stops with [`UploadError::Cancelled`] once `cancel` is raised.
pub fn hash_file(path: &Path, cancel: &AtomicBool) -> Result<Hashed, UploadError> {
    let io = |e: std::io::Error| UploadError::Read(format!("{}: {e}", path.display()));
    let mut f = std::fs::File::open(path).map_err(io)?;
    let mut sha = sha2::Sha256::new();
    let mut md5 = md5::Md5::new();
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
        md5.update(chunk);
        size += n as u64;
    }
    Ok(Hashed { size, sha256: hex(&sha.finalize()), md5: hex(&md5.finalize()) })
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
        assert_eq!(h.md5, "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hash_file(&p, &AtomicBool::new(true)), Err(UploadError::Cancelled));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
