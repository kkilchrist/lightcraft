//! The bucket dialogs as a screen reader meets them: Connect Bucket (a modal dialog with its title, the keyboard in the
//! name field when it opens, Return to connect, and a refusal under its field announced as a live region), Import to
//! Bucket and Bucket Uploads (modal, titled, every control named, the keyboard inside, Escape closes).
use std::sync::Arc;

use egui::accesskit::{Live, Role};
use egui::vec2;
use egui_kittest::{
    Harness,
    kittest::{NodeT, Queryable as _},
};
use lightcraft_engine::bucket::BucketStore;
use lightcraft_engine::bucket::fake::FakeBucket;
use lightcraft_ui_egui::{LightcraftApp, Services};

/// Make `s` read buckets from an in-memory one, with a credentials file holding profile `test` (no real key), in a
/// temporary folder the caller removes.
pub fn give_bucket(s: &mut lightcraft_engine::Session, tag: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("lc-it-bucket-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let creds = dir.join("credentials");
    std::fs::write(&creds, "[test]\nprovider = s3\nregion = us-east-1\nbucket = photos-1\nkey_id = TEST-NOT-A-KEY\nsecret = test-not-a-secret\n")
        .unwrap();
    let fake = FakeBucket::new();
    let store = Arc::new(BucketStore::with_connector(s.activity.clone(), fake.connector()));
    store.set_credentials_file(creds);
    store.set_connector(fake.connector());
    s.install_bucket(store);
    dir
}

/// [`give_bucket`], with bucket `main` connected and uploading with profile `test`, its originals cached in the
/// temporary folder.
pub fn give_upload_bucket(s: &mut lightcraft_engine::Session, tag: &str) -> std::path::PathBuf {
    let dir = give_bucket(s, tag);
    s.bucket_refs = vec![lightcraft_engine::bucket::BucketRef {
        id: "main".into(),
        provider: "s3".into(),
        bucket: "photos-1".into(),
        region: Some("us-east-1".into()),
        read_profile: "test".into(),
        write_profile: Some("test".into()),
        ..Default::default()
    }];
    s.bucket_cache_dir = Some(dir.join("cache"));
    s.reload_buckets();
    dir
}

fn harness(session: lightcraft_engine::Session) -> Harness<'static, LightcraftApp> {
    let mut app = LightcraftApp::new(session, Services { png: None, ..Default::default() });
    app.headless_host = true;
    let mut builder = Harness::builder()
        .with_size(vec2(1500.0, 950.0))
        .with_context_setup(|ctx| LightcraftApp::new(lightcraft_engine::Session::new(), Services::default()).install_framework(ctx));
    if lightcraft_engine::CRAFT_FONTS.is_empty() {
        builder = builder.allow_missing_glyphs();
    }
    let mut h = builder.build_ui_state(
        |ui, app: &mut LightcraftApp| {
            app.logic(&ui.ctx().clone());
            app.ui(ui);
        },
        app,
    );
    h.run_steps(10);
    h
}

