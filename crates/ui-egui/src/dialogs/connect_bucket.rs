//! File ▸ Connect Bucket… (`dialog.connectBucket`): connect the library to a bucket that holds its originals
//! (`bucket.connect`, `docs/bucket-originals.md`).
//!
//! The form names the connection, picks the credentials profile it reads with (the section names of the credentials
//! file on this computer: never a key), an optional profile for uploads and an optional folder in the bucket. The
//! profile alone says where requests go, so the provider, bucket, region and endpoint are shown read-only once one
//! is picked (`bucket.profile`). Connect first lists the bucket on a worker thread, so a bucket that takes its time or
//! can't be reached never freezes the window, then runs `bucket.connect`; a refusal stays in the dialog under the
//! field it is about.
//!
//! New credentials… (what the dialog shows when this computer has no profile yet) takes the keys in the dialog instead
//! ([`typed`]): they are checked the same way and saved as a new profile once the bucket answers.
//!
//! Add Keys… (`dialog.connectBucket {reference}`) is the same form for a connection the library already has and this
//! computer has no keys for: the service and the bucket are the connection's, and the keys are saved as the profile it
//! reads with.

#[cfg(not(target_arch = "wasm32"))]
pub(crate) mod typed;

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::state::Dialog;
use crate::theme::Tokens;

/// Which field a refusal is about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Field {
    Name,
    /// The read profile, and what it points at: the bucket, its endpoint, access to it.
    Read,
    Write,
    Prefix,
    /// New credentials ([`typed`]): Cloudflare R2's Account ID.
    #[cfg(not(target_arch = "wasm32"))]
    Account,
    /// The address of a Backblaze B2 bucket or of another server.
    #[cfg(not(target_arch = "wasm32"))]
    Endpoint,
    #[cfg(not(target_arch = "wasm32"))]
    Region,
    #[cfg(not(target_arch = "wasm32"))]
    KeyId,
    #[cfg(not(target_arch = "wasm32"))]
    Secret,
    #[cfg(not(target_arch = "wasm32"))]
    Bucket,
}

/// What the open dialog knows besides its fields (session only).
#[derive(Clone, Debug, Default)]
pub struct ConnectState {
    /// `bucket.references` when the dialog opened: the profile names and where the credentials file is.
    refs: Value,
    /// `bucket.profile` of each profile picked, or why it can't be read.
    facts: HashMap<String, Result<Value, String>>,
    /// The bucket is being listed (Connect was pressed).
    pub(crate) checking: bool,
    /// The last refusal, and the field it is about.
    pub(crate) error: Option<(Field, String)>,
    /// New credentials being typed instead of a saved profile being picked. It holds a secret while it is typed: it
    /// never prints, is in no command, and goes with the dialog ([`typed::forget`]).
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) typed: Option<typed::Typed>,
    /// What Connect found wrong with what was typed, each under its field.
    pub(crate) problems: Vec<(Field, String)>,
    /// The engine's whole refusal behind [`ConnectState::error`], when it came from the bucket (its tooltip).
    detail: Option<String>,
    /// Which press of Connect a check answers (one started before another is ignored).
    token: u64,
}

