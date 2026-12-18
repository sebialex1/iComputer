//! Objective-C runtime skeleton: class/selector registry and message-dispatch
//! bookkeeping. Phase 1 does not execute real ObjC code; it provides the
//! registry the framework stubs (`objc_getClass`, `sel_registerName`,
//! `objc_msgSend`, …) resolve against, with explicit logging.

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassInfo {
    pub name: String,
    pub superclass: Option<String>,
    pub methods: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjcObject {
    pub id: u64,
    pub class_name: String,
}

#[derive(Debug, Default, Clone)]
pub struct ObjcRuntime {
    classes: HashMap<String, ClassInfo>,
    selectors: HashMap<String, u64>,
    selector_names: HashMap<u64, String>,
    next_selector: u64,
    objects: HashMap<u64, ObjcObject>,
    next_object: u64,
    pub dispatch_log: Vec<String>,
}

impl ObjcRuntime {
    pub fn new() -> Self {
        let mut r = Self {
            next_selector: 0x1000,
            next_object: 0x2000,
            ..Default::default()
        };
        // Seed the small set of classes phase 1 stubs may be asked about.
        for (name, methods) in [
            ("NSObject", vec!["init", "description", "retain", "release"]),
            (
                "NSString",
                vec!["stringWithUTF8String:", "length", "UTF8String"],
            ),
            (
                "NSNumber",
                vec![
                    "numberWithInt:",
                    "numberWithDouble:",
                    "intValue",
                    "doubleValue",
                ],
            ),
            (
                "UIApplication",
                vec!["sharedApplication", "run", "delegate"],
            ),
            (
                "UIWindow",
                vec![
                    "initWithFrame:",
                    "setRootViewController:",
                    "makeKeyAndVisible",
                ],
            ),
            (
                "UIView",
                vec!["initWithFrame:", "addSubview:", "setNeedsDisplay"],
            ),
            ("UILabel", vec!["setText:", "initWithFrame:"]),
            (
                "UIButton",
                vec![
                    "buttonWithType:",
                    "setTitle:forState:",
                    "addTarget:action:forControlEvents:",
                ],
            ),
            ("UIViewController", vec!["viewDidLoad", "view"]),
            ("NSLog", vec![]),
        ] {
            r.register_class(name, None, methods.iter().map(|s| s.to_string()).collect());
        }
        r
    }

    pub fn register_class(
        &mut self,
        name: &str,
        superclass: Option<&str>,
        methods: Vec<String>,
    ) -> u64 {
        self.classes
            .entry(name.to_string())
            .or_insert_with(|| ClassInfo {
                name: name.to_string(),
                superclass: superclass.map(|s| s.to_string()),
                methods,
            });
        // Stable fake class handle: 0x10000 + hash-free index via selector-style counter.
        self.intern_selector(&format!("class:{name}"))
    }

    pub fn class_info(&self, name: &str) -> Option<&ClassInfo> {
        self.classes.get(name)
    }
    pub fn has_class(&self, name: &str) -> bool {
        self.classes.contains_key(name)
    }
    pub fn class_names(&self) -> Vec<&str> {
        let mut v: Vec<&str> = self.classes.keys().map(|s| s.as_str()).collect();
        v.sort();
        v
    }

    pub fn intern_selector(&mut self, sel: &str) -> u64 {
        if let Some(&id) = self.selectors.get(sel) {
            return id;
        }
        let id = self.next_selector;
        self.next_selector += 1;
        self.selectors.insert(sel.to_string(), id);
        self.selector_names.insert(id, sel.to_string());
        id
    }
    pub fn selector_name(&self, id: u64) -> Option<&str> {
        self.selector_names.get(&id).map(|s| s.as_str())
    }

    pub fn alloc_object(&mut self, class_name: &str) -> u64 {
        if !self.has_class(class_name) {
            self.register_class(class_name, Some("NSObject"), Vec::new());
        }
        let id = self.next_object;
        self.next_object += 8;
        self.objects.insert(
            id,
            ObjcObject {
                id,
                class_name: class_name.to_string(),
            },
        );
        id
    }
    pub fn object_class(&self, id: u64) -> Option<&str> {
        self.objects.get(&id).map(|o| o.class_name.as_str())
    }

    /// Phase-1 message dispatch: logs, handles `alloc`/`init` conventions,
    /// returns the receiver otherwise. Real method bodies arrive with the
    /// UIKit/UIKit scene-graph work (phase 3).
    pub fn dispatch(&mut self, receiver: u64, selector: &str, args: &[u64]) -> u64 {
        let line = format!(
            "objc_msgSend(receiver=0x{receiver:x}, sel={selector:?}, args={args:?}) class={:?}",
            self.object_class(receiver)
        );
        eprintln!("[wineglass:objc] {line}");
        self.dispatch_log.push(line);
        match selector {
            "alloc" => {
                // Receiver is a class handle in this convention: the caller
                // (framework stub) maps handles back to names before calling.
                receiver
            }
            _ => receiver,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn class_and_selector_registry() {
        let mut r = ObjcRuntime::new();
        assert!(r.has_class("UIApplication"));
        let a = r.intern_selector("viewDidLoad");
        let b = r.intern_selector("viewDidLoad");
        assert_eq!(a, b);
        let obj = r.alloc_object("UILabel");
        assert_eq!(r.object_class(obj), Some("UILabel"));
        let out = r.dispatch(obj, "setText:", &[0x1234]);
        assert_eq!(out, obj);
        assert_eq!(r.dispatch_log.len(), 1);
        assert!(r.dispatch_log[0].contains("setText:"));
    }
}
