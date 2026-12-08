//! New credentials, typed into Connect Bucket: the service is picked, then its own fields are filled in under the names
//! that service's console gives them. Connect checks what was typed before any request, lists the bucket with it on a
//! worker thread, and only when the bucket answers saves it as a new profile of the credentials file on this computer;
//! `bucket.connect` then runs with that profile's name, as for a saved one.
//!
//! The secret is in [`Typed`] only, in a [`Secret`] (which never prints), for as long as the form is shown: it goes
//! when the dialog closes, when a saved profile is chosen instead, and once it is saved ([`forget`]). It is never a
//! parameter of a command (commands are logged, recorded and open to automation): the check and the save are plain
//! functions of the session's bucket store. [`Typed`] is not part of the window's saved or reported state.
//!
//! Add Keys… ([`Typed::for_reference`], [`keys_body`]) is this form for a connection the library has and this computer
//! has no keys for: the service and the bucket are the connection's, what it records of the address is filled in, and
//! the keys are saved as the profile the connection reads with, never over one that is there. The person typing them
//! is this computer's approval of the connection (`bucket.approve`, run once they are saved).

use std::hash::{Hash as _, Hasher as _};

use lightcraft_engine::bucket::{AddressingStyle, Credentials, Profile, Provider, Secret};
use serde_json::{Value, json};

use super::Field;
use crate::LightcraftApp;
use crate::state::Dialog;
use crate::theme::Tokens;

/// What is typed, as it is typed (trimmed and checked on Connect: [`Typed::build`]).
#[derive(Clone)]
pub(crate) struct Typed {
    pub(crate) provider: Provider,
    /// Cloudflare R2's Account ID (or the S3 API address pasted whole).
    pub(crate) account: String,
    /// Backblaze B2's Endpoint, another server's address.
    pub(crate) endpoint: String,
    pub(crate) region: String,
    pub(crate) key_id: String,
    pub(crate) secret: Secret,
    pub(crate) bucket: String,
    /// Another server reached as `https://<bucket>.<host>` instead of `https://<host>/<bucket>`.
    pub(crate) virtual_hosted: bool,
    /// The connection also uploads with these credentials.
    pub(crate) upload: bool,
    /// Add Keys…: the connection of the library these keys are for (its service and bucket are not asked for).
    pub(crate) keys_for: Option<lightcraft_engine::bucket::BucketRef>,
    /// Add Keys… for another server: the address the person said is their own server, as the field read when they
    /// ticked the box. It counts only while the field still reads the same ([`Typed::address_confirmed`]), so an edit
    /// unticks it; it starts unticked every time the form opens.
    pub(crate) address_mine: Option<String>,
}

impl Typed {
    pub(crate) fn new(provider: Provider) -> Typed {
        Typed {
            provider,
            account: String::new(),
            endpoint: String::new(),
            region: String::new(),
            key_id: String::new(),
            secret: Secret::default(),
            bucket: String::new(),
            virtual_hosted: false,
            upload: false,
            keys_for: None,
            address_mine: None,
        }
    }

    /// Whether this form's address needs the person's word that it is their server before anything is sent to it:
    /// Add Keys… for a connection to another server, whose address is the library's and no known service's own.
    pub(crate) fn needs_address_confirmed(&self) -> bool {
        self.keys_for.is_some() && self.provider == Provider::Other
    }

    /// Whether the person ticked "This address is my server" for the address as the field reads now.
    pub(crate) fn address_confirmed(&self) -> bool {
        self.address_mine.as_deref().is_some_and(|a| a == self.endpoint.trim())
    }

    /// The form for the keys of connection `r`: its service, its bucket, and what it records of where the bucket is
    /// (S3's region, R2's address in Account ID, B2's and another server's endpoint). `None` when it names no
    /// service LightCraft knows.
    pub(crate) fn for_reference(r: &lightcraft_engine::bucket::BucketRef) -> Option<Typed> {
        let mut form = Typed::new(Provider::parse(r.provider.trim())?);
        form.bucket = r.bucket.trim().to_string();
        form.region = r.region.clone().unwrap_or_default();
        let endpoint = r.endpoint.clone().unwrap_or_default();
        match form.provider {
            Provider::R2 => form.account = endpoint,
            Provider::B2 | Provider::Other => form.endpoint = endpoint,
            Provider::S3 => {}
        }
        form.keys_for = Some(r.clone());
        Some(form)
    }
}

/// Neither key prints, nor the account they belong to.
impl std::fmt::Debug for Typed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Typed")
            .field("provider", &self.provider)
            .field("endpoint", &self.endpoint)
            .field("region", &self.region)
            .field("bucket", &self.bucket)
            .field("upload", &self.upload)
            .field("keys_for", &self.keys_for.as_ref().map(|r| r.id.as_str()))
            .finish_non_exhaustive()
    }
}