/// `dialog.connectBucket {name?, readProfile?, writeProfile?, prefix?, newCredentials?, provider?}`: open the dialog,
/// its fields filled from the params (the first profile is picked when there is only one). `newCredentials: true`
/// (and always when this computer has no profile) shows the form that takes new credentials, for the service
/// `provider` (`s3`, `r2`, `b2`, `other`). A key is never a parameter: it is typed into the form.
///
/// `dialog.connectBucket {reference}`: the form that takes the keys of connection `reference`, which this computer
/// has none for ([`typed::Typed::for_reference`]); refused when its profile is on this computer already.
pub(crate) fn open(app: &mut LightcraftApp, p: &Value) -> Result<Value, String> {
    if !crate::bucket::reads_buckets(app) {
        return Err(crate::i18n::tr("This window doesn't read buckets").to_string());
    }
    let refs = app.run("bucket.references", json!({}))?;
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(id) = p.get("reference").and_then(Value::as_str) {
        return open_for(app, id, refs);
    }
    let profiles: Vec<String> =
        refs["profiles"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let text = |k: &str| p.get(k).and_then(Value::as_str).map(str::to_string);
    let read_profile = text("readProfile").or_else(|| (profiles.len() == 1).then(|| profiles[0].clone())).unwrap_or_default();
    let taken: Vec<String> = app.session.bucket_refs.iter().map(|r| r.id.clone()).collect();
    let name = text("name").unwrap_or_else(|| suggested_name(&taken));
    app.ui.bucket.connect = ConnectState { refs, token: app.ui.bucket.connect.token + 1, ..Default::default() };
    #[cfg(not(target_arch = "wasm32"))]
    {
        let asked = p.get("newCredentials").and_then(Value::as_bool).unwrap_or(false);
        let provider = match text("provider") {
            Some(name) => Some(lightcraft_engine::bucket::Provider::parse(&name).ok_or("dialog.connectBucket: `provider` is s3, r2, b2 or other")?),
            None => None,
        };
        if asked || provider.is_some() || (profiles.is_empty() && read_profile.is_empty()) {
            app.ui.bucket.connect.typed = Some(typed::Typed::new(provider.unwrap_or(lightcraft_engine::bucket::Provider::S3)));
        }
    }
    app.ui.dialog = Some(Dialog::ConnectBucket {
        name,
        read_profile,
        write_profile: text("writeProfile").unwrap_or_default(),
        prefix: text("prefix").unwrap_or_default(),
    });
    Ok(json!({"profiles": profiles, "newCredentials": typing(app)}))
}

/// Open the form that takes the keys of connection `id` (Add Keys…).
#[cfg(not(target_arch = "wasm32"))]
fn open_for(app: &mut LightcraftApp, id: &str, refs: Value) -> Result<Value, String> {
    use crate::i18n::tr_format;
    let r = app.session.bucket_refs.iter().find(|r| r.id == id).cloned();
    let r = r.ok_or_else(|| tr_format!("This library has no bucket connected as “{name}”", name = id))?;
    let form = typed::Typed::for_reference(&r)
        .ok_or_else(|| tr_format!("The connection “{name}” doesn't say which service its bucket is with", name = id))?;
    let listed = &refs["references"].as_array().and_then(|a| a.iter().find(|v| v["id"] == id)).map(|v| v["keys"].clone());
    if listed.as_ref().is_some_and(|k| k == "present") {
        let file = refs["credentialsFile"].as_str().unwrap_or_default().to_string();
        return Err(tr_format!(
            "This computer already has a profile “{profile}” in {file}: there are no keys to add. Edit the file to change it.",
            profile = r.read_profile,
            file = file
        ));
    }
    app.ui.bucket.connect = ConnectState { refs, token: app.ui.bucket.connect.token + 1, typed: Some(form), ..Default::default() };
    app.ui.dialog = Some(Dialog::ConnectBucket {
        name: r.id.clone(),
        read_profile: r.read_profile.clone(),
        write_profile: r.write_profile.clone().unwrap_or_default(),
        prefix: r.prefix.clone(),
    });
    Ok(json!({"reference": r.id, "provider": r.provider, "bucket": r.bucket, "profile": r.read_profile, "newCredentials": true}))
}

/// The connection whose keys the open form takes (Add Keys…), when it isn't making a new connection.
pub(crate) fn adding_keys(app: &LightcraftApp) -> Option<&lightcraft_engine::bucket::BucketRef> {
    #[cfg(not(target_arch = "wasm32"))]
    {
        app.ui.bucket.connect.typed.as_ref().and_then(|t| t.keys_for.as_ref())
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        None
    }
}

/// Whether new credentials are being typed, instead of a saved profile being picked.
fn typing(app: &LightcraftApp) -> bool {
    #[cfg(not(target_arch = "wasm32"))]
    {
        app.ui.bucket.connect.typed.is_some()
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = app;
        false
    }
}

/// A name no reference has yet: `photos`, then `photos-2`…
fn suggested_name(taken: &[String]) -> String {
    (1..).map(|n| if n == 1 { "photos".to_string() } else { format!("photos-{n}") }).find(|c| !taken.contains(c)).unwrap_or_default()
}

/// Why `name` can't name a connection (the engine's rule: 1 to 32 of a-z, 0-9 and -).
fn name_problem(name: &str) -> Option<&'static str> {
    if name.trim().is_empty() {
        Some("Give the connection a name")
    } else if !lightcraft_engine::bucket::valid_ref_id(name.trim()) {
        Some("Use up to 32 lowercase letters, digits and hyphens")
    } else {
        None
    }
}

