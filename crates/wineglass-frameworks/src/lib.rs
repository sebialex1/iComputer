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

mod bitmap;
mod gles;
mod streams;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wineglass_graphics::{ColorRgba, Rect, SceneNode, TextAlign};
use wineglass_objc::ObjcRuntime;
use wineglass_runtime::memory::GuestMemory;
use wineglass_runtime::stubs::{stub_handler, StubOutcome, StubRegistry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ViewKind {
    Window,
    View,
    StackView,
    Label,
    Button,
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
    pub files: std::collections::BTreeMap<String, Vec<u8>>,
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
    pub container: Option<AppContainer>,
    pub objc: ObjcRuntime,
    pub log: Vec<String>,
    pub app_launched: bool,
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
    /// `NSDate` object id -> Unix timestamp seconds (f64).
    pub dates: HashMap<u64, f64>,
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
    /// `NSError` object id -> (code, description).
    pub errors: HashMap<u64, (i64, String)>,
    pub battery_monitoring_enabled: bool,
    pub network_policy: wineglass_host::NetworkPolicy,
    pub views: HashMap<u64, ViewState>,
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
    pub gl: HashMap<u64, gles::Context>,
    pub destructors: Vec<(u64, u64, u64)>,
    pub guest_classes: HashMap<String, u64>,
}

impl FrameworkState {
    pub fn new() -> Self {
        Self {
            objc: ObjcRuntime::new(),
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
        } else if self.objc.is_subclass_of(&cls, "UIView") {
            ViewKind::View
        } else {
            return None;
        };
        self.views.insert(id, ViewState::new(id, kind));
        self.views.get_mut(&id)
    }

    /// Compile the live UIKit view hierarchy into a retained `SceneNode` tree
    /// plus a map of button action IDs to real guest ARM64 callbacks.
    pub fn screen(&self) -> (f32, f32) {
        if self.landscape {
            (844., 390.)
        } else {
            (390., 844.)
        }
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
pub fn install_framework_stubs(registry: &mut StubRegistry, state: Arc<Mutex<FrameworkState>>) {
    streams::install(registry, state.clone());
    bitmap::install(registry, state.clone());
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
                                let app=g.objc.alloc_object("UIApplication");
                                let obj=wineglass_runtime::HEAP_BASE+0x1000;
                                g.objc.alloc_object_at(obj,&name);
                                let _=mem.write_u64(obj,class);
                                eprintln!("[wineglass:objc] calling {name} {selector} at {imp:#x}");
                                return StubOutcome::CallGuestWithArgs(imp,[obj,sid,app,0,0,0,0,0]);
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
                // Guest instances need storage for directly accessed ivars.
                let class=g.guest_classes.get(&cls_name).copied();
                let mut size=512;
                if let Some(ptr)=class.filter(|_|!cls_name.starts_with("_TtC")){
                    let (_,ro)=guest_objc_class_name(mem,ptr);
                    let parent=mem.read_u64(ptr+8).ok().and_then(|v|
                        resolve_class_name_from_value(&g.objc,mem,&a.addr_names,mask48(v)));
                    let handle=g.objc.register_class(&cls_name,parent.as_deref(),vec![]);
                    g.class_metadata.insert(ptr,cls_name.clone());
                    for (sel,imp) in parse_guest_method_list(mem,ro){
                        let sid=g.objc.intern_selector(&sel);
                        g.objc.add_method(handle,sid,imp);
                    }
                    size=size.max(mem.read_u32(ro+8).unwrap_or(0) as usize);
                }
                let obj = if class.is_some() || cls_name.starts_with("_TtC") {
                    if g.guest_instance_bump == 0 {
                        g.guest_instance_bump = wineglass_runtime::HEAP_BASE + 0x2000;
                    }
                    let addr = g.guest_instance_bump;
                    if size>1024*1024 || mem.write_bytes(addr,&vec![0;size]).is_err(){return StubOutcome::Return(0)}
                    g.guest_instance_bump += (size as u64+15)&!15;
                    if let Some(ptr)=class{let _=mem.write_u64(addr,ptr);}
                    let _ = g.objc.alloc_object_at(addr, &cls_name);
                    addr
                } else {
                    g.objc.alloc_object(&cls_name)
                };
                let _ = g.ensure_view(obj);
                if g.objc.is_subclass_of(&cls_name, "UIViewController") {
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
                                eprintln!("[wineglass:objc] calling +[{cls_name} {sel_name}] at {imp:#x}");
                                return StubOutcome::CallGuest(imp);
                            }
                        }
                    }
                    match sel_name.as_str() {
                        "alloc" => {
                            let obj = g.objc.alloc_object(&cls_name);
                            let _ = g.ensure_view(obj);
                            if g.objc.is_subclass_of(&cls_name, "UIViewController") {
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
                            return StubOutcome::Return(obj);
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
                            let value=g.container.as_ref().and_then(|c|c.files.get(name)).and_then(|d|plist::Value::from_reader(std::io::Cursor::new(d)).ok());
                            eprintln!("[bundle] plist {name:?} loaded={}",value.is_some());
                            return StubOutcome::Return(value.map_or(0,|v|g.plist_object(&v)));
                        }
                        "dataWithBytes:length:"=>{
                            if a.args[3]>64*1024*1024{return StubOutcome::Return(0)}
                            let Ok(data)=mem.read_bytes(a.args[2],a.args[3]as usize)else{return StubOutcome::Return(0)};
                            let obj=g.objc.alloc_object("NSData");
                            g.data_blobs.insert(obj,data);
                            return StubOutcome::Return(obj);
                        }
                        "imageWithData:"=>{
                            let Some(img)=g.data_blobs.get(&a.args[2]).and_then(|b|bitmap::decode(b))else{return StubOutcome::Return(0)};
                            eprintln!("[wineglass:image] decoded {}x{}",img.width(),img.height());
                            let obj=g.objc.alloc_object("UIImage");
                            g.decoded.insert(obj,Arc::new(img));
                            return StubOutcome::Return(obj);
                        }
                        "dataWithContentsOfFile:" => {
                            let path=g.resolve_string_arg(a.args[2],mem);
                            let data=g.container.as_ref().and_then(|c| match path.strip_prefix("/app/"){
                                Some(rel)=>c.files.get(rel).cloned(),
                                None=>std::fs::read(c.file(&path)?).ok()
                            });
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
                        "requestWithURL:" => {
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
                        "sharedApplication" => {
                            let app = g.objc.alloc_object("UIApplication");
                            return StubOutcome::Return(app);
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

                // Built-in UIKit / Foundation instance methods.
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
                    "presentRenderbuffer:" if receiver==g.current_context=>{
                        let screen=g.screen();
                        g.gl.entry(receiver).or_default().present(screen);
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
                        let mut data=g.strings[&receiver].as_bytes().to_vec();
                        data.push(0);
                        let ptr=g.guest_instance_bump.max(wineglass_runtime::HEAP_BASE+0x20000);
                        let next=ptr+((data.len() as u64+15)&!15);
                        if next>wineglass_runtime::HEAP_BASE+0x10_0000 || mem.write_bytes(ptr,&data).is_err(){return StubOutcome::Return(0)}
                        g.guest_instance_bump=next;
                        StubOutcome::Return(ptr)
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
                    "writeToFile:atomically:" if g.data_blobs.contains_key(&receiver) && a.args[3]==0 => {
                        let path=g.resolve_string_arg(a.args[2],mem);
                        let ok=g.container.as_ref().and_then(|c|c.file(&path)).is_some_and(|p|std::fs::write(p,&g.data_blobs[&receiver]).is_ok());
                        StubOutcome::Return(ok as u64)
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
                        let rect = Rect {
                            x: f64::from_bits(a.fp[0]) as f32,
                            y: f64::from_bits(a.fp[1]) as f32,
                            width: f64::from_bits(a.fp[2]) as f32,
                            height: f64::from_bits(a.fp[3]) as f32,
                        };
                        if let Some(v) = g.ensure_view(receiver) {
                            v.frame = rect;
                        }
                        StubOutcome::Return(receiver)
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
                    "resume" => {
                        let policy = g.network_policy;
                        let maybe_req =
                            g.tasks.get(&receiver).and_then(|(r, _, _, _, cancelled)| {
                                if *cancelled {
                                    None
                                } else {
                                    Some(r.clone())
                                }
                            });
                        if let Some(req) = maybe_req {
                            match wineglass_host::net::execute_http(&req, policy) {
                                Ok(resp) => {
                                    let rid = g.objc.alloc_object("NSHTTPURLResponse");
                                    g.responses.insert(rid, (resp.status_code, resp.headers));
                                    let did = g.objc.alloc_object("NSData");
                                    g.data_blobs.insert(did, resp.body);
                                    if let Some(entry) = g.tasks.get_mut(&receiver) {
                                        entry.1 = rid;
                                        entry.2 = did;
                                        entry.3 = 0;
                                    }
                                }
                                Err(e) => {
                                    let eid = g.objc.alloc_object("NSError");
                                    g.errors.insert(eid, (-1, e.to_string()));
                                    if let Some(entry) = g.tasks.get_mut(&receiver) {
                                        entry.1 = 0;
                                        entry.2 = 0;
                                        entry.3 = eid;
                                    }
                                }
                            }
                        }
                        StubOutcome::Return(0)
                    }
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
                        StubOutcome::Return(res)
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
                    let app = g.objc.alloc_object("UIApplication");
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
                {
                    let mut g = st.lock().unwrap();
                    g.objc.alloc_object_at(self_ptr, &delegate_name);
                }
                eprintln!(
                    "[wineglass:framework] calling guest IMP application:didFinishLaunchingWithOptions: at 0x{imp:x} self=0x{self_ptr:x} app=0x{app_id:x}"
                );
                StubOutcome::CallGuestWithArgs(
                    imp,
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
    eprintln!(
        "[wineglass:framework] parse_guest_method_list ro=0x{ro:x} bm=0x{bm:x} entsize_and_flags=0x{entsize_and_flags:x} entsize={entsize} count={count}"
    );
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
        let mut sel = mem.read_cstring(name_ptr, 256).unwrap_or_default();
        if sel.is_empty() || !sel.chars().all(|c| c.is_ascii_graphic() || c == ' ') {
            // Swift relative method lists point the name field at a
            // selector-reference slot in __DATA; dereference it once.
            if let Ok(slot) = mem.read_u64(name_ptr) {
                sel = mem.read_cstring(mask48(slot), 256).unwrap_or_default();
            }
        }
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
    use super::*;
    use wineglass_runtime::{memory::GuestMemory, stubs::StubRegistry};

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
