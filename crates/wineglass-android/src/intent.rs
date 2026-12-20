//! Android intents: Storage Access Framework import, share sheet and clipboard.
//!
//! These cross into Java through JNI on the activity the glue hands us. The Java
//! side lives in `packaging/java/io/github/sebialex1/wineglass/WineglassActivity
//! .java`; it declares the two callbacks below, and this module exports them so
//! the JVM can resolve them by name:
//!
//! * `nativePickResult(String pathOrNull)` — the picker finished and the chosen
//!   document was copied into the drop folder, or the user cancelled.
//! * `nativePickError(String message)` — the picker or the copy failed.
//! * `nativeShareResult()` — the share chooser was handed to the system.
//! * `nativeShareError(String message)` — the chooser could not be opened.
//!
//! Every failure returns an error string so the launcher can log it and tell
//! the user instead of silently doing nothing. Nothing here claims success
//! without the Java call actually returning.

use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

use android_activity::AndroidApp;
use jni::objects::{JObject, JString, JValue};
use jni::{JNIEnv, JavaVM};

use crate::appdata::Paths;
use crate::logfile::Log;
use crate::wlog;

/// What happened to the last file-picker request, polled by the host once per
/// frame. The picker is asynchronous, so this is how the launcher learns the
/// outcome without blocking the UI thread.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PickOutcome {
    /// The document was copied into the import folder at this path.
    Imported(PathBuf),
    /// The user dismissed the picker.
    Cancelled,
    /// The picker or the copy failed with this reason.
    Failed(String),
    /// A folder was chosen: every IPA in it was copied into the drop folder.
    /// `label` is the folder's display name, `tree` the tree URI to keep
    /// checking it, `detail` an explanation when something was skipped.
    Folder {
        imported: usize,
        failed: usize,
        label: String,
        tree: String,
        detail: String,
    },
}

static PENDING_PICK: Mutex<Option<PickOutcome>> = Mutex::new(None);

fn publish(outcome: PickOutcome) {
    if let Ok(mut slot) = PENDING_PICK.lock() {
        *slot = Some(outcome);
    }
}

/// Takes the pending picker outcome, if one has arrived since the last poll.
pub fn take_pick() -> Option<PickOutcome> {
    PENDING_PICK.lock().ok().and_then(|mut slot| slot.take())
}

/// Log file used by the JNI callbacks, which run without an `AndroidApp`.
/// It is set by the one call that can lead to a callback (`pick_ipa`), using
/// the exact same path as the rest of the app.
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Opens the system document picker for a single IPA.
///
/// The picker runs in Java. When it returns, the activity copies the document
/// into the app's own drop folder (`internal files/import`) and calls
/// `nativePickResult` with the absolute path of the copy, so no permission on
/// the original provider is needed afterwards.
pub fn pick_ipa(app: &AndroidApp) -> Result<(), String> {
    remember_log(app);
    let import = Paths::resolve(app).import;
    // The Java side creates this too, but doing it here means a failure to
    // create it shows up in the launcher's log, not only in logcat.
    if let Err(error) = std::fs::create_dir_all(&import) {
        return Err(format!(
            "cannot create the import folder {}: {error}",
            import.display()
        ));
    }
    let directory = import.to_string_lossy().into_owned();
    with_activity(app, "document picker", |env, activity| {
        let argument = env.new_string(directory.as_str())?;
        let argument = JObject::from(argument);
        env.call_method(
            activity,
            "startIpaPicker",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&argument)],
        )?;
        Ok(())
    })
}

