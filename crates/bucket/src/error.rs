//! Why a request failed.

/// Why a request failed. `Offline` (the bucket can't be reached) is kept apart from `NotFound` (the
/// bucket answered: no such object), so a caller can tell "unreachable" from "missing".
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The bucket answered: there is no such object (HTTP 404).
    NotFound { key: String },
    /// The key may not do this (HTTP 401/403), with the service's error code (`AccessDenied`,
    /// `SignatureDoesNotMatch`, `InvalidAccessKeyId`…).
    AccessDenied { code: Option<String>, message: Option<String> },
    /// A condition failed (HTTP 412): the object changed (`If-Match`) or already exists
    /// (`If-None-Match: *`).
    PreconditionFailed { code: Option<String> },
    /// The bucket could not be reached: name lookup or connecting failed, or the server stopped
    /// answering for longer than the timeout.
    Offline(String),
    /// The connection broke during a request (reset, closed early, truncated).
    Connection(String),
    /// The cancel flag was raised.
    Cancelled,
    /// Any other HTTP error, with the service's error code and message from the XML body.
    Http { status: u16, code: Option<String>, message: Option<String> },
    /// The response was not what the request asked for (wrong range, bad XML…).
    Protocol(String),
    /// A local file could not be read or written.
    Io(String),
    /// The local file to upload is not the content its SHA-256 says (it changed since it was hashed): found while
    /// its bytes were read to be sent, before the last of them went, so no complete object was sent.
    Damaged(String),
    /// The profile or an argument can't be used.
    Config(String),
}

impl Error {
    /// Whether a bounded retry may help (5xx, 429, a broken connection).
    pub(crate) fn retryable(&self) -> bool {
        match self {
            Error::Http { status, .. } => *status >= 500 || *status == 429,
            Error::Connection(_) => true,
            _ => false,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let detail = |code: &Option<String>, message: &Option<String>| match (code, message) {
            (Some(c), Some(m)) => format!(" ({c}: {m})"),
            (Some(c), None) => format!(" ({c})"),
            (None, Some(m)) => format!(" ({m})"),
            (None, None) => String::new(),
        };
        match self {
            Error::NotFound { key } => write!(f, "no object {key}"),
            Error::AccessDenied { code, message } => write!(f, "access denied{}", detail(code, message)),
            Error::PreconditionFailed { code } => write!(f, "precondition failed{}", detail(code, &None)),
            Error::Offline(e) => write!(f, "the bucket can't be reached: {e}"),
            Error::Connection(e) => write!(f, "the connection broke: {e}"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::Http { status, code, message } => write!(f, "HTTP {status}{}", detail(code, message)),
            Error::Protocol(e) => write!(f, "unexpected response: {e}"),
            Error::Io(e) => write!(f, "{e}"),
            Error::Damaged(e) => write!(f, "{e}"),
            Error::Config(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}
