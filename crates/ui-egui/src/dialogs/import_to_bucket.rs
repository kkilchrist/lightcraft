//! File ▸ Import to Bucket… (`dialog.importToBucket`): import photos from this computer while their originals are
//! copied into a connected bucket (`bucket.import`, `docs/bucket-originals.md` "Importing with upload").
//!
//! The dialog names the bucket (a connection with an upload profile on this computer), the files and folders (typed or
//! pasted one per line, or chosen with the file dialog where the host has one) and whether Smart Previews are built
//! now, and says in a sentence what happens. Import reads, hashes and pins the files on a worker thread
//! ([`lightcraft_engine::bucket::UploadImport`]), with the `bucketImport` row on the activity stack that stops it; the
//! photos then join the library at once and their uploads run in the background (the `bucketUpload` row).

use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::state::Dialog;
use crate::theme::Tokens;

/// What the open dialog knows besides its fields (session only).
#[derive(Clone, Debug, Default)]
pub struct ImportState {
    /// The credentials profiles on this computer when the dialog opened (`bucket.references`).
    pub(crate) profiles: Vec<String>,
    /// Why the last Import didn't start.
    pub(crate) error: Option<String>,
    /// An import into a bucket is reading its files.
    pub(crate) running: bool,
}

/// Why reference `r` can't take an import with upload on this computer, when it can't: it has no upload profile, or
/// that profile isn't in the credentials file here (`profiles`).
pub(crate) fn upload_problem(r: &lightcraft_engine::bucket::BucketRef, profiles: &[String]) -> Option<String> {
    match r.write_profile.as_deref().map(str::trim).filter(|w| !w.is_empty()) {
        None => Some(crate::i18n::tr("This bucket has no upload profile: connect it again with one (File → Connect Bucket…)").to_string()),
        Some(w) if !profiles.iter().any(|p| p == w) => {
            Some(crate::i18n::tr_format!("Its upload profile “{profile}” isn't in the credentials file on this computer", profile = w))
        }
        Some(_) => None,
    }
}

/// Why File ▸ Import to Bucket… can't be used now (the menu's state; the dialog says more): this window reads no
/// buckets, or no connected bucket has an upload profile. Reads no file.
pub(crate) fn unavailable(app: &LightcraftApp) -> Option<&'static str> {
    if !crate::bucket::reads_buckets(app) {
        Some("This window doesn't read buckets")
    } else if !app.session.bucket_refs.iter().any(|r| r.write_profile.as_deref().is_some_and(|w| !w.trim().is_empty())) {
        Some("No connected bucket has an upload profile: connect one with an upload profile (File → Connect Bucket…)")
    } else {
        None
    }
}