/// The fields a service asks for, in the order its console shows them.
fn fields(provider: Provider) -> &'static [Field] {
    match provider {
        Provider::S3 => &[Field::KeyId, Field::Secret, Field::Region, Field::Bucket],
        Provider::R2 => &[Field::Account, Field::KeyId, Field::Secret, Field::Bucket],
        Provider::B2 => &[Field::KeyId, Field::Secret, Field::Bucket, Field::Endpoint],
        Provider::Other => &[Field::Endpoint, Field::Region, Field::KeyId, Field::Secret, Field::Bucket],
    }
}

/// A field's name, as the service's own console writes it.
fn label(provider: Provider, field: Field) -> &'static str {
    match (provider, field) {
        (_, Field::Account) => "Account ID",
        (Provider::R2, Field::KeyId) => "Access Key ID",
        (Provider::R2, Field::Secret) => "Secret Access Key",
        (Provider::B2, Field::KeyId) => "keyID",
        (Provider::B2, Field::Secret) => "applicationKey",
        (_, Field::KeyId) => "Access key ID",
        (_, Field::Secret) => "Secret access key",
        (Provider::B2, Field::Endpoint) => "Endpoint",
        (_, Field::Endpoint) => "Endpoint URL",
        (_, Field::Region) => "Region",
        _ => "Bucket name",
    }
}

/// Grey text in an empty field: what its value looks like.
fn hint(provider: Provider, field: Field) -> &'static str {
    match (provider, field) {
        (_, Field::Account) => "32 characters, or the S3 API address of the bucket",
        (Provider::B2, Field::Endpoint) => "s3.us-west-004.backblazeb2.com",
        (_, Field::Endpoint) => "https://storage.example.com",
        (Provider::S3, Field::Region) => "us-west-2",
        (_, Field::Region) => "us-east-1",
        (_, Field::Bucket) => "my-photos",
        _ => "",
    }
}

/// Where in the service's console these values are found.
fn help(provider: Provider) -> &'static str {
    match provider {
        Provider::S3 => {
            "In the AWS console, IAM makes an access key under Users, your user, Security credentials. The list of buckets shows each bucket's Region."
        }
        Provider::R2 => "In the Cloudflare dashboard, R2 has Manage API Tokens, which makes the two keys. The Account ID is on the R2 overview page.",
        Provider::B2 => "In your Backblaze account, Application Keys makes the keyID and applicationKey. Buckets shows each bucket's Endpoint.",
        Provider::Other => "From whoever runs the server: its S3 address, a region name, and an access key.",
    }
}

/// The widget a field is registered as.
fn widget(field: Field) -> &'static str {
    match field {
        Field::Account => "field:bucketAccount",
        Field::Endpoint => "field:bucketEndpoint",
        Field::Region => "field:bucketRegion",
        Field::KeyId => "field:bucketKeyId",
        Field::Secret => "field:bucketSecret",
        _ => "field:bucketBucket",
    }
}

/// The widget the reason under a field is registered as.
fn error_widget(field: Field) -> &'static str {
    match field {
        Field::Account => "text:bucketAccountError",
        Field::Endpoint => "text:bucketEndpointError",
        Field::Region => "text:bucketRegionError",
        Field::KeyId => "text:bucketKeyIdError",
        Field::Secret => "text:bucketSecretError",
        _ => "text:bucketBucketError",
    }
}

fn one_word(text: &str) -> bool {
    !text.chars().any(|c| c.is_whitespace() || c.is_control())
}

impl Typed {
    fn text_mut(&mut self, field: Field) -> &mut String {
        match field {
            Field::Account => &mut self.account,
            Field::Endpoint => &mut self.endpoint,
            Field::Region => &mut self.region,
            Field::KeyId => &mut self.key_id,
            _ => &mut self.bucket,
        }
    }

