//! A small, blocking client for S3-compatible object storage: AWS S3, Backblaze B2 (its S3 API) and
//! Cloudflare R2, or any other server that speaks the same protocol.
//!
//! - [`Profile`] says where a bucket is and how to sign for it; [`load_profile`] reads one from an
//!   INI-like credentials file and [`save_profile`] adds one to it. [`Provider`] and [`Capabilities`] describe what each service can do.
//! - [`Client`] lists, reads (whole objects to a file, or byte ranges into memory), checks
//!   (`HEAD`) and writes objects. Every request is signed with AWS Signature Version 4
//!   ([`sigv4`]). There is deliberately no delete.
//! - [`Counters`] keeps request counts, bytes and wall time per operation and per caller label.
//!
//! Everything runs on the caller's thread with blocking sockets: no async runtime. The HTTP/1.1
//! client is this crate's own (`http`): rustls with the RustCrypto provider and the Mozilla roots,
//! keep-alive with a small per-host connection pool, connect and idle timeouts and a cancel flag.
//!
//! Self-contained on purpose (no LightCraft types): it is meant to move out of this repository.
//!
//! Native only: on wasm32 this crate is empty.

#![cfg(not(target_arch = "wasm32"))]
#![forbid(unsafe_code)]
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

mod checksum;
mod client;
mod counters;
mod error;
mod http;
mod profile;
mod save;
pub mod sigv4;
mod xml;

pub use checksum::{
    CHECKSUM_MODE, CHECKSUM_MODE_ENABLED, CHECKSUM_SHA256, CHECKSUM_TYPE, ContentSha256, METADATA_SHA256, Sha256Claim, Sha256Source, content_sha256,
    is_sha256_hex, sha256_base64,
};
pub use client::{
    Client, Config, GetOptions, ListPage, ObjectMeta, ObjectSummary, PutOptions, PutResult, check_profile, valid_bucket_name, valid_key,
};
pub use counters::{Counters, LabelGuard, OpKind, Record, Snapshot};
pub use error::Error;
pub use profile::{
    AddressingStyle, Capabilities, Credentials, DEFAULT_CREDENTIALS_PATH, Profile, Provider, Secret, b2_endpoint, default_credentials_path,
    load_profile, parse_credentials, profile_names, r2_endpoint, typed_endpoint,
};
pub use save::{IfTaken, profile_name_from, save_profile, with_profile};