#[test]
fn the_connect_dialog_is_modal_takes_the_keyboard_and_announces_a_refusal() {
    let mut session = lightcraft_engine::Session::with_demo();
    let dir = give_bucket(&mut session, "a11y");
    let mut h = harness(session);
    h.state_mut().run("dialog.connectBucket", serde_json::json!({"name": "Not Valid!", "readProfile": "test"})).expect("it opens");
    h.run_steps(6);
    let nodes: Vec<_> = h.root().children_recursive().map(|n| n.accesskit_node()).collect();
    let dialog = nodes.iter().find(|n| matches!(n.role(), Role::Dialog | Role::Window | Role::AlertDialog)).expect("a window");
    assert_eq!(dialog.role(), Role::Dialog);
    assert_eq!(dialog.label().as_deref(), Some("Connect Bucket"));
    assert!(dialog.data().is_modal(), "the rest of the window isn't read");
    let focused = nodes.iter().find(|n| n.is_focused()).expect("something has the keyboard");
    assert_eq!(focused.role(), Role::TextInput, "the name field has the keyboard");
    assert!(focused.label().unwrap_or_default().starts_with("Name"), "{:?}", focused.label());
    // (as the audit reads them: a hidden node folds into its field's; a field with no caption is read by its value)
    for n in nodes.iter().filter(|n| matches!(n.role(), Role::Button | Role::ComboBox | Role::TextInput) && !n.is_hidden()) {
        let name = n.label().filter(|l| !l.trim().is_empty()).or_else(|| n.value()).unwrap_or_default();
        assert!(!name.trim().is_empty(), "every control is named: {:?} at {:?}", n.role(), n.bounding_box());
    }

    // Return in the name field asks to connect: refused, and the reason is read out where it shows
    h.key_press(egui::Key::Enter);
    h.run_steps(6);
    assert!(h.state().ui.dialog.is_some(), "the dialog stays open");
    let live: Vec<String> = h
        .root()
        .children_recursive()
        .map(|n| n.accesskit_node())
        .filter(|n| n.live() == Live::Polite)
        .filter_map(|n| n.label().or_else(|| n.value()))
        .collect();
    assert!(live.iter().any(|l| l.contains("lowercase")), "the name's refusal is a live region: {live:?}");

    // Escape closes it
    h.key_press(egui::Key::Escape);
    h.run_steps(6);
    assert!(h.state().ui.dialog.is_none(), "Escape cancels");
    let _ = std::fs::remove_dir_all(dir);
}

/// Every control of the open dialog has a name, as the audit reads them.
fn named_controls(h: &Harness<'static, LightcraftApp>) -> Vec<(Role, String)> {
    h.root()
        .children_recursive()
        .map(|n| n.accesskit_node())
        .filter(|n| matches!(n.role(), Role::Button | Role::ComboBox | Role::TextInput | Role::MultilineTextInput | Role::CheckBox) && !n.is_hidden())
        .map(|n| (n.role(), n.label().filter(|l| !l.trim().is_empty()).or_else(|| n.value()).unwrap_or_default()))
        .collect()
}