    /// The profile these fields make, or what is wrong with them and under which field: nothing is sent anywhere.
    /// The white space a paste brought around a value is dropped first (from the fields too). The endpoint and region
    /// a service derives come from `lightcraft-bucket`, as do the defaults and the rule on plain `http://`.
    pub(crate) fn build(&mut self) -> Result<Profile, Vec<(Field, String)>> {
        let provider = self.provider;
        for field in [Field::Account, Field::Endpoint, Field::Region, Field::KeyId, Field::Bucket] {
            let text = self.text_mut(field);
            if text.trim().len() != text.len() {
                *text = text.trim().to_string();
            }
        }
        self.secret.trim();
        let mut problems: Vec<(Field, String)> = Vec::new();
        let missing = |field: Field| (field, crate::i18n::tr_format!("Enter the {what}", what = crate::i18n::tr(label(provider, field))));
        for field in fields(provider) {
            let empty = if *field == Field::Secret { self.secret.is_empty() } else { self.text_mut(*field).is_empty() };
            if empty {
                problems.push(missing(*field));
            }
        }
        let filled = |problems: &[(Field, String)], field: Field| !problems.iter().any(|(f, _)| *f == field);
        if filled(&problems, Field::KeyId) && !one_word(&self.key_id) {
            problems.push((Field::KeyId, crate::i18n::tr("A key has no spaces or line breaks in it").to_string()));
        }
        if filled(&problems, Field::Secret) && !self.secret.edit(|s| one_word(s)) {
            problems.push((Field::Secret, crate::i18n::tr("A key has no spaces or line breaks in it").to_string()));
        }
        if filled(&problems, Field::Bucket) && !lightcraft_engine::bucket::valid_bucket_name(&self.bucket) {
            let why = "A bucket name is 3 to 63 lowercase letters, digits, hyphens and dots";
            problems.push((Field::Bucket, crate::i18n::tr(why).to_string()));
        }
        let region_like = |r: &str| r.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if fields(provider).contains(&Field::Region) && filled(&problems, Field::Region) && !region_like(&self.region) {
            problems.push((Field::Region, crate::i18n::tr("A region is lowercase letters, digits and hyphens, like us-west-2").to_string()));
        }
        let mut region = self.region.clone();
        let endpoint = match provider {
            Provider::S3 => None,
            Provider::R2 if filled(&problems, Field::Account) => match lightcraft_engine::bucket::r2_endpoint(&self.account) {
                Ok(endpoint) => {
                    region.clear();
                    Some(endpoint)
                }
                Err(why) => {
                    problems.push((Field::Account, crate::i18n::tr(why).to_string()));
                    None
                }
            },
            Provider::B2 if filled(&problems, Field::Endpoint) => match lightcraft_engine::bucket::b2_endpoint(&self.endpoint) {
                Ok((endpoint, its_region)) => {
                    region = its_region;
                    Some(endpoint)
                }
                Err(why) => {
                    problems.push((Field::Endpoint, crate::i18n::tr(why).to_string()));
                    None
                }
            },
            Provider::Other if filled(&problems, Field::Endpoint) => match lightcraft_engine::bucket::typed_endpoint(&self.endpoint) {
                Ok(endpoint) => Some(endpoint),
                Err(why) => {
                    problems.push((Field::Endpoint, crate::i18n::tr(why).to_string()));
                    None
                }
            },
            _ => None,
        };
        if !problems.is_empty() {
            return Err(problems);
        }
        let credentials = Credentials { key_id: self.key_id.clone(), secret: self.secret.clone() };
        let mut profile = Profile::new(provider, endpoint, &region, &self.bucket, credentials);
        if provider == Provider::Other && self.virtual_hosted {
            profile.addressing = AddressingStyle::VirtualHosted;
        }
        // the rule every client is made under (https, or plain http:// to this computer only), before any request
        if let Err(e) = lightcraft_engine::bucket::check_profile(&profile) {
            let field = if fields(provider).contains(&Field::Endpoint) { Field::Endpoint } else { Field::Bucket };
            let text = e.to_string();
            let text = if text.contains("https://") {
                crate::i18n::tr("The address must start with https:// (plain http:// only reaches a server on this computer)").to_string()
            } else {
                text
            };
            return Err(vec![(field, text)]);
        }
        Ok(profile)
    }
}

/// The field a refusal of typed credentials is about, and its line. The bucket's own words stay out of the line (they
/// are its tooltip), and nothing typed is ever in either.
pub(crate) fn classify(error: &str) -> (Field, String) {
    use super::Refusal;
    let text = error.strip_prefix("bucket.connect: ").unwrap_or(error);
    match super::refusal_of(text) {
        Refusal::Offline => (Field::Read, crate::i18n::tr("The bucket can't be reached: check the connection, and the address above").to_string()),
        Refusal::KeyId => (Field::KeyId, crate::i18n::tr("The bucket doesn't know this key: check it was copied whole").to_string()),
        Refusal::Credentials => (Field::Secret, crate::i18n::tr("The bucket refused the credentials: check both keys were copied whole").to_string()),
        Refusal::NoBucket => (Field::Bucket, crate::i18n::tr("There is no such bucket: check its name, and where it is").to_string()),
        Refusal::Denied => (Field::Read, crate::i18n::tr("Access denied: these credentials can't list this folder of the bucket").to_string()),
        Refusal::Other => (Field::Read, text.to_string()),
    }
}

