//! The uploader: copies local originals into a bucket the user owns, under names made from their content, and
//! checks that the bucket holds what was sent.
//!
//! - Names ([`object_key`]): `<prefix>originals/<first 2 hex>/<sha256 hex>.<extension, lower case>`. The same bytes
//!   always get the same name, so uploading a file twice, from any machine, makes one object.
//! - Never overwrite, never delete: before an upload the object is looked up with the read client (`HEAD`); one
//!   that is there with the same size (and MD5, when its ETag is one) is the same file and is `skipped`. Where the
//!   provider supports it ([`lightcraft_bucket::Capabilities::conditional_put`]: S3, R2) the upload also carries
//!   `If-None-Match: *`; Backblaze B2 answers that with 501, so it is never sent there.
//! - Verify: after each upload the object is looked up again with the read client; its size must be the file's,
//!   and the service's own SHA-256 of it, where it keeps one, the file's (the upload carries `x-amz-checksum-sha256`
//!   where [`lightcraft_bucket::Capabilities::checksum_sha256_put`]: S3, R2); else its ETag, when it is an MD5 (a
//!   simple upload on all three services), the file's MD5.
//! - Metadata ([`object_metadata`]): the original file name (percent-encoded outside printable ASCII), the
//!   capture date when given, the SHA-256.
//! - A manifest per run ([`manifest_key`], written last, never over another): every file's key, name, size,
//!   SHA-256 and capture date.
//! - Bounded parallelism (default 4), progress, a cancel flag, an error per file ([`UploadError`]) and the client's
//!   request counters under the labels [`LABEL`] and [`VERIFY_LABEL`].
//!
//! Errors and progress never carry a credential: the client never puts one in its errors, and nothing here reads
//! the credentials.
//!
//! Native only: on wasm32 this crate is empty.

#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod error;
mod hash;
mod manifest;
mod names;
mod upload;

pub use error::UploadError;
pub use hash::{Hashed, copy_hashing, hash_file, md5_file};
pub use manifest::{MANIFEST_FORMAT, manifest_json, manifest_key};
pub use names::{MANIFESTS, ORIGINALS, content_type, extension_of, is_md5_etag, object_key, object_metadata, percent_encode, sha256_of_key};
pub use upload::{Check, Done, LABEL, Options, Outcome, Progress, READ_BACK_LIMIT, Reader, Report, Source, Uploader, VERIFY_LABEL, Writer};
