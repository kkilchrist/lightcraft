//! Bucket Uploads (`dialog.bucketUploads`): every original imported into a bucket that isn't in it yet, with its state
//! and why it waits or failed, Try Again for one and Try Again for All (`bucket.uploads {retry}`). Read from the upload
//! queue in memory each frame it is open (no command per frame); cancelling is the `bucketUpload` row's stop button.

use crate::LightcraftApp;
use crate::theme::Tokens;

/// `dialog.bucketUploads`: open the list.
pub(crate) fn open(app: &mut LightcraftApp) -> Result<serde_json::Value, String> {
    if !crate::bucket::reads_buckets(app) {
        return Err(crate::i18n::tr("This window doesn't read buckets").to_string());
    }
    app.ui.dialog = Some(crate::state::Dialog::BucketUploads);
    Ok(serde_json::json!({"pending": crate::bucket::pending_under(app, None)}))
}

/// The most rows shown before the list scrolls.
const LIST_HEIGHT: f32 = 300.0;

pub(crate) fn body(app: &mut LightcraftApp, ui: &mut egui::Ui, t: &Tokens) {
    let mut list = crate::bucket::pending_originals(app);
    // the stopped ones first: they are the ones to act on
    list.sort_by_key(|o| (!o.state.retryable(), o.name.to_lowercase()));
    let stopped = list.iter().filter(|o| o.state.retryable()).count();
    let n = list.len();
    let unreadable = crate::bucket::pending_unreadable(app);
    let summary = if let Some(why) = &unreadable {
        // (what was read before is listed; more may wait there: never "every original is in it")
        crate::i18n::tr_format!(
            "The folder of originals waiting to upload can't be read ({why}): {n} known not in the bucket yet; there may be more.",
            why = why,
            n = n
        )
    } else if n == 0 {
        crate::i18n::tr("Every original imported into a bucket is in it.").to_string()
    } else if stopped > 0 {
        crate::i18n::tr_format!("{n} original{} not in the bucket yet · {stopped} stopped", crate::i18n::plural_s(n), n = n, stopped = stopped)
    } else {
        crate::i18n::tr_format!("{n} original{} not in the bucket yet", crate::i18n::plural_s(n), n = n)
    };
    let r = ui.add(egui::Label::new(egui::RichText::new(summary).color(if unreadable.is_some() { t.caution } else { t.text })).wrap());
    crate::widgets::register_response("text:bucketUploadsSummary", r.rect, &r);
    crate::widgets::announce_live(&r);
    if n > 0 {
        ui.add(
            egui::Label::new(
                egui::RichText::new(crate::i18n::tr(
                    "Until an original is uploaded, LightCraft's only copy of it is in this computer's folder of originals waiting to upload (not the download cache: clearing downloads never removes it). Uploads go on in the background and when the library next opens; the stop button on the upload's activity row stops them.",
                ))
                .color(t.caution)
                .size(11.5),
            )
            .wrap(),
        );
    }
    ui.add_space(6.0);
    let mut retry: Option<Option<Vec<String>>> = None;
    egui::ScrollArea::vertical().max_height(LIST_HEIGHT).auto_shrink([false, true]).show(ui, |ui| {
        for o in &list {
            ui.separator();
            ui.horizontal(|ui| {
                ui.vertical(|ui| {
                    ui.set_width((ui.available_width() - 100.0).max(120.0));
                    ui.add(egui::Label::new(egui::RichText::new(&o.name).color(t.text).strong()).truncate());
                    let text = crate::bucket::upload_text(&o.state);
                    let color = if o.state.retryable() { t.caution } else { t.text_label };
                    let line = ui.add(egui::Label::new(egui::RichText::new(&text).color(color).size(11.5)).wrap());
                    crate::widgets::register_response(format!("text:bucketUpload:{}", o.path), line.rect, &line);
                    if let crate::bucket::Upload::Waiting(why) | crate::bucket::Upload::Failed(why) = &o.state {
                        line.on_hover_text(why);
                    }
                    let place = format!("{} · {} MB", crate::bucket::location_text(app, &o.path), crate::bucket::mb(o.size));
                    ui.add(egui::Label::new(egui::RichText::new(place).color(t.text_dim).size(11.0)).truncate());
                });
                if o.state.retryable() && super::dialog_button(ui, &format!("button:bucketUploadRetry:{}", o.path), "Try Again") {
                    retry = Some(Some(vec![o.path.clone()]));
                }
            });
        }
    });
    if list.iter().any(|o| matches!(o.state, crate::bucket::Upload::Uploading { .. } | crate::bucket::Upload::Queued)) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(300));
    }
    if stopped > 0 {
        ui.add_space(6.0);
        if super::dialog_button(ui, "button:bucketUploadsRetryAll", "Try Again for All") {
            retry = Some(None);
        }
    }
    if let Some(paths) = retry {
        crate::bucket::retry_uploads(app, ui.ctx(), paths);
    }
}