/// Forget what was typed: the secret is overwritten, the form goes, and so do the Undo steps its text fields kept
/// (they hold the text as it was typed). Called when the dialog closes, when a saved profile is chosen instead, and
/// once the credentials are saved.
pub(crate) fn forget(app: &mut LightcraftApp, ctx: &egui::Context) {
    if let Some(mut form) = app.ui.bucket.connect.typed.take() {
        form.secret.clear();
    }
    app.ui.bucket.connect.problems.clear();
    for field in [Field::Account, Field::Endpoint, Field::Region, Field::KeyId, Field::Secret, Field::Bucket] {
        let id = crate::text_field::text_id(crate::text_field::id(widget(field)));
        if let Some(mut state) = egui::TextEdit::load_state(ctx, id) {
            state.clear_undoer();
            egui::TextEdit::store_state(ctx, id, state);
        }
    }
}

/// Each frame: what was typed goes with the dialog, however it closed.
pub(crate) fn tick(app: &mut LightcraftApp, ctx: &egui::Context) {
    if app.ui.bucket.connect.typed.is_some() && !matches!(app.ui.dialog, Some(Dialog::ConnectBucket { .. })) {
        forget(app, ctx);
    }
}

/// Connect, with typed credentials: check the fields, then list the bucket with them on a worker thread. When it
/// answers they are saved as a profile and `bucket.connect` runs with its name; a refusal stays under its field and
/// nothing is saved.
pub(super) fn confirm(app: &mut LightcraftApp, id: &str, prefix: String) -> Result<Value, String> {
    let state = &mut app.ui.bucket.connect;
    let Some(form) = state.typed.as_mut() else { return Ok(json!({"connected": false})) };
    if let Some(r) = form.keys_for.clone() {
        return confirm_keys(app, r);
    }
    let upload = form.upload;
    let profile = match form.build() {
        Ok(profile) => profile,
        Err(problems) => {
            state.problems = problems;
            return Ok(json!({"connected": false}));
        }
    };
    let Some(store) = app.session.bucket.clone() else { return Ok(json!({"connected": false})) };
    let id = id.to_string();
    let state = &mut app.ui.bucket.connect;
    state.checking = true;
    state.token += 1;
    let token = state.token;
    let (checked, at) = (profile.clone(), prefix.clone());
    let work = move || store.check_profile(&checked, &at);
    let done = move |app: &mut LightcraftApp, ctx: &egui::Context, listed: Result<(usize, usize), String>| {
        // (a dialog closed or confirmed again meanwhile: what was typed for this check is dropped with it)
        let ours = app.ui.bucket.connect.token == token && matches!(app.ui.dialog, Some(Dialog::ConnectBucket { .. }));
        if !ours {
            return;
        }
        app.ui.bucket.connect.checking = false;
        let seen = match listed {
            Ok(seen) => seen,
            Err(e) => {
                app.ui.bucket.connect.error = Some(classify(&e));
                app.ui.bucket.connect.detail = Some(e);
                return;
            }
        };
        // a plain function of the store, not a command: the secret goes from this form to the file and nowhere else
        let saved =
            app.session.bucket.as_ref().ok_or_else(|| "no bucket store".to_string()).and_then(|s| s.save_profile(&id, &profile, &id, &prefix, seen));
        let saved = match saved {
            Ok(name) => name,
            Err(e) => {
                let line = crate::i18n::tr("The bucket answered, but the credentials couldn't be saved on this computer").to_string();
                app.ui.bucket.connect.error = Some((Field::Read, line));
                app.ui.bucket.connect.detail = Some(e);
                return;
            }
        };
        // saved: from here it is a profile like any other, and what was typed is forgotten
        forget(app, ctx);
        if let Ok(refs) = app.run("bucket.references", json!({})) {
            app.ui.bucket.connect.refs = refs;
        }
        if let Some(Dialog::ConnectBucket { read_profile, write_profile, .. }) = &mut app.ui.dialog {
            *read_profile = saved.clone();
            if upload {
                *write_profile = saved.clone();
            }
        }
        let params = json!({"id": id, "readProfile": saved, "writeProfile": if upload { json!(saved) } else { Value::Null }, "prefix": prefix});
        super::finish(app, ctx, &params);
    };
    if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Checking the bucket"), None, work, done) {
        app.ui.bucket.connect.checking = false;
        app.ui.bucket.connect.error = Some((Field::Read, e));
    }
    Ok(json!({"checking": true}))
}

