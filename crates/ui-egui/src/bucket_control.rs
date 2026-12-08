//! Bucket commands from the control channel (an agent, `mcp --connect`) that make requests or wait: `bucket.add`,
//! `bucket.import`, `bucket.fetch`, `bucket.list`, `bucket.connect` (its check), and `bucket.uploads` with `wait`. The
//! others (`approve`, `disconnect`, `cache`, `uploads` without `wait`) make no request and run as they come (the
//! engine refuses any request on the window's thread: [`lightcraft_engine::bucket::set_window_thread`]). In the window they run as the engine's steps
//! ([`lightcraft_engine::bucket::BucketAdd`] and the others): the session's part on the UI thread, the requests,
//! downloads and waits on a worker, answered when they end, so the window never stops answering while a bucket is
//! slow or can't be reached. (The headless CLI and MCP session run them in one go: nothing there to keep answering.)

use std::sync::mpsc::Sender;

use serde_json::{Value, json};

use crate::LightcraftApp;
use crate::control::{self, Outcome};

/// Whether `id` with `p` is run here (then [`ask`] answers it).
pub fn handles(id: &str, p: &Value) -> bool {
    match id {
        "bucket.add" | "bucket.import" | "bucket.fetch" | "bucket.list" | "bucket.connect" => true,
        "bucket.uploads" => p.get("wait").and_then(Value::as_bool) == Some(true),
        _ => false,
    }
}

/// The longest a wait for uploads lasts unless `timeoutS` says otherwise (as the engine's).
const WAIT_DEFAULT_S: u64 = 3600;

fn wait_limit(p: &Value) -> std::time::Duration {
    std::time::Duration::from_secs(p.get("timeoutS").and_then(Value::as_u64).unwrap_or(WAIT_DEFAULT_S))
}

