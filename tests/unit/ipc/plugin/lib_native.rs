//! Tests for `src/ipc/plugin/lib_native.rs`, attached to it by `#[path]`.

use super::{
    MAX_BOX_TEXT_BYTES, MessageBox, Refusal, asked_for_a_directory, open_external_with,
    record_save_answer, vet_folder_answer, vet_save_answer,
};

/// Without a recent user input the call is refused with a 503; it is not attempted as a launch.
#[test]
fn an_open_external_no_input_stands_behind_is_refused() {
    use crate::app_state::IpcMessage;
    use crate::ipc::plugin::testing::Heard;
    use crate::ui::activation::Activation;
    let (callback, heard) = Heard::callback();
    let raw =
        serde_json::json!({ "channel": "__Luna.openExternal", "args": ["https://example.com"] });
    let msg = IpcMessage::parse(&raw.to_string()).unwrap();
    open_external_with(
        &msg,
        1,
        callback,
        &Activation::new(),
        std::time::Instant::now(),
    );

    assert_eq!(
        Heard::answers(&heard),
        [(503, "openExternal refused: no user input".to_owned())]
    );
}

/// The write grant follows the request for a directory, not the dialog in general: a plugin opening
/// a file dialog to read something must not gain write access to the folder it browsed.
#[test]
fn only_a_directory_request_grants_a_write_folder() {
    assert!(asked_for_a_directory(&["openDirectory"]));
    assert!(asked_for_a_directory(&["openDirectory", "createDirectory"]));

    assert!(!asked_for_a_directory(&[]));
    assert!(!asked_for_a_directory(&["multiSelections"]));
    assert!(!asked_for_a_directory(&["createDirectory"]));
}

/// The download looks its destination up sanitised. Recorded raw, the answer matched nothing and
/// the download was refused for want of a dialog whenever the title held a character Windows refuses.
#[test]
fn a_save_answer_is_recorded_under_its_sanitised_name() {
    use crate::ui::file_dialog::{authorisation_for, consume};

    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("Title: B?.flac");
    let sanitised = dir.path().join("Title_ B_.flac");

    record_save_answer(&raw.to_string_lossy()).unwrap();

    let auth = authorisation_for(&sanitised).expect("the sanitised name is authorised");
    consume(auth);
    assert!(
        authorisation_for(&raw).is_none(),
        "the raw answer is not a name the download will write"
    );
}

/// The guard judges the name the download writes. Windows strips the trailing dot: `install.`
/// is written as the install folder itself, which the raw spelling does not name on Linux.
#[test]
fn a_save_answer_is_judged_under_its_sanitised_name() {
    use crate::platform::install_guard::Protected;
    use crate::ui::file_dialog::NotRecorded;

    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("install");
    std::fs::create_dir(&root).unwrap();
    let guard = Protected::new(&[&root], &parent.path().join("data/native"));

    assert_eq!(
        vet_save_answer(Some(&guard), &parent.path().join("install.")),
        Err(Refusal::Location(NotRecorded::Protected))
    );
    assert_eq!(
        vet_save_answer(Some(&guard), &parent.path().join("Title: B?.flac")),
        Ok(())
    );
}

/// The install folder is refused as a folder, a folder beside it is not.
#[test]
fn a_protected_folder_answer_is_still_refused() {
    use crate::platform::install_guard::Protected;
    use crate::ui::file_dialog::{NotGranted, NotRecorded};

    let parent = tempfile::tempdir().unwrap();
    let root = parent.path().join("install");
    std::fs::create_dir(&root).unwrap();
    let guard = Protected::new(&[&root], &parent.path().join("data/native"));

    assert_eq!(
        vet_folder_answer(Some(&guard), &root),
        Err(NotGranted::Location(NotRecorded::Protected))
    );
    let music = parent.path().join("Music");
    std::fs::create_dir(&music).unwrap();
    assert_eq!(vet_folder_answer(Some(&guard), &music), Ok(()));
}

/// Capped as a whole, buttons included: neither one huge field nor many small buttons gets a
/// window built from it.
#[test]
fn a_message_box_is_refused_past_its_text_cap() {
    let cap = usize::try_from(MAX_BOX_TEXT_BYTES).unwrap();
    let dialog = |message: usize, buttons: Vec<String>| MessageBox {
        title: "t".into(),
        message: "m".repeat(message),
        detail: String::new(),
        buttons,
        default_id: 0,
        cancel_id: 0,
    };

    assert!(dialog(cap - 3, vec!["OK".into()]).within_text_cap().is_ok());
    assert!(
        dialog(cap - 2, vec!["OK".into()])
            .within_text_cap()
            .is_err()
    );
    let many = vec!["b".repeat(1024); cap / 1024 + 1];
    assert!(dialog(0, many).within_text_cap().is_err());
}