/// The prefix as the engine keeps it: no leading `/`, a trailing one.
fn normal_prefix(prefix: &str) -> String {
    let mut p = prefix.trim().trim_start_matches('/').to_string();
    if !p.is_empty() && !p.ends_with('/') {
        p.push('/');
    }
    p
}

/// What a bucket's refusal comes down to.
#[cfg(not(target_arch = "wasm32"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Refusal {
    Offline,
    /// The service doesn't know the key.
    KeyId,
    /// The service knows the key and the signature made with its secret is wrong.
    Credentials,
    NoBucket,
    Denied,
    Other,
}

/// Read a refusal. A key the service doesn't know, or a signature it refuses, is told from a key that may not list:
/// services answer all three as "access denied", with their own code.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn refusal_of(text: &str) -> Refusal {
    let lower = text.to_lowercase();
    if crate::bucket::sentinel(text) == Some(crate::bucket::Sentinel::Offline) {
        Refusal::Offline
    } else if lower.contains("invalidaccesskeyid") {
        Refusal::KeyId
    } else if lower.contains("signature") {
        Refusal::Credentials
    } else if lower.contains("nosuchbucket") || lower.contains("no such bucket") {
        Refusal::NoBucket
    } else if lower.contains("access denied") || lower.contains("accessdenied") || lower.contains("forbidden") {
        Refusal::Denied
    } else {
        Refusal::Other
    }
}

/// The field an engine refusal is about, and its text without the command's name.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) fn classify(error: &str) -> (Field, String) {
    let text = error.strip_prefix("bucket.connect: ").unwrap_or(error).to_string();
    let field = if text.contains("`id`") {
        Field::Name
    } else if text.contains("prefix") {
        Field::Prefix
    } else if text.contains("writeProfile") {
        Field::Write
    } else {
        Field::Read
    };
    // the service's own words (an account, a policy) stay out of the line: they are its tooltip ([`reason`])
    let text = match refusal_of(&text) {
        Refusal::Offline => crate::i18n::tr("The bucket can't be reached: check the connection, or the endpoint in the profile").to_string(),
        Refusal::Denied => crate::i18n::tr("Access denied: these credentials can't list this folder of the bucket").to_string(),
        Refusal::NoBucket => crate::i18n::tr("There is no such bucket: check the bucket and region in the profile").to_string(),
        Refusal::KeyId | Refusal::Credentials => crate::i18n::tr("The bucket refused the credentials: check the key in the profile").to_string(),
        Refusal::Other => text,
    };
    (field, text)
}

/// The start of an engine refusal, before the service's own message in parentheses (shown on hover).
fn short(error: &str) -> &str {
    let e = error.strip_prefix("bucket.connect: ").unwrap_or(error);
    e.split_once(" (").map_or(e, |(head, _)| head)
}

fn facts(app: &mut LightcraftApp, profile: &str) -> Option<Result<Value, String>> {
    if profile.is_empty() {
        return None;
    }
    if !app.ui.bucket.connect.facts.contains_key(profile) {
        // (reads the credentials file on this computer, once per profile picked: no request)
        let r = app.run("bucket.profile", json!({"name": profile})).map_err(|e| e.strip_prefix("bucket.profile: ").unwrap_or(&e).to_string());
        app.ui.bucket.connect.facts.insert(profile.to_string(), r);
    }
    app.ui.bucket.connect.facts.get(profile).cloned()
}

