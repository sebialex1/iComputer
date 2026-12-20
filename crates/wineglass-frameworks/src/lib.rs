//! Foundation / UIKit / CoreAnimation / Darwin Objective-C runtime bridge.
//!
//! Guest ARM64 binaries allocate real `UIWindow`, `UIView`, `UILabel`,
//! `UIButton`, `UIColor`, `UIFont`, `CALayer`, and `NSString` instances via
//! `objc_msgSend`, register custom subclasses via `objc_allocateClassPair` +
//! `class_addMethod`, attach target-action callbacks (`addTarget:action:
//! forControlEvents:`), and call `UIApplicationMain`.
//!
//! `FrameworkState::to_scene()` compiles the live UIKit view hierarchy into a
//! retained `wineglass_graphics::SceneNode` tree that the Vulkan shell renders
//! directly — and button taps invoke the guest's REAL ARM64 `IMP` callback!

mod application_lifecycle;
pub use application_lifecycle::{UIKitActivationCall, UIKitApplicationState, UIKitLaunchReturn};
mod audio_audio_latency_reporting;
mod audio_audio_recording_refusal_path;
mod audio_audio_volume_control;
mod audio_audiounit_render_callback;
mod audio_audioqueue_buffer_refill;
mod audio_bridge;
mod audio_file_api;
mod audio_file_mp3;
mod audio_mute_switch_behaviour;
mod audio_openal_buffer_queue;
mod audio_queue;
mod audio_queue_api;
mod audio_session;
mod audio_unit;
pub use audio_bridge::AudioBridge;
mod bitmap;
mod bundle_file_manager;
mod c_strings;
mod display_link;
mod display_profile;
pub use display_profile::DisplayProfile;
mod foundation_data;
mod foundation_format;
mod foundation_http;
mod foundation_nsblockoperation;
mod foundation_nsbytecountformatter;
mod foundation_nscache;
mod foundation_nscharacterset;
mod foundation_nscondition;
mod foundation_nscountedset;
mod foundation_nsdateformatter;
mod foundation_nsformatter_base;
mod foundation_nshashtable;
mod foundation_nshttpurlresponse_headers;
mod foundation_nsindexpath;
mod foundation_nsindexset;
mod foundation_nsinputstream;
mod foundation_nsjsonserialization;
mod foundation_nskeyedarchiver;
mod foundation_nskeyedunarchiver;
mod foundation_nslock;
mod foundation_nsmachport;
mod foundation_nsmaptable;
mod foundation_nsmeasurement;
mod foundation_nsmutableorderedset;
mod foundation_nsnotificationcenter;
mod foundation_nsnull;
mod foundation_nsnumberformatter;
mod foundation_nsoperationqueue;
mod foundation_nsoutputstream;
mod foundation_nspipe;
mod foundation_nspointerarray;
mod foundation_nsport;
mod foundation_nspredicate;
mod foundation_nspropertylistserialization;
mod foundation_nsregularexpression;
mod foundation_nsrecursivelock;
mod foundation_nsrunloop;
mod foundation_nsscanner;
mod foundation_nsshadow;
mod foundation_nssortdescriptor;
mod foundation_nsstream_pair;
mod foundation_nstask_refusal_path;
mod foundation_nsthread;
mod foundation_nsthread_detachnewthread;
mod foundation_nstimer;
mod foundation_nstimezone;
mod foundation_nsunit;
mod foundation_nsurlconnection_legacy;
mod foundation_nsurlqueryitem;
mod foundation_nsurlrequest_mutable_copy;
mod foundation_nsuserdefaults;
mod foundation_nsxmlparser;
mod gles;
mod matrix_defaults;
mod nsdata_storage;
mod objc_property;
mod posix_bundle_io;
mod resource_phase_profile;
mod streams;
mod system_reachability;
mod touch;
mod uikit_calayer_geometry;
mod uikit_coregraphics_path_fill;
mod uikit_uiappearance_proxy;
mod uikit_uigesturerecognizer_long_press;
mod uikit_uiimage_stretchable;
mod uikit_uipagecontrol;
mod uikit_uipasteboard_strings;
mod uikit_uiscreen_brightness;
mod uikit_uiscreen_scale;
mod uikit_uiscrollview_contentoffset;
mod uikit_uiscrollview_delegate_callbacks;
mod uikit_uiscrollview_zoom;
mod uikit_uisegmentedcontrol;
mod uikit_uiuserinterfacestyle;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
pub use touch::{GuestTouch, GuestTouchCall, GuestTouchPhase};
use wineglass_graphics::{ColorRgba, Rect, SceneNode, TextAlign};
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::memory::GuestMemory;
use wineglass_runtime::stubs::{stub_handler, StubArgs, StubOutcome, StubRegistry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Window,
    View,
    StackView,
    Label,
    Button,
    TextField,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LayoutAnchorAttr {
    Leading,
    Trailing,
    Top,
    Bottom,
    Width,
    Height,
}

/// One guest call owed for a keyboard edit. The host runs it on the guest thread
/// the same way it runs touch callbacks.
#[derive(Clone, Debug)]
pub struct GuestTextCall {
    pub imp: u64,
    pub args: [u64; 4],
    pub what: TextEdit,
}

/// What a keyboard edit asks the guest to do, for logging.
#[derive(Clone, Debug)]
pub enum TextEdit {
    Insert(String),
    Delete,
}

#[derive(Debug, Clone, Copy)]
pub struct LayoutAnchorInfo {
    pub owner_id: u64,
    pub is_safe_area: bool,
    pub attr: LayoutAnchorAttr,
}

#[derive(Debug, Clone, Copy)]
pub struct LayoutConstraintInfo {
    pub first: LayoutAnchorInfo,
    pub second: Option<LayoutAnchorInfo>,
    pub constant: f32,
    pub multiplier: f32,
    pub active: bool,
}

#[derive(Debug, Clone)]
pub struct ViewState {
    pub id: u64,
    pub kind: ViewKind,
    pub frame: Rect,
    pub background: ColorRgba,
    pub tint_color: ColorRgba,
    pub corner_radius: f32,
    pub clips_to_bounds: bool,
    pub translates_autoresizing: bool,
    pub text: String,
    pub placeholder: String,
    pub focused: bool,
    pub image_name: Option<String>,
    pub font_size: f32,
    pub text_color: ColorRgba,
    pub align: TextAlign,
    pub adjusts_font_size: bool,
    pub minimum_scale_factor: f32,
    pub tag: i64,
    pub subviews: Vec<u64>,
    pub arranged_subviews: Vec<u64>,
    /// UIStackView axis: 0 = horizontal, 1 = vertical.
    pub stack_axis: u64,
    pub stack_spacing: f32,
    pub target: u64,
    pub action_sel: u64,
    pub action_imp: u64,
    pub ui_action: Option<u64>,
}

impl ViewState {
    fn new(id: u64, kind: ViewKind) -> Self {
        Self {
            id,
            kind,
            frame: Rect {
                x: 0.0,
                y: 0.0,
                width: if matches!(kind, ViewKind::Window) {
                    390.0
                } else {
                    0.0
                },
                height: if matches!(kind, ViewKind::Window) {
                    844.0
                } else {
                    0.0
                },
            },
            background: if matches!(kind, ViewKind::Window) {
                ColorRgba(0.0, 0.0, 0.0, 1.0)
            } else {
                ColorRgba(0.0, 0.0, 0.0, 0.0)
            },
            tint_color: ColorRgba(1.0, 1.0, 1.0, 1.0),
            corner_radius: 0.0,
            clips_to_bounds: false,
            translates_autoresizing: true,
            text: String::new(),
            placeholder: String::new(),
            focused: false,
            image_name: None,
            font_size: 17.0,
            text_color: ColorRgba(1.0, 1.0, 1.0, 1.0),
            align: if matches!(kind, ViewKind::Button) {
                TextAlign::Center
            } else {
                TextAlign::Left
            },
            adjusts_font_size: false,
            minimum_scale_factor: 1.0,
            tag: 0,
            subviews: Vec::new(),
            arranged_subviews: Vec::new(),
            stack_axis: 0,
            stack_spacing: 0.0,
            target: 0,
            action_sel: 0,
            action_imp: 0,
            ui_action: None,
        }
    }
}

/// Real guest ARM64 callback bound to a `UIButton` via `addTarget:action:forControlEvents:`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ButtonAction {
    pub sender: u64,
    pub target: u64,
    pub selector: u64,
    pub imp: u64,
}

#[derive(Debug, Clone)]
pub struct AppContainer {
    pub landscape: bool,
    pub hidden: bool,
    pub id: String,
    pub root: std::path::PathBuf,
    pub files: std::collections::BTreeMap<String, Arc<Vec<u8>>>,
}

impl AppContainer {
    // Guest paths never supply the host root or an arbitrary parent directory.
    pub fn file(&self, path: &str) -> Option<std::path::PathBuf> {
        let (dir, leaf) = path.strip_prefix("/home/")?.rsplit_once('/')?;
        if !matches!(dir, "Documents" | "Library" | "Library/Preferences" | "tmp")
            || leaf.is_empty()
            || leaf.ends_with(['.', ' '])
            || leaf.contains(['\\', ':', '\0'])
        {
            return None;
        }
        let parent = self.root.join(dir);
        let target = parent.join(leaf);
        if !parent
            .canonicalize()
            .ok()?
            .starts_with(self.root.canonicalize().ok()?)
            || target.is_symlink()
        {
            return None;
        }
        Some(target)
    }
}

#[derive(Debug, Default, Clone)]
pub struct FrameworkState {
    pub landscape: bool,
    pub display_profile: DisplayProfile,
    pub display_density: u8,
    eagl_layers: std::collections::HashSet<u64>,
    pub container: Option<AppContainer>,
    bundle_file_manager: bundle_file_manager::BundleFileManager,
    pub objc: ObjcRuntime,
    pub log: Vec<String>,
    pub app_launched: bool,
    application_lifecycle: application_lifecycle::ApplicationLifecycle,
    uikit_launch_return_scratch: Option<u64>,
    pub launched_with_args: Vec<u64>,
    pub last_nslog: Option<String>,
    pub strings: HashMap<u64, String>,
    pub colors: HashMap<u64, ColorRgba>,
    pub fonts: HashMap<u64, f32>,
    /// `UIImage` object id -> SF Symbol name or fallback glyph string.
    pub images: HashMap<u64, String>,
    /// `CALayer` object id -> owning `UIView` object id.
    pub layers: HashMap<u64, u64>,
    /// `UILayoutGuide` (safeAreaLayoutGuide) id -> owning `UIView` id.
    pub layout_guides: HashMap<u64, u64>,
    /// `NSLayoutAnchor` id -> descriptor.
    pub anchors: HashMap<u64, LayoutAnchorInfo>,
    /// `NSLayoutConstraint` id -> descriptor.
    pub constraints: HashMap<u64, LayoutConstraintInfo>,
    /// `UIButton` titleLabel object id -> owning button id.
    pub title_labels: HashMap<u64, u64>,
    /// `UIAction` object id -> handler pointer (block/closure).
    pub ui_actions: HashMap<u64, u64>,
    /// `UIAction` object id -> block invoke function address.
    pub ui_action_invokes: HashMap<u64, u64>,
    /// Block capture pointer from block + 0x20 used by Swift invoke thunks (x20).
    pub ui_action_contexts: HashMap<u64, u64>,
    /// `NSDecimalNumber` object id -> string representation.
    pub decimals: HashMap<u64, String>,
    /// Interface-style model behind `overrideUserInterfaceStyle` / `traitCollection`.
    ui_style: uikit_uiuserinterfacestyle::Styles,
    /// Stretchable-image cap-inset model behind `UIImage` resizable selectors.
    image_stretch: uikit_uiimage_stretchable::Stretchable,
    /// `UIAppearance` proxy records.
    appearance: uikit_uiappearance_proxy::AppearanceBook,
    /// `UIScreen` brightness / software-dimming model.
    screen_brightness: uikit_uiscreen_brightness::BrightnessState,
    /// `NSDate` object id -> Unix timestamp seconds (f64).
    pub dates: HashMap<u64, f64>,
    /// `NSDateFormatter` object id -> formatter state.
    pub date_formatters: std::collections::BTreeMap<u64, foundation_nsdateformatter::DateFormatter>,
    /// `NSNumberFormatter` object id -> formatter state.
    pub number_formatters:
        std::collections::BTreeMap<u64, foundation_nsnumberformatter::NumberFormatter>,
    /// `NSURL` object id -> raw URL string.
    pub urls: HashMap<u64, String>,
    /// `NSURLRequest`/`NSMutableURLRequest` object id -> HttpRequest.
    pub requests: HashMap<u64, wineglass_host::HttpRequest>,
    /// `NSURLSessionDataTask` object id -> (request, response_id, data_id, error_id, cancelled).
    pub tasks: HashMap<u64, (wineglass_host::HttpRequest, u64, u64, u64, bool)>,
    /// `NSHTTPURLResponse` object id -> (status_code, headers).
    pub responses: HashMap<u64, (u16, HashMap<String, String>)>,
    /// `NSData` object id -> raw bytes.
    pub data_blobs: HashMap<u64, Vec<u8>>,
    data_byte_views: foundation_data::ByteViews,
    /// `NSError` object id -> (code, description).
    pub errors: HashMap<u64, (i64, String)>,
    pub battery_monitoring_enabled: bool,
    pub network_policy: wineglass_host::NetworkPolicy,
    foundation_http: foundation_http::Http,
    nsurlrequest_copy: foundation_nsurlrequest_mutable_copy::Accounting,
    pub offline: bool,
    audio_session: audio_session::AudioSession,
    /// Guest audio output bridge, for session properties that reach the output
    /// stage (volume, mute, category, latency).
    pub audio_bridge: Option<AudioBridge>,
    /// OpenAL buffer/source queue state for the `al*` entry points.
    pub al: audio_openal_buffer_queue::AlState,
    pub views: HashMap<u64, ViewState>,
    view_scales: HashMap<u64, f64>,
    pub key_window: Option<u64>,
    pub root_view_controller: Option<u64>,
    pub vc_views: HashMap<u64, u64>,
    pub pending_alloc_class: HashMap<u64, String>,
    /// `NSArray` object id -> element object ids (from Array bridging).
    pub arrays: HashMap<u64, Vec<u64>>,
    /// Guest Swift/ObjC class metadata address -> class name (from
    /// `swift_getObjCClassFromMetadata` reading the guest class_ro).
    pub class_metadata: HashMap<u64, String>,
    /// Last class name resolved via metadata / NSStringFromClass.
    pub last_class_name: Option<String>,
    /// Guest-memory instance bump allocator for Swift-class instances
    /// (0 = uninitialized; starts at HEAP_BASE+0x2000).
    pub guest_instance_bump: u64,
    /// `swift_initStaticObject` cache: metadata -> stable singleton addr.
    pub static_objects: HashMap<u64, u64>,
    /// Metadata + class_ro of the app delegate (for lifecycle dispatch).
    pub delegate_metadata: Option<u64>,
    pub delegate_ro: Option<u64>,
    /// The current runtime executes guest code on a single thread.
    pub eagl_contexts: HashMap<u64, u64>,
    pub current_context: u64,
    pub dictionaries: HashMap<u64, Vec<(u64, u64)>>,
    pub decoded: HashMap<u64, Arc<image::RgbaImage>>,
    pub bitmaps: HashMap<u64, bitmap::Bitmap>,
    /// `CGContext` id -> pending path, live paths and fill colour, for
    /// `CGContext*Path` construction and `CGContextFillPath` rasterisation.
    cg_paths: uikit_coregraphics_path_fill::Paths,
    pub gl: HashMap<u64, gles::Context>,
    pub destructors: Vec<(u64, u64, u64)>,
    pub guest_classes: HashMap<String, u64>,
    display_links: HashMap<u64, display_link::Link>,
    locks: foundation_nslock::Locks,
    user_defaults: foundation_nsuserdefaults::UserDefaultsStore,
    nscache: foundation_nscache::NsCacheStore,
    nsmachport: foundation_nsmachport::Ports,
    nsport: foundation_nsport::PortMessages,
    nshttp_headers: foundation_nshttpurlresponse_headers::ResponseHeaders,
    nsrunloop: foundation_nsrunloop::RunLoops,
    nsindexset: foundation_nsindexset::IndexSets,
    ns_input_streams: foundation_nsinputstream::Streams,
    ns_output_streams: foundation_nsoutputstream::OutputStreams,
    nsthread: foundation_nsthread::Threads,
    nstimezone: foundation_nstimezone::Zones,
    pipes: foundation_nspipe::Pipes,
    counted_sets: foundation_nscountedset::CountedSets,
    query_items: HashMap<u64, foundation_nsurlqueryitem::QueryItem>,
    map_tables: HashMap<u64, Arc<Mutex<foundation_nsmaptable::Table>>>,
    hash_tables: HashMap<u64, Arc<Mutex<foundation_nshashtable::HashTable>>>,
    stream_pairs: foundation_nsstream_pair::Pairs,
    ordered_sets: foundation_nsmutableorderedset::OrderedSets,
    pointer_arrays: foundation_nspointerarray::PointerArrays,
    pointer_handles: HashMap<u64, u64>,
    block_operations: foundation_nsblockoperation::Registry,
    block_op_missing: foundation_nsblockoperation::MissingLog,
    timers: foundation_nstimer::Timers,
    units: foundation_nsunit::Units,
    xml_parsers: HashMap<u64, foundation_nsxmlparser::ParserState>,
    resource_phase_profile: resource_phase_profile::Profiler,
    main_run_loop: Option<u64>,
    reachability: system_reachability::Reachability,
    touch: touch::TouchState,
    c_strings: c_strings::CStringPool,
    /// The view that asked for the keyboard and receives typed text.
    first_responder: Option<u64>,
    /// What the input method last reported, so the next edit can be turned into
    /// the insert/delete calls a guest `UIKeyInput` expects.
    keyboard_sent: String,
    /// Guest calls still owed for the last keyboard edit, in order.
    keyboard_calls: std::collections::VecDeque<GuestTextCall>,
}

impl FrameworkState {
    pub fn new() -> Self {
        // NOTE: module-global registry resets live in
        // `reset_session_module_state`, not here: `FrameworkState::new()` is
        // also called by unit tests in parallel, and resetting shared
        // registries from it makes those tests interfere with each other.
        Self {
            objc: {
                let mut objc = ObjcRuntime::new();
                for name in ["CADisplayLink", "NSRunLoop", "NSThread"] {
                    objc.register_class(name, Some("NSObject"), vec![]);
                }
                objc.register_class(
                    "NSFileManager",
                    Some("NSObject"),
                    vec![
                        "defaultManager".into(),
                        "fileExistsAtPath:".into(),
                        "fileExistsAtPath:isDirectory:".into(),
                        "isReadableFileAtPath:".into(),
                    ],
                );
                audio_session::register_class(&mut objc);
                uikit_uiscrollview_contentoffset::register_class(&mut objc);
                foundation_nslock::register_class(&mut objc);
                foundation_nsuserdefaults::register_class(&mut objc);
                foundation_nscache::register_class(&mut objc);
                foundation_nsmachport::register_class(&mut objc);
                foundation_nsinputstream::register_class(&mut objc);
                foundation_nsnotificationcenter::register_class(&mut objc);
                foundation_nsnull::register_class(&mut objc);
                foundation_nsoutputstream::register_class(&mut objc);
                foundation_nspipe::register_class(&mut objc);
                foundation_nstimezone::register_class(&mut objc);
                objc.register_class("NSMutableSet", Some("NSObject"), vec![]);
                objc.register_class(
                    "NSCountedSet",
                    Some("NSMutableSet"),
                    vec![
                        "init".into(),
                        "initWithCapacity:".into(),
                        "initWithArray:".into(),
                        "initWithSet:".into(),
                        "count".into(),
                        "countForObject:".into(),
                        "addObject:".into(),
                        "removeObject:".into(),
                        "allObjects".into(),
                        "objectEnumerator".into(),
                    ],
                );
                objc.register_class("NSEnumerator", Some("NSObject"), vec!["nextObject".into()]);
                objc
            },
            ..Default::default()
        }
    }

    pub fn index_classes(&mut self, mem: &GuestMemory, addr: u64, size: u64) {
        for i in 0..(size / 8).min(65536) {
            let Ok(ptr) = mem.read_u64(addr.wrapping_add(i * 8)) else {
                break;
            };
            let (name, ro) = guest_objc_class_name(mem, mask48(ptr));
            if !name.is_empty() && ro != 0 {
                self.guest_classes.insert(name, mask48(ptr));
            }
        }
    }

    fn plist_object(&mut self, v: &plist::Value) -> u64 {
        match v {
            plist::Value::Dictionary(d) => {
                let obj = self.objc.alloc_object("NSDictionary");
                let pairs = d
                    .iter()
                    .map(|(k, v)| (self.ns_string(k.clone()), self.plist_object(v)))
                    .collect();
                self.dictionaries.insert(obj, pairs);
                obj
            }
            plist::Value::Array(a) => {
                let obj = self.objc.alloc_object("NSArray");
                let values = a.iter().map(|v| self.plist_object(v)).collect();
                self.arrays.insert(obj, values);
                obj
            }
            plist::Value::String(s) => self.ns_string(s.clone()),
            plist::Value::Boolean(v) => self.ns_string(if *v { "1" } else { "0" }.into()),
            plist::Value::Integer(v) => self.ns_string(v.to_string()),
            plist::Value::Real(v) => self.ns_string(v.to_string()),
            _ => 0,
        }
    }

    fn ns_string(&mut self, text: String) -> u64 {
        let id = self.objc.alloc_object("NSString");
        self.strings.insert(id, text);
        id
    }

    pub fn get_string(&self, id: u64) -> Option<&str> {
        self.strings.get(&id).map(|s| s.as_str())
    }

    pub fn ensure_view(&mut self, id: u64) -> Option<&mut ViewState> {
        if self.views.contains_key(&id) {
            return self.views.get_mut(&id);
        }
        let cls = self.objc.object_class(id)?.to_string();
        let kind = if self.objc.is_subclass_of(&cls, "UIWindow") {
            ViewKind::Window
        } else if self.objc.is_subclass_of(&cls, "UIStackView") {
            ViewKind::StackView
        } else if self.objc.is_subclass_of(&cls, "UILabel") {
            ViewKind::Label
        } else if self.objc.is_subclass_of(&cls, "UIButton") {
            ViewKind::Button
        } else if self.objc.is_subclass_of(&cls, "UITextField") {
            ViewKind::TextField
        } else if self.objc.is_subclass_of(&cls, "UIView") {
            ViewKind::View
        } else {
            return None;
        };
        self.views.insert(id, ViewState::new(id, kind));
        self.views.get_mut(&id)
    }

    /// Whether a guest view is waiting for typed text, so the host shows the
    /// on-screen keyboard.
    pub fn wants_keyboard(&self) -> bool {
        self.first_responder.is_some()
    }

    /// Class of the view that owns the keyboard, for the host's log.
    pub fn keyboard_responder_class(&self) -> Option<String> {
        self.first_responder
            .and_then(|id| self.objc.object_class(id))
            .map(str::to_owned)
    }

    /// Whether the keyboard owner takes typed text through `UIKeyInput`.
    ///
    /// When this is false the snapshot only reaches the view model, which no
    /// guest that draws its own field ever reads: the host logs that case
    /// instead of dropping the text silently.
    pub fn keyboard_responder_takes_key_input(&self) -> bool {
        self.first_responder
            .is_some_and(|id| self.view_takes_key_input(id))
    }

    /// Whether `receiver` accepts typed text: either a modelled text field or a
    /// guest class that implements `UIKeyInput`'s `insertText:`.
    fn view_takes_key_input(&self, receiver: u64) -> bool {
        let class = self.objc.object_class(receiver).map(str::to_owned);
        self.views.get(&receiver).map(|v| v.kind) == Some(ViewKind::TextField)
            || matches!(
                class.as_deref(),
                Some("UITextField" | "UITextView" | "UISearchBar")
            )
            || class
                .as_deref()
                .is_some_and(|c| self.objc.lookup_guest_imp(c, "insertText:").is_some())
    }

    /// Makes `receiver` the first responder when it can take typed text, and
    /// answers what `becomeFirstResponder` returns.
    ///
    /// A guest view that implements `insertText:` counts as editable even when
    /// it is not one of the modelled view kinds, which is how a game's own
    /// `UIKeyInput` view gets the platform keyboard. Refusing focus there used
    /// to answer NO to the guest's `[super becomeFirstResponder]`, so the app
    /// never showed a field and no text could arrive at all.
    fn focus_keyboard_view(&mut self, receiver: u64) -> bool {
        let editable = self.view_takes_key_input(receiver);
        if self.ensure_view(receiver).is_none() && !editable {
            return false;
        }
        if let Some(view) = self.views.get_mut(&receiver) {
            view.focused = true;
        }
        if editable {
            self.first_responder = Some(receiver);
        }
        true
    }