/// Connect, in Add Keys…: check the fields and that they reach the bucket connection `r` records (the rule every
/// connection is made under, before any request), then list the bucket with them on a worker thread. When it answers
/// they are saved as the profile `r` reads with (never over one that is there), and the connection is approved on this
/// computer as the library records it (`bucket.approve`: the person who typed its keys here agreed to it). A refusal
/// stays in the dialog and nothing is saved.
fn confirm_keys(app: &mut LightcraftApp, r: lightcraft_engine::bucket::BucketRef) -> Result<Value, String> {
    let state = &mut app.ui.bucket.connect;
    let Some(form) = state.typed.as_mut() else { return Ok(json!({"connected": false})) };
    // another server's address is the library's word: nothing is sent to it until the person says it is theirs
    if form.needs_address_confirmed() && !form.address_confirmed() {
        let line = crate::i18n::tr("Tick the box to say this address is your server: nothing is sent to it before");
        state.error = Some((Field::Endpoint, line.to_string()));
        return Ok(json!({"connected": false}));
    }
    let upload = form.upload;
    let profile = match form.build() {
        Ok(profile) => profile,
        Err(problems) => {
            state.problems = problems;
            return Ok(json!({"connected": false}));
        }
    };
    if let Err(e) = lightcraft_engine::bucket::profile_matches(&r, &r.read_profile, &profile) {
        let line =
            crate::i18n::tr("This isn't where the connection's bucket is: check the address above against the one the library was connected with");
        state.error = Some((Field::Read, line.to_string()));
        state.detail = Some(e);
        return Ok(json!({"connected": false}));
    }
    let Some(store) = app.session.bucket.clone() else { return Ok(json!({"connected": false})) };
    state.checking = true;
    state.token += 1;
    let token = state.token;
    let (checked, at) = (profile.clone(), r.prefix.clone());
    let work = move || store.check_profile(&checked, &at).map(|_| ());
    let done = move |app: &mut LightcraftApp, ctx: &egui::Context, listed: Result<(), String>| {
        let ours = app.ui.bucket.connect.token == token && matches!(app.ui.dialog, Some(Dialog::ConnectBucket { .. }));
        if !ours {
            return;
        }
        app.ui.bucket.connect.checking = false;
        if let Err(e) = listed {
            app.ui.bucket.connect.error = Some(classify(&e));
            app.ui.bucket.connect.detail = Some(e);
            return;
        }
        // a plain function of the store, not a command: the secret goes from this form to the file and nowhere else
        let saved = app.session.bucket.as_ref().ok_or_else(|| "no bucket store".to_string()).and_then(|s| s.save_keys(&r, &profile, upload));
        if let Err(e) = saved {
            let line = if e.contains("already has a profile") {
                crate::i18n::tr("This computer already has a profile of that name. It was left as it is, and nothing was saved.")
            } else {
                crate::i18n::tr("The bucket answered, but the keys couldn't be saved on this computer")
            };
            app.ui.bucket.connect.error = Some((Field::Read, line.to_string()));
            app.ui.bucket.connect.detail = Some(e);
            return;
        }
        // saved: from here it is a profile like any other, and what was typed is forgotten
        forget(app, ctx);
        app.ui.dialog = None;
        app.ui.sidebar.reveal(crate::sidebar::SidebarSection::Buckets);
        match app.run("bucket.approve", json!({"ref": r.id})) {
            Ok(v) => {
                let shown = v["display"].as_str().unwrap_or(&r.id).to_string();
                app.toast(ctx, crate::i18n::tr_format!("Keys added for {shown}", shown = shown));
            }
            Err(e) => {
                let e = e.strip_prefix("bucket.approve: ").unwrap_or(&e).to_string();
                app.toast(ctx, crate::i18n::tr_format!("The keys were saved, but the bucket can't be used on this computer yet: {e}", e = e));
            }
        }
        crate::bucket::keys_arrived(app, ctx, Some(&r.id));
    };
    if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Checking the bucket"), None, work, done) {
        app.ui.bucket.connect.checking = false;
        app.ui.bucket.connect.error = Some((Field::Read, e));
    }
    Ok(json!({"checking": true}))
}

fn digest(text: &str) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    text.hash(&mut h);
    h.finish()
}