/// Whether Connect can be pressed: a valid name and a profile (or new credentials being typed: Connect says what is
/// missing under each field), and no check running.
pub(crate) fn can_confirm(app: &LightcraftApp, dlg: &Dialog) -> bool {
    let Dialog::ConnectBucket { name, read_profile, .. } = dlg else { return false };
    #[cfg(not(target_arch = "wasm32"))]
    if app.ui.bucket.connect.typed.as_ref().is_some_and(|t| t.needs_address_confirmed() && !t.address_confirmed()) {
        // (Add Keys… for another server: off until the person says its address is theirs)
        return false;
    }
    !app.ui.bucket.connect.checking && name_problem(name).is_none() && (typing(app) || !read_profile.is_empty())
}

/// Connect: check the form, then list the bucket on a worker thread; `bucket.connect` runs when it answers. The dialog
/// stays open until then ([`keeps_open`]): it closes on success, and shows a refusal under its field.
pub(crate) fn confirm(app: &mut LightcraftApp, dlg: &Dialog) -> Result<Value, String> {
    let Dialog::ConnectBucket { name, read_profile, write_profile, prefix } = dlg else { return Ok(Value::Null) };
    app.ui.bucket.connect.error = None;
    app.ui.bucket.connect.detail = None;
    app.ui.bucket.connect.problems.clear();
    if let Some(why) = name_problem(name) {
        app.ui.bucket.connect.error = Some((Field::Name, crate::i18n::tr(why).to_string()));
        return Ok(json!({"connected": false}));
    }
    if !typing(app) && read_profile.is_empty() {
        app.ui.bucket.connect.error = Some((Field::Read, crate::i18n::tr("Choose the credentials to read the bucket with").to_string()));
        return Ok(json!({"connected": false}));
    }
    let prefix = normal_prefix(prefix);
    if !lightcraft_engine::bucket::valid_prefix(&prefix) {
        app.ui.bucket.connect.error = Some((Field::Prefix, crate::i18n::tr("A folder can't hold “.” or “..” or control characters").to_string()));
        return Ok(json!({"connected": false}));
    }
    #[cfg(not(target_arch = "wasm32"))]
    if typing(app) {
        return typed::confirm(app, name.trim(), prefix);
    }
    let facts = match facts(app, read_profile) {
        Some(Ok(f)) => f,
        Some(Err(e)) => {
            app.ui.bucket.connect.error = Some((Field::Read, e));
            return Ok(json!({"connected": false}));
        }
        None => return Ok(json!({"connected": false})),
    };
    let params = json!({
        "id": name.trim(),
        "readProfile": read_profile,
        "writeProfile": if write_profile.is_empty() { Value::Null } else { json!(write_profile) },
        "prefix": prefix,
    });
    check(app, facts, params);
    Ok(json!({"checking": true}))
}

#[cfg(not(target_arch = "wasm32"))]
fn check(app: &mut LightcraftApp, facts: Value, params: Value) {
    let Some(store) = app.session.bucket.clone() else { return };
    let text = |k: &str| facts[k].as_str().map(str::to_string);
    let r = lightcraft_engine::bucket::BucketRef {
        id: params["id"].as_str().unwrap_or_default().to_string(),
        provider: text("provider").unwrap_or_default(),
        endpoint: text("endpoint"),
        region: text("region"),
        bucket: text("bucket").unwrap_or_default(),
        prefix: params["prefix"].as_str().unwrap_or_default().to_string(),
        read_profile: params["readProfile"].as_str().unwrap_or_default().to_string(),
        write_profile: None,
    };
    let state = &mut app.ui.bucket.connect;
    state.checking = true;
    state.token += 1;
    let token = state.token;
    let work = move || store.check_reference(&r).map(|_| ());
    let done = move |app: &mut LightcraftApp, ctx: &egui::Context, listed: Result<(), String>| {
        let ours = app.ui.bucket.connect.token == token && matches!(app.ui.dialog, Some(Dialog::ConnectBucket { .. }));
        if !ours {
            return;
        }
        app.ui.bucket.connect.checking = false;
        match listed {
            Ok(()) => finish(app, ctx, &params),
            Err(e) => {
                app.ui.bucket.connect.error = Some(classify(&e));
                app.ui.bucket.connect.detail = Some(e);
            }
        }
    };
    if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Checking the bucket"), None, work, done) {
        app.ui.bucket.connect.checking = false;
        app.ui.bucket.connect.error = Some((Field::Read, e));
    }
}

