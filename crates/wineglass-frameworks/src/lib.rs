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
    Label,
    Button,
}

#[derive(Debug, Clone)]
pub struct ViewState {
    pub id: u64,
    pub kind: ViewKind,
    pub frame: Rect,
    pub background: ColorRgba,
    pub corner_radius: f32,
    pub text: String,
    pub font_size: f32,
    pub text_color: ColorRgba,
    pub align: TextAlign,
    pub tag: i64,
    pub subviews: Vec<u64>,
    pub target: u64,
    pub action_sel: u64,
    pub action_imp: u64,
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
            corner_radius: 0.0,
            text: String::new(),
            font_size: 17.0,
            text_color: ColorRgba(1.0, 1.0, 1.0, 1.0),
            align: if matches!(kind, ViewKind::Button) {
                TextAlign::Center
            } else {
                TextAlign::Left
            },
            tag: 0,
            subviews: Vec::new(),
            target: 0,
            action_sel: 0,
            action_imp: 0,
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
    /// `CALayer` object id -> owning `UIView` object id.
    pub layers: HashMap<u64, u64>,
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

    fn build_node(
        &self,
        id: u64,
        actions: &mut HashMap<String, ButtonAction>,
    ) -> Option<SceneNode> {
        let v = self.views.get(&id)?;
        match v.kind {
            ViewKind::Window | ViewKind::View => {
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
                Some(SceneNode::Button {
                    frame: v.frame,
                    title: v.text.clone(),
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

    fn resolve_string_arg(&self, ptr_or_nsstring: u64, mem: &wineglass_runtime::GuestMemory) -> String {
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
        registry.register(sym, stub_handler(|a, _m, _o| StubOutcome::Return(a.args[0])));
    }
    registry.register("objc_release", stub_handler(|_a, _m, _o| StubOutcome::Return(0)));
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
                if let Some(cls_name) = g.objc.class_name_for_handle(receiver).map(|s| s.to_string())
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
                            return StubOutcome::Return(g.alloc_color(ColorRgba(0.0, 0.0, 0.0, 1.0)));
                        }
                        "whiteColor" => {
                            return StubOutcome::Return(g.alloc_color(ColorRgba(1.0, 1.0, 1.0, 1.0)));
                        }
                        "orangeColor" => {
                            return StubOutcome::Return(
                                g.alloc_color(ColorRgba(1.0, 159.0 / 255.0, 10.0 / 255.0, 1.0)),
                            );
                        }
                        "darkGrayColor" => {
                            return StubOutcome::Return(
                                g.alloc_color(ColorRgba(51.0 / 255.0, 51.0 / 255.0, 51.0 / 255.0, 1.0)),
                            );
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
                            return StubOutcome::Return(g.alloc_color(ColorRgba(0.0, 0.0, 0.0, 0.0)));
                        }
                        "colorWithRed:green:blue:alpha:" => {
                            let r = f64::from_bits(a.fp[0]) as f32;
                            let gr = f64::from_bits(a.fp[1]) as f32;
                            let b = f64::from_bits(a.fp[2]) as f32;
                            let al = f64::from_bits(a.fp[3]) as f32;
                            return StubOutcome::Return(g.alloc_color(ColorRgba(r, gr, b, al)));
                        }
                        "systemFontOfSize:" => {
                            let sz = f64::from_bits(a.fp[0]) as f32;
                            let obj = g.objc.alloc_object("UIFont");
                            g.fonts.insert(obj, sz.max(6.0));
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
                        if let Some(&sz) = g.fonts.get(&a.args[2]) {
                            if let Some(v) = g.ensure_view(receiver) {
                                v.font_size = sz;
                            }
                        }
                        StubOutcome::Return(0)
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
                        let len = g.strings.get(&receiver).map(|s| s.len()).unwrap_or(0);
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
}