    /// Turns the platform input method's current text into the calls the guest
    /// expects, and returns the next one to run.
    ///
    /// A guest that implements `UIKeyInput` (`insertText:` / `deleteBackward`)
    /// receives edits that way, so apps with their own text entry — a game
    /// naming a level, for instance — get real typing. Otherwise the focused
    /// `UITextField` view simply takes the text.
    pub fn prepare_keyboard_text(&mut self, text: &str) -> Option<GuestTextCall> {
        if self.keyboard_calls.is_empty() {
            self.plan_keyboard_text(text);
        }
        self.keyboard_calls.pop_front()
    }

    fn plan_keyboard_text(&mut self, text: &str) {
        let Some(responder) = self.first_responder else {
            return;
        };
        let previous = std::mem::take(&mut self.keyboard_sent);
        self.keyboard_sent = text.to_string();
        let Some(class) = self.objc.object_class(responder).map(str::to_owned) else {
            return;
        };
        let insert = self.objc.lookup_guest_imp(&class, "insertText:");
        let delete = self.objc.lookup_guest_imp(&class, "deleteBackward");
        if insert.is_none() && delete.is_none() {
            // No guest text protocol: fall back to the view model.
            if let Some(view) = self.views.get_mut(&responder) {
                view.text = text.to_string();
            }
            return;
        }
        // The input method's string is what the field shows, so the view model
        // keeps the same contents even when the guest does its own editing: a
        // `text` query and the log then agree with what the user typed.
        if insert.is_some() {
            if let Some(view) = self.views.get_mut(&responder) {
                view.text = text.to_string();
            }
        }
        let old: Vec<char> = previous.chars().collect();
        let new: Vec<char> = text.chars().collect();
        // Common prefix/suffix trim: one edit usually means one call.
        let mut prefix = 0;
        while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < old.len() - prefix
            && suffix < new.len() - prefix
            && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
        {
            suffix += 1;
        }
        let removed = old.len() - prefix - suffix;
        let added: String = new[prefix..new.len() - suffix].iter().collect();
        if let Some(imp) = delete {
            let sel = self.objc.intern_selector("deleteBackward");
            for _ in 0..removed {
                self.keyboard_calls.push_back(GuestTextCall {
                    imp,
                    args: [responder, sel, 0, 0],
                    what: TextEdit::Delete,
                });
            }
        }
        if !added.is_empty() {
            if let Some(imp) = insert {
                let sel = self.objc.intern_selector("insertText:");
                let text_id = self.ns_string(added.clone());
                self.keyboard_calls.push_back(GuestTextCall {
                    imp,
                    args: [responder, sel, text_id, 0],
                    what: TextEdit::Insert(added),
                });
            } else if let Some(view) = self.views.get_mut(&responder) {
                view.text.push_str(&added);
            }
        }
    }

    /// Drops the keyboard focus, e.g. when the user puts the platform keyboard
    /// away. The next edit starts from an empty baseline, because the platform
    /// field is cleared whenever the keyboard is shown again.
    pub fn clear_keyboard_focus(&mut self) {
        if let Some(id) = self.first_responder.take() {
            if let Some(view) = self.views.get_mut(&id) {
                view.focused = false;
            }
        }
        self.reset_keyboard_baseline();
    }

    /// Forgets what the input method last reported, without owing the guest any
    /// edit. Used when a keyboard session ends or its field contents were
    /// cleared, so the next snapshot is never diffed against stale text.
    pub fn reset_keyboard_baseline(&mut self) {
        self.keyboard_sent.clear();
        self.keyboard_calls.clear();
    }

    /// Compile the live UIKit view hierarchy into a retained `SceneNode` tree
    /// plus a map of button action IDs to real guest ARM64 callbacks.
    fn set_view_frame_from_fp(&mut self, receiver: u64, fp: [u64; 8]) {
        let rect = Rect {
            x: f64::from_bits(fp[0]) as f32,
            y: f64::from_bits(fp[1]) as f32,
            width: f64::from_bits(fp[2]) as f32,
            height: f64::from_bits(fp[3]) as f32,
        };
        if let Some(view) = self.ensure_view(receiver) {
            view.frame = rect;
        }
    }

    pub fn screen(&self) -> (f32, f32) {
        self.display_profile.dimensions(self.landscape)
    }
    pub fn display_scale(&self) -> f64 {
        if self.display_density == 2 {
            2.0
        } else {
            1.0
        }
    }

    pub(crate) fn window_drawable_metrics(&self) -> Option<([f32; 2], f64)> {
        let view = *self.vc_views.get(&self.root_view_controller?)?;
        if self.key_window.is_none()
            || !self
                .layers
                .iter()
                .any(|(layer, owner)| *owner == view && self.eagl_layers.contains(layer))
        {
            return None;
        }
        let rect = self.views.get(&view)?.frame;
        let scale = self
            .view_scales
            .get(&view)
            .copied()
            .unwrap_or_else(|| self.display_scale());
        Some(([rect.width, rect.height], scale))
    }

    pub fn prepare_scene_layout(&mut self) {
        let (width, height) = self.screen();
        let root = self
            .root_view_controller
            .and_then(|id| self.vc_views.get(&id).copied());
        for id in [self.key_window, root].into_iter().flatten() {
            if let Some(view) = self.views.get_mut(&id) {
                view.frame.width = width;
                view.frame.height = height;
            }
        }
        self.solve_layout();
    }

    pub fn to_scene_and_actions(&self) -> Option<(SceneNode, HashMap<String, ButtonAction>)> {
        let win_id = self.key_window?;
        let mut actions = HashMap::new();
        if let Some(surface) = self
            .gl
            .get(&self.current_context)
            .and_then(|gl| gl.front.clone())
        {
            return Some((surface, actions));
        }
        let root = self.build_node(win_id, &mut actions)?;
        Some((root, actions))
    }

    /// Apply active `NSLayoutConstraint` entries (constant and anchor-relative)
    /// and distribute `UIStackView` arranged subviews so real frames are computed.
    pub fn solve_layout(&mut self) {
        let safe_top = if self.landscape { 0. } else { 47. };
        const SAFE_BOTTOM: f32 = 34.0;

        let mut active: Vec<LayoutConstraintInfo> = self
            .constraints
            .values()
            .copied()
            .filter(|c| c.active)
            .collect();

        // Resolve dimensions and starting edges before trailing/bottom anchors.
        use LayoutAnchorAttr::*;
        active.sort_by_key(|c| match c.first.attr {
            Width | Height => 0,
            Leading | Top => 1,
            Trailing | Bottom => 2,
        });
        let has = |id, attr| {
            active
                .iter()
                .any(|c| c.first.owner_id == id && c.first.attr == attr)
        };

        // Two passes handle simple anchor chains (e.g. expression above display).
        for _ in 0..2 {
            for c in &active {
                let Some(target_v) = self.views.get(&c.first.owner_id).map(|v| v.frame) else {
                    continue;
                };
                let rhs = match c.second {
                    None => c.constant,
                    Some(sec) => {
                        let Some(sv) = self.views.get(&sec.owner_id).map(|v| v.frame) else {
                            continue;
                        };
                        let inset_top = if sec.is_safe_area { safe_top } else { 0.0 };
                        let inset_bot = if sec.is_safe_area { SAFE_BOTTOM } else { 0.0 };
                        let base = match sec.attr {
                            LayoutAnchorAttr::Leading => sv.x,
                            LayoutAnchorAttr::Trailing => sv.x + sv.width,
                            LayoutAnchorAttr::Top => sv.y + inset_top,
                            LayoutAnchorAttr::Bottom => sv.y + sv.height - inset_bot,
                            LayoutAnchorAttr::Width => sv.width,
                            LayoutAnchorAttr::Height => sv.height - inset_top - inset_bot,
                        };
                        base * c.multiplier + c.constant
                    }
                };
                let mut f = target_v;
                match c.first.attr {
                    LayoutAnchorAttr::Leading => f.x = rhs,
                    LayoutAnchorAttr::Trailing => {
                        if has(c.first.owner_id, Width) && !has(c.first.owner_id, Leading) {
                            f.x = rhs - f.width;
                        } else if rhs > f.x {
                            f.width = rhs - f.x;
                        }
                    }
                    LayoutAnchorAttr::Top => f.y = rhs,
                    LayoutAnchorAttr::Bottom => {
                        if f.height > 0.0 && !has(c.first.owner_id, Top) {
                            f.y = rhs - f.height;
                        } else if rhs > f.y {
                            f.height = rhs - f.y;
                        }
                    }
                    LayoutAnchorAttr::Width => f.width = rhs.max(0.0),
                    LayoutAnchorAttr::Height => f.height = rhs.max(0.0),
                }
                if let Some(v) = self.views.get_mut(&c.first.owner_id) {
                    v.frame = f;
                }
            }
        }

        // Layout UIStackView arranged subviews (equal fill along axis).
        let stack_ids: Vec<u64> = self
            .views
            .values()
            .filter(|v| v.kind == ViewKind::StackView && !v.arranged_subviews.is_empty())
            .map(|v| v.id)
            .collect();
        // Each row needs its parent stack's final frame before sizing its buttons.
        let nested: std::collections::HashSet<_> = stack_ids
            .iter()
            .flat_map(|id| self.views[id].arranged_subviews.iter().copied())
            .collect();
        let mut pending: Vec<_> = stack_ids
            .into_iter()
            .filter(|id| !nested.contains(id))
            .collect();
        let mut visited = std::collections::HashSet::new();
        while let Some(sid) = pending.pop() {
            if !visited.insert(sid) {
                continue;
            }
            let (frame, axis, spacing, children) = {
                let sv = &self.views[&sid];
                (
                    sv.frame,
                    sv.stack_axis,
                    sv.stack_spacing,
                    sv.arranged_subviews.clone(),
                )
            };
            pending.extend(children.iter().copied().filter(|id| {
                self.views.get(id).is_some_and(|v| {
                    v.kind == ViewKind::StackView && !v.arranged_subviews.is_empty()
                })
            }));
            let n = children.len() as f32;
            let total_gap = spacing * (n - 1.0).max(0.0);
            if axis == 0 {
                let item_w = ((frame.width - total_gap) / n).max(0.0);
                for (i, cid) in children.into_iter().enumerate() {
                    if let Some(cv) = self.views.get_mut(&cid) {
                        cv.frame = Rect {
                            x: (i as f32) * (item_w + spacing),
                            y: 0.0,
                            width: item_w,
                            height: frame.height,
                        };
                    }
                }
            } else {
                let item_h = ((frame.height - total_gap) / n).max(0.0);
                for (i, cid) in children.into_iter().enumerate() {
                    if let Some(cv) = self.views.get_mut(&cid) {
                        cv.frame = Rect {
                            x: 0.0,
                            y: (i as f32) * (item_h + spacing),
                            width: frame.width,
                            height: item_h,
                        };
                    }
                }
            }
        }
    }

    fn build_node(
        &self,
        id: u64,
        actions: &mut HashMap<String, ButtonAction>,
    ) -> Option<SceneNode> {
        let v = self.views.get(&id)?;
        match v.kind {
            ViewKind::Window | ViewKind::View | ViewKind::StackView => {
                let mut children = Vec::with_capacity(v.subviews.len());
                for &child_id in &v.subviews {
                    if let Some(node) = self.build_node(child_id, actions) {
                        children.push(node);
                    }
                }
                Some(SceneNode::View {
                    frame: v.frame,
                    background: v.background,
                    corner_radius: v.corner_radius,
                    children,
                })
            }
            ViewKind::Label => Some(SceneNode::Label {
                frame: v.frame,
                text: v.text.clone(),
                font_size: v.font_size,
                color: v.text_color,
                align: v.align,
            }),
            // An editable field draws like a label: the text typed into it, or
            // the placeholder dimmed while it is empty.
            ViewKind::TextField => {
                let empty = v.text.is_empty();
                Some(SceneNode::Label {
                    frame: v.frame,
                    text: if empty {
                        v.placeholder.clone()
                    } else {
                        v.text.clone()
                    },
                    font_size: if v.font_size > 0.0 { v.font_size } else { 17.0 },
                    color: if empty {
                        ColorRgba(
                            v.text_color.0,
                            v.text_color.1,
                            v.text_color.2,
                            v.text_color.3.min(0.45),
                        )
                    } else {
                        v.text_color
                    },
                    align: v.align,
                })
            }
            ViewKind::Button => {
                let action_id = format!("btn:0x{:x}", v.id);
                if v.action_imp != 0 {
                    actions.insert(
                        action_id.clone(),
                        ButtonAction {
                            sender: v.id,
                            target: v.target,
                            selector: v.action_sel,
                            imp: v.action_imp,
                        },
                    );
                } else if let Some(act_id) = v.ui_action {
                    if let (Some(&block_ptr), Some(&invoke)) = (
                        self.ui_actions.get(&act_id),
                        self.ui_action_invokes.get(&act_id),
                    ) {
                        if invoke != 0 {
                            actions.insert(
                                action_id.clone(),
                                ButtonAction {
                                    sender: v.id,
                                    target: self
                                        .ui_action_contexts
                                        .get(&act_id)
                                        .copied()
                                        .unwrap_or(block_ptr),
                                    selector: 0,
                                    imp: invoke,
                                },
                            );
                        }
                    }
                }
                // iOS Calculator '0' pill is wider than tall and left-aligned
                // inside its left circle.
                let align_left_circle =
                    v.frame.width > v.frame.height * 1.4 && v.align == TextAlign::Left;
                let title = if !v.text.is_empty() {
                    v.text.clone()
                } else if let Some(img) = &v.image_name {
                    sf_symbol_fallback_glyph(img).to_string()
                } else {
                    String::new()
                };
                Some(SceneNode::Button {
                    frame: v.frame,
                    title,
                    font_size: v.font_size,
                    corner_radius: v.corner_radius,
                    background: v.background,
                    text_color: v.text_color,
                    align_left_circle,
                    action: action_id,
                })
            }
        }
    }

    fn alloc_color(&mut self, c: ColorRgba) -> u64 {
        let id = self.objc.alloc_object("UIColor");
        self.colors.insert(id, c);
        id
    }

    fn resolve_string_arg(
        &self,
        ptr_or_nsstring: u64,
        mem: &wineglass_runtime::GuestMemory,
    ) -> String {
        if let Some(s) = self.strings.get(&ptr_or_nsstring) {
            return s.clone();
        }
        mem.read_cstring(ptr_or_nsstring, 4096).unwrap_or_default()
    }
}

/// Install Foundation / UIKit / ObjC stubs into a registry.
// Guest Objective-C classes require mapped ivar storage and their real isa.
fn allocate_objc_instance(
    g: &mut FrameworkState,
    mem: &mut GuestMemory,
    addr_names: &std::collections::HashMap<u64, String>,
    cls_name: &str,
) -> Option<u64> {
    let class = g.guest_classes.get(cls_name).copied();
    let mut size = 512usize;
    if let Some(ptr) = class.filter(|_| !cls_name.starts_with("_TtC")) {
        let (_, ro) = guest_objc_class_name(mem, ptr);
        let parent = ptr
            .checked_add(8)
            .and_then(|addr| mem.read_u64(addr).ok())
            .and_then(|v| resolve_class_name_from_value(&g.objc, mem, addr_names, mask48(v)));
        let handle = g.objc.register_class(cls_name, parent.as_deref(), vec![]);
        g.class_metadata.insert(ptr, cls_name.to_owned());
        for (sel, imp) in parse_guest_method_list(mem, ro) {
            let sid = g.objc.intern_selector(&sel);
            g.objc.add_method(handle, sid, imp);
        }
        size = size.max(mem.read_u32(ro.checked_add(8)?).unwrap_or(0) as usize);
    }
    let obj = if class.is_some() || cls_name.starts_with("_TtC") {
        if g.guest_instance_bump == 0 {
            g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
        }
        let addr = g.guest_instance_bump;
        if size > 1024 * 1024 {
            return None;
        }
        let next = addr.checked_add((size as u64 + 15) & !15)?;
        mem.write_bytes(addr, &vec![0; size]).ok()?;
        if let Some(ptr) = class {
            mem.write_u64(addr, ptr).ok()?;
        }
        g.guest_instance_bump = next;
        g.objc.alloc_object_at(addr, cls_name);
        addr
    } else {
        g.objc.alloc_object(cls_name)
    };
    let _ = g.ensure_view(obj);
    if g.objc.is_subclass_of(cls_name, "UIViewController") {
        let view = g.objc.alloc_object("UIView");
        if let Some(vs) = g.ensure_view(view) {
            vs.frame = Rect {
                x: 0.0,
                y: 0.0,
                width: 390.0,
                height: 844.0,
            };
            vs.background = ColorRgba(0.0, 0.0, 0.0, 1.0);
        }
        g.vc_views.insert(obj, view);
    }
    Some(obj)
}

fn class_from_ns_string(
    g: &FrameworkState,
    mem: &GuestMemory,
    object: u64,
) -> Option<(String, u64)> {
    if object == 0 {
        return None;
    }
    let name = if let Some(value) = g.get_string(object) {
        value.to_owned()
    } else {
        // Constant CFString/NSString layout: guest byte pointer at +16 and byte length at +24.
        let ptr = mask48(mem.read_u64(object.checked_add(16)?).ok()?);
        let len = mem.read_u64(object.checked_add(24)?).ok()?;
        if ptr == 0 || !(1..=256).contains(&len) {
            return None;
        }
        String::from_utf8(mem.read_bytes(ptr, len as usize).ok()?).ok()?
    };
    if name.is_empty()
        || name.len() > 256
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'$'))
    {
        return None;
    }
    let class = g
        .guest_classes
        .get(&name)
        .copied()
        .or_else(|| g.objc.class_handle(&name))
        .unwrap_or(0);
    Some((name, class))
}

pub fn install_guest_audio(
    registry: &mut StubRegistry,
    state: &Arc<Mutex<FrameworkState>>,
    bridge: AudioBridge,
) {
    state
        .lock()
        .unwrap()
        .audio_session
        .set_available(bridge.enabled());
    audio_openal_buffer_queue::guest::install(registry, Arc::clone(state));
    state.lock().unwrap().audio_bridge = Some(bridge.clone());
    if bridge.enabled() {
        audio_queue_api::install(registry);
        audio_bridge::install(registry, bridge);
        audio_file_api::install(registry);
    }
}

impl FrameworkState {
    fn uikit_launch_delegate_entry(
        &mut self,
        mem: &mut GuestMemory,
        application: u64,
        delegate: u64,
        style: UIKitLaunchReturn,
        imp: u64,
    ) -> u64 {
        // UIApplicationMain's existing tail-call convention cannot report an
        // IMP's return to the host. A scratch bridge stores x0 only after the
        // real IMP returns, then passes x0 unchanged to the original caller.
        // ARM64 x16/x17 are volatile; x29/x30 and 16-byte SP alignment are
        // preserved. The last three words are IMP, returned x0 and marker.
        const WORDS: [u32; 10] = [
            0xa9bf_7bfd, // stp x29, x30, [sp, #-16]!
            0x9100_03fd, // mov x29, sp
            0x5800_0110, // ldr x16, [pc + 32] (IMP literal)
            0xd63f_0200, // blr x16
            0x1000_0110, // adr x16, pc + 32 (return slot)
            0xf900_0200, // str x0, [x16]
            0x5280_0031, // mov w17, #1
            0xb900_0a11, // str w17, [x16, #8]
            0xa8c1_7bfd, // ldp x29, x30, [sp], #16
            0xd65f_03c0, // ret
        ];
        if self.uikit_launch_return_scratch.is_some() {
            return imp;
        }
        let Some(scratch) = mem.allocate_scratch(64) else {
            eprintln!("[wineglass:uikit] no scratch for launch completion; activation not armed");
            return imp;
        };
        let mut code = [0u8; 64];
        for (index, word) in WORDS.into_iter().enumerate() {
            code[index * 4..index * 4 + 4].copy_from_slice(&word.to_le_bytes());
        }
        code[40..48].copy_from_slice(&imp.to_le_bytes());
        if mem.write_bytes(scratch, &code).is_err()
            || !self.record_uikit_launch(application, delegate, style)
        {
            mem.release_scratch(scratch);
            return imp;
        }
        self.uikit_launch_return_scratch = Some(scratch);
        scratch
    }

    /// Call only after the machine has stopped running startup instructions.
    /// No marked delegate return means there is no evidence for activation.
    pub fn observe_uikit_launch_return(&mut self, mem: &mut GuestMemory) -> bool {
        let Some(scratch) = self.uikit_launch_return_scratch.take() else {
            return false;
        };
        let observed = if mem.read_u32(scratch + 56) == Ok(1) {
            mem.read_u64(scratch + 48).ok()
        } else {
            None
        };
        mem.release_scratch(scratch);
        observed.is_some_and(|returned| self.complete_uikit_launch(returned))
    }
}

/// Disjoint borrows of the framework fields `NSCountedSet` needs.
struct CountedSetCtx<'a> {
    objc: &'a mut ObjcRuntime,
    strings: &'a HashMap<u64, String>,
    decimals: &'a HashMap<u64, String>,
    arrays: &'a mut HashMap<u64, Vec<u64>>,
    log: &'a mut Vec<String>,
}

impl foundation_nscountedset::CountedSetHost for CountedSetCtx<'_> {
    fn class_name(&self, object: u64) -> Option<&str> {
        self.objc.object_class(object)
    }
    fn text_value(&self, object: u64) -> Option<&str> {
        self.strings.get(&object).map(String::as_str)
    }
    fn decimal_value(&self, object: u64) -> Option<&str> {
        self.decimals.get(&object).map(String::as_str)
    }
    fn array_elements(&self, object: u64) -> Option<&[u64]> {
        self.arrays.get(&object).map(Vec::as_slice)
    }
    fn alloc_object(&mut self, class_name: &str) -> u64 {
        self.objc.alloc_object(class_name)
    }
    fn alloc_array(&mut self, elements: Vec<u64>) -> u64 {
        let id = self.objc.alloc_object("NSArray");
        self.arrays.insert(id, elements);
        id
    }
    fn log(&mut self, message: &str) {
        eprintln!("[wineglass:nscountedset] {message}");
        self.log.push(message.to_string());
    }
}

/// Disjoint borrows of the framework fields `NSUnit`/`NSMeasurement` need.
struct UnitCtx<'a> {
    objc: &'a mut ObjcRuntime,
    strings: &'a mut HashMap<u64, String>,
    log: &'a mut Vec<String>,
}

impl foundation_nsunit::UnitHost for UnitCtx<'_> {
    fn class_name(&self, object: u64) -> Option<&str> {
        self.objc.object_class(object)
    }
    fn text_value(&self, object: u64) -> Option<&str> {
        self.strings.get(&object).map(String::as_str)
    }
    fn alloc_object(&mut self, class_name: &str) -> u64 {
        self.objc.alloc_object(class_name)
    }
    fn alloc_string(&mut self, text: &str) -> u64 {
        let id = self.objc.alloc_object("NSString");
        self.strings.insert(id, text.to_string());
        id
    }
    fn log(&mut self, message: &str) {
        eprintln!("[wineglass:nsunit] {message}");
        self.log.push(message.to_string());
    }
}

/// Disjoint borrows of the framework fields `NSBlockOperation` needs.
struct BlockOpCtx<'a> {
    objc: &'a mut ObjcRuntime,
    strings: &'a mut HashMap<u64, String>,
    arrays: &'a mut HashMap<u64, Vec<u64>>,
}

impl foundation_nsblockoperation::DispatchHost for BlockOpCtx<'_> {
    fn class_of(&self, object: u64) -> Option<String> {
        self.objc.object_class(object).map(str::to_owned)
    }
    fn text_value(&self, object: u64) -> Option<String> {
        self.strings.get(&object).cloned()
    }
    fn alloc_object(&mut self, class: &str) -> u64 {
        self.objc.alloc_object(class)
    }
    fn alloc_array(&mut self, items: Vec<u64>) -> u64 {
        let id = self.objc.alloc_object("NSArray");
        self.arrays.insert(id, items);
        id
    }
    fn alloc_string(&mut self, text: &str) -> u64 {
        let id = self.objc.alloc_object("NSString");
        self.strings.insert(id, text.to_string());
        id
    }
}

/// Disjoint borrows of the framework fields ordered sets need.
struct OrderedSetCtx<'a> {
    objc: &'a mut ObjcRuntime,
    strings: &'a HashMap<u64, String>,
    decimals: &'a HashMap<u64, String>,
    arrays: &'a mut HashMap<u64, Vec<u64>>,
    log: &'a mut Vec<String>,
}

