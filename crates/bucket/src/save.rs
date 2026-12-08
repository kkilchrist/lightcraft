//! Writing a profile into the credentials file ([`save_profile`]): one `[name]` section is added or replaced and every
//! other byte of the file is kept; the file is written whole beside itself and renamed into place, readable by its
//! owner only.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::profile::{AddressingStyle, Profile, Provider, parse_credentials, profile_names};
use crate::{Error, Secret};

/// What [`save_profile`] does when the file already has a section of the name asked for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IfTaken {
    /// Refuse: the file is left as it is.
    Refuse,
    /// Save under the next free name instead: `name-2`, `name-3`…
    Rename,
    /// Replace that section's settings with the new ones.
    Replace,
}

/// A section name made from `text` (a connection's name, say): lower-case letters, digits, `-`, `_` and `.`, anything
/// else a `-`, at most 64 characters, `bucket` when nothing is left.
pub fn profile_name_from(text: &str) -> String {
    let kept: String = text
        .trim()
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .map(|c| if c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.') { c } else { '-' })
        .take(64)
        .collect();
    let kept = kept.trim_matches('-');
    if kept.is_empty() { "bucket".to_string() } else { kept.to_string() }
}

/// Why `value` can't be a setting's value: the file is read line by line and a value is trimmed.
fn unwritable(value: &str) -> bool {
    value.is_empty() || value.trim() != value || value.chars().any(char::is_control)
}

/// The section of `profile` as the file holds it. The addressing is written only when it isn't the provider's own.
fn section(name: &str, profile: &Profile, secret: &Secret) -> String {
    let mut out = format!("[{name}]\nprovider = {}\n", profile.provider.name());
    let mut line = |key: &str, value: &str| {
        out.push_str(key);
        out.push_str(" = ");
        out.push_str(value);
        out.push('\n');
    };
    if let Some(endpoint) = &profile.endpoint {
        line("endpoint", endpoint);
    }
    line("region", &profile.region);
    line("bucket", &profile.bucket);
    if let Some(prefix) = &profile.prefix {
        line("prefix", prefix);
    }
    let default = if profile.provider == Provider::S3 { AddressingStyle::VirtualHosted } else { AddressingStyle::Path };
    if profile.addressing != default {
        line("addressing", if profile.addressing == AddressingStyle::Path { "path" } else { "virtual" });
    }
    line("key_id", &profile.credentials.key_id);
    line("secret", secret.expose());
    out
}

/// The name of the section a line opens, as the reader takes it.
fn header(line: &str) -> Option<&str> {
    line.trim().strip_prefix('[').and_then(|l| l.strip_suffix(']')).map(str::trim)
}

/// Where the first section `name` is in `text`: from its `[name]` line to the end of its last setting (the blank
/// lines and comments after that stay with what follows).
fn span(text: &str, name: &str) -> Option<(usize, usize)> {
    let mut at = 0;
    let mut found: Option<(usize, usize)> = None;
    for raw in text.split_inclusive('\n') {
        let end = at + raw.len();
        let line = raw.trim();
        match (header(raw), &mut found) {
            (Some(n), None) if n == name => found = Some((at, end)),
            (Some(_), Some(_)) => break,
            (None, Some((_, last))) if !line.is_empty() && !line.starts_with('#') && !line.starts_with(';') => *last = end,
            _ => {}
        }
        at = end;
    }
    found
}

/// `text` (a credentials file's) with `profile` as section `name`, and the name it was given. Every other byte of
/// `text` is kept. Refused, without a value in the message: a file that can't be read as it is, a name or a value the
/// file can't hold (empty, with a line break, with white space around it), and a profile that would not read back as
/// it was given.
pub fn with_profile(text: &str, name: &str, profile: &Profile, if_taken: IfTaken) -> Result<(String, String), Error> {
    let name = name.trim();
    if unwritable(name) || name.contains(['[', ']']) || name.starts_with(['#', ';']) {
        return Err(Error::Config("the profile's name can't be written to the credentials file".into()));
    }
    let optional = [profile.endpoint.as_deref(), profile.prefix.as_deref()];
    let values = [Some(profile.region.as_str()), Some(profile.bucket.as_str()), Some(profile.credentials.key_id.as_str())];
    if values.iter().chain(&optional).flatten().any(|v| unwritable(v)) {
        return Err(Error::Config(format!("profile [{name}]: a setting is empty, or has a line break or white space around it")));
    }
    if unwritable(profile.credentials.secret.expose()) {
        return Err(Error::Config(format!("profile [{name}]: the secret is empty, or has a line break or white space around it")));
    }
    // (a file that can't be read is not added to: the new profile couldn't be read from it either)
    let taken = profile_names(text)?;
    let free = |n: &str| !taken.iter().any(|t| t == n);
    let name = match if_taken {
        _ if free(name) => name.to_string(),
        IfTaken::Replace => name.to_string(),
        IfTaken::Refuse => return Err(Error::Config(format!("the credentials file already has a profile [{name}]"))),
        IfTaken::Rename => (2u32..).map(|n| format!("{name}-{n}")).find(|n| free(n)).unwrap_or_default(),
    };
    let new = section(&name, profile, &profile.credentials.secret);
    let out = match span(text, &name) {
        Some((from, to)) => {
            let mut out = String::with_capacity(text.len() + new.len());
            out.push_str(&text[..from]);
            // (the last setting of a file that doesn't end in a line break)
            out.push_str(if text[from..to].ends_with('\n') { &new } else { new.trim_end_matches('\n') });
            out.push_str(&text[to..]);
            out
        }
        None => {
            let mut out = String::with_capacity(text.len() + new.len() + 2);
            out.push_str(text);
            if !out.is_empty() && !out.ends_with('\n') {
                out.push('\n');
            }
            if !out.is_empty() && !out.ends_with("\n\n") {
                out.push('\n');
            }
            out.push_str(&new);
            out
        }
    };
    // what is written is what will be read
    if parse_credentials(&out, &name)? != *profile {
        return Err(Error::Config(format!("profile [{name}] would not be read back from the credentials file as it was given")));
    }
    Ok((out, name))
}

/// A file beside `target` to write its new contents into, made for its owner alone from the start.
fn temp_beside(target: &Path) -> Result<(std::fs::File, PathBuf), std::io::Error> {
    static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    let dir = target.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let file_name = target.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut last = None;
    for _ in 0..16 {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let temp = dir.join(format!(".{file_name}.{}-{n}.tmp", std::process::id()));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        match options.open(&temp) {
            Ok(file) => return Ok((file, temp)),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no temporary file")))
}

/// Save `profile` as section `name` of the credentials file at `path` ([`with_profile`]), and answer the name it was
/// saved under. The file and its folder are made when they aren't there. The new contents are written to a file
/// beside it, created readable and writable by its owner only (mode 0600 on Unix, whatever the old file's was), and
/// renamed over it: a reader sees the old file or the new one, never a part. Errors name the file, never a value.
pub fn save_profile(path: &Path, name: &str, profile: &Profile, if_taken: IfTaken) -> Result<String, Error> {
    let io = |e: std::io::Error| Error::Io(format!("{}: {e}", path.display()));
    // (a link to the file is followed: the file it names is the one replaced)
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let old = match std::fs::read(&target) {
        Ok(bytes) => String::from_utf8(bytes).map_err(|_| Error::Config(format!("{}: not UTF-8 text", path.display())))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(io(e)),
    };
    let (text, name) = with_profile(&old, name, profile, if_taken)?;
    if let Some(dir) = target.parent().filter(|d| !d.as_os_str().is_empty()) {
        std::fs::create_dir_all(dir).map_err(io)?;
    }
    let (mut file, temp) = temp_beside(&target).map_err(io)?;
    let written = file.write_all(text.as_bytes()).and_then(|()| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|()| std::fs::rename(&temp, &target)) {
        let _ = std::fs::remove_file(&temp);
        return Err(io(e));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Credentials;

    const SECRET: &str = "typed+not/a=secret#1";

    fn r2() -> Profile {
        let credentials = Credentials { key_id: "TYPED-NOT-A-KEY".into(), secret: Secret::new(SECRET) };
        Profile::new(Provider::R2, Some("https://0123456789abcdef0123456789abcdef.r2.cloudflarestorage.com".into()), "", "my-photos", credentials)
    }

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("lc-bucket-save-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn a_saved_profile_reads_back_for_each_provider_and_setting() {
        let key = || Credentials { key_id: "TYPED-NOT-A-KEY".into(), secret: Secret::new(SECRET) };
        let mut other = Profile::new(Provider::Other, Some("http://127.0.0.1:9000".into()), "us-east-1", "my-photos", key());
        other.addressing = AddressingStyle::Path;
        let mut s3 = Profile::new(Provider::S3, None, "eu-west-1", "my-photos.2026", key());
        s3.prefix = Some("shoots/".into());
        let mut s3_path = s3.clone();
        s3_path.addressing = AddressingStyle::Path;
        let b2 = Profile::new(Provider::B2, Some("https://s3.us-west-004.backblazeb2.com".into()), "us-west-004", "my-photos", key());
        let mut text = String::new();
        for (i, p) in [r2(), other, s3, s3_path, b2].iter().enumerate() {
            let (next, name) = with_profile(&text, &format!("p{i}"), p, IfTaken::Refuse).unwrap();
            assert_eq!(parse_credentials(&next, &name).unwrap(), *p, "{name}");
            text = next;
        }
        assert_eq!(profile_names(&text).unwrap().len(), 5, "each is its own section");
    }

    #[test]
    fn every_other_byte_of_the_file_survives_an_added_section() {
        let old = "# my keys\r\n[s3-read]\nprovider = s3\nregion = us-west-2\nbucket = bucket-1\nkey_id = k\nsecret = se#cr=et\n\n; kept\n   # and this, with no line break after it";
        let (new, name) = with_profile(old, "photos", &r2(), IfTaken::Refuse).unwrap();
        assert_eq!(name, "photos");
        assert!(new.starts_with(old), "the file as it was, then the section");
        assert_eq!(profile_names(&new).unwrap(), ["s3-read", "photos"]);
        assert_eq!(parse_credentials(&new, "s3-read").unwrap(), parse_credentials(old, "s3-read").unwrap());
        assert_eq!(parse_credentials(&new, "photos").unwrap(), r2());
    }

    #[test]
    fn a_name_that_is_taken_is_never_overwritten_unless_asked() {
        let (one, _) = with_profile("", "photos", &r2(), IfTaken::Refuse).unwrap();
        let mut second = r2();
        second.bucket = "other-photos".into();
        // refused: the message names the profile and nothing of it
        let e = with_profile(&one, "photos", &second, IfTaken::Refuse).unwrap_err().to_string();
        assert!(e.contains("[photos]") && !e.contains(SECRET) && !e.contains("TYPED-NOT-A-KEY"), "{e}");
        // the next free name: the first section is as it was
        let (two, name) = with_profile(&one, "photos", &second, IfTaken::Rename).unwrap();
        assert_eq!(name, "photos-2");
        assert!(two.starts_with(&one));
        assert_eq!(parse_credentials(&two, "photos").unwrap(), r2());
        let (three, name) = with_profile(&two, "photos", &second, IfTaken::Rename).unwrap();
        assert_eq!(name, "photos-3");
        assert_eq!(profile_names(&three).unwrap(), ["photos", "photos-2", "photos-3"]);
    }

    #[test]
    fn replacing_a_section_keeps_what_is_around_it() {
        let before = "# top\n[a]\nprovider = s3\nregion = x\nbucket = bucket-a\nkey_id = k\nsecret = s\n";
        let after = "\n# about z\n[z]\nprovider = s3\nregion = x\nbucket = bucket-z\nkey_id = k\nsecret = s\n";
        let (mid, _) = with_profile("", "photos", &r2(), IfTaken::Refuse).unwrap();
        let old = format!("{before}{mid}{after}");
        let mut changed = r2();
        changed.bucket = "other-photos".into();
        let (new, name) = with_profile(&old, "photos", &changed, IfTaken::Replace).unwrap();
        assert_eq!(name, "photos");
        assert!(new.starts_with(before) && new.ends_with(after), "{new:?}");
        assert_eq!(profile_names(&new).unwrap(), ["a", "photos", "z"]);
        assert_eq!(parse_credentials(&new, "photos").unwrap(), changed);
        // the last section of a file without a final line break
        let (new, _) = with_profile(mid.trim_end(), "photos", &changed, IfTaken::Replace).unwrap();
        assert_eq!(parse_credentials(&new, "photos").unwrap(), changed);
        assert_eq!(profile_names(&new).unwrap(), ["photos"]);
    }

    #[test]
    fn what_the_file_cannot_hold_is_refused_without_quoting_it() {
        let with = |f: &dyn Fn(&mut Profile)| {
            let mut p = r2();
            f(&mut p);
            with_profile("", "photos", &p, IfTaken::Refuse)
        };
        let refused = [
            with(&|p| p.credentials.secret = Secret::new("line\nsecret = other")),
            with(&|p| p.credentials.secret = Secret::new(" padded-secret ")),
            with(&|p| p.credentials.secret = Secret::new("")),
            with(&|p| p.credentials.key_id = "key\n[other]".into()),
            with(&|p| p.bucket = "My Photos".into()),
            with(&|p| p.endpoint = Some("https://host\r\nbucket = x".into())),
            with_profile("", "a]\n[b", &r2(), IfTaken::Refuse),
            with_profile("", "", &r2(), IfTaken::Refuse),
            // a file that can't be read isn't added to
            with_profile("not a setting\n", "photos", &r2(), IfTaken::Refuse),
        ];
        for r in refused {
            let e = r.unwrap_err().to_string();
            assert!(!e.contains("padded-secret") && !e.contains("other") && !e.contains(SECRET), "{e}");
        }
    }

    #[test]
    fn a_name_is_made_of_what_a_section_name_can_be() {
        assert_eq!(profile_name_from("photos"), "photos");
        assert_eq!(profile_name_from("  My Photos [2026]! "), "my-photos--2026");
        assert_eq!(profile_name_from("#;[]"), "bucket");
        assert_eq!(profile_name_from(&"a".repeat(200)).len(), 64);
        // and a profile saved under it is found under it
        let name = profile_name_from("My Photos [2026]");
        let (text, saved) = with_profile("", &name, &r2(), IfTaken::Refuse).unwrap();
        assert_eq!(profile_names(&text).unwrap(), [saved]);
    }

    #[test]
    fn the_file_and_its_folder_are_made_and_the_file_is_its_owners_alone() {
        let dir = temp("new");
        let file = dir.join("deeper").join("bucket-credentials");
        assert_eq!(save_profile(&file, "photos", &r2(), IfTaken::Rename).unwrap(), "photos");
        assert_eq!(crate::load_profile(Some(&file), "photos").unwrap(), r2());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // nothing is left beside it
        let left: Vec<_> = std::fs::read_dir(file.parent().unwrap()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["bucket-credentials"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn saving_into_a_file_others_could_read_leaves_it_its_owners_alone_with_the_rest_kept() {
        let dir = temp("old");
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("credentials");
        let old = "# by hand\n[s3-read]\nprovider = s3\nregion = us-west-2\nbucket = bucket-1\nkey_id = k\nsecret = s\n";
        std::fs::write(&file, old).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        assert_eq!(save_profile(&file, "s3-read", &r2(), IfTaken::Rename).unwrap(), "s3-read-2", "the section there is not overwritten");
        let new = std::fs::read_to_string(&file).unwrap();
        assert!(new.starts_with(old));
        assert_eq!(crate::load_profile(Some(&file), "s3-read-2").unwrap(), r2());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // refused: the file is as it was, byte for byte
        assert!(save_profile(&file, "s3-read", &r2(), IfTaken::Refuse).is_err());
        assert_eq!(std::fs::read_to_string(&file).unwrap(), new);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