/// Opens the system folder picker and imports every IPA in the chosen folder.
///
/// The folder is read through the Storage Access Framework grant and each IPA
/// is copied into the app's own drop folder, exactly like a single import, so
/// nothing is left pointing at a provider that may revoke access later.
pub fn pick_folder(app: &AndroidApp) -> Result<(), String> {
    remember_log(app);
    let import = Paths::resolve(app).import;
    if let Err(error) = std::fs::create_dir_all(&import) {
        return Err(format!(
            "cannot create the import folder {}: {error}",
            import.display()
        ));
    }
    let directory = import.to_string_lossy().into_owned();
    with_activity(app, "folder picker", |env, activity| {
        let argument = env.new_string(directory.as_str())?;
        let argument = JObject::from(argument);
        env.call_method(
            activity,
            "startFolderPicker",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&argument)],
        )?;
        Ok(())
    })
}

/// Copies the visible log to the clipboard.
pub fn copy_text(app: &AndroidApp, text: &str) -> Result<(), String> {
    remember_log(app);
    with_activity(app, "clipboard copy", |env, activity| {
        let value = env.new_string(text)?;
        let value = JObject::from(value);
        env.call_method(
            activity,
            "copyToClipboard",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&value)],
        )?;
        Ok(())
    })
}

/// Opens the Android share sheet with the log text.
///
/// The chooser is started on the Java UI thread, so the outcome arrives later
/// through `nativeShareResult` or `nativeShareError`; this call only reports
/// whether the request could be handed to Java.
pub fn share_text(app: &AndroidApp, text: &str) -> Result<(), String> {
    remember_log(app);
    with_activity(app, "share sheet", |env, activity| {
        let value = env.new_string(text)?;
        let value = JObject::from(value);
        env.call_method(
            activity,
            "shareText",
            "(Ljava/lang/String;)V",
            &[JValue::Object(&value)],
        )?;
        Ok(())
    })
}

// ---------------------------------------------------------------- keyboard

/// One keyboard event from the platform input method, waiting for the guest
/// worker. `Text` carries the full contents of the focused field, which is what
/// the input method reports, so deleting and autocorrect need no special
/// casing. `Reset` marks a new editing session whose field started empty.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyboardEvent {
    Text(String),
    Reset,
}

/// Keyboard events in the order the input method produced them.
static KEYBOARD_EVENTS: Mutex<Vec<KeyboardEvent>> = Mutex::new(Vec::new());

/// Takes every keyboard event since the last frame, oldest first. Order matters:
/// a reset must reach the guest worker before the text typed after it, and each
/// snapshot is the whole field, so replaying them in order yields the same edits
/// the user made.
pub fn take_keyboard_events() -> Vec<KeyboardEvent> {
    match KEYBOARD_EVENTS.lock() {
        Ok(mut queue) => std::mem::take(&mut *queue),
        Err(_) => Vec::new(),
    }
}

/// Set when the user put the platform keyboard away, so the host clears guest
/// focus and the next focus request is a real change again. Without this the
/// guest kept believing it was focused after the first dismissal and the
/// keyboard could never be shown a second time.
static KEYBOARD_DISMISSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Takes the pending dismissal, if the user closed the keyboard since the last
/// frame.
pub fn take_keyboard_dismissed() -> bool {
    KEYBOARD_DISMISSED.swap(false, std::sync::atomic::Ordering::SeqCst)
}

/// Shows or hides the system keyboard. The Java side owns the input view, so a
/// guest that focuses a text field ends up with the real Android keyboard.
pub fn set_keyboard(app: &AndroidApp, show: bool) -> Result<(), String> {
    remember_log(app);
    with_activity(app, "keyboard", |env, activity| {
        env.call_method(
            activity,
            if show { "showKeyboard" } else { "hideKeyboard" },
            "()V",
            &[],
        )?;
        Ok(())
    })
}

// ------------------------------------------------------------- JNI glue

fn remember_log(app: &AndroidApp) {
    let _ = LOG_PATH.set(Paths::resolve(app).log_file());
}