/// The bucket answered: run `bucket.connect` with `params`, then close the dialog and show the connection in Buckets,
/// or keep the refusal under its field.
#[cfg(not(target_arch = "wasm32"))]
fn finish(app: &mut LightcraftApp, ctx: &egui::Context, params: &Value) {
    match app.run("bucket.connect", params.clone()) {
        Ok(v) => {
            app.ui.dialog = None;
            let id = params["id"].as_str().unwrap_or_default();
            crate::panels::left::forget_bucket_listings(ctx, Some(id));
            app.ui.sidebar.reveal(crate::sidebar::SidebarSection::Buckets);
            let shown = v["display"].as_str().unwrap_or(id).to_string();
            app.toast(ctx, crate::i18n::tr_format!("Connected {shown}", shown = shown));
        }
        Err(e) => {
            app.ui.bucket.connect.error = Some(classify(&e));
            app.ui.bucket.connect.detail = Some(e);
        }
    }
}

#[cfg(target_arch = "wasm32")]
fn check(app: &mut LightcraftApp, _facts: Value, _params: Value) {
    app.ui.bucket.connect.error = Some((Field::Read, crate::i18n::tr("This window doesn't read buckets").to_string()));
}

/// The dialog stays open after Connect: the check closes it, or shows why not.
pub(crate) fn keeps_open(dlg: &Dialog) -> bool {
    matches!(dlg, Dialog::ConnectBucket { .. })
}

/// A provider's name as people know it.
fn provider_name(p: &str) -> &'static str {
    match p {
        "s3" => "Amazon S3",
        "r2" => "Cloudflare R2",
        "b2" => "Backblaze B2",
        _ => "Other S3-compatible service",
    }
}

/// The reason under a field, when the last refusal (or what Connect found wrong with what was typed) is about it.
fn reason(ui: &mut egui::Ui, t: &Tokens, app: &LightcraftApp, field: Field, widget: &str) {
    if let Some((_, text)) = app.ui.bucket.connect.problems.iter().find(|(f, _)| *f == field) {
        let r = ui.add(egui::Label::new(egui::RichText::new(text).color(t.caution)).wrap());
        crate::widgets::register_response(widget, r.rect, &r);
        crate::widgets::announce_live(&r);
    } else if let Some((f, text)) = &app.ui.bucket.connect.error
        && *f == field
    {
        let r = ui.add(egui::Label::new(egui::RichText::new(text).color(t.caution)).wrap());
        crate::widgets::register_response(widget, r.rect, &r);
        crate::widgets::announce_live(&r);
        if let Some(detail) = &app.ui.bucket.connect.detail {
            // where it failed, as the engine says it; the service's message in full on hover
            let d = ui.add(egui::Label::new(egui::RichText::new(short(detail)).color(t.text_dim).size(11.5)).truncate());
            d.on_hover_text(detail.strip_prefix("bucket.connect: ").unwrap_or(detail));
        }
    }
}

fn caption(ui: &mut egui::Ui, t: &Tokens, text: &str) {
    ui.add_space(6.0);
    ui.label(egui::RichText::new(crate::i18n::tr(text)).color(t.text_label));
}

fn dim(ui: &mut egui::Ui, t: &Tokens, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).color(t.text_dim).size(11.5)).wrap());
}