/// Run `id` with `p` off the UI thread; `reply` gets its answer when it ends.
#[cfg(not(target_arch = "wasm32"))]
pub fn ask(app: &mut LightcraftApp, id: &str, p: &Value, reply: Sender<Value>) -> Outcome {
    use lightcraft_engine::bucket::{BucketAdd, BucketFetch, BucketList, UploadImport};
    let generation = app.session.library_generation();
    let answer = move |r: Result<Value, String>| {
        // (a caller that gave up has no one to send to)
        let _ = reply.send(match r {
            Ok(v) => control::success(v),
            Err(e) => control::failure(e),
        });
    };
    let moved = "another library was opened before it ended";
    // (`wait`: the answer comes once the Smart Previews of the originals it brought here are there)
    let wait = p.get("wait").and_then(Value::as_bool) == Some(true);
    let started = match id {
        "bucket.add" => BucketAdd::new(&mut app.session, p).map_err(|e| e.to_string()).and_then(|mut job| {
            let work = move || {
                job.prepare();
                job
            };
            let done = move |app: &mut LightcraftApp, _: &egui::Context, job: BucketAdd| {
                if app.session.library_generation() != generation {
                    job.abandon();
                    return answer(Err(format!("bucket.add: {moved}")));
                }
                let r = app.session.execute_fn("bucket.add", |s| job.finish(s)).map_err(|e| e.to_string());
                crate::bucket::originals_changed(app);
                match r {
                    Ok(v) => with_thumbnails(
                        app,
                        v,
                        Box::new(move |app, v| with_smart_previews(app, v, &["imported", "restored"], wait, Box::new(move |_, v| answer(Ok(v))))),
                    ),
                    Err(e) => answer(Err(e)),
                }
            };
            crate::tasks::spawn(app, crate::i18n::tr("Adding photos from a bucket"), None, work, done)
        }),
        "bucket.fetch" => BucketFetch::new(&mut app.session, p).map_err(|e| e.to_string()).and_then(|mut job| {
            let work = move || {
                job.run();
                job
            };
            let done = move |app: &mut LightcraftApp, _: &egui::Context, job: BucketFetch| {
                let r = job.finish(&mut app.session).map_err(|e| e.to_string());
                crate::bucket::originals_changed(app);
                match r {
                    Ok(v) => with_smart_previews(app, v, &["fetched", "alreadyLocal"], wait, Box::new(move |_, v| answer(Ok(v)))),
                    Err(e) => answer(Err(e)),
                }
            };
            crate::tasks::spawn(app, crate::i18n::tr("Downloading originals"), None, work, done)
        }),
        "bucket.list" => BucketList::new(&mut app.session, p).map_err(|e| e.to_string()).and_then(|mut job| {
            let work = move || {
                job.run();
                job
            };
            let done = move |app: &mut LightcraftApp, _: &egui::Context, job: BucketList| {
                answer(job.finish(&mut app.session).map_err(|e| e.to_string()));
            };
            crate::tasks::spawn(app, crate::i18n::tr("Listing a bucket"), None, work, done)
        }),
        "bucket.connect" => lightcraft_engine::bucket::connect_check(&app.session, p).map_err(|e| e.to_string()).and_then(|(store, r)| {
            // listed on a worker first: the command then takes that check instead of listing on this thread
            let params = p.clone();
            let work = move || store.check_reference(&r).map(|_| ());
            let done = move |app: &mut LightcraftApp, _: &egui::Context, checked: Result<(), String>| {
                answer(checked.map_err(|e| format!("bucket.connect: {e}")).and_then(|()| app.run("bucket.connect", params)));
            };
            crate::tasks::spawn(app, crate::i18n::tr("Checking the bucket"), None, work, done)
        }),
        "bucket.import" => {
            let limit = wait_limit(p);
            // (`smartPreviews: true`, from before they were made by themselves: wait for them)
            let previews = wait || p.get("smartPreviews").and_then(Value::as_bool) == Some(true);
            let mut params = p.clone();
            if let Some(o) = params.as_object_mut() {
                o.remove("wait");
            }
            UploadImport::new(&mut app.session, &params).map_err(|e| e.to_string()).and_then(|mut job| {
                let work = move || {
                    job.prepare();
                    job
                };
                let done = move |app: &mut LightcraftApp, _: &egui::Context, job: UploadImport| {
                    if app.session.library_generation() != generation {
                        job.abandon(&mut app.session);
                        return answer(Err(format!("bucket.import: {moved}")));
                    }
                    let r = app.session.execute_fn("bucket.import", |s| job.finish(s)).map_err(|e| e.to_string());
                    crate::bucket::originals_changed(app);
                    let v = match r {
                        Ok(v) => v,
                        Err(e) => return answer(Err(e)),
                    };
                    with_thumbnails(
                        app,
                        v,
                        Box::new(move |app, v| {
                            with_smart_previews(
                                app,
                                v,
                                &["imported", "restored"],
                                previews,
                                Box::new(move |app, v| waited(app, v, wait, limit, answer)),
                            )
                        }),
                    );
                };
                crate::tasks::spawn(app, crate::i18n::tr("Importing photos into a bucket"), None, work, done)
            })
        }
        "bucket.uploads" => {
            // retry and confirm at once; the wait on a worker; then the queue as it is
            let mut params = p.clone();
            if let Some(o) = params.as_object_mut() {
                o.remove("wait");
            }
            match (app.run("bucket.uploads", params), app.session.bucket_uploads.clone()) {
                (Err(e), _) => Err(e),
                (Ok(_), None) => Err("bucket.uploads: this session doesn't upload to buckets".to_string()),
                (Ok(first), Some(uploads)) => {
                    let limit = wait_limit(p);
                    let work = move || uploads.wait(None, limit);
                    let done = move |app: &mut LightcraftApp, _: &egui::Context, finished: bool| {
                        let r = app.run("bucket.uploads", json!({})).map(|mut v| {
                            v["finished"] = json!(finished);
                            for k in ["confirmed", "retried"] {
                                if !first[k].is_null() {
                                    v[k] = first[k].clone();
                                }
                            }
                            v
                        });
                        answer(r);
                    };
                    crate::tasks::spawn(app, crate::i18n::tr("Uploading originals"), None, work, done)
                }
            }
        }
        _ => Err(format!("{id}: not a bucket command run in the background")),
    };
    match started {
        Ok(()) => Outcome::Later,
        Err(e) => Outcome::Done(control::failure(e)),
    }
}

/// What to do with an answer once its thumbnails are kept.
#[cfg(not(target_arch = "wasm32"))]
type Then = Box<dyn FnOnce(&mut LightcraftApp, Value) + Send>;

/// Keep the grid thumbnails of the photos `v` (bucket.add's or bucket.import's answer) added, on a worker, as the
/// engine's commands do ([`lightcraft_engine::bucket::KeepThumbnails`]), then `then` with `v` and each file's report.
#[cfg(not(target_arch = "wasm32"))]
fn with_thumbnails(app: &mut LightcraftApp, v: Value, then: Then) {
    let ids: Vec<u64> = v["imported"].as_array().map(|a| a.iter().filter_map(Value::as_u64).collect()).unwrap_or_default();
    let Some(keep) = lightcraft_engine::bucket::KeepThumbnails::new(&mut app.session, &ids) else { return then(app, v) };
    // (the answer is shared between the worker's end and a refusal to start one)
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some((v, then))));
    let back = slot.clone();
    let work = move || keep.run();
    let done = move |app: &mut LightcraftApp, _: &egui::Context, thumbs: std::collections::BTreeMap<u64, Value>| {
        if let Some((mut v, then)) = back.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            lightcraft_engine::bucket::merge_thumbnails(&mut v, &thumbs);
            then(app, v);
        }
    };
    if crate::tasks::spawn(app, crate::i18n::tr("Making thumbnails"), None, work, done).is_err()
        && let Some((v, then)) = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    {
        then(app, v);
    }
}

