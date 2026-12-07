//! Why one file (or the manifest) wasn't put in the bucket.

/// Why one file (or the manifest) wasn't put in the bucket. The text never holds a credential.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UploadError {
    /// The local file could not be read.
    Read(String),
    /// The file's content isn't the one its object name was made from (it changed since it was hashed).
    ContentChanged { expected: String, actual: String },
    /// The file is no longer the bytes that were hashed (its size changed, or the bucket refused the upload because
    /// the body wasn't the SHA-256 it was sent with): nothing was stored. Trying again can't help.
    Damaged { key: String, what: String },
    /// An object with this name is in the bucket with another size or MD5. It is never replaced.
    Conflict { key: String, what: String },
    /// After the upload the bucket doesn't report what was sent.
    Verify { key: String, what: String },
    /// The bucket refused the request or could not be reached.
    Bucket { key: String, error: lightcraft_bucket::Error },
    /// The cancel flag was raised.
    Cancelled,
    /// The uploader can't be used this way.
    Config(String),
}

impl UploadError {
    pub(crate) fn bucket(key: &str, error: lightcraft_bucket::Error) -> UploadError {
        match error {
            lightcraft_bucket::Error::Cancelled => UploadError::Cancelled,
            error => UploadError::Bucket { key: key.to_string(), error },
        }
    }
}

impl std::fmt::Display for UploadError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UploadError::Read(e) => write!(f, "{e}"),
            UploadError::ContentChanged { expected, actual } => {
                write!(f, "the file changed: its SHA-256 is {actual}, its object is named after {expected}")
            }
            UploadError::Damaged { key, what } => {
                write!(f, "{key}: the file to upload is damaged: it is no longer the content that was hashed ({what}); nothing was uploaded")
            }
            UploadError::Conflict { key, what } => write!(f, "{key} is already in the bucket with {what}; it is never replaced"),
            UploadError::Verify { key, what } => write!(f, "{key}: the upload could not be verified ({what})"),
            UploadError::Bucket { key, error } => write!(f, "{key}: {error}"),
            UploadError::Cancelled => write!(f, "cancelled"),
            UploadError::Config(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for UploadError {}