impl foundation_nsmutableorderedset::OrderedSetHost for OrderedSetCtx<'_> {
    fn class_name(&self, object: u64) -> Option<&str> {
        self.objc.object_class(object)
    }
    fn text_value(&self, object: u64) -> Option<&str> {
        self.strings.get(&object).map(String::as_str)
    }
    fn decimal_value(&self, object: u64) -> Option<&str> {
        self.decimals.get(&object).map(String::as_str)
    }
    fn array_elements(&self, object: u64) -> Option<&[u64]> {
        self.arrays.get(&object).map(Vec::as_slice)
    }
    fn ordered_elements(&self, _object: u64) -> Option<&[u64]> {
        // Owned by the registry itself; the module reads those directly.
        None
    }
    fn set_elements(&self, _object: u64) -> Option<&[u64]> {
        None
    }
    fn index_set_members(&self, _object: u64) -> Option<&[usize]> {
        None
    }
    fn alloc_object(&mut self, class_name: &str) -> u64 {
        self.objc.alloc_object(class_name)
    }
    fn alloc_array(&mut self, elements: Vec<u64>) -> u64 {
        let id = self.objc.alloc_object("NSArray");
        self.arrays.insert(id, elements);
        id
    }
    fn log(&mut self, message: &str) {
        eprintln!("[wineglass:nsorderedset] {message}");
        self.log.push(message.to_string());
    }
}

/// Disjoint borrows of the framework fields `NSMeasurement` needs.
struct MeasurementCtx<'a> {
    objc: &'a mut ObjcRuntime,
    log: &'a mut Vec<String>,
}

impl foundation_nsmeasurement::Host for MeasurementCtx<'_> {
    fn allocate_object(&mut self, class: &str) -> u64 {
        self.objc.alloc_object(class)
    }
    fn class_name(&self, object: u64) -> Option<String> {
        self.objc.object_class(object).map(str::to_owned)
    }
    fn log_missing(&mut self, line: &str) {
        eprintln!("[wineglass:nsmeasurement] {line}");
        self.log.push(line.to_string());
    }
}