/// The fields of the form's service, each with the reason under it, and how another server is addressed.
/// `fixed_bucket`: the bucket is the connection's and isn't asked for (Add Keys…).
fn field_rows(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, confirm: &mut bool, form: &mut Typed, real: bool, fixed_bucket: bool) {
    use craft::ui::contract::Entry;
    let provider = form.provider;
    for field in fields(provider).iter().filter(|f| !(fixed_bucket && **f == Field::Bucket)) {
        let name = crate::i18n::tr(label(provider, *field));
        super::caption(ui, t, label(provider, *field));
        let show = |ui: &mut egui::Ui, text: &mut String| {
            let before = (text.len(), digest(text));
            let r = crate::text_field::TextField::singleline(widget(*field), text)
                .label(name)
                .hint(crate::i18n::tr(hint(provider, *field)))
                .width(f32::INFINITY)
                .masked(*field == Field::Secret)
                .show(ui);
            (r.ending, before != (text.len(), digest(text)))
        };
        let (ending, changed) = if *field == Field::Secret { form.secret.edit(|text| show(ui, text)) } else { show(ui, form.text_mut(*field)) };
        if ending == Some(crate::text_field::Ending::Return) {
            *confirm = true;
        }
        if ending == Some(crate::text_field::Ending::Escape) {
            super::super::field_escape_closes(ui);
        }
        if changed && real {
            // what was wrong with it may not be any more: said again on the next Connect if it still is
            app.ui.bucket.connect.problems.retain(|(f, _)| f != field);
            if app.ui.bucket.connect.error.as_ref().is_some_and(|(f, _)| f == field) {
                app.ui.bucket.connect.error = None;
            }
        }
        super::reason(ui, t, app, *field, error_widget(*field));
    }

    if provider == Provider::Other {
        super::caption(ui, t, "Addressing");
        let styles = [
            Entry::new(false, crate::i18n::tr("Path-style: https://server/bucket").to_string()),
            Entry::new(true, crate::i18n::tr("Virtual-hosted: https://bucket.server").to_string()),
        ];
        let width = Some(ui.available_width());
        if let Some(next) =
            crate::widgets::select(ui, "combo:bucketAddressing", crate::i18n::tr("Addressing"), form.virtual_hosted, &styles, None, width)
        {
            form.virtual_hosted = next;
        }
    }
}

/// "This address is my server: <host>", for Add Keys… to another server: unticked until the person ticks it for the
/// address as it reads, and unticked again by any edit of the address.
fn address_check(ui: &mut egui::Ui, form: &mut Typed, real: bool) {
    use craft::ui::choice::Checkbox;
    use craft::ui::contract::{Bind, Props as _, Show as _};
    let address = form.endpoint.trim().to_string();
    let host = address.split_once("://").map_or(address.as_str(), |(_, rest)| rest).split('/').next().unwrap_or_default().to_string();
    // A measuring or disabled run edits a copy only.
    let mut candidate = form.address_confirmed();
    let shown = Checkbox::new(Bind::bound(&mut candidate))
        .id_salt("bucketAddressMine")
        .label(crate::i18n::tr_format!("This address is my server: {host}", host = host))
        .tooltip(crate::i18n::tr("Connect stays off, and nothing is sent to this address, until you say it is yours").to_owned())
        .show(ui);
    if real && ui.is_enabled() {
        form.address_mine = candidate.then_some(address);
    }
    if real {
        crate::widgets::register_response("check:bucketAddressMine", shown.response.rect, &shown.response);
    }
}

/// "Also upload with these credentials".
fn upload_check(ui: &mut egui::Ui, form: &mut Typed, real: bool) {
    ui.add_space(6.0);
    {
        use craft::ui::choice::Checkbox;
        use craft::ui::contract::{Bind, Props as _, Show as _};
        // A measuring or disabled run edits a copy only.
        let mut candidate = form.upload;
        let shown = Checkbox::new(Bind::bound(&mut candidate))
            .id_salt("bucketUploadSame")
            .label(crate::i18n::tr("Also upload with these credentials").to_owned())
            .tooltip(crate::i18n::tr("For Import to Bucket: the key must be allowed to write").to_owned())
            .show(ui);
        if real && ui.is_enabled() {
            form.upload = candidate;
        }
        if real {
            crate::widgets::register_response("check:bucketUploadSame", shown.response.rect, &shown.response);
        }
    }
}

