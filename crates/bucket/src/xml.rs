//! The two XML documents this client reads: a ListObjectsV2 page and an error body. Parsed with
//! `craft-xml` (bounded, no DTDs, only the predefined and numeric entities), matched by local name
//! so the S3 namespace (or its absence on other servers) makes no difference.

use craft_xml::{El, Local};

use crate::Error;
use crate::client::{ListPage, ObjectSummary};

/// An ETag without its quotes (and without a weak `W/` prefix).
pub(crate) fn unquote_etag(s: &str) -> String {
    let s = s.trim();
    let s = s.strip_prefix("W/").unwrap_or(s);
    s.trim_matches('"').to_string()
}

fn text(el: &El, name: &str) -> Option<String> {
    el.child(Local(name)).map(|c| c.text().trim().to_string())
}

fn parse(body: &[u8]) -> Result<El, Error> {
    craft_xml::parse(body).map_err(|e| Error::Protocol(format!("bad XML: {e}")))
}

/// A ListObjectsV2 page.
pub(crate) fn list_page(body: &[u8]) -> Result<ListPage, Error> {
    let root = parse(body)?;
    if root.local() != "ListBucketResult" {
        return Err(Error::Protocol(format!("expected ListBucketResult, got {}", root.local())));
    }
    let mut objects = Vec::new();
    for c in root.children(Local("Contents")) {
        let key = text(c, "Key").ok_or_else(|| Error::Protocol("a listed object without a Key".into()))?;
        let size = text(c, "Size").and_then(|s| s.parse::<u64>().ok()).ok_or_else(|| Error::Protocol(format!("no Size for {key}")))?;
        let last_modified =
            text(c, "LastModified").and_then(|s| chrono::DateTime::parse_from_rfc3339(&s).ok()).map(|d| d.with_timezone(&chrono::Utc));
        objects.push(ObjectSummary { key, size, etag: text(c, "ETag").map(|e| unquote_etag(&e)).unwrap_or_default(), last_modified });
    }
    let common_prefixes = root.children(Local("CommonPrefixes")).filter_map(|c| text(c, "Prefix")).collect();
    let truncated = text(&root, "IsTruncated").is_some_and(|t| t.eq_ignore_ascii_case("true"));
    let next_token = if truncated { text(&root, "NextContinuationToken").filter(|t| !t.is_empty()) } else { None };
    if truncated && next_token.is_none() {
        return Err(Error::Protocol("a truncated list without a continuation token".into()));
    }
    Ok(ListPage { objects, common_prefixes, next_token, skipped_keys: 0 })
}

/// The `Code` and `Message` of an error body, when it is one.
pub(crate) fn error_body(body: &[u8]) -> (Option<String>, Option<String>) {
    match parse(body) {
        Ok(root) if root.local() == "Error" => {
            (text(&root, "Code").filter(|s| !s.is_empty()), text(&root, "Message").filter(|s| !s.is_empty()).map(|m| m.chars().take(300).collect()))
        }
        _ => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGE: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<ListBucketResult xmlns="http://s3.amazonaws.com/doc/2006-03-01/">
  <Name>b</Name><Prefix>_rig/</Prefix><KeyCount>3</KeyCount><MaxKeys>2</MaxKeys>
  <IsTruncated>true</IsTruncated><NextContinuationToken>tok/+=</NextContinuationToken>
  <Contents><Key>_rig/a &amp; b &#233;.txt</Key><LastModified>2026-12-01T10:00:00.000Z</LastModified>
    <ETag>&quot;5d41402abc4b2a76b9719d911017c592&quot;</ETag><Size>5</Size><StorageClass>STANDARD</StorageClass></Contents>
  <Contents><Key>_rig/big</Key><ETag>"abc-2"</ETag><Size>12345678901</Size></Contents>
  <CommonPrefixes><Prefix>_rig/sub/</Prefix></CommonPrefixes>
</ListBucketResult>"#;

    #[test]
    fn reads_a_list_page_with_entities_and_the_namespace() {
        let p = list_page(PAGE.as_bytes()).unwrap();
        let keys: Vec<_> = p.objects.iter().map(|o| o.key.as_str()).collect();
        assert_eq!(keys, ["_rig/a & b é.txt", "_rig/big"]);
        assert_eq!(p.objects.first().map(|o| o.etag.as_str()), Some("5d41402abc4b2a76b9719d911017c592"));
        assert!(p.objects.first().is_some_and(|o| o.last_modified.is_some()));
        assert!(p.objects.get(1).is_some_and(|o| o.size > u64::from(u32::MAX) && o.last_modified.is_none()));
        assert_eq!(p.common_prefixes, ["_rig/sub/"]);
        assert_eq!(p.next_token.as_deref(), Some("tok/+="));
    }

    #[test]
    fn the_last_page_has_no_token_and_a_truncated_one_must() {
        let last = PAGE.replace("<IsTruncated>true", "<IsTruncated>false");
        assert_eq!(list_page(last.as_bytes()).unwrap().next_token, None);
        let broken = PAGE.replace("<NextContinuationToken>tok/+=</NextContinuationToken>", "");
        assert!(list_page(broken.as_bytes()).is_err());
        assert!(list_page(b"<Error><Code>X</Code></Error>").is_err());
        assert!(list_page(b"not xml <").is_err());
    }

    #[test]
    fn reads_error_codes_and_ignores_other_bodies() {
        let (code, msg) =
            error_body(b"<?xml version=\"1.0\"?><Error><Code>NoSuchKey</Code><Message>The key &lt;x&gt; does not exist</Message></Error>");
        assert_eq!((code.as_deref(), msg.as_deref()), (Some("NoSuchKey"), Some("The key <x> does not exist")));
        assert_eq!(error_body(b"<html>busy</html>"), (None, None));
        assert_eq!(error_body(b""), (None, None));
        // no external entities: a DTD is not expanded into the message
        let (_, msg) = error_body(b"<!DOCTYPE e [<!ENTITY x \"BOOM\">]><Error><Code>C</Code><Message>&x;</Message></Error>");
        assert!(!msg.unwrap_or_default().contains("BOOM"));
    }

    #[test]
    fn etags_lose_quotes_and_weak_prefix() {
        assert_eq!(unquote_etag("\"abc\""), "abc");
        assert_eq!(unquote_etag("W/\"abc-3\""), "abc-3");
        assert_eq!(unquote_etag("abc"), "abc");
    }
}