/// Runs `call` with a JNI environment attached to the current thread and the
/// activity as the receiver. Any Java exception is described to logcat and
/// turned into an error string.
pub(crate) fn with_activity<F>(app: &AndroidApp, what: &str, call: F) -> Result<(), String>
where
    F: FnOnce(&mut JNIEnv<'_>, &JObject<'_>) -> jni::errors::Result<()>,
{
    let vm = unsafe { JavaVM::from_raw(app.vm_as_ptr().cast()) }
        .map_err(|error| format!("{what}: no Java VM ({error})"))?;
    let mut env = vm
        .attach_current_thread()
        .map_err(|error| format!("{what}: cannot attach to the Java VM ({error})"))?;
    // A global reference owned by android-activity; it must not be deleted.
    let activity = unsafe { JObject::from_raw(app.activity_as_ptr().cast()) };
    match call(&mut env, &activity) {
        Ok(()) => Ok(()),
        Err(error) => {
            if env.exception_check().unwrap_or(false) {
                let _ = env.exception_describe();
                let _ = env.exception_clear();
            }
            Err(format!("{what}: {error}"))
        }
    }
}

/// Writes one line through the same log sink the rest of the app uses. The
/// callbacks arrive on a Java thread, so the log is reopened by path.
fn log_line(message: &str) {
    match LOG_PATH.get() {
        Some(path) => {
            let log = Log::open(path.clone());
            wlog!(log, "{message}");
        }
        // Should not happen: the picker is only started from `pick_ipa`.
        None => eprintln!("wineglass: {message}"),
    }
}

/// The device's default language tag, `Locale.getDefault().toLanguageTag()`.
///
/// The launcher uses this to pick which launcher-string translation to show when
/// the user has not chosen one, which is the "follow the system" default. A failed
/// JNI call yields `None` rather than an error: no locale simply means the source
/// language, which is what the launcher showed before this existed.
pub fn system_locale(app: &AndroidApp) -> Option<String> {
    let mut tag = None;
    let _ = with_activity(app, "locale", |env, _activity| {
        let Ok(value) = env.call_static_method(
            "java/util/Locale",
            "getDefault",
            "()Ljava/util/Locale;",
            &[],
        ) else {
            return Ok(());
        };
        let locale = value.l()?;
        let text = env.call_method(&locale, "toLanguageTag", "()Ljava/lang/String;", &[])?;
        let text: JString = text.l()?.into();
        if let Ok(value) = java_string(env, &text) {
            tag = Some(value);
        }
        Ok(())
    });
    tag
}

/// Reads a Java string into Rust without failing on odd encodings.
fn java_string(env: &mut JNIEnv<'_>, value: &JString<'_>) -> Result<String, String> {
    match env.get_string(value) {
        Ok(text) => Ok(String::from_utf8_lossy(text.to_bytes()).into_owned()),
        Err(error) => Err(format!("{error}")),
    }
}

// ------------------------------------------------------- Java callbacks

/// Called by `WineglassActivity.onActivityResult` once the picked document has
/// been copied into the drop folder, or with a null path on cancel.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativePickResult(
    mut env: JNIEnv,
    _this: JObject,
    path: JString,
) {
    if path.is_null() {
        log_line("import: file picker cancelled, nothing was imported");
        publish(PickOutcome::Cancelled);
        return;
    }
    match java_string(&mut env, &path) {
        Ok(path) if !path.is_empty() => {
            log_line(&format!(
                "import: copy placed at {path}; it is in the drop folder until imported"
            ));
            publish(PickOutcome::Imported(PathBuf::from(path)));
        }
        Ok(_) => {
            log_line("import: picker returned an empty path, nothing was imported");
            publish(PickOutcome::Cancelled);
        }
        Err(error) => {
            log_line(&format!(
                "import: picked file but the path was unreadable: {error}"
            ));
            publish(PickOutcome::Failed(format!(
                "the picked path was unreadable: {error}"
            )));
        }
    }
}

