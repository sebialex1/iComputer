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

// ------------------------------------------------------------- JNI glue

fn remember_log(app: &AndroidApp) {
    let _ = LOG_PATH.set(Paths::resolve(app).log_file());
}

/// Runs `call` with a JNI environment attached to the current thread and the
/// activity as the receiver. Any Java exception is described to logcat and
/// turned into an error string.
fn with_activity<F>(app: &AndroidApp, what: &str, call: F) -> Result<(), String>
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