#[test]
fn new_credentials_are_named_as_the_service_names_them_and_the_secret_is_not_read_out() {
    const SECRET: &str = "typed-not-a-secret";
    let mut session = lightcraft_engine::Session::with_demo();
    let dir = give_bucket(&mut session, "a11y-typed");
    let mut h = harness(session);
    h.state_mut().run("dialog.connectBucket", serde_json::json!({"name": "second", "newCredentials": true, "provider": "b2"})).expect("it opens");
    h.run_steps(6);
    let controls = named_controls(&h);
    assert!(controls.iter().all(|(_, name)| !name.trim().is_empty()), "every control is named: {controls:?}");
    for field in ["keyID", "Bucket name", "Endpoint"] {
        assert!(controls.iter().any(|(r, n)| *r == Role::TextInput && n.starts_with(field)), "Backblaze B2's {field}: {controls:?}");
    }
    // the secret's field is a password field by name, with no value to read
    let secret = |h: &Harness<'static, LightcraftApp>| {
        let found = h.root().children_recursive().map(|n| n.accesskit_node()).find(|n| n.role() == Role::PasswordInput);
        found.map(|n| (n.label().unwrap_or_default(), n.value()))
    };
    assert_eq!(secret(&h), Some(("applicationKey".to_string(), None)));
    assert!(controls.iter().any(|(r, n)| *r == Role::ComboBox && n.starts_with("Service")), "{controls:?}");
    assert!(controls.iter().any(|(r, n)| *r == Role::CheckBox && n.starts_with("Also upload")), "{controls:?}");

    // the secret is typed, then Return asks to connect: every other field says it is empty, as a live region
    h.get_by_role_and_label(Role::PasswordInput, "applicationKey").focus();
    h.run_steps(4);
    h.get_by_role_and_label(Role::PasswordInput, "applicationKey").type_text(SECRET);
    h.run_steps(4);
    h.key_press(egui::Key::Enter);
    h.run_steps(6);
    assert!(h.state().ui.dialog.is_some(), "the dialog stays open");
    let nodes: Vec<_> = h.root().children_recursive().map(|n| n.accesskit_node()).collect();
    let live: Vec<String> = nodes.iter().filter(|n| n.live() == Live::Polite).filter_map(|n| n.label().or_else(|| n.value())).collect();
    assert!(live.iter().any(|l| l.contains("Enter the keyID")) && live.iter().any(|l| l.contains("Enter the Endpoint")), "{live:?}");
    assert!(!live.iter().any(|l| l.contains("applicationKey")), "the secret was typed: {live:?}");
    // and nothing a screen reader is given holds it
    let read: Vec<String> = nodes.iter().flat_map(|n| [n.label(), n.value(), n.description()]).flatten().collect();
    assert!(read.iter().all(|text| !text.contains(SECRET)), "the secret is not in the accessibility tree");
    assert_eq!(secret(&h).and_then(|(_, value)| value), None, "its field still has no value");
    assert!(read.iter().any(|text| text.contains("second")), "(which does hold what is typed in the other fields)");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn import_to_bucket_is_a_modal_dialog_with_named_controls_the_keyboard_in_it_and_escape() {
    let mut session = lightcraft_engine::Session::with_demo();
    let dir = give_upload_bucket(&mut session, "a11y-import");
    let mut h = harness(session);
    h.state_mut().run("dialog.importToBucket", serde_json::json!({})).expect("it opens");
    h.run_steps(6);
    let nodes: Vec<_> = h.root().children_recursive().map(|n| n.accesskit_node()).collect();
    let dialog = nodes.iter().find(|n| matches!(n.role(), Role::Dialog | Role::Window | Role::AlertDialog)).expect("a window");
    assert_eq!(dialog.role(), Role::Dialog);
    assert_eq!(dialog.label().as_deref(), Some("Import to Bucket"));
    assert!(dialog.data().is_modal());
    let focused = nodes.iter().find(|n| n.is_focused()).expect("something has the keyboard");
    assert!(matches!(focused.role(), Role::TextInput | Role::MultilineTextInput), "the paths field has the keyboard: {:?}", focused.role());
    assert!(focused.label().unwrap_or_default().starts_with("Files and folders"), "{:?}", focused.label());
    let controls = named_controls(&h);
    assert!(controls.iter().all(|(_, name)| !name.trim().is_empty()), "every control is named: {controls:?}");
    assert!(controls.iter().any(|(r, n)| *r == Role::ComboBox && n.starts_with("Bucket")), "the bucket choice: {controls:?}");
    // (no Smart Preview choice: they are made by themselves from the files being imported)
    assert!(controls.iter().all(|(r, _)| *r != Role::CheckBox), "{controls:?}");
    assert!(controls.iter().any(|(r, n)| *r == Role::Button && n.starts_with("Import")), "{controls:?}");
    // Escape in the field leaves it, and closes the dialog
    for _ in 0..2 {
        if h.state().ui.dialog.is_some() {
            h.key_press(egui::Key::Escape);
            h.run_steps(6);
        }
    }
    assert!(h.state().ui.dialog.is_none(), "Escape cancels");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn bucket_uploads_is_a_modal_dialog_with_its_summary_read_out_and_escape() {
    let mut session = lightcraft_engine::Session::with_demo();
    let dir = give_upload_bucket(&mut session, "a11y-uploads");
    let mut h = harness(session);
    h.state_mut().run("dialog.bucketUploads", serde_json::json!({})).expect("it opens");
    h.run_steps(6);
    let nodes: Vec<_> = h.root().children_recursive().map(|n| n.accesskit_node()).collect();
    let dialog = nodes.iter().find(|n| matches!(n.role(), Role::Dialog | Role::Window | Role::AlertDialog)).expect("a window");
    assert_eq!(dialog.role(), Role::Dialog);
    assert_eq!(dialog.label().as_deref(), Some("Bucket Uploads"));
    assert!(dialog.data().is_modal());
    let live: Vec<String> = nodes.iter().filter(|n| n.live() == Live::Polite).filter_map(|n| n.label().or_else(|| n.value())).collect();
    assert!(live.iter().any(|l| l.contains("in it")), "the summary is a live region: {live:?}");
    let controls = named_controls(&h);
    assert!(controls.iter().all(|(_, name)| !name.trim().is_empty()), "{controls:?}");
    h.key_press(egui::Key::Escape);
    h.run_steps(6);
    assert!(h.state().ui.dialog.is_none(), "Escape closes it");
    let _ = std::fs::remove_dir_all(dir);
}