pub fn install_framework_stubs(registry: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    {
        let st = state.clone();
        registry.register(
            "NSClassFromString",
            stub_handler(move |a, mem, _| {
                let g = st.lock().unwrap();
                let Some((name, class)) = class_from_ns_string(&g, mem, a.args[0]) else {
                    return StubOutcome::Return(0);
                };
                eprintln!("[wineglass:framework] NSClassFromString({name:?}) -> {class:#x}");
                StubOutcome::Return(class)
            }),
        );
    }

    streams::install(registry, state.clone());
    let prior = registry.registered_handler("close");
    let file_descriptors = posix_bundle_io::install(registry, state.clone());
    let close = file_descriptors.wrap_close(prior);
    registry.register("close", close.clone());
    registry.register("close$NOCANCEL", close);
    #[cfg(unix)]
    posix_bundle_io::install_sandbox(registry, state.clone());
    bitmap::install(registry, state.clone());
    uikit_coregraphics_path_fill::install(registry, state.clone());
    system_reachability::install(registry, state.clone());
    gles::install(registry, state.clone());
    let dirs = state.clone();
    registry.register(
        "NSSearchPathForDirectoriesInDomains",
        stub_handler(move |a, _, _| {
            let mut g = dirs.lock().unwrap();
            let mut paths = Vec::new();
            if a.args[1] & 1 != 0 && g.container.is_some() {
                let path = match a.args[0] {
                    5 => Some("Library"),
                    9 => Some("Documents"),
                    13 => Some("Library/Caches"),
                    14 => Some("Library/Application Support"),
                    _ => None,
                };
                if let Some(path) = path {
                    paths.push(g.ns_string(format!("/home/{path}")));
                }
            }
            let obj = g.objc.alloc_object("NSArray");
            g.arrays.insert(obj, paths);
            StubOutcome::Return(obj)
        }),
    );
    for (name, path) in [
        ("NSHomeDirectory", "/home"),
        ("NSTemporaryDirectory", "/home/tmp/"),
    ] {
        let st = state.clone();
        registry.register(
            name,
            stub_handler(move |_, _, _| {
                let mut g = st.lock().unwrap();
                StubOutcome::Return(if g.container.is_some() {
                    g.ns_string(path.into())
                } else {
                    0
                })
            }),
        );
    }
    // Keep destructor registrations for the lifetime of the loaded image.
    let exits = state.clone();
    registry.register(
        "__cxa_atexit",
        stub_handler(move |a, _, _| {
            exits
                .lock()
                .unwrap()
                .destructors
                .push((a.args[0], a.args[1], a.args[2]));
            StubOutcome::Return(0)
        }),
    );
    // No AudioUnit providers yet. Let guests choose their no-device path.
    registry.register(
        "AudioComponentFindNext",
        stub_handler(|_, _, _| {
            eprintln!("[compatibility] AudioToolbox has no registered output components");
            StubOutcome::Return(0)
        }),
    );
    for name in [
        "AudioComponentInstanceNew",
        "AudioUnitInitialize",
        "AudioOutputUnitStop",
        "AudioUnitUninitialize",
        "AudioComponentInstanceDispose",
        "AudioUnitSetProperty",
        "AudioOutputUnitStart",
    ] {
        registry.register(
            name,
            stub_handler(|_, _, _| StubOutcome::Return((-50i32) as u32 as u64)),
        );
    }
    // ---- NSLog -----------------------------------------------------------
    {
        let st = state.clone();
        registry.register(
            "NSLog",
            stub_handler(move |a, mem, _out| {
                let mut g = st.lock().unwrap();
                let text = g.resolve_string_arg(a.args[0], mem);
                let line = if text.is_empty() {
                    format!("[NSLog] <NSString object at 0x{:x}>", a.args[0])
                } else {
                    format!("[NSLog] {text}")
                };
                eprintln!("[wineglass:framework] {line}");
                g.last_nslog = Some(line.clone());
                g.log.push(line);
                StubOutcome::Return(0)
            }),
        );
    }

    registry.register(
        "CAFrameRateRangeMake",
        stub_handler(|a, _, _| {
            StubOutcome::ReturnRect([
                a.fp[0] as u32 as u64,
                a.fp[1] as u32 as u64,
                a.fp[2] as u32 as u64,
                0,
            ])
        }),
    );

    // ---- UIApplicationMain ----------------------------------------------
    {
        let st = state.clone();
        registry.register(
            "UIApplicationMain",
            stub_handler(move |a, mem, _out| {
                eprintln!(
                    "[wineglass:framework] UIApplicationMain(argc={}, argv=0x{:x}, principal=0x{:x}, delegate=0x{:x}) — launching live UIKit scene loop",
                    a.args[0], a.args[1], a.args[2], a.args[3]
                );
                let mut g = st.lock().unwrap();
                g.app_launched = true;
                g.launched_with_args = a.args.to_vec();
                g.log.push("UIApplicationMain".to_string());
                if a.args[3]!=0 {
                    let name=g.get_string(a.args[3]).map(str::to_owned).unwrap_or_else(||{
                        let chars=mem.read_u64(a.args[3].wrapping_add(16)).unwrap_or(0);
                        mem.read_cstring(mask48(chars),256).unwrap_or_default()
                    });
                    eprintln!("[wineglass:objc] delegate {name:?}, {} indexed classes",g.guest_classes.len());
                    if let Some(&class)=g.guest_classes.get(&name){
                        let (_,ro)=guest_objc_class_name(mem,class);
                        let handle=g.objc.register_class(&name,Some("NSObject"),vec![]);
                        for (sel,imp) in parse_guest_method_list(mem,ro){
                            let sid=g.objc.intern_selector(&sel);
                            g.objc.add_method(handle,sid,imp);
                        }
                        for selector in ["application:didFinishLaunchingWithOptions:","applicationDidFinishLaunching:"]{
                            if let Some(imp)=g.objc.lookup_guest_imp(&name,selector){
                                let sid=g.objc.intern_selector(selector);
                                let app = g.shared_uikit_application();
                                let obj = wineglass_runtime::HEAP_BASE + 0x1000;
                                g.objc.alloc_object_at(obj, &name);
                                let _ = mem.write_u64(obj, class);
                                let style = if selector == "applicationDidFinishLaunching:" {
                                    UIKitLaunchReturn::Void
                                } else {
                                    UIKitLaunchReturn::Bool
                                };
                                let entry = g.uikit_launch_delegate_entry(mem, app, obj, style, imp);
                                eprintln!("[wineglass:objc] calling {name} {selector} at {imp:#x}");
                                return StubOutcome::CallGuestWithArgs(entry, [obj,sid,app,0,0,0,0,0]);
                            }
                        }
                    }
                }
                StubOutcome::Return(0)
            }),
        );
    }

    // ---- ObjC class / method registration --------------------------------
    {
        let st = state.clone();
        registry.register(
            "objc_getClass",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                match g.objc.class_handle(&name) {
                    Some(h) => StubOutcome::Return(h),
                    None => {
                        g.log
                            .push(format!("objc_getClass({name:?}) -> nil (unregistered)"));
                        StubOutcome::Return(0)
                    }
                }
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "objc_allocateClassPair",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[1], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                let sup = g
                    .objc
                    .class_name_for_handle(a.args[0])
                    .unwrap_or("NSObject")
                    .to_string();
                let h = g.objc.allocate_class_pair(&sup, &name);
                StubOutcome::Return(h)
            }),
        );
    }
    for allocation in ["objc_allocWithZone", "objc_alloc"] {
        let st = state.clone();
        registry.register(
            allocation,
            stub_handler(move |a, mem, _o| {
                let mut g = st.lock().unwrap();
                let Some(cls_name) =
                    resolve_class_name_from_value(&g.objc, mem, &a.addr_names, a.args[0])
                else {
                    eprintln!(
                        "[wineglass:objc] objc_allocWithZone(0x{:x}) -> nil (unresolvable class) call_site=0x{:x}",
                        a.args[0], a.call_site
                    );
                    return StubOutcome::Return(0);
                };
                let obj = allocate_objc_instance(&mut g, mem, &a.addr_names, &cls_name).unwrap_or(0);
                eprintln!(
                    "[wineglass:objc] objc_allocWithZone({cls_name:?}) -> 0x{obj:x} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(obj)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "objc_registerClassPair",
            stub_handler(move |a, _mem, _out| {
                let mut g = st.lock().unwrap();
                g.objc.register_class_pair(a.args[0]);
                StubOutcome::Return(0)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "class_addMethod",
            stub_handler(move |a, _mem, _out| {
                let mut g = st.lock().unwrap();
                let ok = g.objc.add_method(a.args[0], a.args[1], a.args[2]);
                StubOutcome::Return(ok as u64)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "sel_registerName",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                StubOutcome::Return(g.objc.intern_selector(&name))
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "sel_getUid",
            stub_handler(move |a, mem, _out| {
                let name = mem.read_cstring(a.args[0], 256).unwrap_or_default();
                let mut g = st.lock().unwrap();
                StubOutcome::Return(g.objc.intern_selector(&name))
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "class_getName",
            stub_handler(move |a, _mem, _out| {
                let g = st.lock().unwrap();
                let _name = g
                    .objc
                    .class_name_for_handle(a.args[0])
                    .unwrap_or("<unknown>");
                StubOutcome::Return(a.args[0])
            }),
        );
    }

    // ---- ARC retention helpers -------------------------------------------
    for sym in [
        "objc_retain",
        "objc_autorelease",
        "objc_autoreleaseReturnValue",
        "objc_retainAutoreleasedReturnValue",
        "objc_retainAutoreleaseReturnValue",
    ] {
        registry.register(
            sym,
            stub_handler(|a, _m, _o| StubOutcome::Return(a.args[0])),
        );
    }
    registry.register(
        "objc_release",
        stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
    );
    // libobjc specialized retain variants (`objc_retain_x0`..`x28`):
    // retain the object held in register N and return it in x0.
    for i in 0..=28u32 {
        let idx = i as usize;
        registry.register(
            &format!("objc_retain_x{i}"),
            stub_handler(move |a, _m, _o| StubOutcome::Return(a.all_regs[idx])),
        );
    }
    // libobjc specialized release variants (`objc_release_x0`..`x28`):
    // release the object in the named register (Swift compiler emits these
    // as tail calls throughout generated code).
    for i in 0..=28u32 {
        registry.register(
            &format!("objc_release_x{i}"),
            stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
        );
    }
    // Optimized property setters pass (self, _cmd, newValue, ivarOffset).
    // NSString values are immutable. Other objects currently retain identity.
    for name in [
        "objc_setProperty_nonatomic_copy",
        "objc_setProperty_nonatomic",
    ] {
        registry.register(
            name,
            stub_handler(|a, mem, _| {
                if let Some(slot) = a.args[0].checked_add(a.args[3]) {
                    if let Err(e) = mem.write_u64(slot, a.args[2]) {
                        eprintln!("[wineglass:objc] property write failed: {e}");
                    }
                }
                StubOutcome::Return(0)
            }),
        );
    }
    objc_property::install(registry, state.clone());
    // Guest object ids live for the session, so weak slots only need to
    // be cleared on explicit destruction until ARC deallocation is modelled.
    registry.register(
        "objc_storeWeak",
        stub_handler(|a, mem, _| {
            StubOutcome::Return(if mem.write_u64(a.args[0], a.args[1]).is_ok() {
                a.args[1]
            } else {
                0
            })
        }),
    );
    registry.register(
        "objc_destroyWeak",
        stub_handler(|a, mem, _| {
            let _ = mem.write_u64(a.args[0], 0);
            StubOutcome::Return(0)
        }),
    );
    registry.register(
        "objc_loadWeakRetained",
        stub_handler(|a, mem, _| StubOutcome::Return(mem.read_u64(a.args[0]).unwrap_or(0))),
    );
    registry.register(
        "objc_storeStrong",
        stub_handler(|a, mem, _o| {
            let _ = mem.write_u64(a.args[0], a.args[1]);
            StubOutcome::Return(0)
        }),
    );

    // ---- objc_msgSendSuper2 ----------------------------------------------
    {
        let st = state.clone();
        registry.register(
            "objc_msgSendSuper2",
            stub_handler(move |a, mem, _o| {
                let super_ptr = a.args[0];
                let receiver = mem.read_u64(super_ptr).unwrap_or(0);
                let super_val = mem.read_u64(super_ptr + 8).unwrap_or(0);
                let mut g = st.lock().unwrap();
                let sel_name = g
                    .objc
                    .selector_name(a.args[1])
                    .map(|s| s.to_string())
                    .or_else(|| {
                        let s = mem.read_cstring(a.args[1], 256).unwrap_or_default();
                        if !s.is_empty()
                            && s.chars().all(|c| c.is_ascii_graphic() || c == ' ')
                        {
                            Some(s)
                        } else {
                            None
                        }
                    })
                    .unwrap_or_else(|| format!("<sel 0x{:x}>", a.args[1]));
                let defining_class =
                    resolve_class_name_from_value(&g.objc, mem, &a.addr_names, super_val);
                // Swift super calls pass the *defining* class's metadata in
                // super.superclass (result of swift_getObjectType(self));
                // lookup must start at that class's superclass. Plain ObjC
                // super calls pass the superclass itself.
                let super_class = if g.class_metadata.contains_key(&super_val) {
                    defining_class.as_deref().and_then(|c| {
                        g.objc
                            .class_info(c)
                            .and_then(|info| info.superclass.clone())
                    })
                } else {
                    defining_class.clone()
                };
                eprintln!(
                    "[wineglass:objc] objc_msgSendSuper2(recv=0x{receiver:x}, super={super_class:?} (defining={defining_class:?}), sel={sel_name:?}) call_site=0x{:x}",
                    a.call_site
                );
                if let Some(sc) = &super_class {
                    if let Some(imp) = g.objc.lookup_guest_imp(sc, &sel_name) {
                        let sid = g.objc.intern_selector(&sel_name);
                        let mut args = [0u64; 8];
                        args[0] = receiver;
                        args[1] = sid;
                        args[2..].copy_from_slice(&a.args[2..]);
                        return StubOutcome::CallGuestWithArgs(imp, args);
                    }
                }
                match sel_name.as_str() {
                    // A view class that overrides the focus methods usually
                    // forwards to its superclass, so the host has to answer the
                    // super send too or the app's own text entry never gets a
                    // keyboard.
                    "becomeFirstResponder" => {
                        StubOutcome::Return(g.focus_keyboard_view(receiver) as u64)
                    }
                    "resignFirstResponder" => {
                        if let Some(view) = g.views.get_mut(&receiver) {
                            view.focused = false;
                        }
                        if g.first_responder == Some(receiver) {
                            g.first_responder = None;
                        }
                        StubOutcome::Return(1)
                    }
                    "initWithFrame:" => {
                        g.set_view_frame_from_fp(receiver, a.fp);
                        StubOutcome::Return(receiver)
                    }
                    "viewDidLoad" => {
                        if !g.vc_views.contains_key(&receiver) {
                            let view = g.objc.alloc_object("UIView");
                            if let Some(vs) = g.ensure_view(view) {
                                vs.frame = Rect {
                                    x: 0.0,
                                    y: 0.0,
                                    width: 390.0,
                                    height: 844.0,
                                };
                                vs.background = ColorRgba(0.0, 0.0, 0.0, 1.0);
                            }
                            g.vc_views.insert(receiver, view);
                        }
                        StubOutcome::Return(receiver)
                    }
                    _ => StubOutcome::Return(receiver),
                }
            }),
        );
    }

    // ---- objc_msgSend ----------------------------------------------------
    {
        let st = state.clone();
        registry.register(
            "objc_msgSend",
            stub_handler(move |a, mem, _out| {
                let receiver = a.args[0];
                let sel_arg = a.args[1];
                let mut g = st.lock().unwrap();

                let sel_name = if let Some(n) = g.objc.selector_name(sel_arg) {
                    n.to_string()
                } else {
                    let s = mem.read_cstring(sel_arg, 256).unwrap_or_default();
                    if !s.is_empty() && s.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
                        s
                    } else {
                        format!("<sel 0x{sel_arg:x}>")
                    }
                };

                if std::env::var_os("WINEGLASS_MESSAGES").is_some(){eprintln!("[wineglass:message] {receiver:#x} {sel_name}");}
                if receiver == 0 {
                    return StubOutcome::Return(0);
                }

                // Is the receiver a Class handle (or a loader stub address
                // standing in for a `_OBJC_CLASS_$_*` data symbol)?
                let cls_name_opt = g
                    .objc
                    .class_name_for_handle(receiver)
                    .map(|s| s.to_string())
                    .or_else(|| {
                        resolve_class_name_from_value(&g.objc, mem, &a.addr_names, receiver)
                    });
                if let Some(cls_name) = cls_name_opt {
                    if let Some(&class)=g.guest_classes.get(&cls_name){
                        let meta=mask48(mem.read_u64(class).unwrap_or(0));
                        let (_,ro)=guest_objc_class_name(mem,meta);
                        if ro!=0 {
                            if let Some((_,imp))=parse_guest_method_list(mem,ro).into_iter().find(|(sel,_)|sel==&sel_name){
                                if std::env::var_os("WINEGLASS_MESSAGES").is_some() {
                                    eprintln!("[wineglass:objc] calling +[{cls_name} {sel_name}] at {imp:#x}");
                                }
                                return StubOutcome::CallGuest(imp);
                            }
                        }
                    }
                    let framework = &mut *g;
                    if let Some(result) = bundle_file_manager::class_message(
                        &mut framework.bundle_file_manager, &mut framework.objc, &cls_name, &sel_name
                    ) {
                        return result;
                    }
                    if let Some(result) = audio_session::class_message(&mut g, &cls_name, &sel_name, a, mem) {
                        return result;
                    }
                    if let Some(result) = audio_audio_recording_refusal_path::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = display_link::class_message(&mut g, &cls_name, &sel_name, a, mem) {
                        return result;
                    }
                    if let Some(result) = foundation_http::class_message(&mut g, &cls_name, &sel_name, a) {
                        return result;
                    }
                    if let Some(result) =
                        foundation_nsnull::class_message(&mut g, &cls_name, &sel_name, a)
                    {
                        return result;
                    }
                    if let Some(result) = foundation_nshttpurlresponse_headers::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsindexpath::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsmachport::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsoperationqueue::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsrunloop::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsurlconnection_legacy::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsuserdefaults::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsinputstream::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsoutputstream::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nspredicate::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(value) = foundation_nsthread_detachnewthread::class_message(
                        &cls_name,
                        &sel_name,
                        a.args[2],
                        a.args[3],
                        a.on_main_thread,
                        a.call_site,
                    ) {
                        return StubOutcome::Return(value);
                    }
                    if let Some(result) = foundation_nsthread::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nstimezone::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nskeyedarchiver::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nskeyedunarchiver::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsscanner::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nspipe::class_message(
                        &mut g, &cls_name, &sel_name, a,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsnotificationcenter::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nssortdescriptor::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsjsonserialization::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nspropertylistserialization::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsindexset::class_message(
                        &mut g, &cls_name, &sel_name, a,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nscharacterset::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) =
                        foundation_nsbytecountformatter::class_message(&mut g, &cls_name, &sel_name, a)
                    {
                        return result;
                    }
                    if let Some(result) = foundation_nsregularexpression::class_message(
                        &mut g, &cls_name, &sel_name, &a.args,
                    ) {
                        return result;
                    }
                    {
                        let FrameworkState {
                            objc,
                            strings,
                            decimals,
                            arrays,
                            log,
                            counted_sets,
                            ..
                        } = &mut *g;
                        let mut ctx = CountedSetCtx {
                            objc,
                            strings,
                            decimals,
                            arrays,
                            log,
                        };
                        if let Some(result) = foundation_nscountedset::class_message(
                            &mut ctx,
                            counted_sets,
                            &cls_name,
                            &sel_name,
                            &a.args,
                        ) {
                            return StubOutcome::Return(result);
                        }
                    }
                    if let Some(result) = foundation_nsurlqueryitem::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    {
                        let FrameworkState {
                            objc,
                            strings,
                            arrays,
                            log,
                            block_operations,
                            block_op_missing,
                            ..
                        } = &mut *g;
                        let mut ctx = BlockOpCtx {
                            objc,
                            strings,
                            arrays,
                        };
                        let handled = foundation_nsblockoperation::class_message(
                            block_operations,
                            block_op_missing,
                            &mut ctx,
                            &cls_name,
                            &sel_name,
                            &a.args,
                            a.on_main_thread,
                            a.call_site,
                        );
                        for line in &handled.log {
                            eprintln!("{line}");
                            log.push(line.clone());
                        }
                        match handled.reply {
                            foundation_nsblockoperation::Reply::Value(v) => {
                                return StubOutcome::Return(v)
                            }
                            foundation_nsblockoperation::Reply::Start(plan) => {
                                return foundation_nsblockoperation::run_plan(plan, mem)
                            }
                            foundation_nsblockoperation::Reply::Missing => {
                                return StubOutcome::Return(0)
                            }
                            foundation_nsblockoperation::Reply::NotHandled => {}
                        }
                    }
                    if let Some(result) = foundation_nstimer::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    {
                        let FrameworkState {
                            objc,
                            strings,
                            log,
                            units,
                            ..
                        } = &mut *g;
                        let mut ctx = UnitCtx {
                            objc,
                            strings,
                            log,
                        };
                        if let Some(reply) =
                            foundation_nsunit::class_message(&mut ctx, units, &cls_name, &sel_name)
                        {
                            return match reply {
                                foundation_nsunit::UnitReply::Object(id) => {
                                    StubOutcome::Return(id)
                                }
                                foundation_nsunit::UnitReply::Bool(b) => {
                                    StubOutcome::Return(u64::from(b))
                                }
                                foundation_nsunit::UnitReply::Double(v) => {
                                    StubOutcome::ReturnFloat(v.to_bits())
                                }
                            };
                        }
                    }
                    if let Some(result) = foundation_nsmaptable::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nshashtable::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nspointerarray::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    if let Some(result) = foundation_nsstream_pair::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    {
                        let FrameworkState { objc, log, .. } = &mut *g;
                        let mut ctx = MeasurementCtx { objc, log };
                        if let Some(reply) = foundation_nsmeasurement::class_message(
                            &mut ctx,
                            &cls_name,
                            &sel_name,
                            f64::from_bits(a.fp[0]),
                            f64::from_bits(a.fp[1]),
                            a.call_site,
                        ) {
                            return match reply {
                                foundation_nsmeasurement::Reply::Object(id)
                                | foundation_nsmeasurement::Reply::Unsigned(id) => {
                                    StubOutcome::Return(id)
                                }
                                foundation_nsmeasurement::Reply::Bool(b) => {
                                    StubOutcome::Return(u64::from(b))
                                }
                                foundation_nsmeasurement::Reply::Double(v) => {
                                    StubOutcome::ReturnFloat(v.to_bits())
                                }
                                foundation_nsmeasurement::Reply::Nil => StubOutcome::Return(0),
                            };
                        }
                    }
                    {
                        let FrameworkState {
                            objc,
                            strings,
                            decimals,
                            arrays,
                            log,
                            ordered_sets,
                            ..
                        } = &mut *g;
                        let mut ctx = OrderedSetCtx {
                            objc,
                            strings,
                            decimals,
                            arrays,
                            log,
                        };
                        if let Some(result) = foundation_nsmutableorderedset::class_message(
                            &mut ctx,
                            ordered_sets,
                            &cls_name,
                            &sel_name,
                            &a.args,
                        ) {
                            return StubOutcome::Return(result);
                        }
                    }
                    if let Some(result) =
                        uikit_uiappearance_proxy::class_message(&mut g, &cls_name, &sel_name, a, mem)
                    {
                        return result;
                    }
                    if let Some(result) =
                        uikit_uiscreen_scale::class_message(&mut g, &cls_name, &sel_name, a, mem)
                    {
                        return result;
                    }
                    if let Some(result) = uikit_uipasteboard_strings::class_message(
                        &mut g, &cls_name, &sel_name, a, mem,
                    ) {
                        return result;
                    }
                    match sel_name.as_str() {
                        "alloc" | "new" => {
                            let Some(obj) = allocate_objc_instance(&mut g, mem, &a.addr_names, &cls_name) else {
                                return StubOutcome::Return(0);
                            };
                            if sel_name == "new" {
                                if let Some(imp) = g.objc.lookup_guest_imp(&cls_name, "init") {
                                    let sid = g.objc.intern_selector("init");
                                    return StubOutcome::CallGuestWithArgs(imp, [obj, sid, 0, 0, 0, 0, 0, 0]);
                                }
                            }
                            return StubOutcome::Return(obj);
                        }

                        "stringWithFormat:" if cls_name == "NSString" => {
                            return foundation_format::string_with_format(&mut g, a, mem);
                        }
                        "stringWithString:" if cls_name == "NSString" => {
                            return StubOutcome::Return(foundation_data::copy_string(&mut g, a, mem));
                        }
                        "stringWithUTF8String:" => {
                            let text = mem.read_cstring(a.args[2], 4096).unwrap_or_default();
                            let obj = g.objc.alloc_object("NSString");
                            g.strings.insert(obj, text);
                            return StubOutcome::Return(obj);
                        }
                        "blackColor" => {
                            return StubOutcome::Return(
                                g.alloc_color(ColorRgba(0.0, 0.0, 0.0, 1.0)),
                            );
                        }
                        "whiteColor" => {
                            return StubOutcome::Return(
                                g.alloc_color(ColorRgba(1.0, 1.0, 1.0, 1.0)),
                            );
                        }
                        "orangeColor" => {
                            return StubOutcome::Return(g.alloc_color(ColorRgba(
                                1.0,
                                159.0 / 255.0,
                                10.0 / 255.0,
                                1.0,
                            )));
                        }
                        "darkGrayColor" => {
                            return StubOutcome::Return(g.alloc_color(ColorRgba(
                                51.0 / 255.0,
                                51.0 / 255.0,
                                51.0 / 255.0,
                                1.0,
                            )));
                        }
                        "lightGrayColor" => {
                            return StubOutcome::Return(g.alloc_color(ColorRgba(
                                165.0 / 255.0,
                                165.0 / 255.0,
                                165.0 / 255.0,
                                1.0,
                            )));
                        }
                        "systemBlueColor" => {
                            return StubOutcome::Return(g.alloc_color(ColorRgba(
                                10.0 / 255.0,
                                132.0 / 255.0,
                                1.0,
                                1.0,
                            )));
                        }
                        "clearColor" => {
                            return StubOutcome::Return(
                                g.alloc_color(ColorRgba(0.0, 0.0, 0.0, 0.0)),
                            );
                        }
                        "colorWithRed:green:blue:alpha:" => {
                            let r = f64::from_bits(a.fp[0]) as f32;
                            let gr = f64::from_bits(a.fp[1]) as f32;
                            let b = f64::from_bits(a.fp[2]) as f32;
                            let al = f64::from_bits(a.fp[3]) as f32;
                            return StubOutcome::Return(g.alloc_color(ColorRgba(r, gr, b, al)));
                        }
                        "colorWithWhite:alpha:" => {
                            let w = f64::from_bits(a.fp[0]) as f32;
                            let al = f64::from_bits(a.fp[1]) as f32;
                            return StubOutcome::Return(g.alloc_color(ColorRgba(w, w, w, al)));
                        }
                        "systemFontOfSize:" | "systemFontOfSize:weight:" => {
                            let sz = f64::from_bits(a.fp[0]) as f32;
                            let obj = g.objc.alloc_object("UIFont");
                            g.fonts.insert(obj, sz.max(6.0));
                            return StubOutcome::Return(obj);
                        }
                        "systemImageNamed:" => {
                            let name = g.resolve_string_arg(a.args[2], mem);
                            let obj = g.objc.alloc_object("UIImage");
                            g.images.insert(obj, name);
                            return StubOutcome::Return(obj);
                        }
                        "configurationWithPointSize:weight:" => {
                            let obj = g.objc.alloc_object("UIImageSymbolConfiguration");
                            return StubOutcome::Return(obj);
                        }
                        "actionWithTitle:image:identifier:handler:" => {
                            let obj = g.objc.alloc_object("UIAction");
                            g.ui_actions.insert(obj, a.args[5]);
                            if let Ok(invoke) = mem.read_u64(a.args[5] + 24) {
                                g.ui_action_invokes.insert(obj, invoke);
                            }
                            return StubOutcome::Return(obj);
                        }
                        "setCurrentContext:" if cls_name=="EAGLContext" => {
                            let context=a.args[2];
                            if context!=0 && !g.eagl_contexts.contains_key(&context){return StubOutcome::Return(0)}
                            g.current_context=context;
                            return StubOutcome::Return(1);
                        }
                        "currentContext" if cls_name=="EAGLContext" => return StubOutcome::Return(g.current_context),
                        "class"=>return StubOutcome::Return(receiver),
                        "mainBundle" => return StubOutcome::Return(g.objc.alloc_object("NSBundle")),
                        "dictionaryWithContentsOfFile:"=>{
                            let path=g.resolve_string_arg(a.args[2],mem);
                            let name=path.strip_prefix("/app/").unwrap_or(&path);
                            let kind = resource_phase_profile::Kind::Plist;
                            let started = g.resource_phase_profile.start(kind);
                            let data = g.container.as_ref().and_then(|c| c.files.get(name));
                            let input_bytes = data.map_or(0, |d| d.len() as u64);
                            let value = data.and_then(|d| plist::Value::from_reader(std::io::Cursor::new(d.as_slice())).ok());
                            eprintln!("[bundle] plist {name:?} loaded={}", value.is_some());
                            let result = value.map_or(0, |v| g.plist_object(&v));
                            g.resource_phase_profile.record(kind, started, input_bytes, 0, result != 0);
                            return StubOutcome::Return(result);
                        }
                        "dataWithBytes:length:"=>{
                            if a.args[3]>64*1024*1024{return StubOutcome::Return(0)}
                            let Ok(data)=mem.read_bytes(a.args[2],a.args[3]as usize)else{return StubOutcome::Return(0)};
                            let obj=g.objc.alloc_object("NSData");
                            g.data_blobs.insert(obj,data);
                            return StubOutcome::Return(obj);
                        }
                        "imageWithData:"=>{
                            let Some(bytes) = g.data_blobs.get(&a.args[2]) else {
                                return StubOutcome::Return(0);
                            };
                            let kind = resource_phase_profile::Kind::ImageDecode;
                            let started = g.resource_phase_profile.start(kind);
                            let input_bytes = bytes.len() as u64;
                            let decoded = bitmap::decode(bytes);
                            let rgba_bytes = decoded.as_ref().map_or(0, |img| img.as_raw().len() as u64);
                            g.resource_phase_profile.record(kind, started, input_bytes, rgba_bytes, decoded.is_some());
                            let Some(img) = decoded else { return StubOutcome::Return(0); };
                            eprintln!("[wineglass:image] decoded {}x{}",img.width(),img.height());
                            let obj=g.objc.alloc_object("UIImage");
                            g.decoded.insert(obj,Arc::new(img));
                            return StubOutcome::Return(obj);
                        }
                        "dataWithContentsOfFile:" => {
                            let path=g.resolve_string_arg(a.args[2],mem);
                            let data = g.container.as_ref()
                                .and_then(|c| nsdata_storage::read(c, &path));
                            let Some(data)=data else{return StubOutcome::Return(0)};
                            let obj=g.objc.alloc_object("NSData");
                            g.data_blobs.insert(obj,data);
                            return StubOutcome::Return(obj);
                        }
                        "mainScreen" => {
                            let scr = g.objc.alloc_object("UIScreen");
                            return StubOutcome::Return(scr);
                        }
                        "activateConstraints:" => {
                            if let Some(elems) = g.arrays.get(&a.args[2]).cloned() {
                                for e in elems {
                                    if let Some(c) = g.constraints.get_mut(&e) {
                                        c.active = true;
                                    }
                                }
                            }
                            g.solve_layout();
                            return StubOutcome::Return(0);
                        }
                        "decimalNumberWithString:" => {
                            let s = g.resolve_string_arg(a.args[2], mem);
                            let obj = g.objc.alloc_object("NSDecimalNumber");
                            g.decimals.insert(obj, s);
                            return StubOutcome::Return(obj);
                        }
                        "date" => {
                            let obj = g.objc.alloc_object("NSDate");
                            g.dates.insert(obj, wineglass_host::unix_time_f64());
                            return StubOutcome::Return(obj);
                        }
                        "dateWithTimeIntervalSince1970:" => {
                            let obj = g.objc.alloc_object("NSDate");
                            g.dates.insert(obj, f64::from_bits(a.fp[0]));
                            return StubOutcome::Return(obj);
                        }
                        "localTimeZone" | "systemTimeZone" => {
                            let obj = g.objc.alloc_object("NSTimeZone");
                            return StubOutcome::Return(obj);
                        }
                        "currentDevice" => {
                            let obj = g.objc.alloc_object("UIDevice");
                            return StubOutcome::Return(obj);
                        }
                        "URLWithString:" => {
                            let raw = g.resolve_string_arg(a.args[2], mem);
                            let obj = g.objc.alloc_object("NSURL");
                            g.urls.insert(obj, raw);
                            return StubOutcome::Return(obj);
                        }
                        "requestWithURL:cachePolicy:timeoutInterval:" => {
                            return foundation_http::create_with_options(&mut g, &cls_name, a);
                        }
                        "sendSynchronousRequest:returningResponse:error:" if cls_name == "NSURLConnection" => {
                            return foundation_http::send_synchronous(&st, g, a, mem);
                        }
                        "requestWithURL:" => {
                            g.foundation_http.note("request.basic", 0);
                            let url_str = g.urls.get(&a.args[2]).cloned().unwrap_or_default();
                            let obj = g.objc.alloc_object("NSURLRequest");
                            g.requests
                                .insert(obj, wineglass_host::HttpRequest::get(url_str));
                            return StubOutcome::Return(obj);
                        }
                        "sharedSession" => {
                            let obj = g.objc.alloc_object("NSURLSession");
                            return StubOutcome::Return(obj);
                        }
                        "buttonWithType:" => {
                            let obj = g.objc.alloc_object("UIButton");
                            let _ = g.ensure_view(obj);
                            return StubOutcome::Return(obj);
                        }
                        "sharedApplication" if cls_name == "UIApplication" => {
                            return StubOutcome::Return(g.shared_uikit_application());
                        }
                        _ => {
                            g.objc.dispatch(receiver, &sel_name, &a.args[2..]);
                            return StubOutcome::Return(0);
                        }
                    }
                }

                // Instance method dispatch: check guest-registered IMP first!
                if let Some(cls_name) = g.objc.object_class(receiver).map(|s| s.to_string()) {
                    if let Some(imp) = g.objc.lookup_guest_imp(&cls_name, &sel_name) {
                        return StubOutcome::CallGuest(imp);
                    }
                }

                if let Some(result) = foundation_http::instance_message(&mut g, receiver, &sel_name, a, mem) {
                    return result;
                }
                if let Some(result) =
                    foundation_nsnull::instance_message(&mut g, receiver, &sel_name, a)
                {
                    return result;
                }
                if let Some(result) = foundation_nsformatter_base::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nshttpurlresponse_headers::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsindexpath::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsmachport::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsoperationqueue::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsport::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsrunloop::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsurlconnection_legacy::instance_message(
                    &mut g, receiver, &sel_name, a,
                ) {
                    return result;
                }
                if let Some(class) = g.objc.object_class(receiver) {
                    let class = class.to_string();
                    if let Some(value) = foundation_nscondition::instance_message(
                        &class,
                        receiver,
                        &sel_name,
                        a.args[2],
                        a.on_main_thread,
                        a.call_site,
                    ) {
                        return StubOutcome::Return(value);
                    }
                }
                if let Some(result) = foundation_nsurlrequest_mutable_copy::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsuserdefaults::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) =
                    foundation_nscache::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
                if let Some(result) = uikit_uiscrollview_contentoffset::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) =
                    uikit_uiscrollview_zoom::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
                if let Some(result) = foundation_nsinputstream::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsoutputstream::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nspredicate::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsthread::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nstimezone::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nskeyedarchiver::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nskeyedunarchiver::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsscanner::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nspipe::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsnotificationcenter::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsshadow::instance_message(
                    &mut g, receiver, &sel_name, a,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nssortdescriptor::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(class) = g.objc.object_class(receiver) {
                    let class = class.to_string();
                    if let Some(value) = foundation_nstask_refusal_path::instance_message(
                        &class,
                        receiver,
                        &sel_name,
                        a.args[2],
                        a.on_main_thread,
                        a.call_site,
                    ) {
                        return StubOutcome::Return(value);
                    }
                }
                if let Some(result) = foundation_nsindexset::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nscharacterset::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsbytecountformatter::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsdateformatter::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsnumberformatter::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsregularexpression::instance_message(
                    &mut g, receiver, &sel_name, &a.args,
                ) {
                    return result;
                }
                {
                    let FrameworkState {
                        objc,
                        strings,
                        decimals,
                        arrays,
                        log,
                        counted_sets,
                        ..
                    } = &mut *g;
                    let mut ctx = CountedSetCtx {
                        objc,
                        strings,
                        decimals,
                        arrays,
                        log,
                    };
                    if let Some(result) = foundation_nscountedset::instance_message(
                        &mut ctx,
                        counted_sets,
                        receiver,
                        &sel_name,
                        &a.args,
                    ) {
                        return StubOutcome::Return(result);
                    }
                }
                if let Some(result) = foundation_nsurlqueryitem::instance_message(
                    &mut g, receiver, &sel_name, a,
                ) {
                    return result;
                }
                {
                    let FrameworkState {
                        objc,
                        strings,
                        arrays,
                        log,
                        block_operations,
                        block_op_missing,
                        ..
                    } = &mut *g;
                    let mut ctx = BlockOpCtx {
                        objc,
                        strings,
                        arrays,
                    };
                    let handled = foundation_nsblockoperation::instance_message(
                        block_operations,
                        block_op_missing,
                        &mut ctx,
                        receiver,
                        &sel_name,
                        &a.args,
                        a.on_main_thread,
                        a.call_site,
                    );
                    for line in &handled.log {
                        eprintln!("{line}");
                        log.push(line.clone());
                    }
                    match handled.reply {
                        foundation_nsblockoperation::Reply::Value(v) => {
                            return StubOutcome::Return(v)
                        }
                        foundation_nsblockoperation::Reply::Start(plan) => {
                            return foundation_nsblockoperation::run_plan(plan, mem)
                        }
                        foundation_nsblockoperation::Reply::Missing => {
                            return StubOutcome::Return(0)
                        }
                        foundation_nsblockoperation::Reply::NotHandled => {}
                    }
                }
                if let Some(result) = foundation_nstimer::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                {
                    let FrameworkState {
                        objc,
                        strings,
                        log,
                        units,
                        ..
                    } = &mut *g;
                    let mut ctx = UnitCtx {
                        objc,
                        strings,
                        log,
                    };
                    if let Some(reply) = foundation_nsunit::instance_message(
                        &mut ctx,
                        units,
                        receiver,
                        &sel_name,
                        &a.args,
                        &a.fp,
                    ) {
                        return match reply {
                            foundation_nsunit::UnitReply::Object(id) => StubOutcome::Return(id),
                            foundation_nsunit::UnitReply::Bool(b) => {
                                StubOutcome::Return(u64::from(b))
                            }
                            foundation_nsunit::UnitReply::Double(v) => {
                                StubOutcome::ReturnFloat(v.to_bits())
                            }
                        };
                    }
                }
                if let Some(result) = foundation_nsmaptable::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nshashtable::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nspointerarray::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = foundation_nsstream_pair::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                {
                    let FrameworkState {
                        objc,
                        strings,
                        decimals,
                        arrays,
                        log,
                        ordered_sets,
                        ..
                    } = &mut *g;
                    let mut ctx = OrderedSetCtx {
                        objc,
                        strings,
                        decimals,
                        arrays,
                        log,
                    };
                    if let Some(result) = foundation_nsmutableorderedset::instance_message(
                        &mut ctx,
                        ordered_sets,
                        receiver,
                        &sel_name,
                        &a.args,
                    ) {
                        return StubOutcome::Return(result);
                    }
                }
                {
                    let FrameworkState { objc, log, .. } = &mut *g;
                    let mut ctx = MeasurementCtx { objc, log };
                    if let Some(reply) = foundation_nsmeasurement::instance_message(
                        &mut ctx,
                        receiver,
                        &sel_name,
                        f64::from_bits(a.fp[0]),
                        f64::from_bits(a.fp[1]),
                        a.args[2],
                        a.call_site,
                    ) {
                        return match reply {
                            foundation_nsmeasurement::Reply::Object(id)
                            | foundation_nsmeasurement::Reply::Unsigned(id) => {
                                StubOutcome::Return(id)
                            }
                            foundation_nsmeasurement::Reply::Bool(b) => {
                                StubOutcome::Return(u64::from(b))
                            }
                            foundation_nsmeasurement::Reply::Double(v) => {
                                StubOutcome::ReturnFloat(v.to_bits())
                            }
                            foundation_nsmeasurement::Reply::Nil => StubOutcome::Return(0),
                        };
                    }
                }
                if let Some(result) = foundation_nsxmlparser::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = audio_audio_recording_refusal_path::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) = audio_session::instance_message(&mut g, receiver, &sel_name, a, mem) {
                    return result;
                }
                if let Some(result) = display_link::instance_message(&mut g, receiver, &sel_name, a) {
                    return result;
                }
                if let Some(class) = g.objc.object_class(receiver) {
                    if let Some(value) = foundation_nsrecursivelock::instance_message(
                        class,
                        receiver,
                        &sel_name,
                        a.args[2],
                        a.on_main_thread,
                        a.call_site,
                    ) {
                        return StubOutcome::Return(value);
                    }
                }
                if let Some(result) = touch::instance_message(&mut g, receiver, &sel_name, a, mem) {
                    return result;
                }
                if let Some(result) =
                    foundation_nslock::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
                // Built-in UIKit / Foundation instance methods.
                if let Some(state) = g.uikit_application_state(receiver) {
                    if sel_name == "applicationState" {
                        return StubOutcome::Return(state as u64);
                    }
                    if sel_name == "delegate" {
                        return StubOutcome::Return(g.uikit_application_delegate(receiver).unwrap_or(0));
                    }
                }
                if let Some(result) = bundle_file_manager::instance_message(&g, receiver, &sel_name, a, mem) {
                    return result;
                }
                if let Some(result) =
                    uikit_calayer_geometry::instance_message(&mut g, receiver, &sel_name, a)
                {
                    return result;
                }
                if let Some(result) =
                    uikit_uiappearance_proxy::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
                if let Some(result) =
                    uikit_uiimage_stretchable::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
                if let Some(result) = uikit_uiuserinterfacestyle::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) =
                    uikit_uiscreen_scale::instance_message(&mut g, receiver, &sel_name, a, mem)
                {
                    return result;
                }
                if let Some(result) =
                    uikit_uiscreen_brightness::instance_message(&mut g, receiver, &sel_name, a)
                {
                    return result;
                }
                if let Some(result) = uikit_uipasteboard_strings::instance_message(
                    &mut g, receiver, &sel_name, a, mem,
                ) {
                    return result;
                }
                if let Some(result) =
                    uikit_uipagecontrol::instance_message(&mut g, receiver, &sel_name, a)
                {
                    return result;
                }
                if let Some(result) =
                    uikit_uisegmentedcontrol::instance_message(&mut g, receiver, &sel_name, a)
                {
                    return result;
                }
                if let Some(result) = uikit_uigesturerecognizer_long_press::instance_message(
                    &mut g, receiver, &sel_name, a,
                ) {
                    return result;
                }
                match sel_name.as_str() {
                    "initWithAPI:" if g.objc.object_class(receiver)==Some("EAGLContext") => {
                        if a.args[2]!=2 { return StubOutcome::Return(0); }
                        g.eagl_contexts.insert(receiver,a.args[2]);
                        StubOutcome::Return(receiver)
                    }
                    "API" if g.eagl_contexts.contains_key(&receiver)=> StubOutcome::Return(g.eagl_contexts[&receiver]),
                    "countByEnumeratingWithState:objects:count:"=>{
                        let [_,_,state,buf,limit,..]=a.args;
                        let start=mem.read_u64(state).unwrap_or(0)as usize;
                        let Some(items)=g.arrays.get(&receiver)else{return StubOutcome::Return(0)};
                        let mut n=0;
                        for item in items.iter().skip(start).take(limit as usize){
                            if mem.write_u64(buf.wrapping_add(n*8),*item).is_err(){break}
                            n+=1;
                        }
                        let _=mem.write_u64(state,start as u64+n);
                        let _=mem.write_u64(state.wrapping_add(8),buf);
                        let _=mem.write_u64(state.wrapping_add(16),state.wrapping_add(24));
                        if touch::trace_is_active(&g) { eprintln!("[wineglass:touch-probe] enumerate receiver={receiver:#x} start={start} returned={n}"); }
                        StubOutcome::Return(n)
                    }
                    "isKindOfClass:"|"isMemberOfClass:"=>{
                        let target=resolve_class_name_from_value(&g.objc,mem,&a.addr_names,a.args[2]);
                        let class=g.objc.object_class(receiver);
                        StubOutcome::Return(class.zip(target.as_deref()).is_some_and(|(c,t)|if sel_name=="isMemberOfClass:"{c==t}else{g.objc.is_subclass_of(c,t)}) as u64)
                    }
                    "objectForKey:"|"objectForKeyedSubscript:" if g.dictionaries.contains_key(&receiver)=>{
                        let key=g.resolve_string_arg(a.args[2],mem);
                        StubOutcome::Return(g.dictionaries[&receiver].iter().find(|(k,_)|g.strings.get(k)==Some(&key)).map_or(0,|(_,v)|*v))
                    }
                    "count" if g.dictionaries.contains_key(&receiver)=>StubOutcome::Return(g.dictionaries[&receiver].len()as u64),
                    "allKeys" if g.dictionaries.contains_key(&receiver)=>{
                        let keys=g.dictionaries[&receiver].iter().map(|p|p.0).collect();
                        let array=g.objc.alloc_object("NSArray");
                        g.arrays.insert(array,keys);
                        StubOutcome::Return(array)
                    }
                    "renderbufferStorage:fromDrawable:" if receiver==g.current_context=>{
                        let target=a.args[2] as u32;
                        let layer=a.args[3];
                        let root=g.root_view_controller.and_then(|id|g.vc_views.get(&id).copied());
                        let metrics=g.window_drawable_metrics();
                        let accepted=if let (Some(view),Some((logical,scale)))=(root,metrics) {
                            if !g.eagl_layers.contains(&layer) || g.layers.get(&layer)!=Some(&view) {
                                false
                            } else {
                                g.gl.entry(receiver).or_default().store_window_renderbuffer(target,layer,view,logical,scale)
                            }
                        } else { false };
                        StubOutcome::Return(u64::from(accepted))
                    }
                    "presentRenderbuffer:" if receiver==g.current_context=>{
                        let screen=g.screen();
                        let metrics=g.window_drawable_metrics();
                        let context=g.gl.entry(receiver).or_default();
                        context.set_window_drawable_metrics(metrics);
                        context.observe_window_renderbuffer_present(a.args[2] as u32);
                        context.present(screen);
                        StubOutcome::Return(1)
                    }
                    "CGImage" if g.decoded.contains_key(&receiver)=>StubOutcome::Return(receiver),
                    "objectAtIndex:"|"objectAtIndexedSubscript:"|"firstObject"|"lastObject" if g.arrays.contains_key(&receiver)=>{
                        let items=&g.arrays[&receiver];
                        StubOutcome::Return(match sel_name.as_str(){
                            "firstObject"=>items.first(),"lastObject"=>items.last(),_=>items.get(a.args[2] as usize)
                        }.copied().unwrap_or(0))
                    }
                    "count" if g.arrays.contains_key(&receiver)=>StubOutcome::Return(g.arrays[&receiver].len() as u64),
                    "UTF8String"|"fileSystemRepresentation" if g.strings.contains_key(&receiver)=>{
                        let g = &mut *g;
                        let text = &g.strings[&receiver];
                        StubOutcome::Return(g.c_strings.get(text, mem).unwrap_or(0))
                    }
                    // Typed text reaches a cocos2d-x game through this call:
                    // `insertText:` converts its `NSString` to a C string with
                    // encoding 4 (UTF-8) and hands those bytes to the input
                    // method dispatcher. Without the conversion the dispatcher
                    // receives no bytes, so the keystroke is dropped without an
                    // error. ASCII (1) and UTF-8 (4) both keep our stored bytes,
                    // which are already UTF-8; anything else is nil, as
                    // Foundation answers for an encoding it cannot represent.
                    "cStringUsingEncoding:" if g.strings.contains_key(&receiver)=>{
                        let g = &mut *g;
                        let encoding = a.args[2];
                        if encoding == 4 || encoding == 1 {
                            let text = &g.strings[&receiver];
                            StubOutcome::Return(g.c_strings.get(text, mem).unwrap_or(0))
                        } else {
                            StubOutcome::Return(0)
                        }
                    }
                    "isAbsolutePath" => {
                        // Foundation recognizes POSIX and tilde absolute paths
                        // lexically. No host lookup or tilde expansion occurs.
                        let absolute = bundle_file_manager::path_string(&g, a, mem, receiver)
                            .is_some_and(|path| path.starts_with(['/', '~']));
                        StubOutcome::Return(u64::from(absolute))
                    }
                    "stringByAppendingPathComponent:" if g.strings.contains_key(&receiver)=>{
                        let component=g.resolve_string_arg(a.args[2],mem);
                        let path=format!("{}/{}",g.strings[&receiver].trim_end_matches('/'),component.trim_start_matches('/'));
                        StubOutcome::Return(g.ns_string(path))
                    }
                    "bundleIdentifier" => {
                        let id=g.container.as_ref().map(|c|c.id.clone());
                        StubOutcome::Return(id.map_or(0,|id|g.ns_string(id)))
                    }
                    "bundlePath" => StubOutcome::Return(g.ns_string("/app".into())),
                    "pathForResource:ofType:inDirectory:"
                        if g.objc.object_class(receiver)
                            .is_some_and(|class| g.objc.is_subclass_of(class, "NSBundle")) =>
                    {
                        let found = (|| {
                            let name = bundle_file_manager::path_string(&g, a, mem, a.args[2])?;
                            let optional_path = |id| {
                                if id == 0 {
                                    Some(None)
                                } else {
                                    bundle_file_manager::path_string(&g, a, mem, id).map(Some)
                                }
                            };
                            let kind = optional_path(a.args[3])?;
                            let directory = optional_path(a.args[4])?;
                            bundle_file_manager::resource_path(
                                g.container.as_ref()?, &name, kind.as_deref(), directory.as_deref()
                            )
                        })();
                        StubOutcome::Return(found.map_or(0, |path| g.ns_string(path)))
                    }
                    "pathForResource:ofType:" => {
                        let mut name=g.resolve_string_arg(a.args[2],mem);
                        if a.args[3]!=0{
                            let ext=g.resolve_string_arg(a.args[3],mem);
                            if !ext.is_empty(){name.push('.');name.push_str(&ext);}
                        }
                        StubOutcome::Return(if g.container.as_ref().is_some_and(|c|c.files.contains_key(&name)){
                            g.ns_string(format!("/app/{name}"))
                        }else{0})
                    }
                    "dataUsingEncoding:" => {
                        StubOutcome::Return(foundation_data::encode_string(&mut g, a, mem))
                    }
                    "bytes" if g.objc.object_class(receiver)
                        .is_some_and(|class| g.objc.is_subclass_of(class, "NSData")) =>
                    {
                        let state = &mut *g;
                        let address = state.data_blobs.get(&receiver).map_or(0, |bytes| {
                            state.data_byte_views.address(receiver, bytes, mem)
                        });
                        StubOutcome::Return(address)
                    }
                    "writeToFile:atomically:" if g.data_blobs.contains_key(&receiver) => {
                        let path = g.resolve_string_arg(a.args[2], mem);
                        let ok = g.container.as_ref().is_some_and(|c| nsdata_storage::write(
                            c, &path, &g.data_blobs[&receiver], a.args[3] as u8 != 0,
                        ));
                        StubOutcome::Return(u64::from(ok))
                    }
                    "initWithNibName:bundle:" => StubOutcome::Return(receiver),
                    "initWithWhite:alpha:" => {
                        let w = f64::from_bits(a.fp[0]) as f32;
                        let al = f64::from_bits(a.fp[1]) as f32;
                        g.colors.insert(receiver, ColorRgba(w, w, w, al));
                        StubOutcome::Return(receiver)
                    }
                    "initWithRed:green:blue:alpha:" => {
                        let r = f64::from_bits(a.fp[0]) as f32;
                        let gr = f64::from_bits(a.fp[1]) as f32;
                        let b = f64::from_bits(a.fp[2]) as f32;
                        let al = f64::from_bits(a.fp[3]) as f32;
                        g.colors.insert(receiver, ColorRgba(r, gr, b, al));
                        StubOutcome::Return(receiver)
                    }
                    "retain" | "autorelease" => StubOutcome::Return(receiver),
                    "init" => {
                        if let Some(cls_name) = g.objc.object_class(receiver).map(|s| s.to_string()) {
                            if let Some(imp) = g.objc.lookup_guest_imp(&cls_name, "initWithNibName:bundle:") {
                                let sid = g.objc.intern_selector("initWithNibName:bundle:");
                                return StubOutcome::CallGuestWithArgs(imp, [receiver, sid, 0, 0, 0, 0, 0, 0]);
                            }
                        }
                        StubOutcome::Return(receiver)
                    },
                    "release" => StubOutcome::Return(0),
                    "initWithFrame:" => {
                        g.set_view_frame_from_fp(receiver, a.fp);
                        StubOutcome::Return(receiver)
                    }
                    "scale" if g.objc.object_class(receiver) == Some("UIScreen") => {
                        StubOutcome::ReturnFloat(g.display_scale().to_bits())
                    }
                    "contentScaleFactor" if g.ensure_view(receiver).is_some() => {
                        let scale = g.view_scales.get(&receiver).copied().unwrap_or_else(|| g.display_scale());
                        if touch::trace_is_active(&g) { eprintln!("[wineglass:touch-probe] view={receiver:#x} contentScaleFactor={scale}"); }
                        StubOutcome::ReturnFloat(scale.to_bits())
                    }
                    "setContentScaleFactor:" if g.ensure_view(receiver).is_some() => {
                        let scale = f64::from_bits(a.fp[0]);
                        if scale.is_finite() && scale >= 0.0 {
                            let effective = if scale == 0.0 { g.display_scale() } else { scale };
                            g.view_scales.insert(receiver, effective);
                        }
                        StubOutcome::Return(0)
                    }

                    "bounds" => {
                        let cls = g.objc.object_class(receiver).unwrap_or("").to_string();
                        let (w, h) = if cls == "UIScreen" {
                            g.screen()
                        } else if let Some(v) = g.views.get(&receiver) {
                            (v.frame.width, v.frame.height)
                        } else {
                            g.screen()
                        };
                        StubOutcome::ReturnRect([
                            0.0_f64.to_bits(),
                            0.0_f64.to_bits(),
                            (w as f64).to_bits(),
                            (h as f64).to_bits(),
                        ])
                    }
                    "frame" => {
                        let f = g
                            .views
                            .get(&receiver)
                            .map(|v| v.frame)
                            .unwrap_or(Rect {
                                x: 0.0,
                                y: 0.0,
                                width: 390.0,
                                height: 844.0,
                            });
                        StubOutcome::ReturnRect([
                            (f.x as f64).to_bits(),
                            (f.y as f64).to_bits(),
                            (f.width as f64).to_bits(),
                            (f.height as f64).to_bits(),
                        ])
                    }
                    "setFrame:" => {
                        let rect = Rect {
                            x: f64::from_bits(a.fp[0]) as f32,
                            y: f64::from_bits(a.fp[1]) as f32,
                            width: f64::from_bits(a.fp[2]) as f32,
                            height: f64::from_bits(a.fp[3]) as f32,
                        };
                        if let Some(v) = g.ensure_view(receiver) {
                            v.frame = rect;
                        }
                        StubOutcome::Return(0)
                    }
                    "setBackgroundColor:" => {
                        if let Some(&c) = g.colors.get(&a.args[2]) {
                            if let Some(v) = g.ensure_view(receiver) {
                                v.background = c;
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "addSubview:" => {
                        let child = a.args[2];
                        let _ = g.ensure_view(child);
                        if let Some(v) = g.ensure_view(receiver) {
                            if !v.subviews.contains(&child) {
                                v.subviews.push(child);
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "becomeFirstResponder" => {
                        // Any view can become the first responder; only an
                        // editable one means the platform keyboard is wanted.
                        // A game's own view counts as editable when it takes
                        // `insertText:`, which is how UIKeyInput text arrives.
                        StubOutcome::Return(g.focus_keyboard_view(receiver) as u64)
                    }
                    "resignFirstResponder" => {
                        if let Some(view) = g.views.get_mut(&receiver) {
                            view.focused = false;
                        }
                        if g.first_responder == Some(receiver) {
                            g.first_responder = None;
                        }
                        StubOutcome::Return(1)
                    }
                    "isFirstResponder" => StubOutcome::Return(
                        (g.first_responder == Some(receiver)
                            || g.views.get(&receiver).is_some_and(|v| v.focused))
                            as u64,
                    ),
                    "setPlaceholder:" => {
                        let text = g.resolve_string_arg(a.args[2], mem);
                        if let Some(view) = g.ensure_view(receiver) {
                            view.placeholder = text;
                        }
                        StubOutcome::Return(0)
                    }
                    "insertText:" => {
                        let text = g.resolve_string_arg(a.args[2], mem);
                        if let Some(view) = g.views.get_mut(&receiver) {
                            view.text.push_str(&text);
                        }
                        StubOutcome::Return(0)
                    }
                    "deleteBackward" => {
                        if let Some(view) = g.views.get_mut(&receiver) {
                            view.text.pop();
                        }
                        StubOutcome::Return(0)
                    }
                    "text" => {
                        let text = g
                            .views
                            .get(&receiver)
                            .map(|v| v.text.clone())
                            .unwrap_or_default();
                        let id = g.ns_string(text);
                        StubOutcome::Return(id)
                    }
                    "setText:" => {
                        let text = g.resolve_string_arg(a.args[2], mem);
                        if let Some(v) = g.ensure_view(receiver) {
                            v.text = text;
                        }
                        StubOutcome::Return(0)
                    }
                    "setTextColor:" => {
                        if let Some(&c) = g.colors.get(&a.args[2]) {
                            if let Some(v) = g.ensure_view(receiver) {
                                v.text_color = c;
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "setFont:" => {
                        let target_id = g.title_labels.get(&receiver).copied().unwrap_or(receiver);
                        if let Some(&sz) = g.fonts.get(&a.args[2]) {
                            if let Some(v) = g.ensure_view(target_id) {
                                v.font_size = sz;
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "setAdjustsFontSizeToFitWidth:" => {
                        if let Some(v) = g.ensure_view(receiver) {
                            v.adjusts_font_size = a.args[2] != 0;
                        }
                        StubOutcome::Return(0)
                    }
                    "setMinimumScaleFactor:" => {
                        let f = f64::from_bits(a.fp[0]) as f32;
                        if let Some(v) = g.ensure_view(receiver) {
                            v.minimum_scale_factor = f;
                        }
                        StubOutcome::Return(0)
                    }
                    "setTintColor:" => {
                        if let Some(&c) = g.colors.get(&a.args[2]) {
                            if let Some(v) = g.ensure_view(receiver) {
                                v.tint_color = c;
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "setClipsToBounds:" => {
                        if let Some(v) = g.ensure_view(receiver) {
                            v.clips_to_bounds = a.args[2] != 0;
                        }
                        StubOutcome::Return(0)
                    }
                    "setTranslatesAutoresizingMaskIntoConstraints:" => {
                        if let Some(v) = g.ensure_view(receiver) {
                            v.translates_autoresizing = a.args[2] != 0;
                        }
                        StubOutcome::Return(0)
                    }
                    "safeAreaLayoutGuide" => {
                        let lg = g.objc.alloc_object("UILayoutGuide");
                        g.layout_guides.insert(lg, receiver);
                        StubOutcome::Return(lg)
                    }
                    "leadingAnchor" | "trailingAnchor" | "topAnchor" | "bottomAnchor"
                    | "widthAnchor" | "heightAnchor" => {
                        let attr = match sel_name.as_str() {
                            "leadingAnchor" => LayoutAnchorAttr::Leading,
                            "trailingAnchor" => LayoutAnchorAttr::Trailing,
                            "topAnchor" => LayoutAnchorAttr::Top,
                            "bottomAnchor" => LayoutAnchorAttr::Bottom,
                            "widthAnchor" => LayoutAnchorAttr::Width,
                            _ => LayoutAnchorAttr::Height,
                        };
                        let (owner_id, is_safe_area) = match g.layout_guides.get(&receiver) {
                            Some(&vid) => (vid, true),
                            None => (receiver, false),
                        };
                        let aid = g.objc.alloc_object("NSLayoutAnchor");
                        g.anchors.insert(
                            aid,
                            LayoutAnchorInfo {
                                owner_id,
                                is_safe_area,
                                attr,
                            },
                        );
                        StubOutcome::Return(aid)
                    }
                    "constraintEqualToAnchor:"
                    | "constraintEqualToAnchor:constant:"
                    | "constraintEqualToAnchor:multiplier:"
                    | "constraintEqualToConstant:" => {
                        let Some(&first) = g.anchors.get(&receiver) else {
                            return StubOutcome::Return(0);
                        };
                        let info = match sel_name.as_str() {
                            "constraintEqualToAnchor:" => LayoutConstraintInfo {
                                first,
                                second: g.anchors.get(&a.args[2]).copied(),
                                constant: 0.0,
                                multiplier: 1.0,
                                active: false,
                            },
                            "constraintEqualToAnchor:constant:" => LayoutConstraintInfo {
                                first,
                                second: g.anchors.get(&a.args[2]).copied(),
                                constant: f64::from_bits(a.fp[0]) as f32,
                                multiplier: 1.0,
                                active: false,
                            },
                            "constraintEqualToAnchor:multiplier:" => LayoutConstraintInfo {
                                first,
                                second: g.anchors.get(&a.args[2]).copied(),
                                constant: 0.0,
                                multiplier: f64::from_bits(a.fp[0]) as f32,
                                active: false,
                            },
                            _ => LayoutConstraintInfo {
                                first,
                                second: None,
                                constant: f64::from_bits(a.fp[0]) as f32,
                                multiplier: 1.0,
                                active: false,
                            },
                        };
                        let cid = g.objc.alloc_object("NSLayoutConstraint");
                        g.constraints.insert(cid, info);
                        StubOutcome::Return(cid)
                    }
                    "setActive:" => {
                        if let Some(c) = g.constraints.get_mut(&receiver) {
                            c.active = a.args[2] != 0;
                        }
                        if a.args[2] != 0 {
                            g.solve_layout();
                        }
                        StubOutcome::Return(0)
                    }
                    "setAxis:" => {
                        if let Some(v) = g.ensure_view(receiver) {
                            v.stack_axis = a.args[2];
                        }
                        StubOutcome::Return(0)
                    }
                    "setSpacing:" => {
                        let sp = f64::from_bits(a.fp[0]) as f32;
                        if let Some(v) = g.ensure_view(receiver) {
                            v.stack_spacing = sp;
                        }
                        StubOutcome::Return(0)
                    }
                    "setDistribution:" | "setAlignment:" => StubOutcome::Return(0),
                    "addArrangedSubview:" => {
                        let child = a.args[2];
                        let _ = g.ensure_view(child);
                        if let Some(v) = g.ensure_view(receiver) {
                            if !v.arranged_subviews.contains(&child) {
                                v.arranged_subviews.push(child);
                            }
                            if !v.subviews.contains(&child) {
                                v.subviews.push(child);
                            }
                        }
                        g.solve_layout();
                        StubOutcome::Return(0)
                    }
                    "titleLabel" => {
                        let lid = g.objc.alloc_object("UILabel");
                        g.title_labels.insert(lid, receiver);
                        StubOutcome::Return(lid)
                    }
                    "setImage:forState:" => {
                        let name = g.images.get(&a.args[2]).cloned();
                        if let Some(v) = g.ensure_view(receiver) {
                            v.image_name = name;
                        }
                        StubOutcome::Return(0)
                    }
                    "setPreferredSymbolConfiguration:forImageIn:" => StubOutcome::Return(0),
                    "setContentHorizontalAlignment:" => {
                        let align = match a.args[2] {
                            1 => TextAlign::Left,
                            2 => TextAlign::Right,
                            _ => TextAlign::Center,
                        };
                        if let Some(v) = g.ensure_view(receiver) {
                            v.align = align;
                        }
                        StubOutcome::Return(0)
                    }
                    "addAction:forControlEvents:" => {
                        if let Some(v) = g.ensure_view(receiver) {
                            v.ui_action = Some(a.args[2]);
                        }
                        StubOutcome::Return(0)
                    }
                    "initWithDecimal:" => {
                        let value = mem
                            .read_u64(a.args[2])
                            .map(f64::from_bits)
                            .unwrap_or(0.0);
                        g.decimals.insert(receiver, format_swift_decimal(value));
                        StubOutcome::Return(receiver)
                    }
                    "stringValue" => {
                        let text = g
                            .decimals
                            .get(&receiver)
                            .cloned()
                            .unwrap_or_else(|| "0".to_string());
                        let obj = g.objc.alloc_object("NSString");
                        g.strings.insert(obj, text);
                        StubOutcome::Return(obj)
                    }
                    "timeIntervalSince1970" => {
                        let ts = g
                            .dates
                            .get(&receiver)
                            .copied()
                            .unwrap_or_else(wineglass_host::unix_time_f64);
                        StubOutcome::ReturnFloat(ts.to_bits())
                    }
                    "secondsFromGMT" => {
                        let off = wineglass_host::local_time().utc_offset_secs as i64;
                        StubOutcome::Return(off as u64)
                    }
                    "abbreviation" => {
                        let name = wineglass_host::local_time().tz_name;
                        let obj = g.objc.alloc_object("NSString");
                        g.strings.insert(obj, name);
                        StubOutcome::Return(obj)
                    }
                    "setBatteryMonitoringEnabled:" => {
                        g.battery_monitoring_enabled = a.args[2] != 0;
                        StubOutcome::Return(0)
                    }
                    "batteryMonitoringEnabled" => {
                        StubOutcome::Return(g.battery_monitoring_enabled as u64)
                    }
                    "batteryLevel" => {
                        let lvl = wineglass_host::read_battery().level;
                        StubOutcome::ReturnFloat((lvl as f64).to_bits())
                    }
                    "batteryState" => {
                        let st_raw = wineglass_host::read_battery().state as i64;
                        StubOutcome::Return(st_raw as u64)
                    }
                    "scheme" | "host" | "path" | "query" | "absoluteString" => {
                        let raw = g.urls.get(&receiver).cloned().unwrap_or_default();
                        let val = if sel_name == "absoluteString" {
                            raw
                        } else if let Ok(p) = wineglass_host::net::ParsedUrl::parse(&raw) {
                            match sel_name.as_str() {
                                "scheme" => p.scheme,
                                "host" => p.host,
                                "path" => p.path,
                                _ => p.query,
                            }
                        } else {
                            String::new()
                        };
                        let obj = g.objc.alloc_object("NSString");
                        g.strings.insert(obj, val);
                        StubOutcome::Return(obj)
                    }
                    "setHTTPMethod:" => {
                        let m = g.resolve_string_arg(a.args[2], mem);
                        if let Some(r) = g.requests.get_mut(&receiver) {
                            r.method = m;
                        }
                        StubOutcome::Return(0)
                    }
                    "setValue:forHTTPHeaderField:" => {
                        let v = g.resolve_string_arg(a.args[2], mem);
                        let k = g.resolve_string_arg(a.args[3], mem);
                        if let Some(r) = g.requests.get_mut(&receiver) {
                            r.headers.push((k, v));
                        }
                        StubOutcome::Return(0)
                    }
                    "dataTaskWithURL:" | "dataTaskWithRequest:" => {
                        g.foundation_http.note("task.create", 0);
                        let req = if sel_name == "dataTaskWithURL:" {
                            let u = g.urls.get(&a.args[2]).cloned().unwrap_or_default();
                            wineglass_host::HttpRequest::get(u)
                        } else {
                            g.requests
                                .get(&a.args[2])
                                .cloned()
                                .unwrap_or_else(|| wineglass_host::HttpRequest::get(""))
                        };
                        let task = g.objc.alloc_object("NSURLSessionDataTask");
                        g.tasks.insert(task, (req, 0, 0, 0, false));
                        StubOutcome::Return(task)
                    }
                    "cancel" => {
                        if let Some(entry) = g.tasks.get_mut(&receiver) {
                            entry.4 = true;
                        }
                        StubOutcome::Return(0)
                    }
                    "resume" => foundation_http::resume(&st, g, receiver),
                    "response" => {
                        let id = g.tasks.get(&receiver).map(|t| t.1).unwrap_or(0);
                        StubOutcome::Return(id)
                    }
                    "data" => {
                        let id = g.tasks.get(&receiver).map(|t| t.2).unwrap_or(0);
                        StubOutcome::Return(id)
                    }
                    "error" => {
                        let id = g.tasks.get(&receiver).map(|t| t.3).unwrap_or(0);
                        StubOutcome::Return(id)
                    }
                    "statusCode" => {
                        let code = g.responses.get(&receiver).map(|r| r.0 as u64).unwrap_or(0);
                        StubOutcome::Return(code)
                    }
                    "code" => {
                        let c = g.errors.get(&receiver).map(|e| e.0 as u64).unwrap_or(0);
                        StubOutcome::Return(c)
                    }
                    "localizedDescription" => {
                        let msg = g
                            .errors
                            .get(&receiver)
                            .map(|e| e.1.clone())
                            .unwrap_or_default();
                        let obj = g.objc.alloc_object("NSString");
                        g.strings.insert(obj, msg);
                        StubOutcome::Return(obj)
                    }
                    "setTextAlignment:" => {
                        let align = match a.args[2] {
                            1 => TextAlign::Center,
                            2 => TextAlign::Right,
                            _ => TextAlign::Left,
                        };
                        if let Some(v) = g.ensure_view(receiver) {
                            v.align = align;
                        }
                        StubOutcome::Return(0)
                    }
                    "setTag:" => {
                        if let Some(v) = g.ensure_view(receiver) {
                            v.tag = a.args[2] as i64;
                        }
                        StubOutcome::Return(0)
                    }
                    "tag" => {
                        let t = g.views.get(&receiver).map(|v| v.tag).unwrap_or(0);
                        StubOutcome::Return(t as u64)
                    }
                    "setTitle:forState:" => {
                        let title = g.resolve_string_arg(a.args[2], mem);
                        if let Some(v) = g.ensure_view(receiver) {
                            v.text = title;
                        }
                        StubOutcome::Return(0)
                    }
                    "setTitleColor:forState:" => {
                        if let Some(&c) = g.colors.get(&a.args[2]) {
                            if let Some(v) = g.ensure_view(receiver) {
                                v.text_color = c;
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "addTarget:action:forControlEvents:" => {
                        let target = a.args[2];
                        let sel_id = a.args[3];
                        let sel_str = g.objc.selector_name(sel_id).unwrap_or("").to_string();
                        let imp = g
                            .objc
                            .object_class(target)
                            .and_then(|cls| g.objc.lookup_guest_imp(cls, &sel_str))
                            .unwrap_or(0);
                        if let Some(v) = g.ensure_view(receiver) {
                            v.target = target;
                            v.action_sel = sel_id;
                            v.action_imp = imp;
                        }
                        StubOutcome::Return(0)
                    }
                    "layer" => {
                        if let Some((&lid, _)) = g.layers.iter().find(|(_, &vid)| vid == receiver) {
                            return StubOutcome::Return(lid);
                        }
                        let lid = g.objc.alloc_object("CALayer");
                        g.layers.insert(lid, receiver);
                        StubOutcome::Return(lid)
                    }
                    "setDrawableProperties:" if g.layers.contains_key(&receiver) => {
                        g.eagl_layers.insert(receiver);
                        StubOutcome::Return(0)
                    }
                    "setCornerRadius:" => {
                        let r = f64::from_bits(a.fp[0]) as f32;
                        if let Some(&view_id) = g.layers.get(&receiver) {
                            if let Some(v) = g.views.get_mut(&view_id) {
                                v.corner_radius = r.max(0.0);
                            }
                        }
                        StubOutcome::Return(0)
                    }
                    "view" => {
                        if let Some(&vid) = g.vc_views.get(&receiver) {
                            return StubOutcome::Return(vid);
                        }
                        StubOutcome::Return(0)
                    }
                    "setView:" if g.views.contains_key(&a.args[2])=>{
                        g.vc_views.insert(receiver,a.args[2]);
                        StubOutcome::Return(0)
                    }
                    "setRootViewController:" => {
                        let vc = a.args[2];
                        g.root_view_controller = Some(vc);
                        if let Some(&vc_view) = g.vc_views.get(&vc) {
                            if let Some(win) = g.ensure_view(receiver) {
                                if !win.subviews.contains(&vc_view) {
                                    win.subviews.push(vc_view);
                                }
                            }
                        }
                        // Drive the root VC's guest viewDidLoad (UIKit loads
                        // the view when the VC becomes root).
                        let vc_class = g.objc.object_class(vc).map(|s| s.to_string());
                        let imp = vc_class
                            .as_deref()
                            .and_then(|c| g.objc.lookup_guest_imp(c, "viewDidLoad"));
                        if let Some(imp) = imp {
                            let sid = g.objc.intern_selector("viewDidLoad");
                            eprintln!(
                                "[wineglass:uikit] setRootViewController: driving guest viewDidLoad IMP 0x{imp:x} on 0x{vc:x}"
                            );
                            return StubOutcome::CallGuestWithArgs(
                                imp,
                                [vc, sid, 0, 0, 0, 0, 0, 0],
                            );
                        }
                        StubOutcome::Return(0)
                    }
                    // No recognizers attached yet. UIKit returns nil in this case.
                    "gestureRecognizers" if g.views.contains_key(&receiver) => StubOutcome::Return(0),
                    "makeKeyAndVisible" => {
                        g.key_window = Some(receiver);
                        StubOutcome::Return(0)
                    }
                    "length" => {
                        let len = g
                            .strings
                            .get(&receiver)
                            .map(|s| s.len())
                            .or_else(|| g.data_blobs.get(&receiver).map(|b| b.len()))
                            .unwrap_or(0);
                        StubOutcome::Return(len as u64)
                    }
                    _ => {
                        let res = g.objc.dispatch(receiver, &sel_name, &a.args[2..]);
                        // Unmodelled selector on a known object: answer the
                        // documented Cocoa default (scalar getter 0, object
                        // getter nil) instead of echoing the receiver handle.
                        // `dispatch` still runs first so the unhandled-selector
                        // log line is unchanged for every unmodelled call.
                        match matrix_defaults::resolve(&sel_name, receiver) {
                            Some(value) => StubOutcome::Return(value),
                            None => StubOutcome::Return(res),
                        }
                    }
                }
            }),
        );
    }

    // ---- Targeted Swift runtime / ARC / metadata stubs -------------------
    // Smallest subset required by Swift UIKit apps like StandardCalculator.
    for sym in [
        "swift_retain",
        "swift_retain_n",
        "swift_bridgeObjectRetain",
        "swift_getInitializedObjCClass",
        "objc_opt_self",
    ] {
        registry.register(
            sym,
            stub_handler(|a, _m, _o| StubOutcome::Return(a.args[0])),
        );
    }
    for sym in [
        "swift_release",
        "swift_release_n",
        "swift_bridgeObjectRelease",
        "swift_deallocObject",
        "swift_beginAccess",
        "swift_endAccess",
    ] {
        registry.register(sym, stub_handler(|_a, _m, _o| StubOutcome::Return(0)));
    }
    registry.register(
        "swift_once",
        stub_handler(|a, mem, _o| {
            // Minimal single-threaded dispatch_once semantics: if *token == 0,
            // mark done (-1) and tail-call the initializer function.
            let token_addr = a.args[0];
            let init_fn = a.args[1];
            let cur = mem.read_u64(token_addr).unwrap_or(0);
            if cur == 0 && init_fn != 0 {
                let _ = mem.write_u64(token_addr, u64::MAX);
                return StubOutcome::CallGuest(init_fn);
            }
            StubOutcome::Return(0)
        }),
    );

    // Swift `CommandLine.unsafeArgv` getter: the generated Swift entry
    // point calls this first and treats the return value as `char**`.
    // Materialize a one-element argv array ([ "app", NULL ]) in guest heap
    // scratch space and return its address.
    registry.register(
        "$ss11CommandLineO10unsafeArgvSpySpys4Int8VGSgGvgZ",
        stub_handler(|a, mem, _o| {
            const ARGV_ARRAY: u64 = wineglass_runtime::HEAP_BASE + 0x200;
            const ARGV0: u64 = wineglass_runtime::HEAP_BASE + 0x300;
            let _ = mem.write_bytes(ARGV0, b"app\0");
            let _ = mem.write_u64(ARGV_ARRAY, ARGV0);
            let _ = mem.write_u64(ARGV_ARRAY + 8, 0);
            eprintln!(
                "[wineglass:swift] CommandLine.unsafeArgv -> 0x{ARGV_ARRAY:x} ([\"app\", NULL]) call_site=0x{:x}",
                a.call_site
            );
            StubOutcome::Return(ARGV_ARRAY)
        }),
    );

    // Swift `CommandLine.argc` getter (called right after unsafeArgv by the
    // generated entry point).
    registry.register(
        "$ss11CommandLineO4argcs5Int32VvgZ",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:swift] CommandLine.argc -> 1 call_site=0x{:x}",
                a.call_site
            );
            StubOutcome::Return(1)
        }),
    );

    // `swift_getObjCClassFromMetadata(metadata) -> Class`: read the ObjC
    // class name out of the guest class_ro (data field at +32, name at
    // class_ro+24) and return our registry handle for it.
    {
        let st = state.clone();
        registry.register(
            "swift_getObjCClassFromMetadata",
            stub_handler(move |a, mem, _o| {
                let metadata = a.args[0];
                let (name, ro) = guest_objc_class_name(mem, metadata);
                let super_raw = mem.read_u64(metadata + 8).unwrap_or(0);
                let mut super_name = guest_objc_class_name(mem, mask48(super_raw)).0;
                if super_name.is_empty() {
                    // Superclass field may hold a loader stub address for
                    // `_OBJC_CLASS_$_<Super>`; resolve via the import map.
                    if let Some(sym) = a.addr_names.get(&mask48(super_raw)) {
                        if let Some(n) = class_name_from_data_symbol(sym) {
                            super_name = n;
                        }
                    }
                }
                // Register this class's guest IMPs (parsed from its
                // class_ro method list) so lifecycle methods such as
                // viewDidLoad can be tail-called into guest code.
                let guest_methods = parse_guest_method_list(mem, ro);
                let mut g = st.lock().unwrap();
                if name.is_empty() {
                    let raw_data = mem.read_u64(metadata + 32).unwrap_or(0);
                    let raw_super = mem.read_u64(metadata + 8).unwrap_or(0);
                    let raw_name = if ro != 0 {
                        mem.read_u64(ro + 24).unwrap_or(0)
                    } else {
                        0
                    };
                    eprintln!(
                        "[wineglass:swift] swift_getObjCClassFromMetadata(0x{metadata:x}) -> nil (raw data=0x{raw_data:x} ro=0x{ro:x} name_ptr_raw=0x{raw_name:x} super_raw=0x{raw_super:x})"
                    );
                    return StubOutcome::Return(0);
                }
                let sup = if super_name.is_empty() || super_name == name {
                    "NSObject"
                } else {
                    // Register the superclass first so the chain resolves.
                    let sname = super_name.clone();
                    g.objc.register_class(&sname, Some("NSObject"), Vec::new());
                    // Leak-free path: use the name string via a second lookup below.
                    ""
                };
                let handle = if sup.is_empty() {
                    // superclass already registered above under super_name
                    let sn = super_name.clone();
                    g.objc.register_class(&name, Some(&sn), Vec::new())
                } else {
                    g.objc.register_class(&name, Some(sup), Vec::new())
                };
                for (sel, imp) in &guest_methods {
                    let sid = g.objc.intern_selector(sel);
                    g.objc.add_method(handle, sid, *imp);
                }
                if !guest_methods.is_empty() {
                    eprintln!(
                        "[wineglass:swift] registered {} guest IMPs for {name:?}: {:?}",
                        guest_methods.len(),
                        guest_methods
                            .iter()
                            .map(|(s2, imp)| format!("{s2}@0x{imp:x}"))
                            .collect::<Vec<_>>()
                    );
                }
                g.class_metadata.insert(metadata, name.clone());
                g.last_class_name = Some(name.clone());
                if name.contains("AppDelegate") {
                    g.delegate_metadata = Some(metadata);
                    g.delegate_ro = Some(ro);
                }
                eprintln!(
                    "[wineglass:swift] swift_getObjCClassFromMetadata(0x{metadata:x}) -> {name:?} (super={super_name:?}) handle=0x{handle:x} call_site=0x{:x}",
                    a.call_site
                );
                let _ = (ro, super_name);
                StubOutcome::Return(handle)
            }),
        );
    }
    // `NSStringFromClass(Class) -> NSString*`
    {
        let st = state.clone();
        registry.register(
            "NSStringFromClass",
            stub_handler(move |a, _m, _o| {
                let mut g = st.lock().unwrap();
                let name = g
                    .objc
                    .class_name_for_handle(a.args[0])
                    .unwrap_or("<unknown>")
                    .to_string();
                let obj = g.objc.alloc_object("NSString");
                g.strings.insert(obj, name.clone());
                g.last_class_name = Some(name.clone());
                eprintln!(
                    "[wineglass:framework] NSStringFromClass(0x{:x}) -> {name:?} call_site=0x{:x}",
                    a.args[0], a.call_site
                );
                StubOutcome::Return(obj)
            }),
        );
    }
    // `String._unconditionallyBridgeFromObjectiveC(NSString) -> String`:
    // return a guest-heap copy of the text (x0); the Swift String pair's
    // second word is not modelled by stub returns (downstream stubs in
    // this layer do not depend on it).
    {
        let st = state.clone();
        registry.register(
            "$sSS10FoundationE36_unconditionallyBridgeFromObjectiveCySSSo8NSStringCSgFZ",
            stub_handler(move |a, mem, _o| {
                let text = {
                    let g = st.lock().unwrap();
                    g.strings.get(&a.args[0]).cloned()
                }
                .or_else(|| mem.read_cstring(a.args[0], 4096).ok())
                .unwrap_or_default();
                if let Some((x0, x1)) = encode_swift_small_string(&text) {
                    return StubOutcome::Return2(x0, x1);
                }
                let dst = wineglass_runtime::HEAP_BASE + 0x400;
                let _ = mem.write_bytes(dst, text.as_bytes());
                let _ = mem.write_bytes(dst + text.len() as u64, &[0]);
                eprintln!(
                    "[wineglass:swift] String._unconditionallyBridgeFromObjectiveC -> {text:?} at 0x{dst:x} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return2(dst, text.len() as u64)
            }),
        );
    }

    // Swift `UIKit.UIApplicationMain(argc, argv, principal, delegate, ...)`:
    // records launch, registers the delegate's guest IMPs parsed from its
    // class_ro method list, allocates a guest-memory delegate instance,
    // and tail-calls `application:didFinishLaunchingWithOptions:` into
    // guest code when the delegate implements it (the usual programmatic
    // UIKit launch path). Returns 0 when there is no delegate IMP to call.
    {
        let st = state.clone();
        registry.register(
            "$s5UIKit17UIApplicationMainys5Int32VAD_SpySpys4Int8VGGSgSSSgAJtF",
            stub_handler(move |a, mem, _o| {
                let (delegate_name, ro, handle) = {
                    let mut g = st.lock().unwrap();
                    g.app_launched = true;
                    g.launched_with_args = a.args.to_vec();
                    g.log.push("UIApplicationMain(swift)".to_string());
                    let name = g.last_class_name.clone().unwrap_or_default();
                    let h = g
                        .objc
                        .class_handle(&name)
                        .unwrap_or(0);
                    (name, g.delegate_ro.unwrap_or(0), h)
                };
                eprintln!(
                    "[wineglass:framework] swift UIApplicationMain(argc={}, argv=0x{:x}, delegate={delegate_name:?}) ro=0x{ro:x}",
                    a.args[0], a.args[1]
                );
                if handle == 0 || ro == 0 {
                    eprintln!("[wineglass:framework] no delegate class/ro known; UIApplicationMain returns 0");
                    return StubOutcome::Return(0);
                }
                let methods = parse_guest_method_list(mem, ro);
                eprintln!(
                    "[wineglass:framework] delegate {delegate_name:?} guest methods: {:?}",
                    methods.iter().map(|(s, imp)| format!("{s}@0x{imp:x}")).collect::<Vec<_>>()
                );
                let (sel_id, app_id) = {
                    let mut g = st.lock().unwrap();
                    for (sel, imp) in &methods {
                        let sid = g.objc.intern_selector(sel);
                        g.objc.add_method(handle, sid, *imp);
                    }
                    let sid = g
                        .objc
                        .intern_selector("application:didFinishLaunchingWithOptions:");
                    let app = g.shared_uikit_application();
                    (sid, app)
                };
                let Some((_, imp)) = methods
                    .iter()
                    .find(|(s, _)| s == "application:didFinishLaunchingWithOptions:")
                else {
                    eprintln!("[wineglass:framework] delegate has no application:didFinishLaunchingWithOptions: IMP; UIApplicationMain returns 0");
                    return StubOutcome::Return(0);
                };
                let imp = *imp;
                // Delegate instance storage in guest heap scratch space.
                let self_ptr = wineglass_runtime::HEAP_BASE + 0x1000;
                let _ = mem.write_bytes(self_ptr, &vec![0u8; 512]);
                let entry = {
                    let mut g = st.lock().unwrap();
                    g.objc.alloc_object_at(self_ptr, &delegate_name);
                    g.uikit_launch_delegate_entry(mem, app_id, self_ptr, UIKitLaunchReturn::Bool, imp)
                };
                eprintln!(
                    "[wineglass:framework] calling guest IMP application:didFinishLaunchingWithOptions: at 0x{imp:x} self=0x{self_ptr:x} app=0x{app_id:x}"
                );
                StubOutcome::CallGuestWithArgs(
                    entry,
                    [self_ptr, sel_id, app_id, 0, 0, 0, 0, 0],
                )
            }),
        );
    }

    // `swift_getObjectType(obj) -> metadata`: dynamic (swift) type of an
    // object, resolved through our class registry + metadata map.
    {
        let st = state.clone();
        registry.register(
            "swift_getObjectType",
            stub_handler(move |a, _m, _o| {
                let g = st.lock().unwrap();
                let class = g.objc.object_class(a.args[0]).map(|s| s.to_string());
                let meta = class.as_deref().and_then(|c| {
                    g.class_metadata
                        .iter()
                        .find(|(_, n)| n.as_str() == c)
                        .map(|(addr, _)| *addr)
                });
                eprintln!(
                    "[wineglass:swift] swift_getObjectType(0x{:x}) class={class:?} -> 0x{:x} call_site=0x{:x}",
                    a.args[0],
                    meta.unwrap_or(0),
                    a.call_site
                );
                StubOutcome::Return(meta.unwrap_or(0))
            }),
        );
    }

    // libdispatch `dispatch_once_f(pred, context, fn)`: run fn(context)
    // exactly once per token.
    registry.register(
        "dispatch_once_f",
        stub_handler(|a, mem, _o| {
            let (pred, ctx, f) = (a.args[0], a.args[1], a.args[2]);
            let cur = mem.read_u64(pred).unwrap_or(1);
            if cur == 0 && f != 0 {
                let _ = mem.write_u64(pred, u64::MAX);
                eprintln!(
                    "[wineglass:dispatch] dispatch_once_f -> call 0x{f:x} ctx=0x{ctx:x} call_site=0x{:x}",
                    a.call_site
                );
                return StubOutcome::CallGuestWithArgs(f, [ctx, 0, 0, 0, 0, 0, 0, 0]);
            }
            StubOutcome::Return(0)
        }),
    );

    // `__availability_version_check(platform, major, ...) -> bool`:
    // report the host as new enough (modern API path).
    registry.register(
        "_availability_version_check",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:framework] __availability_version_check(platform={}) -> true call_site=0x{:x}",
                a.args[0], a.call_site
            );
            StubOutcome::Return(1)
        }),
    );

    // `String._bridgeToObjectiveC() -> NSString`: decode a Swift String
    // (small-string inline in x0/x1, or heap buffer+count) into an
    // NSString object. Also accepts an existing NSString object id.
    {
        let st = state.clone();
        registry.register(
            "$sSS10FoundationE19_bridgeToObjectiveCSo8NSStringCyF",
            stub_handler(move |a, mem, _o| {
                let (x0, x1) = (a.args[0], a.args[1]);
                let existing = {
                    let g = st.lock().unwrap();
                    g.strings.get(&x0).cloned()
                };
                let text = if let Some(t) = existing {
                    t
                } else {
                    let bytes = x0
                        .to_le_bytes()
                        .iter()
                        .chain(x1.to_le_bytes().iter())
                        .copied()
                        .collect::<Vec<u8>>();
                    if bytes[15] & 0xF0 == 0xF0
                        || bytes[15] & 0xE0 == 0xA0
                        || bytes[15] & 0xE0 == 0xE0
                    {
                        let len = (bytes[15] & 0x0F) as usize;
                        String::from_utf8_lossy(&bytes[..len.min(15)]).into_owned()
                    } else if (0..=1_000_000).contains(&x1) {
                        mem.read_bytes(x0, x1 as usize)
                            .map(|b| String::from_utf8_lossy(&b).into_owned())
                            .unwrap_or_default()
                    } else {
                        String::new()
                    }
                };
                let mut g = st.lock().unwrap();
                let obj = g.objc.alloc_object("NSString");
                g.strings.insert(obj, text.clone());
                eprintln!(
                    "[wineglass:swift] String._bridgeToObjectiveC -> {text:?} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(obj)
            }),
        );
    }

    // `swift_getTypeByMangledNameInContext2(name, context) -> metadata`:
    // return the known guest metadata for a matching class name, else a
    // stable per-name scratch slot (identity semantics for cast checks).
    {
        let st = state.clone();
        registry.register(
            "swift_getTypeByMangledNameInContext2",
            stub_handler(move |a, mem, _o| {
                let name = mem.read_cstring(a.args[0], 512).unwrap_or_default();
                let g = st.lock().unwrap();
                let known = g
                    .class_metadata
                    .iter()
                    .find(|(_, n)| name.contains(n.as_str()) || n.contains(&name))
                    .map(|(addr, _)| *addr);
                let meta = if let Some(m) = known {
                    m
                } else {
                    // FNV-1a hash to a 16-byte scratch slot in guest heap.
                    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                    for b in name.as_bytes() {
                        h ^= *b as u64;
                        h = h.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    let meta = wineglass_runtime::HEAP_BASE + 0x3000 + (h % 256) * 16;
                    let vwt = wineglass_runtime::HEAP_BASE + 0x10000 + (h % 256) * 0x80;
                    install_trivial_swift_witnesses(mem, vwt);
                    let _ = mem.write_u64(meta.wrapping_sub(8), vwt);
                    meta
                };
                eprintln!(
                    "[wineglass:swift] swift_getTypeByMangledNameInContext2({name:?}) -> 0x{meta:x} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(meta)
            }),
        );
    }

    // `swift_allocObject(metadata, size, alignMask) -> object`: allocate
    // guest-heap storage, stamp the metadata pointer at offset 0 (Swift
    // object header), and register the instance's class when known.
    {
        let st = state.clone();
        registry.register(
            "swift_allocObject",
            stub_handler(move |a, mem, _o| {
                let (metadata, size) = (a.args[0], a.args[1]);
                let mut g = st.lock().unwrap();
                if g.guest_instance_bump == 0 {
                    g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
                }
                let alloc_size = ((size.max(16).min(0x100000)) + 15) & !15u64;
                let addr = g.guest_instance_bump;
                g.guest_instance_bump += alloc_size;
                let _ = mem.write_bytes(addr, &vec![0u8; alloc_size as usize]);
                let _ = mem.write_u64(addr, metadata);
                if let Some(name) = g.class_metadata.get(&metadata).cloned() {
                    g.objc.alloc_object_at(addr, &name);
                }
                eprintln!(
                    "[wineglass:swift] swift_allocObject(metadata=0x{metadata:x}, size={size}) -> 0x{addr:x} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(addr)
            }),
        );
    }

    // `swift_getObjCClassMetadata(Class) -> metadata`: inverse of
    // swift_getObjCClassFromMetadata; known guest metadata when available,
    // else a stable per-name scratch slot.
    {
        let st = state.clone();
        registry.register(
            "swift_getObjCClassMetadata",
            stub_handler(move |a, mem, _o| {
                let g = st.lock().unwrap();
                let name = resolve_class_name_from_value(&g.objc, mem, &a.addr_names, a.args[0]);
                let meta = name.as_deref().and_then(|n| {
                    g.class_metadata
                        .iter()
                        .find(|(_, cn)| cn.as_str() == n)
                        .map(|(addr, _)| *addr)
                });
                let meta = meta.unwrap_or_else(|| {
                    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
                    for b in name.as_deref().unwrap_or("").as_bytes() {
                        h ^= *b as u64;
                        h = h.wrapping_mul(0x0000_0100_0000_01b3);
                    }
                    let meta = wineglass_runtime::HEAP_BASE + 0x3000 + (h % 256) * 16;
                    let vwt = wineglass_runtime::HEAP_BASE + 0x10000 + (h % 256) * 0x80;
                    install_trivial_swift_witnesses(mem, vwt);
                    let _ = mem.write_u64(meta.wrapping_sub(8), vwt);
                    meta
                });
                eprintln!(
                    "[wineglass:swift] swift_getObjCClassMetadata(0x{:x}) class={name:?} -> 0x{meta:x} call_site=0x{:x}",
                    a.args[0], a.call_site
                );
                StubOutcome::Return(meta)
            }),
        );
    }

    // `Array._bridgeToObjectiveC() -> NSArray`: snapshot element object
    // ids from the Swift array storage (struct {buffer, count}; elements
    // past the 16-byte storage header) into our NSArray registry.
    {
        let st = state.clone();
        registry.register(
            "$sSa10FoundationE19_bridgeToObjectiveCSo7NSArrayCyF",
            stub_handler(move |a, mem, _o| {
                // Storage box layout: [metadata, refcount, count, _, elems…]
                let mut elems = Vec::new();
                let buf = mem.read_u64(a.args[0]).unwrap_or(0);
                let cnt = mem.read_u64(a.args[0] + 16).unwrap_or(0);
                if (1..=10000).contains(&cnt) {
                    for i in 0..cnt {
                        if let Ok(v) = mem.read_u64(a.args[0] + 32 + i * 8) {
                            if v != 0 {
                                elems.push(v);
                            }
                        }
                    }
                }
                let dbg: Vec<u64> = (0..6)
                    .map(|i| mem.read_u64(a.args[0] + i * 8).unwrap_or(0))
                    .collect();
                eprintln!(
                    "[wineglass:swift] Array._bridgeToObjectiveC x0=0x{:x} qwords={dbg:x?}",
                    a.args[0]
                );
                let mut g = st.lock().unwrap();
                let obj = g.objc.alloc_object("NSArray");
                g.arrays.insert(obj, elems.clone());
                eprintln!(
                    "[wineglass:swift] Array._bridgeToObjectiveC -> NSArray 0x{obj:x} ({} elements, buf=0x{buf:x} cnt={cnt}) call_site=0x{:x}",
                    elems.len(),
                    a.call_site
                );
                StubOutcome::Return(obj)
            }),
        );
    }

    // `swift_arrayDestroy(buffer)`: releasing a bridged Swift array's
    // storage; elements are host-side objects, nothing to release here.
    registry.register(
        "swift_arrayDestroy",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:swift] swift_arrayDestroy(0x{:x}) call_site=0x{:x}",
                a.args[0], a.call_site
            );
            StubOutcome::Return(0)
        }),
    );

    // `swift_initStackObject(metadata, size, align) -> object`: like
    // swift_allocObject but for compiler stack-allocated instances;
    // allocate in guest heap scratch with metadata header stamped.
    {
        let st = state.clone();
        registry.register(
            "swift_initStackObject",
            stub_handler(move |a, mem, _o| {
                // Signature: (metadata, buffer) -> buffer. Initializes the
                // caller-provided stack buffer as a Swift object.
                let (metadata, buffer) = (a.args[0], a.args[1]);
                let _ = mem.write_u64(buffer, metadata);
                let mut g = st.lock().unwrap();
                if let Some(name) = g.class_metadata.get(&metadata).cloned() {
                    g.objc.alloc_object_at(buffer, &name);
                }
                eprintln!(
                    "[wineglass:swift] swift_initStackObject(metadata=0x{metadata:x}, buffer=0x{buffer:x}) call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(buffer)
            }),
        );
    }

    // `swift_initStaticObject(metadata, size, align)`: stable singleton
    // storage per metadata (Swift static/instance-once objects).
    {
        let st = state.clone();
        registry.register(
            "swift_initStaticObject",
            stub_handler(move |a, mem, _o| {
                // Signature: (metadata, storage) -> storage. Initializes
                // the static storage variable in place (stamps metadata
                // word on first use) and returns its address.
                let (metadata, storage) = (a.args[0], a.args[1]);
                let first = mem.read_u64(storage).unwrap_or(0);
                if first == 0 {
                    let _ = mem.write_u64(storage, metadata);
                }
                let mut g = st.lock().unwrap();
                if let Some(name) = g.class_metadata.get(&metadata).cloned() {
                    g.objc.alloc_object_at(storage, &name);
                }
                eprintln!(
                    "[wineglass:swift] swift_initStaticObject(metadata=0x{metadata:x}, storage=0x{storage:x}) call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(storage)
            }),
        );
    }

    // Swift unknown-object weak references: weak semantics are not
    // modelled (objects are host/guest-scratch managed), so init/destroy
    // are no-ops and load-strong reads the referenced object pointer.
    registry.register(
        "swift_unknownObjectWeakInit",
        stub_handler(|a, mem, _o| {
            let _ = mem.write_u64(a.args[0], a.args[1]);
            let _ = mem.write_u64(a.args[0] + 8, 0);
            StubOutcome::Return(0)
        }),
    );
    registry.register(
        "swift_unknownObjectWeakDestroy",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:swift] swift_unknownObjectWeakDestroy(0x{:x}) call_site=0x{:x}",
                a.args[0], a.call_site
            );
            StubOutcome::Return(0)
        }),
    );
    registry.register(
        "swift_unknownObjectWeakLoadStrong",
        stub_handler(|a, mem, _o| {
            let v = mem.read_u64(a.args[0]).unwrap_or(a.args[0]);
            eprintln!(
                "[wineglass:swift] swift_unknownObjectWeakLoadStrong(0x{:x}) -> 0x{v:x} call_site=0x{:x}",
                a.args[0], a.call_site
            );
            StubOutcome::Return(v)
        }),
    );

    // Swift `UIAction.init(title:subtitle:image:selectedImage:identifier:
    // discoverabilityTitle:attributes:state:handler:)`: the handler block
    // arrives on the guest stack at [sp] (invoke fn at +24, captures after).
    // Copy the block literal to guest heap scratch (the stack copy dies
    // with the configure call) and register it like the ObjC factory.
    {
        let st = state.clone();
        registry.register(
            "$sSo8UIActionC5UIKitE5title8subtitle5image13selectedImage10identifier20discoverabilityTitle10attributes5state7handlerABSS_SSSgSo7UIImageCSgAPSo0A10IdentifieraSgAMSo23UIMenuElementAttributesVSo0pQ5StateVyABctcfC",
            stub_handler(move |a, mem, _o| {
                let block_ptr = a.sp;
                let invoke = mem.read_u64(block_ptr + 24).unwrap_or(0);
                let capture_ctx = mem.read_u64(block_ptr + 0x20).unwrap_or(0);
                let mut g = st.lock().unwrap();
                if g.guest_instance_bump == 0 {
                    g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
                }
                let heap_block = g.guest_instance_bump;
                g.guest_instance_bump += 64;
                if let Ok(bytes) = mem.read_bytes(block_ptr, 64) {
                    let _ = mem.write_bytes(heap_block, &bytes);
                }
                let obj = g.objc.alloc_object("UIAction");
                g.ui_actions.insert(obj, heap_block);
                g.ui_action_invokes.insert(obj, invoke);
                g.ui_action_contexts.insert(obj, capture_ctx);
                eprintln!(
                    "[wineglass:framework] swift UIAction.init -> 0x{obj:x} block=0x{heap_block:x} invoke=0x{invoke:x} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(obj)
            }),
        );
    }

    // Inline numeric strings use UTF-8 byte offsets in the high bits of String.Index.
    registry.register(
        "$sSS5index6beforeSS5IndexVAD_tF",
        stub_handler(|a, mem, _| {
            let text = decode_swift_string_pair(a.args[1], a.args[2], mem);
            let prefix = text.get(..(a.args[0] >> 16) as usize).unwrap_or_default();
            let pos = prefix.char_indices().next_back().map_or(0, |(i, _)| i);
            StubOutcome::Return((pos as u64) << 16 | 7)
        }),
    );
    registry.register(
        "$sSS6remove2atSJSS5IndexV_tF",
        stub_handler(|a, mem, _| {
            let addr = a.all_regs[20];
            let mut text = decode_swift_string_pair(
                mem.read_u64(addr).unwrap_or(0),
                mem.read_u64(addr + 8).unwrap_or(0),
                mem,
            );
            let pos = (a.args[0] >> 16) as usize;
            if pos >= text.len() || !text.is_char_boundary(pos) {
                return StubOutcome::Return2(0, 0);
            }
            let removed = text.remove(pos);
            if let Some((lo, hi)) = encode_swift_small_string(&text) {
                let _ = mem.write_u64(addr, lo);
                let _ = mem.write_u64(addr + 8, hi);
            }
            let (lo, hi) = encode_swift_small_string(&removed.to_string()).unwrap();
            StubOutcome::Return2(lo, hi)
        }),
    );
    registry.register(
        "$sSy10FoundationE8containsySbqd__SyRd__lF",
        stub_handler(|a, mem, _| {
            // Generic StringProtocol arguments are passed indirectly.
            let read = |addr: u64| {
                decode_swift_string_pair(
                    mem.read_u64(addr).unwrap_or(0),
                    mem.read_u64(addr + 8).unwrap_or(0),
                    mem,
                )
            };
            StubOutcome::Return(read(a.all_regs[20]).contains(&read(a.args[0])) as u64)
        }),
    );
    // `String.hasPrefix(_:) -> Bool`
    {
        let st = state.clone();
        registry.register(
            "$sSS9hasPrefixySbSSF",
            stub_handler(move |a, mem, _o| {
                let self_text = {
                    let g = st.lock().unwrap();
                    g.strings
                        .get(&a.args[0])
                        .cloned()
                        .unwrap_or_else(|| decode_swift_string_pair(a.args[0], a.args[1], mem))
                };
                let prefix = decode_swift_string_pair(a.args[2], a.args[3], mem);
                let result = self_text.starts_with(&prefix);
                eprintln!(
                    "[wineglass:swift] String.hasPrefix({self_text:?}, {prefix:?}) -> {result} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(result as u64)
            }),
        );
    }

    // `String.index(_:offsetBy:limitedBy:) -> Index?`: returns the
    // (possibly unchanged) index in x0 with Optional tag 0 (present) in x1.
    // Exact encoded-index arithmetic for dropFirst-style slicing is
    // approximated as identity for now (see docs); execution continues.
    registry.register(
        "$sSS5index_8offsetBy07limitedC0SS5IndexVSgAE_SiAEtF",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:swift] String.index(offsetBy:limitedBy:) args={:x?} -> present(args[2]) call_site=0x{:x}",
                &a.args[..5],
                a.call_site
            );
            StubOutcome::Return2(a.args[2], 0)
        }),
    );

    // `String.subscript(range) -> Substring`: slice by encoded-index
    // offsets (index >> 16), return heap buffer+count pair.
    {
        let st = state.clone();
        registry.register(
            "$sSSySsSnySS5IndexVGcig",
            stub_handler(move |a, mem, _o| {
                let self_text = {
                    let g = st.lock().unwrap();
                    g.strings
                        .get(&a.args[0])
                        .cloned()
                        .unwrap_or_else(|| decode_swift_string_pair(a.args[0], a.args[1], mem))
                };
                let lo = ((a.args[2] >> 16) as usize).min(self_text.len());
                let hi = ((a.args[3] >> 16) as usize).min(self_text.len());
                let (lo, hi) = if lo <= hi { (lo, hi) } else { (hi, lo) };
                let sliced = &self_text[lo..hi];
                let mut g = st.lock().unwrap();
                if g.guest_instance_bump == 0 {
                    g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
                }
                let dst = g.guest_instance_bump;
                let alloc_size = (((sliced.len() as u64).max(16)) + 15) & !15u64;
                g.guest_instance_bump += alloc_size;
                let _ = mem.write_bytes(dst, sliced.as_bytes());
                eprintln!(
                    "[wineglass:swift] String.subscript({self_text:?}[{lo}..{hi}]) -> {sliced:?} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return2(dst, sliced.len() as u64)
            }),
        );
    }

    // `swift_getWitnessTable(protocol, type) -> witness table`: stable
    // zeroed scratch slot (protocol dispatch through it is not modelled;
    // identity is preserved for comparisons).
    registry.register(
        "swift_getWitnessTable",
        stub_handler(|a, _m, _o| {
            let slot = wineglass_runtime::HEAP_BASE + 0xFE00;
            eprintln!(
                "[wineglass:swift] swift_getWitnessTable(0x{:x}, 0x{:x}) -> 0x{slot:x} call_site=0x{:x}",
                a.args[0], a.args[1], a.call_site
            );
            StubOutcome::Return(slot)
        }),
    );

    {
        let st = state.clone();
        registry.register(
            "$sSS6appendyySSF",
            stub_handler(move |a, mem, _o| {
                append_to_swift_string(a.all_regs[20], a.args[0], a.args[1], &st, mem);
                StubOutcome::Return(0)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "$sSJ5write2toyxz_ts16TextOutputStreamRzlF",
            stub_handler(move |a, mem, _o| {
                append_to_swift_string(a.all_regs[20], a.args[1], a.args[2], &st, mem);
                StubOutcome::Return(0)
            }),
        );
    }

    // `String.append(contentsOf:)`: self is an indirect String struct
    // pointer (x0); contents arrive as a String pair on the stack at
    // sp+0x18 in this specialization. Append and write the result String
    // struct (heap ptr + len) back to both candidate slots.
    {
        let st = state.clone();
        registry.register(
            "$sSS6append10contentsOfyx_tSTRzSJ7ElementRtzlF",
            stub_handler(move |a, mem, _o| {
                let self_pair = (
                    mem.read_u64(a.args[0]).unwrap_or(0),
                    mem.read_u64(a.args[0] + 8).unwrap_or(0),
                );
                let contents_pair = (
                    mem.read_u64(a.sp + 0x18).unwrap_or(0),
                    mem.read_u64(a.sp + 0x20).unwrap_or(0),
                );
                let self_text = decode_swift_string_pair(self_pair.0, self_pair.1, mem);
                let contents = decode_swift_string_pair(contents_pair.0, contents_pair.1, mem);
                let result = format!("{self_text}{contents}");
                let mut g = st.lock().unwrap();
                if g.guest_instance_bump == 0 {
                    g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
                }
                let dst = g.guest_instance_bump;
                let alloc_size = (((result.len() as u64).max(16)) + 15) & !15u64;
                g.guest_instance_bump += alloc_size;
                let _ = mem.write_bytes(dst, result.as_bytes());
                for slot in [a.args[0], a.sp + 0x28] {
                    let _ = mem.write_u64(slot, dst);
                    let _ = mem.write_u64(slot + 8, result.len() as u64);
                }
                eprintln!(
                    "[wineglass:swift] String.append(contentsOf:) -> {result:?} call_site=0x{:x}",
                    a.call_site
                );
                StubOutcome::Return(0)
            }),
        );
    }

    registry.register(
        "___chkstk_darwin",
        stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
    );

    registry.register(
        "$s10Foundation6LocaleVMa",
        stub_handler(|_a, mem, _o| StubOutcome::Return(install_locale_metadata(mem))),
    );
    {
        let st = state.clone();
        registry.register(
            "$sSo9NSDecimala10FoundationE6string6localeABSgSSh_AC6LocaleVSghtcfC",
            stub_handler(move |a, mem, _o| {
                let text = {
                    let g = st.lock().unwrap();
                    g.strings
                        .get(&a.args[0])
                        .cloned()
                        .unwrap_or_else(|| decode_swift_string_pair(a.args[0], a.args[1], mem))
                };
                match text.parse::<f64>() {
                    Ok(value) if value.is_finite() => StubOutcome::Return3(value.to_bits(), 0, 0),
                    _ => StubOutcome::Return3(0, 0, 1u64 << 32),
                }
            }),
        );
    }
    registry.register(
        "$sSo9NSDecimala10FoundationE14integerLiteralABSi_tcfC",
        stub_handler(|a, _mem, _o| {
            StubOutcome::Return3(((a.args[0] as i64) as f64).to_bits(), 0, 0)
        }),
    );
    for (name, op) in [
        ("$sSo9NSDecimala10FoundationE1doiyA2B_ABtFZ", '/'),
        ("$sSo9NSDecimala10FoundationE1moiyA2B_ABtFZ", '*'),
        ("$sSo9NSDecimala10FoundationE1poiyA2B_ABtFZ", '+'),
        ("$sSo9NSDecimala10FoundationE1soiyA2B_ABtFZ", '-'),
    ] {
        registry.register(
            name,
            stub_handler(move |a, _mem, _o| {
                let lhs = f64::from_bits(a.args[0]);
                let rhs = f64::from_bits(a.args[3]);
                let value = match op {
                    '/' => lhs / rhs,
                    '*' => lhs * rhs,
                    '+' => lhs + rhs,
                    _ => lhs - rhs,
                };
                StubOutcome::Return3(value.to_bits(), 0, 0)
            }),
        );
    }
    registry.register(
        "$sSo9NSDecimala10FoundationE2eeoiySbAB_ABtFZ",
        stub_handler(|a, _mem, _o| StubOutcome::Return((a.args[0] == a.args[3]) as u64)),
    );

    {
        let st = state.clone();
        registry.register(
            "$ss27_stringCompareWithSmolCheck__9expectingSbs11_StringGutsV_ADs01_G16ComparisonResultOtF",
            stub_handler(move |a, mem, _o| {
                let lhs = { let g = st.lock().unwrap(); g.strings.get(&a.args[0]).cloned().unwrap_or_else(|| decode_swift_string_pair(a.args[0], a.args[1], mem)) };
                let rhs = decode_swift_string_pair(a.args[2], a.args[3], mem);
                let cmp = lhs.cmp(&rhs);
                let result = matches!((a.args[4], cmp), (0, std::cmp::Ordering::Equal) | (1, std::cmp::Ordering::Less) | (2, std::cmp::Ordering::Greater));
                StubOutcome::Return(result as u64)
            }),
        );
    }
    {
        let st = state.clone();
        registry.register(
            "$sSS5countSivg",
            stub_handler(move |a, mem, _o| {
                let text = {
                    let g = st.lock().unwrap();
                    g.strings
                        .get(&a.args[0])
                        .cloned()
                        .unwrap_or_else(|| decode_swift_string_pair(a.args[0], a.args[1], mem))
                };
                StubOutcome::Return(text.chars().count() as u64)
            }),
        );
    }

    // ---- stack canary symbols (clang -fstack-protector) ------------------
    registry.register(
        "___stack_chk_guard",
        stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
    );
    registry.register(
        "__stack_chk_guard",
        stub_handler(|_a, _m, _o| StubOutcome::Return(0)),
    );
    registry.register(
        "___stack_chk_fail",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:framework] __stack_chk_fail reached call_site=0x{:x}",
                a.call_site
            );
            StubOutcome::Exit(134)
        }),
    );
    registry.register(
        "__stack_chk_fail",
        stub_handler(|a, _m, _o| {
            eprintln!(
                "[wineglass:framework] __stack_chk_fail reached call_site=0x{:x}",
                a.call_site
            );
            StubOutcome::Exit(134)
        }),
    );
}

/// Mask a possibly chained-encoded guest pointer to its vmaddr.
fn mask48(v: u64) -> u64 {
    v & 0x0000_FFFF_FFFF_FFFF
}

/// Parse a guest class_ro method list into (selector name, IMP addr) pairs.
/// Handles both absolute (24-byte) and relative-pointer (12-byte stride
/// fields are 32-bit relays in entsize-sized entries) method_t layouts by
/// validating the decoded selector string.
fn parse_guest_method_list(mem: &GuestMemory, ro: u64) -> Vec<(String, u64)> {
    let mut out = Vec::new();
    let Ok(bm_raw) = mem.read_u64(ro + 32) else {
        return out;
    };
    let bm = mask48(bm_raw) & !3u64;
    if bm == 0 {
        return out;
    }
    let Ok(hdr) = mem.read_bytes(bm, 8) else {
        return out;
    };
    let entsize_and_flags = u32::from_le_bytes(hdr[0..4].try_into().unwrap());
    let count = u32::from_le_bytes(hdr[4..8].try_into().unwrap()) as usize;
    let entsize = (entsize_and_flags & 0xFFFF) as u64;
    if std::env::var_os("WINEGLASS_MESSAGES").is_some() {
        eprintln!(
            "[wineglass:framework] parse_guest_method_list ro=0x{ro:x} bm=0x{bm:x} entsize_and_flags=0x{entsize_and_flags:x} entsize={entsize} count={count}"
        );
    }
    if count == 0 || count > 10000 || !(12..=24).contains(&entsize) {
        eprintln!(
            "[wineglass:framework] method list at 0x{bm:x}: suspicious entsize={entsize} count={count}, skipping"
        );
        return out;
    }
    let read_rel_or_abs = |field_addr: u64, mem: &GuestMemory| -> u64 {
        if entsize_and_flags & 0x80000000 == 0 {
            return mem.read_u64(field_addr).map(mask48).unwrap_or(0);
        }
        // Relative method list entries use signed field-relative offsets.
        if let Ok(b) = mem.read_bytes(field_addr, 4) {
            let rel = i32::from_le_bytes(b.try_into().unwrap()) as i64;
            let target = field_addr.wrapping_add(rel as u64);
            if target != 0 {
                return target;
            }
        }
        mem.read_u64(field_addr).map(mask48).unwrap_or(0)
    };
    for i in 0..count {
        let entry = bm + 8 + (i as u64) * entsize;
        let name_ptr = read_rel_or_abs(entry, mem);
        // A selref pointer can itself look like a short ASCII string.
        // Small-method flags determine whether to dereference its slot.
        let selector = if entsize_and_flags & 0xc000_0000 == 0x8000_0000 {
            mem.read_u64(name_ptr).map(mask48).unwrap_or(0)
        } else {
            name_ptr
        };
        let sel = mem.read_cstring(selector, 256).unwrap_or_default();
        if sel.is_empty() || !sel.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
            continue;
        }
        // imp is the third pointer-sized field (offset 16 absolute / 8 relative);
        // try the entsize-derived third field first, then absolute offset 16.
        let imp_field = if entsize >= 16 {
            entry + entsize - 8
        } else {
            entry + 8
        };
        let imp = read_rel_or_abs(imp_field, mem);
        if imp != 0 {
            out.push((sel, imp));
        }
    }
    out
}

/// Class name encoded in a data import symbol, e.g.
/// `_OBJC_CLASS_$_UIWindow` -> `UIWindow`,
/// `_OBJC_METACLASS_$_NSObject` -> `NSObject`.
fn class_name_from_data_symbol(sym: &str) -> Option<String> {
    for prefix in [
        "_OBJC_CLASS_$_",
        "__OBJC_CLASS_$_",
        "_OBJC_METACLASS_$_",
        "__OBJC_METACLASS_$_",
    ] {
        if let Some(rest) = sym.strip_prefix(prefix) {
            if !rest.is_empty() {
                return Some(rest.to_string());
            }
        }
    }
    None
}

/// Resolve a guest/opaque class value (registry handle, loader stub
/// address for a `_OBJC_CLASS_$_*` data symbol, or a guest class struct
/// address) to a class name.
fn resolve_class_name_from_value(
    objc: &ObjcRuntime,
    mem: &GuestMemory,
    addr_names: &std::collections::HashMap<u64, String>,
    v: u64,
) -> Option<String> {
    if let Some(n) = objc.class_name_for_handle(v) {
        return Some(n.to_string());
    }
    if let Some(sym) = addr_names.get(&v) {
        if let Some(n) = class_name_from_data_symbol(sym) {
            return Some(n);
        }
    }
    let (n, _) = guest_objc_class_name(mem, v);
    if !n.is_empty() {
        return Some(n);
    }
    None
}

fn install_trivial_swift_witnesses(mem: &mut GuestMemory, witnesses: u64) {
    let destroy = witnesses + 0x60;
    let get_enum_tag = witnesses + 0x64;
    let store_enum_tag = witnesses + 0x6c;
    let copy = witnesses + 0x70;
    for (offset, word) in [
        (0x60, 0xd65f_03c0),
        (0x64, 0xaa1f_03e0),
        (0x68, 0xd65f_03c0),
        (0x6c, 0xd65f_03c0),
        (0x70, 0xa940_4828),
        (0x74, 0xa900_4808),
        (0x78, 0xd65f_03c0),
    ] {
        mem.write_u32(witnesses + offset, word).unwrap();
    }
    for (offset, value) in [
        (0x08, destroy),
        (0x10, copy),
        (0x18, copy),
        (0x20, copy),
        (0x28, copy),
        (0x30, get_enum_tag),
        (0x38, store_enum_tag),
        (0x40, 16),
        (0x48, 16),
        (0x50, 7),
        (0x58, 0),
    ] {
        mem.write_u64(witnesses + offset, value).unwrap();
    }
}

fn format_swift_decimal(value: f64) -> String {
    if value == 0.0 {
        "0".to_string()
    } else if value.is_finite() && value.fract() == 0.0 && value.abs() <= 9_007_199_254_740_992.0 {
        format!("{value:.0}")
    } else {
        value.to_string()
    }
}

fn install_locale_metadata(mem: &mut GuestMemory) -> u64 {
    let metadata = wineglass_runtime::HEAP_BASE + wineglass_runtime::HEAP_SIZE - 0x3000;
    let witnesses = metadata + 0x1000;
    let code = metadata + 0x2000;
    let get_enum_tag = code;
    let store_enum_tag = code + 8;
    mem.write_u32(get_enum_tag, 0x3940_2000).unwrap();
    mem.write_u32(get_enum_tag + 4, 0xd65f_03c0).unwrap();
    mem.write_u32(store_enum_tag, 0x3900_2001).unwrap();
    mem.write_u32(store_enum_tag + 4, 0xd65f_03c0).unwrap();
    mem.write_u64(metadata - 8, witnesses).unwrap();
    mem.write_u64(witnesses + 0x30, get_enum_tag).unwrap();
    mem.write_u64(witnesses + 0x38, store_enum_tag).unwrap();
    mem.write_u64(witnesses + 0x40, 8).unwrap();
    mem.write_u64(witnesses + 0x48, 8).unwrap();
    mem.write_u64(witnesses + 0x50, 7).unwrap();
    mem.write_u64(witnesses + 0x58, 0).unwrap();
    metadata
}

fn append_to_swift_string(
    self_ptr: u64,
    suffix_x0: u64,
    suffix_x1: u64,
    state: &Arc<Mutex<FrameworkState>>,
    mem: &mut GuestMemory,
) {
    let self_text = decode_swift_string_pair(
        mem.read_u64(self_ptr).unwrap_or(0),
        mem.read_u64(self_ptr + 8).unwrap_or(0),
        mem,
    );
    let suffix = decode_swift_string_pair(suffix_x0, suffix_x1, mem);
    let result = format!("{self_text}{suffix}");
    let pair = if let Some(pair) = encode_swift_small_string(&result) {
        pair
    } else {
        let mut g = state.lock().unwrap();
        if g.guest_instance_bump == 0 {
            g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
        }
        let dst = g.guest_instance_bump;
        let alloc_size = (((result.len() as u64).max(16)) + 15) & !15u64;
        g.guest_instance_bump += alloc_size;
        let _ = mem.write_bytes(dst, result.as_bytes());
        (dst, result.len() as u64)
    };
    let _ = mem.write_u64(self_ptr, pair.0);
    let _ = mem.write_u64(self_ptr + 8, pair.1);
}

fn encode_swift_small_string(text: &str) -> Option<(u64, u64)> {
    if text.len() > 15 {
        return None;
    }
    let mut bytes = [0u8; 16];
    bytes[..text.len()].copy_from_slice(text.as_bytes());
    bytes[15] = 0xe0 | text.len() as u8;
    Some((
        u64::from_le_bytes(bytes[..8].try_into().unwrap()),
        u64::from_le_bytes(bytes[8..].try_into().unwrap()),
    ))
}

/// Decode a Swift String passed by value in a register pair: small-string
/// inline encoding (x0/x1 bytes, tag byte 0xF0|len at [15]) or heap
/// buffer pointer + count.
fn decode_swift_string_pair(x0: u64, x1: u64, mem: &GuestMemory) -> String {
    let bytes: Vec<u8> = x0
        .to_le_bytes()
        .iter()
        .chain(x1.to_le_bytes().iter())
        .copied()
        .collect();
    if bytes[15] & 0xF0 == 0xF0 || bytes[15] & 0xE0 == 0xA0 || bytes[15] & 0xE0 == 0xE0 {
        let len = (bytes[15] & 0x0F) as usize;
        return String::from_utf8_lossy(&bytes[..len.min(15)]).into_owned();
    }
    if x1 <= 1_000_000 {
        if let Ok(b) = mem.read_bytes(x0, x1 as usize) {
            return String::from_utf8_lossy(&b).into_owned();
        }
    }
    String::new()
}

/// Read (name, class_ro) for a guest ObjC class struct address:
/// `data` at class+32 (class_ro_t*), name char* at class_ro+24.
fn guest_objc_class_name(mem: &GuestMemory, class_addr: u64) -> (String, u64) {
    let Ok(data) = mem.read_u64(class_addr.wrapping_add(32)) else {
        return (String::new(), 0);
    };
    // objc_class.data carries low flag bits (FAST_DATA_MASK); clear them.
    let ro = mask48(data) & !3u64;
    if ro == 0 {
        return (String::new(), 0);
    }
    if let Ok(np) = mem.read_u64(ro + 24) {
        let s = mem.read_cstring(mask48(np), 256).unwrap_or_default();
        if !s.is_empty() && s.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
            return (s, ro);
        }
    }
    (String::new(), ro)
}

/// Fallback glyph for SF Symbols used by StandardCalculator when Apple's
/// proprietary SF Symbol font assets are not present.
pub fn sf_symbol_fallback_glyph(name: &str) -> &str {
    match name {
        "list.bullet" => "≡",
        "delete.left" => "⌫",
        "calculator" => "▦",
        other => other,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn small_method_list_flags_distinguish_direct_and_indirect_selectors() {
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(0x4000, 0x1000);
        let ro = 0x1000;
        let list = 0x1100;
        let entry = list + 8;
        let imp = 0x1700;
        let text = 0x4141u64;
        mem.write_u64(ro + 32, list).unwrap();
        mem.write_u32(list + 4, 1).unwrap();
        mem.write_u32(entry + 8, (imp - entry - 8) as u32).unwrap();
        mem.write_bytes(text, b"actualSelector:\0").unwrap();
        mem.write_u64(0x1200, text).unwrap();
        mem.write_u32(entry, (0x1200 - entry) as u32).unwrap();
        mem.write_u32(list, 0x8000000c).unwrap();
        assert_eq!(
            parse_guest_method_list(&mem, ro),
            vec![("actualSelector:".to_owned(), imp)]
        );
        mem.write_u32(list, 0xc000000c).unwrap();
        mem.write_u32(entry, (text - entry) as u32).unwrap();
        assert_eq!(
            parse_guest_method_list(&mem, ro),
            vec![("actualSelector:".to_owned(), imp)]
        );
    }

    #[test]
    fn absent_audio_components_report_failure_without_touching_outputs() {
        let mut registry = StubRegistry::with_builtins();
        install_framework_stubs(&mut registry, Arc::new(Mutex::new(FrameworkState::new())));
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_u64(0x1000, 73).unwrap();
        for name in ["_AudioComponentInstanceNew", "_AudioUnitInitialize"] {
            let result = registry.dispatch(name, [0, 0x1000, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem);
            assert_eq!(result, Some(StubOutcome::Return((-50i32) as u32 as u64)));
            assert_eq!(mem.read_u64(0x1000).unwrap(), 73);
        }
    }

    use super::*;
    use wineglass_runtime::{memory::GuestMemory, stubs::StubRegistry};

    #[test]
    fn foundation_guest_path_predicate_returns_real_boolean() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        let selector = state.lock().unwrap().objc.intern_selector("isAbsolutePath");
        for (text, want) in [
            ("assets/sprite.png", 0),
            ("./assets/sprite.png", 0),
            ("", 0),
            ("/app/assets/sprite.png", 1),
            ("~/Documents", 1),
            ("~guest", 1),
            ("C:\\assets\\sprite.png", 0),
            ("file:///app/assets", 0),
        ] {
            let object = state.lock().unwrap().ns_string(text.into());
            assert_eq!(
                reg.dispatch(
                    "objc_msgSend",
                    [object, selector, 0, 0, 0, 0, 0, 0],
                    0,
                    0,
                    0,
                    &mut mem
                ),
                Some(StubOutcome::Return(want)),
                "path {text:?}"
            );
        }
    }

    #[test]
    fn foundation_guest_bundle_and_file_manager_use_only_virtual_resources() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        let (
            nsbundle,
            main_bundle,
            resource,
            nsfile,
            default_manager,
            file_exists,
            name,
            ext,
            directory,
            outside,
        ) = {
            let mut s = state.lock().unwrap();
            s.container = Some(AppContainer {
                landscape: false,
                hidden: false,
                id: "org.example.assets".into(),
                root: "does-not-exist-on-host".into(),
                files: [("art/panel-hd.png".into(), Arc::new(vec![42]))]
                    .into_iter()
                    .collect(),
            });
            (
                s.objc.class_handle("NSBundle").unwrap(),
                s.objc.intern_selector("mainBundle"),
                s.objc
                    .intern_selector("pathForResource:ofType:inDirectory:"),
                s.objc.class_handle("NSFileManager").unwrap_or(0),
                s.objc.intern_selector("defaultManager"),
                s.objc.intern_selector("fileExistsAtPath:"),
                s.ns_string("panel-hd".into()),
                s.ns_string("png".into()),
                s.ns_string("art".into()),
                s.ns_string("../art".into()),
            )
        };
        let mut send = |receiver, selector, a, b, c| {
            reg.dispatch(
                "objc_msgSend",
                [receiver, selector, a, b, c, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap()
        };
        let StubOutcome::Return(bundle) = send(nsbundle, main_bundle, 0, 0, 0) else {
            panic!("no bundle");
        };
        let StubOutcome::Return(path) = send(bundle, resource, name, ext, directory) else {
            panic!("no resource path");
        };
        assert_eq!(
            state.lock().unwrap().get_string(path),
            Some("/app/art/panel-hd.png")
        );
        assert_eq!(
            send(bundle, resource, name, ext, outside),
            StubOutcome::Return(0)
        );
        assert_eq!(send(bundle, resource, name, ext, 0), StubOutcome::Return(0));
        let StubOutcome::Return(manager) = send(nsfile, default_manager, 0, 0, 0) else {
            panic!("no file manager");
        };
        assert_ne!(manager, 0);
        assert_eq!(
            send(nsfile, default_manager, 0, 0, 0),
            StubOutcome::Return(manager)
        );
        assert_eq!(
            send(manager, file_exists, path, 0, 0),
            StubOutcome::Return(1)
        );
        assert_eq!(
            send(manager, file_exists, outside, 0, 0),
            StubOutcome::Return(0)
        );
    }

    #[test]
    fn uikit_launch_trampoline_observes_only_a_real_delegate_return() {
        use wineglass_runtime::{CpuState, Machine};

        for returned in [Some(false), Some(true), None] {
            let mut framework = FrameworkState::new();
            let app = framework.shared_uikit_application();
            let window = framework.objc.alloc_object("UIWindow");
            framework.key_window = Some(window);
            let delegate = 0x1100;
            framework
                .objc
                .alloc_object_at(delegate, "FixtureReturnProbeDelegate");

            let mut memory = GuestMemory::new();
            memory.map_region(0x1000, 0x2000);
            let imp = 0x1800;
            let words = [
                0xf900_0402, // str x2, [x0, #8]
                0xf900_0803, // str x3, [x0, #16]
                match returned {
                    Some(true) => 0x5280_0020,  // mov w0, #1
                    Some(false) => 0x5280_0000, // mov w0, #0
                    None => 0xf940_0080,        // ldr x0, [x4] (unmapped before RET)
                },
                0xd65f_03c0, // ret
            ];
            for (index, word) in words.into_iter().enumerate() {
                memory.write_u32(imp + index as u64 * 4, word).unwrap();
            }
            let entry = framework.uikit_launch_delegate_entry(
                &mut memory,
                app,
                delegate,
                UIKitLaunchReturn::Bool,
                imp,
            );
            assert_ne!(entry, imp);
            let mut machine = Machine::new(
                CpuState::new(0x1900, 0x2800),
                memory,
                StubRegistry::new(),
                Vec::new(),
            );
            let result = machine.call_guest_callback(entry, &[delegate, 0x55, app, 0x77], &[], 32);
            assert_eq!(result.ok(), returned.map(i64::from));
            assert_eq!(machine.memory.read_u64(delegate + 8).unwrap(), app);
            assert_eq!(machine.memory.read_u64(delegate + 16).unwrap(), 0x77);
            // The caller can change its register result after UIKitMain. It
            // must not change the recorded evidence of the delegate's return.
            machine.cpu.x[0] = 0xdead_beef;
            assert_eq!(
                framework.observe_uikit_launch_return(&mut machine.memory),
                returned == Some(true)
            );
            assert!(!machine.memory.is_mapped(entry, 64));
            assert!(!framework.observe_uikit_launch_return(&mut machine.memory));
        }
    }

    #[test]
    fn nsstring_utf8_retains_bytes_independently_of_instance_heap() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(wineglass_runtime::HEAP_BASE, 0x10_0000);
        let (first, second, sel, limit) = {
            let mut s = state.lock().unwrap();
            let limit = wineglass_runtime::HEAP_BASE + 0x10_0000 - 8;
            s.guest_instance_bump = limit;
            (
                s.ns_string("é-animation".into()),
                s.ns_string("é-animation".into()),
                s.objc.intern_selector("UTF8String"),
                limit,
            )
        };
        let get = |reg: &mut StubRegistry, mem: &mut GuestMemory, obj| match reg.dispatch(
            "objc_msgSend",
            [obj, sel, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            mem,
        ) {
            Some(StubOutcome::Return(ptr)) => ptr,
            other => panic!("unexpected UTF8String: {other:?}"),
        };
        let ptr = get(&mut reg, &mut mem, first);
        assert_ne!(ptr, 0);
        assert_eq!(mem.read_cstring(ptr, 40).unwrap(), "é-animation");
        assert_eq!(get(&mut reg, &mut mem, first), ptr);
        assert_eq!(get(&mut reg, &mut mem, second), ptr);
        assert_eq!(state.lock().unwrap().guest_instance_bump, limit);
    }
    #[test]
    fn nsstring_c_string_using_encoding_answers_utf8_and_refuses_others() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(wineglass_runtime::HEAP_BASE, 0x10_0000);
        let (text, sel, delete_backward) = {
            let mut s = state.lock().unwrap();
            (
                s.ns_string("typed".into()),
                s.objc.intern_selector("cStringUsingEncoding:"),
                s.objc.intern_selector("deleteBackward"),
            )
        };
        let ask = |reg: &mut StubRegistry, mem: &mut GuestMemory, encoding: u64| match reg.dispatch(
            "objc_msgSend",
            [text, sel, encoding, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            mem,
        ) {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("unexpected cStringUsingEncoding: {other:?}"),
        };
        // UTF-8 is what a game's text input converts with, and ASCII passes
        // through unchanged. Both must produce readable bytes.
        for encoding in [4, 1] {
            let ptr = ask(&mut reg, &mut mem, encoding);
            assert_ne!(ptr, 0);
            assert_eq!(mem.read_cstring(ptr, 40).unwrap(), "typed");
        }
        // An encoding we cannot represent is nil, not a bogus pointer.
        assert_eq!(ask(&mut reg, &mut mem, 2), 0);
        assert!(delete_backward != 0);
    }

    #[test]
    fn guest_super_init_with_frame_preserves_drawable_bounds_and_scale() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut m = GuestMemory::new();
        m.map_region(0x1000, 0x1000);
        let (obj, superclass, init, bounds, get_scale, set_scale, screen, scale) = {
            let mut s = state.lock().unwrap();
            s.objc
                .register_class("TestDrawableView", Some("UIView"), vec![]);
            (
                s.objc.alloc_object("TestDrawableView"),
                s.objc.class_handle("UIView").unwrap(),
                s.objc.intern_selector("initWithFrame:"),
                s.objc.intern_selector("bounds"),
                s.objc.intern_selector("contentScaleFactor"),
                s.objc.intern_selector("setContentScaleFactor:"),
                s.objc.alloc_object("UIScreen"),
                s.objc.intern_selector("scale"),
            )
        };
        m.write_u64(0x1000, obj).unwrap();
        m.write_u64(0x1008, superclass).unwrap();
        let send = |r: &mut StubRegistry, m: &mut GuestMemory, sym, recv, sel, fp| {
            r.dispatch_fp(sym, [recv, sel, 0, 0, 0, 0, 0, 0], fp, 0, 0, 0, [0; 31], m)
                .unwrap()
        };
        assert_eq!(
            send(
                &mut reg,
                &mut m,
                "objc_msgSendSuper2",
                0x1000,
                init,
                [
                    10f64.to_bits(),
                    20f64.to_bits(),
                    844f64.to_bits(),
                    390f64.to_bits(),
                    0,
                    0,
                    0,
                    0
                ]
            ),
            StubOutcome::Return(obj)
        );
        assert_eq!(
            send(&mut reg, &mut m, "objc_msgSend", obj, bounds, [0; 8]),
            StubOutcome::ReturnRect([0, 0, 844f64.to_bits(), 390f64.to_bits()])
        );
        assert_eq!(
            send(&mut reg, &mut m, "objc_msgSend", obj, get_scale, [0; 8]),
            StubOutcome::ReturnFloat(1f64.to_bits())
        );
        send(
            &mut reg,
            &mut m,
            "objc_msgSend",
            obj,
            set_scale,
            [2f64.to_bits(), 0, 0, 0, 0, 0, 0, 0],
        );
        assert_eq!(
            send(&mut reg, &mut m, "objc_msgSend", obj, get_scale, [0; 8]),
            StubOutcome::ReturnFloat(2f64.to_bits())
        );
        assert_eq!(
            send(&mut reg, &mut m, "objc_msgSend", screen, scale, [0; 8]),
            StubOutcome::ReturnFloat(1f64.to_bits())
        );
    }

    #[test]
    fn display_link_factory_and_run_loop_schedule_the_guest_selector() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        let send = |reg: &mut StubRegistry, mem: &mut GuestMemory, args| {
            reg.dispatch("objc_msgSend", args, 0, 0, 0, mem).unwrap()
        };
        let alloc = {
            let mut s = state.lock().unwrap();
            let class = s
                .objc
                .register_class("TestAnimator", Some("NSObject"), vec![]);
            let fire = s.objc.intern_selector("tick:");
            s.objc.add_method(class, fire, 0x1700);
            let target = s.objc.alloc_object("TestAnimator");
            [
                // Missing classes become 0 so the initial test can fail on the public API.
                s.objc.class_handle("CADisplayLink").unwrap_or(0),
                s.objc.intern_selector("displayLinkWithTarget:selector:"),
                target,
                fire,
                0,
                0,
                0,
                0,
            ]
        };
        let link = match send(&mut reg, &mut mem, alloc) {
            StubOutcome::Return(id) if id != 0 => id,
            out => panic!("display-link factory did not return an object: {out:?}"),
        };
        let args = {
            let mut s = state.lock().unwrap();
            [
                s.objc.class_handle("NSRunLoop").unwrap(),
                s.objc.intern_selector("currentRunLoop"),
                0,
                0,
                0,
                0,
                0,
                0,
            ]
        };
        let StubOutcome::Return(loop_id) = send(&mut reg, &mut mem, args) else {
            panic!("no run loop");
        };
        assert_ne!(loop_id, 0);
        let add = state
            .lock()
            .unwrap()
            .objc
            .intern_selector("addToRunLoop:forMode:");
        assert_eq!(
            send(&mut reg, &mut mem, [link, add, loop_id, 0, 0, 0, 0, 0]),
            StubOutcome::Return(0)
        );
        let timestamp = state.lock().unwrap().objc.intern_selector("timestamp");
        assert_eq!(
            send(&mut reg, &mut mem, [link, timestamp, 0, 0, 0, 0, 0, 0]),
            StubOutcome::ReturnFloat(0.0f64.to_bits())
        );
    }

    #[test]
    fn ns_class_from_string_resolves_guest_and_foundation_classes() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        let foundation;
        let known;
        {
            let mut s = state.lock().unwrap();
            s.guest_classes
                .insert("TestDisplayController".to_owned(), 0x1700);
            let nsstring = s.objc.alloc_object("NSString");
            s.strings.insert(nsstring, "NSString".to_owned());
            foundation = s.objc.class_handle("NSString").unwrap();
            known = nsstring;
        }
        mem.write_u64(0x1100 + 16, 0x1200).unwrap();
        mem.write_u64(0x1100 + 24, 21).unwrap();
        mem.write_bytes(0x1200, b"TestDisplayController\0").unwrap();
        mem.write_u64(0x1300 + 16, 0x1400).unwrap();
        mem.write_u64(0x1300 + 24, 15).unwrap();
        mem.write_bytes(0x1400, b"UnknownTestType\0").unwrap();
        for (arg, want) in [(0x1100, 0x1700), (known, foundation), (0x1300, 0), (0, 0)] {
            assert_eq!(
                reg.dispatch(
                    "_NSClassFromString",
                    [arg, 0, 0, 0, 0, 0, 0, 0],
                    0,
                    0,
                    0,
                    &mut mem
                ),
                Some(StubOutcome::Return(want))
            );
        }
    }

    #[test]
    fn guest_class_new_allocates_instance_storage_and_dispatches_init() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.map_region(wineglass_runtime::HEAP_BASE, 0x10_000);
        mem.write_u64(0x1100 + 32, 0x1200).unwrap();
        mem.write_u32(0x1200 + 8, 64).unwrap();
        mem.write_u64(0x1200 + 24, 0x1400).unwrap();
        mem.write_u64(0x1200 + 32, 0x1500).unwrap();
        mem.write_bytes(0x1400, b"TestSceneController\0").unwrap();
        mem.write_u32(0x1500, 24).unwrap();
        mem.write_u32(0x1504, 1).unwrap();
        mem.write_u64(0x1508, 0x1600).unwrap();
        mem.write_u64(0x1518, 0x1700).unwrap();
        mem.write_bytes(0x1600, b"init\0").unwrap();
        mem.write_bytes(0x1610, b"new\0").unwrap();
        state
            .lock()
            .unwrap()
            .guest_classes
            .insert("TestSceneController".into(), 0x1100);
        let outcome = reg.dispatch(
            "objc_msgSend",
            [0x1100, 0x1610, 0, 0, 0, 0, 0, 0],
            0,
            0,
            0,
            &mut mem,
        );
        let Some(StubOutcome::CallGuestWithArgs(imp, args)) = outcome else {
            panic!("new didn't invoke the guest initializer: {outcome:?}");
        };
        assert_eq!(imp, 0x1700);
        assert_eq!(mem.read_u64(args[0]).unwrap(), 0x1100);
        assert_eq!(mem.read_bytes(args[0] + 8, 56).unwrap(), [0; 56]);
        let s = state.lock().unwrap();
        assert_eq!(s.objc.object_class(args[0]), Some("TestSceneController"));
        assert_eq!(s.objc.selector_name(args[1]), Some("init"));
    }

    #[test]
    fn nslog_stub_records_message() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"hello log\0").unwrap();
        let out = reg
            .dispatch("_NSLog", [0x1000, 0, 0, 0, 0, 0, 0, 0], 0, 0, 0, &mut mem)
            .unwrap();
        assert_eq!(out, StubOutcome::Return(0));
        let g = state.lock().unwrap();
        assert_eq!(g.last_nslog.as_deref(), Some("[NSLog] hello log"));
    }

    #[test]
    fn objc_get_class_roundtrip() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state.clone());
        let mut mem = GuestMemory::new();
        mem.map_region(0x1000, 0x1000);
        mem.write_bytes(0x1000, b"UILabel\0").unwrap();
        let out = reg
            .dispatch(
                "objc_getClass",
                [0x1000, 0, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem,
            )
            .unwrap();
        assert!(matches!(out, StubOutcome::Return(v) if v != 0));
    }

    #[test]
    fn stack_view_and_constraints_compute_frames() {
        let mut st = FrameworkState::new();
        let stack = st.objc.alloc_object("UIStackView");
        {
            let sv = st.ensure_view(stack).unwrap();
            sv.frame = Rect {
                x: 16.0,
                y: 400.0,
                width: 358.0,
                height: 80.0,
            };
            sv.stack_axis = 0; // horizontal
            sv.stack_spacing = 10.0;
        }
        let mut btns = Vec::new();
        for _ in 0..4 {
            let b = st.objc.alloc_object("UIButton");
            st.ensure_view(b);
            st.views.get_mut(&stack).unwrap().arranged_subviews.push(b);
            st.views.get_mut(&stack).unwrap().subviews.push(b);
            btns.push(b);
        }
        st.solve_layout();
        // (358 - 3*10) / 4 = 82.0 width each
        assert!((st.views[&btns[0]].frame.width - 82.0).abs() < 0.01);
        assert!((st.views[&btns[1]].frame.x - 92.0).abs() < 0.01);
        assert!((st.views[&btns[3]].frame.x - 276.0).abs() < 0.01);
        assert_eq!(sf_symbol_fallback_glyph("delete.left"), "⌫");
        assert_eq!(sf_symbol_fallback_glyph("list.bullet"), "≡");
    }

    #[test]
    fn swift_runtime_arc_and_once_stubs() {
        let state = Arc::new(Mutex::new(FrameworkState::new()));
        let mut reg = StubRegistry::with_builtins();
        install_framework_stubs(&mut reg, state);
        let mut mem = GuestMemory::new();
        mem.map_region(0x2000, 0x1000);
        assert_eq!(
            reg.dispatch(
                "swift_retain",
                [0xDEAD, 0, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem
            ),
            Some(StubOutcome::Return(0xDEAD))
        );
        assert_eq!(
            reg.dispatch(
                "swift_release",
                [0xDEAD, 0, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem
            ),
            Some(StubOutcome::Return(0))
        );
        assert_eq!(
            reg.dispatch(
                "swift_once",
                [0x2000, 0x1_0000_4000, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem
            ),
            Some(StubOutcome::CallGuest(0x1_0000_4000))
        );
        // Second call sees token != 0 and skips initializer.
        assert_eq!(
            reg.dispatch(
                "swift_once",
                [0x2000, 0x1_0000_4000, 0, 0, 0, 0, 0, 0],
                0,
                0,
                0,
                &mut mem
            ),
            Some(StubOutcome::Return(0))
        );
    }
}

/// Clear process-wide module registries (keyed by guest object id) at the
/// start of a real guest session, since object ids are recycled between
/// sessions. Callers that construct `FrameworkState` for tests must not call
/// this from `FrameworkState::new` (see the note there).
pub fn reset_session_module_state() {
    foundation_nsrecursivelock::reset();
    foundation_nscondition::reset();
    foundation_nsthread_detachnewthread::reset();
    foundation_nsshadow::reset();
    foundation_nssortdescriptor::reset();
    foundation_nsmeasurement::reset();
    uikit_calayer_geometry::reset();
    uikit_uipagecontrol::reset();
    uikit_uisegmentedcontrol::reset();
    uikit_uiscreen_brightness::reset();
    uikit_uigesturerecognizer_long_press::reset();
    uikit_uipasteboard_strings::reset();
    uikit_uiscrollview_contentoffset::reset();
    uikit_uiscrollview_zoom::reset();
    foundation_nscharacterset::reset();
}

/// Bind an optional surface-compatible Vulkan producer only to the live guest worker.
pub fn set_live_resident_gpu(
    presenter: Option<std::sync::Arc<wineglass_graphics::resident_present::SharedPresentGpu>>,
) {
    gles::set_live_resident_gpu(presenter);
}