/// Called by `WineglassActivity` with the full text of the input view whenever
/// the platform keyboard changes it. The guest worker applies it to the focused
/// field on its own thread.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardText(
    mut env: JNIEnv,
    _this: JObject,
    text: JString,
) {
    let Ok(text) = java_string(&mut env, &text) else {
        log_line("keyboard: typed text was unreadable");
        return;
    };
    if let Ok(mut queue) = KEYBOARD_EVENTS.lock() {
        // The input method can report the same contents twice; a repeat would
        // diff to nothing anyway, so it only costs a lock and a wake-up.
        if queue.last() == Some(&KeyboardEvent::Text(text.clone())) {
            return;
        }
        queue.push(KeyboardEvent::Text(text));
    }
}

/// Called by `WineglassActivity` when a new keyboard session starts: the input
/// view is empty, so the guest-side diff has to start from empty too.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardReset(
    _env: JNIEnv,
    _this: JObject,
) {
    if let Ok(mut queue) = KEYBOARD_EVENTS.lock() {
        queue.push(KeyboardEvent::Reset);
    }
}

/// Called by `WineglassActivity` when the user put the keyboard away (Done, the
/// back gesture, or focus loss). The host clears guest focus so the next tap on
/// a text field asks for the keyboard again.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardDismissed(
    _env: JNIEnv,
    _this: JObject,
) {
    KEYBOARD_DISMISSED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Keys the text-diff channel cannot express: Return and Backspace on an empty
/// field change nothing in the field text, so they arrive as separate events.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardKey {
    Return,
    Backspace,
    /// Any other hardware key, as the Android `KeyEvent` key code.
    Other(i32),
}

static KEYBOARD_KEYS: Mutex<Vec<KeyboardKey>> = Mutex::new(Vec::new());

/// Takes Return/Backspace/hardware keys since the last frame, oldest first.
pub fn take_keyboard_keys() -> Vec<KeyboardKey> {
    match KEYBOARD_KEYS.lock() {
        Ok(mut queue) => std::mem::take(&mut *queue),
        Err(_) => Vec::new(),
    }
}

fn push_key(key: KeyboardKey) {
    if let Ok(mut queue) = KEYBOARD_KEYS.lock() {
        // Bounded: a stuck key repeat must not grow memory while the guest is busy.
        if queue.len() < 256 {
            queue.push(key);
        }
    }
}

/// Android `KeyEvent` codes for the keys with dedicated variants.
pub fn key_from_android(key_code: i32) -> KeyboardKey {
    match key_code {
        66 | 160 => KeyboardKey::Return, // KEYCODE_ENTER, KEYCODE_NUMPAD_ENTER
        67 => KeyboardKey::Backspace,    // KEYCODE_DEL
        other => KeyboardKey::Other(other),
    }
}

/// Called by `WineglassActivity` for a key the text field did not consume
/// (hardware keyboard, Return action, Backspace on an empty field).
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardKey(
    _env: JNIEnv,
    _this: JObject,
    key_code: jni::sys::jint,
) {
    push_key(key_from_android(key_code));
}

/// Keyboard kind the guest asked for, as the `InputKeyboardHints` constants.
/// 0 = default text. Read by Java through `nativeKeyboardHint` when it shows the field.
static KEYBOARD_HINT: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);

/// Records the guest's keyboard type (UIKeyboardType raw value) for the next show.
pub fn set_keyboard_hint(ui_keyboard_type: i32, secure: bool) {
    let hint = if secure { 100 } else { ui_keyboard_type.clamp(0, 12) };
    KEYBOARD_HINT.store(hint, std::sync::atomic::Ordering::SeqCst);
}

/// Called by Java just before it shows the keyboard.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardHint(
    _env: JNIEnv,
    _this: JObject,
) -> jni::sys::jint {
    KEYBOARD_HINT.load(std::sync::atomic::Ordering::SeqCst)
}

#[cfg(test)]
mod keyboard_tests {
    use super::*;

    #[test]
    fn key_codes_map() {
        assert_eq!(key_from_android(66), KeyboardKey::Return);
        assert_eq!(key_from_android(67), KeyboardKey::Backspace);
        assert_eq!(key_from_android(29), KeyboardKey::Other(29));
    }