/// With `wait`, the Smart Previews of the originals answer `v` brought onto this computer (its ids under `keys`) are
/// there before `then`: the files read and the previews built on workers, said under `smartPreviews` as the engine's
/// commands do (`lightcraft_engine::bucket::arrivals`). Without it they are built after, by themselves
/// ([`crate::bucket::arrivals_tick`]).
#[cfg(not(target_arch = "wasm32"))]
fn with_smart_previews(app: &mut LightcraftApp, v: Value, keys: &[&str], wait: bool, then: Then) {
    use lightcraft_engine::bucket::arrivals;
    let ids = lightcraft_engine::bucket::answer_ids(&v, keys);
    let Some(mut arrived) = (if wait { arrivals::collect(&mut app.session, &ids) } else { None }) else { return then(app, v) };
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some((v, then))));
    let take = |slot: &std::sync::Arc<std::sync::Mutex<Option<(Value, Then)>>>| slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take();
    let back = slot.clone();
    let work = move || {
        arrived.work();
        arrived
    };
    let done = move |app: &mut LightcraftApp, _: &egui::Context, arrived: arrivals::Arrivals| {
        let Some((mut v, then)) = take(&back) else { return };
        let (mut said, build) = match arrived.apply(&mut app.session, true) {
            Ok(r) => r,
            Err(e) => {
                v["smartPreviews"] = json!({"error": e.to_string()});
                return then(app, v);
            }
        };
        let Some(build) = build else {
            arrivals::built(&mut said, &json!({"failed": []}));
            v["smartPreviews"] = said;
            return then(app, v);
        };
        let slot = std::sync::Arc::new(std::sync::Mutex::new(Some((v, then, said))));
        let back = slot.clone();
        let finish = |app: &mut LightcraftApp, (mut v, then, mut said): (Value, Then, Value), run: &Value| {
            arrivals::built(&mut said, run);
            v["smartPreviews"] = said;
            then(app, v);
        };
        let done = move |app: &mut LightcraftApp, _: &egui::Context, run: Value| {
            if let Some(held) = back.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
                finish(app, held, &run);
            }
        };
        if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Building smart previews"), Some("smartPreviews"), move || build.run(), done)
            && let Some(held) = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
        {
            finish(app, held, &json!({"failed": [[Value::Null, e]]}));
        }
    };
    if crate::tasks::spawn(app, crate::i18n::tr("Checking downloaded originals"), None, work, done).is_err()
        && let Some((v, then)) = take(&slot)
    {
        then(app, v);
    }
}

/// [`with_thumbnails`] with nothing after: the Import into Bucket dialog's import.
#[cfg(not(target_arch = "wasm32"))]
pub fn keep_thumbnails(app: &mut LightcraftApp, v: &Value) {
    with_thumbnails(app, v.clone(), Box::new(|_, _| {}));
}

/// bucket.import's answer `v`, after its uploads when `wait` asks (on a worker, at most `limit`).
#[cfg(not(target_arch = "wasm32"))]
fn waited(app: &mut LightcraftApp, v: Value, wait: bool, limit: std::time::Duration, answer: impl FnOnce(Result<Value, String>) + Send + 'static) {
    let Some(uploads) = app.session.bucket_uploads.clone().filter(|_| wait) else { return answer(Ok(v)) };
    let paths: Vec<String> = v["files"].as_array().into_iter().flatten().filter_map(|f| f["path"].as_str().map(str::to_string)).collect();
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some((v, answer))));
    let back = slot.clone();
    let work = move || uploads.wait(Some(&paths), limit);
    let done = move |app: &mut LightcraftApp, _: &egui::Context, finished: bool| {
        if let Some((mut v, answer)) = back.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take() {
            lightcraft_engine::bucket::import_waited(&app.session, &mut v, finished);
            answer(Ok(v));
        }
    };
    if let Err(e) = crate::tasks::spawn(app, crate::i18n::tr("Uploading originals"), None, work, done)
        && let Some((_, answer)) = slot.lock().unwrap_or_else(std::sync::PoisonError::into_inner).take()
    {
        answer(Err(e));
    }
}

#[cfg(target_arch = "wasm32")]
pub fn ask(_app: &mut LightcraftApp, id: &str, _p: &Value, _reply: Sender<Value>) -> Outcome {
    Outcome::Done(control::failure(format!("{id}: this window doesn't read buckets")))
}
