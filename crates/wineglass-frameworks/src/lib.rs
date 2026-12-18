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

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use wineglass_graphics::{ColorRgba, Rect, SceneNode, TextAlign};
use wineglass_objc::ObjcRuntime;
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

#[derive(Debug, Default, Clone)]
pub struct FrameworkState {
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
}

impl FrameworkState {
    pub fn new() -> Self {
        Self {
            objc: ObjcRuntime::new(),
            ..Default::default()
        }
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
    pub fn to_scene_and_actions(&self) -> Option<(SceneNode, HashMap<String, ButtonAction>)> {
        let win_id = self.key_window?;
        let mut actions = HashMap::new();
        let root = self.build_node(win_id, &mut actions)?;
        Some((root, actions))
    }

    /// Apply active `NSLayoutConstraint` entries (constant and anchor-relative)
    /// and distribute `UIStackView` arranged subviews so real frames are computed.
    pub fn solve_layout(&mut self) {
        const SAFE_TOP: f32 = 47.0;
        const SAFE_BOTTOM: f32 = 34.0;

        let active: Vec<LayoutConstraintInfo> = self
            .constraints
            .values()
            .copied()
            .filter(|c| c.active)
            .collect();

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
                        let inset_top = if sec.is_safe_area { SAFE_TOP } else { 0.0 };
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
                        if rhs > f.x {
                            f.width = rhs - f.x;
                        }
                    }
                    LayoutAnchorAttr::Top => f.y = rhs,
                    LayoutAnchorAttr::Bottom => {
                        if f.height > 0.0 {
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
        for sid in stack_ids {
            let (frame, axis, spacing, children) = {
                let sv = &self.views[&sid];
                (
                    sv.frame,
                    sv.stack_axis,
                    sv.stack_spacing,
                    sv.arranged_subviews.clone(),
                )
            };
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
            stub_handler(move |a, _mem, _out| {
                eprintln!(
                    "[wineglass:framework] UIApplicationMain(argc={}, argv=0x{:x}, principal=0x{:x}, delegate=0x{:x}) — launching live UIKit scene loop",
                    a.args[0], a.args[1], a.args[2], a.args[3]
                );
                let mut g = st.lock().unwrap();
                g.app_launched = true;
                g.launched_with_args = a.args.to_vec();
                g.log.push("UIApplicationMain".to_string());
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
    registry.register(
        "objc_storeStrong",
        stub_handler(|a, mem, _o| {
            let _ = mem.write_u64(a.args[0], a.args[1]);
            StubOutcome::Return(0)
        }),
    );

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

                if receiver == 0 {
                    return StubOutcome::Return(0);
                }

                // Is the receiver a Class handle?
                if let Some(cls_name) = g
                    .objc
                    .class_name_for_handle(receiver)
                    .map(|s| s.to_string())
                {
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
                            return StubOutcome::Return(obj);
                        }
                        "mainScreen" => {
                            let scr = g.objc.alloc_object("UIScreen");
                            return StubOutcome::Return(scr);
                        }
                        "activateConstraints:" => {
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
                    "init" | "retain" | "autorelease" => StubOutcome::Return(receiver),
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
                        StubOutcome::Return(0)
                    }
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