    #[test]
    fn hint_secure_wins_and_clamps() {
        set_keyboard_hint(7, true);
        assert_eq!(KEYBOARD_HINT.load(std::sync::atomic::Ordering::SeqCst), 100);
        set_keyboard_hint(99, false);
        assert_eq!(KEYBOARD_HINT.load(std::sync::atomic::Ordering::SeqCst), 12);
    }
}

/// Called by `WineglassActivity` when the system keyboard could not be shown or
/// hidden. It only needs to reach the log.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardError(
    mut env: JNIEnv,
    _this: JObject,
    message: JString,
) {
    let detail = match java_string(&mut env, &message) {
        Ok(detail) => detail,
        Err(error) => format!("<unreadable message: {error}>"),
    };
    log_line(&format!("keyboard: {detail}"));
}

/// Called by `WineglassActivity` when the picker or the copy failed.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativePickError(
    mut env: JNIEnv,
    _this: JObject,
    message: JString,
) {
    let detail = match java_string(&mut env, &message) {
        Ok(detail) => detail,
        Err(error) => format!("<unreadable message: {error}>"),
    };
    log_line(&format!("import: picker failed: {detail}"));
    publish(PickOutcome::Failed(detail));
}

/// Called by `WineglassActivity` when a chosen folder has been imported.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeFolderResult(
    mut env: JNIEnv,
    _this: JObject,
    imported: jni::sys::jint,
    failed: jni::sys::jint,
    label: JString,
    tree: JString,
    detail: JString,
) {
    let label = match java_string(&mut env, &label) {
        Ok(label) => label,
        Err(error) => format!("<unreadable label: {error}>"),
    };
    let tree = match java_string(&mut env, &tree) {
        Ok(tree) => tree,
        Err(error) => format!("<unreadable tree: {error}>"),
    };
    let detail = match java_string(&mut env, &detail) {
        Ok(detail) => detail,
        Err(error) => format!("<unreadable detail: {error}>"),
    };
    log_line(&format!(
        "import: folder {label} copied {imported} app(s), {failed} file(s) skipped: {detail}"
    ));
    publish(PickOutcome::Folder {
        imported: imported.max(0) as usize,
        failed: failed.max(0) as usize,
        label,
        tree,
        detail,
    });
}

/// Re-checks a folder the user picked earlier, importing anything new.
pub fn scan_folder(app: &AndroidApp, tree: &str) -> Result<(), String> {
    remember_log(app);
    let import = Paths::resolve(app).import;
    if let Err(error) = std::fs::create_dir_all(&import) {
        return Err(format!(
            "cannot create the import folder {}: {error}",
            import.display()
        ));
    }
    let directory = import.to_string_lossy().into_owned();
    with_activity(app, "folder scan", |env, activity| {
        let tree = env.new_string(tree)?;
        let import_dir = env.new_string(directory.as_str())?;
        env.call_method(
            activity,
            "scanFolder",
            "(Ljava/lang/String;Ljava/lang/String;)V",
            &[JValue::Object(&tree), JValue::Object(&import_dir)],
        )?;
        Ok(())
    })
}

/// Called by `WineglassActivity` after the share chooser was started.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeShareResult(
    _env: JNIEnv,
    _this: JObject,
) {
    log_line("log share: share sheet opened");
}

/// Called by `WineglassActivity` when the share chooser could not be started.
#[no_mangle]
pub extern "system" fn Java_io_github_sebialex1_wineglass_WineglassActivity_nativeShareError(
    mut env: JNIEnv,
    _this: JObject,
    message: JString,
) {
    let detail = match java_string(&mut env, &message) {
        Ok(detail) => detail,
        Err(error) => format!("<unreadable message: {error}>"),
    };
    log_line(&format!("log share: share sheet failed: {detail}"));
}