/// Add Keys…: which connection and bucket the keys are for (read only: they are the library's), the service's help,
/// its key fields (and what the connection doesn't record of the address), and where they will be saved.
pub(super) fn keys_body(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, confirm: &mut bool) {
    let Some(mut form) = app.ui.bucket.connect.typed.take() else { return };
    let Some(r) = form.keys_for.clone() else {
        app.ui.bucket.connect.typed = Some(form);
        return;
    };
    let real = !ui.is_sizing_pass() && !craft::ui::runtime::measure::active(ui.ctx());
    let head = ui.add(egui::Label::new(egui::RichText::new(crate::bucket::no_keys_headline(&r.id)).color(t.text_label)).wrap());
    if real {
        crate::widgets::register_response("text:bucketKeysFor", head.rect, &head);
    }
    super::dim(
        ui,
        t,
        crate::i18n::tr("The library says where its originals are, and never holds a key. Type this bucket's keys to use it from this computer."),
    );
    let rows = [("Service", crate::i18n::tr(super::provider_name(form.provider.name())).to_string()), ("Bucket", r.display(&r.prefix))];
    ui.add_space(4.0);
    egui::Grid::new("bucket-keys-facts").num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
        for (k, v) in rows {
            ui.label(egui::RichText::new(crate::i18n::tr(k)).color(t.text_dim).size(11.5));
            let shown = ui.add(egui::Label::new(egui::RichText::new(&v).color(t.text_label).size(11.5)).selectable(true).truncate());
            if real {
                crate::widgets::register_response(format!("text:bucketFact:{}", k.to_lowercase()), shown.rect, &shown);
            }
            ui.end_row();
        }
    });
    // The address is the library's word, and a library can come from anyone: the keys typed here are used with it, so
    // it is said plainly before they are typed.
    if let Some(address) = r.endpoint.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
        let line = crate::i18n::tr_format!(
            "This library says the bucket is at {address}. The keys you type are used with that address and saved for it: check that it is yours.",
            address = address
        );
        let warned = ui.add(egui::Label::new(egui::RichText::new(line).color(t.caution)).wrap());
        if real {
            crate::widgets::register_response("text:bucketKeysAddress", warned.rect, &warned);
        }
    }
    ui.add_space(4.0);
    super::dim(ui, t, crate::i18n::tr(help(form.provider)));
    field_rows(app, ui, t, confirm, &mut form, real, true);
    if form.needs_address_confirmed() {
        address_check(ui, &mut form, real);
    }

    // (uploads: only when the connection uploads with another profile, and that one isn't on this computer either)
    let profiles = &app.ui.bucket.connect.refs["profiles"];
    let here = |name: &str| profiles.as_array().is_some_and(|a| a.iter().any(|p| p == name));
    let uploads = r.write_profile.as_deref().filter(|w| !w.trim().is_empty() && *w != r.read_profile && !here(w));
    match uploads {
        Some(_) => upload_check(ui, &mut form, real),
        None => form.upload = false,
    }
    let file = app.ui.bucket.connect.refs["credentialsFile"].as_str().unwrap_or_default().to_string();
    let note = crate::i18n::tr_format!(
        "Saved on this computer once the bucket answers, as the profile “{profile}” in {file}.",
        profile = r.read_profile,
        file = file
    );
    super::dim(ui, t, &note);
    app.ui.bucket.connect.typed = Some(form);
}

