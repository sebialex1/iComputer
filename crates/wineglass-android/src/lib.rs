//! Wineglass for Android: the launcher, the guest host and the Vulkan surface,
//! packaged as a NativeActivity shared library.
//!
//! Android runs the same interpreter and framework stubs as the desktop build.
//! Nothing here emulates an iPhone, boots iOS, or decrypts app binaries.

mod appdata;
mod audio;
mod display;
#[allow(dead_code)]
mod gestures;
mod guest;
mod intent;
mod launcher_ui;
mod logfile;
mod platform;
mod renderer;
mod touch;

use android_activity::AndroidApp;

#[no_mangle]
pub fn android_main(app: AndroidApp) {
    platform::run(app);
}

/// Shell/engine ABI version. The stable shell (libwineglass_android.so in the
/// APK) refuses hot payloads whose ABI differs from this value and falls back
/// to the bundled engine.
#[no_mangle]
pub extern "C" fn wineglass_engine_abi_version() -> u32 {
    1
}

/// Build ID (`YY-MMDD-HHMM`, e.g. `26-1221-1348`) baked in at compile time by
/// build.rs (WINEGLASS_BUILD_ID; see build.rs for how it is derived). The
/// shell logs it at startup so a hot-swap run can prove which payload is
/// executing, and Settings > About shows the same value.
#[no_mangle]
pub extern "C" fn wineglass_engine_build_id() -> *const std::ffi::c_char {
    static BUILD_ID: std::sync::OnceLock<std::ffi::CString> = std::sync::OnceLock::new();
    BUILD_ID
        .get_or_init(|| {
            let id = option_env!("WINEGLASS_BUILD_ID")
                .or_else(|| option_env!("WINEGLASS_COMMIT"))
                .unwrap_or("unknown");
            std::ffi::CString::new(id)
                .unwrap_or_else(|_| std::ffi::CString::new("unknown").unwrap())
        })
        .as_ptr()
}

/// Register every `WineglassActivity` native method by name.
///
/// The shell loads this library with dlopen (not System.loadLibrary), so the
/// JVM does not associate it with the activity classloader and would not find
/// the `Java_*` exports by name. The shell calls this entry point with the
/// activity instance right after loading, before forwarding
/// `ANativeActivity_onCreate`.
#[no_mangle]
pub unsafe extern "system" fn wineglass_engine_register_natives(
    vm: *mut jni::sys::JavaVM,
    clazz: jni::sys::jobject,
) -> jni::sys::jint {
    let vm = match unsafe { jni::JavaVM::from_raw(vm) } {
        Ok(vm) => vm,
        Err(_) => return -1,
    };
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(_) => return -1,
    };
    let instance = unsafe { jni::objects::JObject::from_raw(clazz) };
    let class = match env.get_object_class(&instance) {
        Ok(class) => class,
        Err(_) => return -1,
    };
    let methods: [jni::NativeMethod; 9] = [
        jni::NativeMethod {
            name: "nativePickResult".into(),
            sig: "(Ljava/lang/String;)V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativePickResult
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeShareResult".into(),
            sig: "()V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeShareResult
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativePickError".into(),
            sig: "(Ljava/lang/String;)V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativePickError
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeFolderResult".into(),
            sig: "(IILjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeFolderResult
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeShareError".into(),
            sig: "(Ljava/lang/String;)V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeShareError
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeKeyboardText".into(),
            sig: "(Ljava/lang/String;)V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardText
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeKeyboardReset".into(),
            sig: "()V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardReset
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeKeyboardDismissed".into(),
            sig: "()V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardDismissed
                as *mut std::ffi::c_void,
        },
        jni::NativeMethod {
            name: "nativeKeyboardError".into(),
            sig: "(Ljava/lang/String;)V".into(),
            fn_ptr: intent::Java_io_github_sebialex1_wineglass_WineglassActivity_nativeKeyboardError
                as *mut std::ffi::c_void,
        },
    ];
    match env.register_native_methods(&class, &methods) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}