/// The body: the fields, the profile's facts, the reasons under the fields, and the check running.
pub(crate) fn body(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, confirm: &mut bool, dlg: &mut Dialog) {
    let Dialog::ConnectBucket { name, read_profile, write_profile, prefix } = dlg else { return };
    let checking = app.ui.bucket.connect.checking;
    #[cfg(not(target_arch = "wasm32"))]
    if adding_keys(app).is_some() {
        typed::keys_body(app, ui, t, confirm);
        reason(ui, t, app, Field::Read, "text:bucketReadError");
        checking_row(ui, t, checking);
        return;
    }
    dim(
        ui,
        t,
        crate::i18n::tr(
            "Originals stay in your bucket. The catalog, edits and Smart Previews stay on this computer; an original is downloaded when it is needed.",
        ),
    );

    caption(ui, t, "Name");
    let r = crate::text_field::TextField::singleline("field:bucketName", name)
        .label(crate::i18n::tr("Name"))
        .hint(crate::i18n::tr("photos"))
        .width(f32::INFINITY)
        .select_on_focus(true)
        .show(ui);
    if ui.is_enabled() && super::frame::just_opened(ui, "field:bucketName") {
        crate::text_field::focus_id(ui.ctx(), r.response.id);
    }
    if r.ending == Some(crate::text_field::Ending::Return) {
        *confirm = true;
    }
    if r.cancelled() {
        super::field_escape_closes(ui);
    }
    match name_problem(name) {
        Some(why) if !name.is_empty() => {
            // (said as it is typed: a live region, so the field keeps the keyboard)
            let r = ui.label(egui::RichText::new(crate::i18n::tr(why)).color(t.caution));
            crate::widgets::register_response("text:bucketNameProblem", r.rect, &r);
            crate::widgets::announce_live(&r);
        }
        _ if app.session.bucket_refs.iter().any(|b| b.id == name.trim()) => {
            dim(ui, t, &crate::i18n::tr_format!("Replaces the bucket connected as “{name}”", name = name.trim()));
        }
        _ => {}
    }
    reason(ui, t, app, Field::Name, "text:bucketNameError");

    let profiles: Vec<String> = app.ui.bucket.connect.refs["profiles"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect())
        .unwrap_or_default();
    let file = app.ui.bucket.connect.refs["credentialsFile"].as_str().unwrap_or_default().to_string();
    // (no profile to pick, and nothing typed yet: the form that takes new credentials is what there is to show)
    #[cfg(not(target_arch = "wasm32"))]
    if profiles.is_empty() && read_profile.is_empty() && app.ui.bucket.connect.typed.is_none() {
        app.ui.bucket.connect.typed = Some(typed::Typed::new(lightcraft_engine::bucket::Provider::S3));
    }
    let typing = typing(app);
    caption(ui, t, if typing { "New credentials" } else { "Credentials" });
    if typing {
        #[cfg(not(target_arch = "wasm32"))]
        typed::body(app, ui, t, confirm, !profiles.is_empty(), &file);
    } else {
        let entries: Vec<craft::ui::contract::Entry<String>> =
            profiles.iter().map(|p| craft::ui::contract::Entry::new(p.clone(), p.clone())).collect();
        let placeholder = Some(crate::i18n::tr("Choose a profile").to_string());
        if let Some(next) = crate::widgets::select(
            ui,
            "combo:bucketReadProfile",
            crate::i18n::tr("Credentials"),
            read_profile.clone(),
            &entries,
            placeholder,
            Some(ui.available_width()),
        ) {
            *read_profile = next;
            app.ui.bucket.connect.error = None;
        }
        dim(ui, t, &crate::i18n::tr_format!("Profiles are sections of {file}", file = file));
        match facts(app, read_profile) {
            Some(Ok(f)) => {
                let s = |k: &str| f[k].as_str().unwrap_or("").to_string();
                let rows = [
                    ("Service", crate::i18n::tr(provider_name(&s("provider"))).to_string()),
                    ("Bucket", s("bucket")),
                    ("Region", if s("region").is_empty() { "—".to_string() } else { s("region") }),
                    ("Endpoint", if s("endpoint").is_empty() { crate::i18n::tr("The service's own").to_string() } else { s("endpoint") }),
                ];
                egui::Grid::new("bucket-profile-facts").num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
                    for (k, v) in rows {
                        ui.label(egui::RichText::new(crate::i18n::tr(k)).color(t.text_dim).size(11.5));
                        let r = ui.add(egui::Label::new(egui::RichText::new(&v).color(t.text_label).size(11.5)).selectable(true).truncate());
                        crate::widgets::register_response(format!("text:bucketFact:{}", k.to_lowercase()), r.rect, &r);
                        ui.end_row();
                    }
                });
                dim(ui, t, crate::i18n::tr("Set by the profile on this computer, not by the library."));
            }
            Some(Err(e)) => {
                ui.label(egui::RichText::new(e).color(t.caution));
            }
            None => {}
        }
        #[cfg(not(target_arch = "wasm32"))]
        if crate::widgets::text_button(ui, "bucketNewCredentials", "New Credentials…", false).clicked() && ui.is_enabled() {
            app.ui.bucket.connect.typed = Some(typed::Typed::new(lightcraft_engine::bucket::Provider::S3));
            app.ui.bucket.connect.error = None;
        }
    }
    reason(ui, t, app, Field::Read, "text:bucketReadError");

    if !profiles.is_empty() && !typing {
        caption(ui, t, "Uploads with");
        let mut entries = vec![craft::ui::contract::Entry::new(String::new(), crate::i18n::tr("None (read only)").to_string())];
        entries.extend(profiles.iter().map(|p| craft::ui::contract::Entry::new(p.clone(), p.clone())));
        if let Some(next) = crate::widgets::select(
            ui,
            "combo:bucketWriteProfile",
            crate::i18n::tr("Uploads with"),
            write_profile.clone(),
            &entries,
            None,
            Some(ui.available_width()),
        ) {
            *write_profile = next;
        }
        reason(ui, t, app, Field::Write, "text:bucketWriteError");
    }

    caption(ui, t, "Folder in the bucket");
    let r = crate::text_field::TextField::singleline("field:bucketPrefix", prefix)
        .label(crate::i18n::tr("Folder in the bucket"))
        .hint(crate::i18n::tr("Optional, like photos/ (blank: the whole bucket)"))
        .width(f32::INFINITY)
        .show(ui);
    if r.ending == Some(crate::text_field::Ending::Return) {
        *confirm = true;
    }
    if r.cancelled() {
        super::field_escape_closes(ui);
    }
    reason(ui, t, app, Field::Prefix, "text:bucketPrefixError");
    checking_row(ui, t, checking);
}