/// The form: the service, its help, its fields with the reasons under them, and whether to upload with the same
/// credentials. `saved`: there are saved profiles to go back to. `file`: where the credentials will be saved.
pub(super) fn body(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, confirm: &mut bool, saved: bool, file: &str) {
    use craft::ui::contract::Entry;
    let Some(mut form) = app.ui.bucket.connect.typed.take() else { return };
    let real = !ui.is_sizing_pass() && !craft::ui::runtime::measure::active(ui.ctx());
    let services = [Provider::S3, Provider::R2, Provider::B2, Provider::Other];
    let entries: Vec<Entry<String>> =
        services.iter().map(|p| Entry::new(p.name().to_string(), crate::i18n::tr(super::provider_name(p.name())).to_string())).collect();
    let picked = crate::widgets::select(
        ui,
        "combo:bucketProvider",
        crate::i18n::tr("Service"),
        form.provider.name().to_string(),
        &entries,
        None,
        Some(ui.available_width()),
    );
    if let Some(next) = picked.and_then(|name| Provider::parse(&name)) {
        // (what was typed stays: the same key is tried under another service)
        form.provider = next;
        app.ui.bucket.connect.problems.clear();
        app.ui.bucket.connect.error = None;
    }
    super::dim(ui, t, crate::i18n::tr(help(form.provider)));
    field_rows(app, ui, t, confirm, &mut form, real, false);

    upload_check(ui, &mut form, real);
    let note = crate::i18n::tr_format!(
        "Saved on this computer once the bucket answers, as a profile in {file}. The library never holds a key.",
        file = file
    );
    super::dim(ui, t, &note);
    let back = saved && crate::widgets::text_button(ui, "bucketSavedProfile", "Use a Saved Profile…", false).clicked();
    app.ui.bucket.connect.typed = Some(form);
    if back && real {
        forget(app, ui.ctx());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "TYPED-NOT-A-KEY";
    const SECRET: &str = "typed-not-a-secret";

    fn typed(provider: Provider) -> Typed {
        let mut f = Typed::new(provider);
        f.key_id = format!("  {KEY}\n");
        f.secret = Secret::new(format!("\t{SECRET} \n"));
        f.bucket = " my-photos ".into();
        f
    }

    fn about(r: &Result<Profile, Vec<(Field, String)>>) -> Vec<Field> {
        r.as_ref().err().map(|p| p.iter().map(|(f, _)| *f).collect()).unwrap_or_default()
    }

    #[test]
    fn each_service_makes_its_profile_from_its_own_fields_with_pasted_white_space_dropped() {
        let key = Credentials { key_id: KEY.into(), secret: Secret::new(SECRET) };
        let mut s3 = typed(Provider::S3);
        s3.region = " eu-west-1 ".into();
        assert_eq!(s3.build().unwrap(), Profile::new(Provider::S3, None, "eu-west-1", "my-photos", key.clone()));
        assert_eq!(s3.key_id, KEY, "the field shows what is used");

        let account = "0123456789abcdef0123456789abcdef";
        let mut r2 = typed(Provider::R2);
        r2.account = format!("https://{account}.r2.cloudflarestorage.com/my-photos");
        // (a region left from another service is not R2's)
        r2.region = "eu-west-1".into();
        let p = r2.build().unwrap();
        assert_eq!(p, Profile::new(Provider::R2, Some(format!("https://{account}.r2.cloudflarestorage.com")), "", "my-photos", key.clone()));
        assert_eq!(p.region, "auto");

        let mut b2 = typed(Provider::B2);
        b2.endpoint = "s3.us-west-004.backblazeb2.com".into();
        let p = b2.build().unwrap();
        assert_eq!((p.endpoint.as_deref(), p.region.as_str()), (Some("https://s3.us-west-004.backblazeb2.com"), "us-west-004"));

        let mut other = typed(Provider::Other);
        other.endpoint = "storage.example.com".into();
        other.region = "us-east-1".into();
        assert_eq!(other.build().unwrap().addressing, AddressingStyle::Path);
        other.virtual_hosted = true;
        let p = other.build().unwrap();
        assert_eq!((p.endpoint.as_deref(), p.addressing), (Some("https://storage.example.com"), AddressingStyle::VirtualHosted));
    }

    #[test]
    fn what_is_wrong_is_said_under_its_field_before_any_request_and_never_quotes_a_key() {
        // every empty field of the service, at once
        assert_eq!(about(&Typed::new(Provider::S3).build()), [Field::KeyId, Field::Secret, Field::Region, Field::Bucket]);
        assert_eq!(about(&Typed::new(Provider::R2).build()), [Field::Account, Field::KeyId, Field::Secret, Field::Bucket]);
        assert_eq!(about(&Typed::new(Provider::B2).build()), [Field::KeyId, Field::Secret, Field::Bucket, Field::Endpoint]);
        assert_eq!(about(&Typed::new(Provider::Other).build()), [Field::Endpoint, Field::Region, Field::KeyId, Field::Secret, Field::Bucket]);

        let mut r2 = typed(Provider::R2);
        r2.account = "my-account".into();
        assert_eq!(about(&r2.build()), [Field::Account]);
        let mut b2 = typed(Provider::B2);
        b2.endpoint = "http://s3.us-west-004.backblazeb2.com".into();
        assert_eq!(about(&b2.build()), [Field::Endpoint]);
        let mut s3 = typed(Provider::S3);
        s3.region = "US West".into();
        s3.bucket = "My Photos".into();
        assert_eq!(about(&s3.build()), [Field::Bucket, Field::Region]);

        // plain http:// reaches this computer only
        let mut other = typed(Provider::Other);
        other.region = "us-east-1".into();
        other.endpoint = "http://storage.example.com".into();
        assert_eq!(about(&other.build()), [Field::Endpoint]);
        other.endpoint = "http://127.0.0.1:9000".into();
        assert!(other.build().is_ok());

        // a key with a space or a line break in it was not copied whole
        let mut split = typed(Provider::S3);
        split.region = "us-west-2".into();
        split.key_id = "TYPED NOT-A-KEY".into();
        split.secret = Secret::new("typed-not\na-secret");
        let r = split.build();
        assert_eq!(about(&r), [Field::KeyId, Field::Secret]);
        let said = format!("{r:?}");
        assert!(!said.contains("typed-not") && !said.contains("NOT-A-KEY"), "{said}");
    }

    #[test]
    fn what_is_typed_does_not_print() {
        let mut f = typed(Provider::R2);
        f.account = "0123456789abcdef0123456789abcdef".into();
        let shown = format!("{f:?} {f:#?}");
        assert!(!shown.contains(SECRET) && !shown.contains(KEY) && !shown.contains("0123456789abcdef"), "{shown}");
        assert!(shown.contains("my-photos"), "the rest does: {shown}");
    }

    #[test]
    fn a_refusal_of_typed_credentials_goes_under_the_field_to_look_at() {
        for (error, field) in [
            ("s3://b/: access denied (SignatureDoesNotMatch: the signature does not match)", Field::Secret),
            ("s3://b/: access denied (InvalidAccessKeyId: no such key)", Field::KeyId),
            ("s3://b/: HTTP 404 (NoSuchBucket)", Field::Bucket),
            ("s3://b/: access denied (AccessDenied)", Field::Read),
            (lightcraft_engine::bucket::BUCKET_OFFLINE, Field::Read),
        ] {
            assert_eq!(classify(error).0, field, "{error}");
        }
    }
}
