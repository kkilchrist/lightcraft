//! The manifest of a run: one JSON object per upload run listing what it put (or found) in the bucket.

use serde_json::{Value, json};

use crate::Done;

/// The manifest's `format`.
pub const MANIFEST_FORMAT: &str = "lightcraft-upload-manifest";

/// `<prefix>manifests/<UTC time, basic ISO 8601>-<id>.json`.
pub fn manifest_key(prefix: &str, created: chrono::DateTime<chrono::Utc>, id: &str) -> String {
    format!("{prefix}{}{}-{id}.json", crate::MANIFESTS, created.format("%Y%m%dT%H%M%SZ"))
}

/// The manifest's JSON: `{format, version: 1, id, created, files: [{key, name, size, sha256, captured}]}`.
pub fn manifest_json(id: &str, created: chrono::DateTime<chrono::Utc>, files: &[Done]) -> Value {
    let files: Vec<Value> =
        files.iter().map(|d| json!({"key": d.key, "name": d.name, "size": d.size, "sha256": d.sha256, "captured": d.captured})).collect();
    json!({
        "format": MANIFEST_FORMAT,
        "version": 1,
        "id": id,
        "created": created.format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        "files": files,
    })
}