/// The paths a `paths` param holds: a list, or one path (what a folder dialog answers).
fn paths_param(p: &Value) -> Vec<String> {
    match p.get("paths") {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).map(str::to_string).collect(),
        Some(Value::String(s)) if !s.trim().is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

/// The paths the field holds, one per line.
fn lines(text: &str) -> Vec<String> {
    text.lines().map(str::trim).filter(|l| !l.is_empty()).map(str::to_string).collect()
}

/// `dialog.importToBucket {ref?, paths?, smartPreviews?, choose?: "files" | "folder"}`: open the dialog (or, when it
/// is open, add `paths` to it). `choose` asks the host's file dialog first; its answer comes back as `paths`.
pub(crate) fn open(app: &mut LightcraftApp, id: &str, p: &Value) -> Result<Value, String> {
    if let Some(why) = unavailable(app) {
        return Err(crate::i18n::tr(why).to_string());
    }
    let mut paths = paths_param(p);
    if paths.is_empty()
        && let Some(choose) = p.get("choose").and_then(Value::as_str)
    {
        use crate::pick::{PickRequest, Picked};
        let (req, folder) = match choose {
            "folder" => (PickRequest::folder(crate::i18n::tr("Import to Bucket")), true),
            _ => (
                PickRequest::files(
                    Some(crate::i18n::tr("Import to Bucket").into()),
                    crate::i18n::tr("Photos"),
                    lightcraft_engine::import::EXTENSIONS,
                ),
                false,
            ),
        };
        let now = move |s: &mut crate::Services| {
            if folder { s.pick_folder.as_mut().map(|f| f().into_iter().collect()) } else { s.pick_files.as_mut().map(|f| f()) }
        };
        match crate::pick::ask(app, id, p, "paths", req, now) {
            Picked::Now(v) => paths = v,
            Picked::Later => return Ok(json!({"choosing": true})),
            Picked::Unavailable => return Err(crate::i18n::tr("There is no file dialog here: type the paths of the files or folders").to_string()),
        }
        if paths.is_empty() {
            return Ok(Value::Null);
        }
    }
    let smart = p.get("smartPreviews").and_then(Value::as_bool);
    let wanted = p.get("ref").and_then(Value::as_str).map(str::to_string);
    // an open dialog takes the paths chosen for it, keeping what was set in it
    if let Some(Dialog::ImportToBucket { reference, paths: text, smart_previews }) = app.ui.dialog.as_mut() {
        for path in paths {
            if !lines(text).contains(&path) {
                if !text.trim().is_empty() && !text.ends_with('\n') {
                    text.push('\n');
                }
                text.push_str(&path);
            }
        }
        if let Some(r) = wanted {
            *reference = r;
        }
        if let Some(s) = smart {
            *smart_previews = s;
        }
        return Ok(json!({"paths": lines(text)}));
    }
    let refs = app.run("bucket.references", json!({}))?;
    let profiles: Vec<String> =
        refs["profiles"].as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
    let reference = match wanted {
        Some(r) if app.session.bucket_refs.iter().any(|b| b.id == r) => r,
        Some(r) => return Err(crate::i18n::tr_format!("No bucket is connected as “{name}”", name = r)),
        // the first that can take it here, else the first with an upload profile (the dialog says what's missing)
        None => app
            .session
            .bucket_refs
            .iter()
            .find(|r| upload_problem(r, &profiles).is_none())
            .or_else(|| app.session.bucket_refs.iter().find(|r| r.write_profile.is_some()))
            .map(|r| r.id.clone())
            .unwrap_or_default(),
    };
    app.ui.bucket.import = ImportState { profiles, running: app.ui.bucket.import.running, error: None };
    app.ui.dialog = Some(Dialog::ImportToBucket { reference, paths: paths.join("\n"), smart_previews: smart.unwrap_or(true) });
    Ok(json!({"paths": paths}))
}

/// Import can be pressed: a bucket that can take it, at least one path, no import into a bucket running.
pub(crate) fn can_confirm(app: &LightcraftApp, dlg: &Dialog) -> bool {
    let Dialog::ImportToBucket { reference, paths, .. } = dlg else { return false };
    let usable =
        app.session.bucket_refs.iter().find(|r| r.id == *reference).is_some_and(|r| upload_problem(r, &app.ui.bucket.import.profiles).is_none());
    usable && !lines(paths).is_empty() && !app.ui.bucket.import.running
}

/// Import: check the request with the engine, then read the files on a worker thread; the dialog closes. A refusal
/// keeps it open with the reason under the fields (and is the command's error, for automation).
pub(crate) fn confirm(app: &mut LightcraftApp, dlg: &Dialog) -> Result<Value, String> {
    let Dialog::ImportToBucket { reference, paths, smart_previews } = dlg else { return Ok(Value::Null) };
    let refused = |app: &mut LightcraftApp, why: String| {
        app.ui.bucket.import.error = Some(why.clone());
        Err(why)
    };
    app.ui.bucket.import.error = None;
    if app.ui.bucket.import.running {
        return refused(app, crate::i18n::tr("Photos are being imported into a bucket: wait until that import ends").to_string());
    }
    let Some(r) = app.session.bucket_refs.iter().find(|r| r.id == *reference).cloned() else {
        return refused(app, crate::i18n::tr("Choose a bucket").to_string());
    };
    if let Some(why) = upload_problem(&r, &app.ui.bucket.import.profiles) {
        return refused(app, why);
    }
    let paths = lines(paths);
    if paths.is_empty() {
        return refused(app, crate::i18n::tr("Add the files or folders to import").to_string());
    }
    start(app, &r.id, paths, *smart_previews).or_else(|e| refused(app, e))
}

#[cfg(not(target_arch = "wasm32"))]
fn start(app: &mut LightcraftApp, reference: &str, paths: Vec<String>, smart: bool) -> Result<Value, String> {
    // (Smart Previews are built after, in the background: not while the import holds the session)
    let params = json!({"ref": reference, "paths": paths});
    let mut job = lightcraft_engine::bucket::UploadImport::new(&mut app.session, &params).map_err(|e| {
        let e = e.to_string();
        e.strip_prefix("bucket.import: ").unwrap_or(&e).to_string()
    })?;
    let generation = app.session.library_generation();
    let label = crate::i18n::tr("Importing photos into a bucket").to_string();
    let work = move || {
        job.prepare();
        job
    };
    let done = move |app: &mut LightcraftApp, ctx: &egui::Context, job: lightcraft_engine::bucket::UploadImport| {
        app.ui.bucket.import.running = false;
        if app.session.library_generation() != generation {
            job.abandon(&mut app.session);
            app.toast(ctx, crate::i18n::tr("Another library was opened: the import into the bucket stopped and nothing was added"));
            return;
        }
        match app.session.execute_fn("bucket.import", |s| job.finish(s)) {
            Ok(v) => finished(app, ctx, &v, smart),
            Err(e) => app.toast_error(ctx, crate::i18n::tr_format!("Import failed: {e}", e = e)),
        }
    };
    crate::tasks::spawn(app, &label, None, work, done)?;
    app.ui.bucket.import.running = true;
    Ok(json!({"importing": true}))
}

#[cfg(target_arch = "wasm32")]
fn start(_app: &mut LightcraftApp, _reference: &str, _paths: Vec<String>, _smart: bool) -> Result<Value, String> {
    Err(crate::i18n::tr("This window doesn't read buckets").to_string())
}

/// The import ended: show its photos, build their Smart Previews in the background when asked, and say what happened.
#[cfg(not(target_arch = "wasm32"))]
fn finished(app: &mut LightcraftApp, ctx: &egui::Context, v: &Value, smart: bool) {
    // their grid thumbnails kept from the files in hand, on a worker
    crate::bucket_control::keep_thumbnails(app, v);
    let ids = |k: &str| -> Vec<u64> { v[k].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default() };
    let (imported, restored) = (ids("imported"), ids("restored"));
    let len = |k: &str| v[k].as_array().map_or(0, Vec::len);
    if let Some(first) = imported.first().or(restored.first()).copied() {
        if !app.session.visible().contains(&lightcraft_catalog::PhotoId(first)) {
            let _ = app.run("library.source", json!({"kind": "all"}));
        }
        let _ = app.run("library.select", json!({"ids": [first]}));
    }
    if smart
        && !imported.is_empty()
        && let Err(e) = app.run("library.smartPreviews", json!({"ids": imported, "background": true}))
    {
        app.toast(ctx, e);
    }
    crate::bucket::originals_changed(app);
    let n = imported.len();
    let mut msg = if v["cancelled"].as_bool() == Some(true) {
        crate::i18n::tr_format!("Import cancelled · {} photo{} added", n, crate::i18n::plural_s(n))
    } else {
        crate::i18n::tr_format!("Imported {} photo{}", n, crate::i18n::plural_s(n))
    };
    let queued = v["uploads"]["queued"].as_u64().unwrap_or(0);
    if queued > 0 {
        msg.push_str(&crate::i18n::tr_format!(" · uploading {} original{} in the background", queued, crate::i18n::plural_s(queued as usize)));
    }
    if len("duplicates") > 0 {
        msg.push_str(&crate::i18n::tr_format!(" · {} duplicate{} skipped", len("duplicates"), crate::i18n::plural_s(len("duplicates"))));
    }
    if len("failed") > 0 {
        msg.push_str(&crate::i18n::tr_format!(" · {} not readable", len("failed")));
    }
    app.toast(ctx, msg);
}

/// The dialog stays open after a refused Import (the reason shows under the fields).
pub(crate) fn keeps_open_on_error(dlg: &Dialog) -> bool {
    matches!(dlg, Dialog::ImportToBucket { .. })
}

fn caption(ui: &mut egui::Ui, t: &Tokens, text: &str) {
    ui.add_space(8.0);
    ui.label(egui::RichText::new(crate::i18n::tr(text)).color(t.text_label));
}

fn dim(ui: &mut egui::Ui, t: &Tokens, text: &str) {
    ui.add(egui::Label::new(egui::RichText::new(text).color(t.text_dim).size(11.5)).wrap());
}

/// A line that says why something can't be done, read out when it shows.
fn problem(ui: &mut egui::Ui, t: &Tokens, widget: &str, text: &str) {
    let r = ui.add(egui::Label::new(egui::RichText::new(text).color(t.caution)).wrap());
    crate::widgets::register_response(widget, r.rect, &r);
    crate::widgets::announce_live(&r);
}

/// The body: what happens, the bucket, the files, Smart Previews, and why Import can't be pressed.
pub(crate) fn body(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens, confirm: &mut bool, dlg: &mut Dialog) {
    let _ = confirm;
    let Dialog::ImportToBucket { reference, paths, smart_previews } = dlg else { return };
    dim(
        ui,
        t,
        crate::i18n::tr(
            "The photos join My Photos now and their originals are copied into the bucket in the background. The files you choose stay where they are: nothing is deleted. Until an original is uploaded, LightCraft's only copy of it is in this computer's folder of originals waiting to upload; uploads that don't finish go on when the library next opens.",
        ),
    );

    caption(ui, t, "Bucket");
    let entries: Vec<craft::ui::contract::Entry<String>> = app
        .session
        .bucket_refs
        .iter()
        .map(|r| craft::ui::contract::Entry::new(r.id.clone(), format!("{} · {}", r.id, r.display(&r.prefix))))
        .collect();
    let placeholder = Some(crate::i18n::tr("Choose a bucket").to_string());
    if let Some(next) = crate::widgets::select(
        ui,
        "combo:importBucketRef",
        crate::i18n::tr("Bucket"),
        reference.clone(),
        &entries,
        placeholder,
        Some(ui.available_width()),
    ) {
        *reference = next;
        app.ui.bucket.import.error = None;
    }
    if let Some(r) = app.session.bucket_refs.iter().find(|r| r.id == *reference)
        && let Some(why) = upload_problem(r, &app.ui.bucket.import.profiles)
    {
        problem(ui, t, "text:importBucketRefProblem", &why);
    }

    caption(ui, t, "Files and folders");
    let r = crate::text_field::TextField::multiline("field:importBucketPaths", paths)
        .label(crate::i18n::tr("Files and folders"))
        .hint(crate::i18n::tr("One file or folder per line"))
        .width(f32::INFINITY)
        .rows(4)
        .show(ui);
    if ui.is_enabled() && super::frame::just_opened(ui, "field:importBucketPaths") && lines(paths).is_empty() {
        crate::text_field::focus_id(ui.ctx(), r.response.id);
    }
    if r.cancelled() {
        super::field_escape_closes(ui);
    }
    if app.services.picker.is_some() || app.services.pick_files.is_some() || app.services.pick_folder.is_some() {
        ui.horizontal(|ui| {
            let mut choose = None;
            if super::dialog_button(ui, "button:importBucketFiles", "Choose Files…") {
                choose = Some("files");
            }
            if super::dialog_button(ui, "button:importBucketFolder", "Choose Folder…") {
                choose = Some("folder");
            }
            if let Some(kind) = choose
                && let Err(e) = app.run("dialog.importToBucket", json!({"choose": kind}))
            {
                app.toast(ui.ctx(), e);
            }
        });
    }
    let n = lines(paths).len();
    if n > 0 {
        dim(
            ui,
            t,
            &crate::i18n::tr_format!(
                "{n} file{} or folder{} (folders are read with their subfolders)",
                crate::i18n::plural_s(n),
                crate::i18n::plural_s(n),
                n = n
            ),
        );
    }

    ui.add_space(8.0);
    super::dialog_check(ui, "check:importBucketSmart", "Build Smart Previews", smart_previews);
    dim(ui, t, crate::i18n::tr("Edit the photos from their Smart Previews once the originals are only in the bucket."));

    if let Some(e) = app.ui.bucket.import.error.clone() {
        ui.add_space(6.0);
        problem(ui, t, "text:importBucketError", &e);
    }
    if app.ui.bucket.import.running {
        ui.add_space(6.0);
        dim(ui, t, crate::i18n::tr("Another import into a bucket is reading its files: Import waits until it ends."));
    }
}

#[cfg(test)]
mod tests {
    use super::{lines, paths_param};
    use serde_json::json;

    #[test]
    fn paths_come_one_per_line_or_from_either_kind_of_param() {
        assert_eq!(lines(" /a/b.ARW \n\n/c \n"), vec!["/a/b.ARW", "/c"]);
        assert_eq!(paths_param(&json!({"paths": ["/a", "/b"]})), vec!["/a", "/b"]);
        assert_eq!(paths_param(&json!({"paths": "/folder"})), vec!["/folder"], "a folder dialog answers one path");
        assert!(paths_param(&json!({})).is_empty());
    }
}