/// "Checking the bucket…", while Connect's check runs.
fn checking_row(ui: &mut egui::Ui, t: &Tokens, checking: bool) {
    if checking {
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            crate::widgets::progress::spinner(ui, 14.0);
            let r = ui.label(egui::RichText::new(crate::i18n::tr("Checking the bucket…")).color(t.text_dim));
            crate::widgets::announce_live(&r);
        });
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
    }
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{Field, classify, normal_prefix, suggested_name};

    #[test]
    fn a_refusal_goes_under_the_field_it_is_about() {
        assert_eq!(classify("bucket.connect: `id` must be 1 to 32 of a-z, 0-9 and -").0, Field::Name);
        assert_eq!(classify("bucket.connect: `prefix` must not start with `/`").0, Field::Prefix);
        assert_eq!(classify("bucket.connect: credentials (writeProfile): no profile [w]").0, Field::Write);
        for read in [
            "bucket.connect: credentials: no profile [x] in the credentials file",
            "bucket.connect: s3://b/: access denied (AccessDenied)",
            "bucket.connect: s3://b/: HTTP 404 (NoSuchBucket)",
            "bucket.connect: bucket reference 'm' doesn't match the credentials profile 'p' on this computer (endpoint)",
            lightcraft_engine::bucket::BUCKET_OFFLINE,
        ] {
            let (field, text) = classify(read);
            assert_eq!(field, Field::Read, "{read}");
            assert!(!text.starts_with("bucket.connect"), "the command's name is not shown: {text}");
        }
    }

    #[test]
    fn a_folder_is_kept_with_one_trailing_slash_and_no_leading_one() {
        assert_eq!(normal_prefix(" /adopt "), "adopt/");
        assert_eq!(normal_prefix("adopt/x/"), "adopt/x/");
        assert_eq!(normal_prefix(""), "");
    }

    #[test]
    fn the_suggested_name_is_one_not_taken() {
        assert_eq!(suggested_name(&[]), "photos");
        assert_eq!(suggested_name(&["photos".into(), "photos-2".into()]), "photos-3");
    }
}
