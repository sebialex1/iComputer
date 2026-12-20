//! Objective-C runtime: class/selector registry, guest-registered methods
//! (`objc_allocateClassPair` / `class_addMethod` / `objc_registerClassPair`),
//! object allocation, and IMP lookup for real `objc_msgSend` dispatch.

pub mod conformstoprotocol;
pub mod ivar_getoffset;
pub mod missing;

use std::collections::HashMap;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassInfo {
    pub name: String,
    pub superclass: Option<String>,
    pub methods: Vec<String>,
    /// Guest ARM64 function-pointer IMPs registered via `class_addMethod`.
    pub guest_methods: HashMap<String, u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjcObject {
    pub id: u64,
    pub class_name: String,
}

#[derive(Debug, Default, Clone)]
pub struct ObjcRuntime {
    classes: HashMap<String, ClassInfo>,
    class_handles: HashMap<String, u64>,
    handle_to_class: HashMap<u64, String>,
    selectors: HashMap<String, u64>,
    selector_names: HashMap<u64, String>,
    next_class_handle: u64,
    next_selector: u64,
    objects: HashMap<u64, ObjcObject>,
    next_object: u64,
    pub dispatch_log: Vec<String>,
    pub protocols: conformstoprotocol::ProtocolRegistry,
}

impl ObjcRuntime {
    pub fn new() -> Self {
        let mut r = Self {
            next_class_handle: 0x0010_0000,
            next_selector: 0x0020_0000,
            next_object: 0x0040_0000,
            ..Default::default()
        };
        r.protocols = conformstoprotocol::ProtocolRegistry::new();
        for (name, sup, methods) in [
            (
                "NSObject",
                None,
                vec!["init", "description", "retain", "release"],
            ),
            (
                "NSString",
                Some("NSObject"),
                vec!["stringWithUTF8String:", "length", "UTF8String"],
            ),
            (
                "NSNumber",
                Some("NSObject"),
                vec![
                    "numberWithInt:",
                    "numberWithDouble:",
                    "intValue",
                    "doubleValue",
                ],
            ),
            (
                "UIColor",
                Some("NSObject"),
                vec![
                    "blackColor",
                    "whiteColor",
                    "orangeColor",
                    "darkGrayColor",
                    "lightGrayColor",
                    "systemBlueColor",
                    "clearColor",
                    "colorWithRed:green:blue:alpha:",
                    "colorWithWhite:alpha:",
                ],
            ),
            (
                "UIFont",
                Some("NSObject"),
                vec!["systemFontOfSize:", "systemFontOfSize:weight:"],
            ),
            ("CALayer", Some("NSObject"), vec!["setCornerRadius:"]),
            ("UIResponder", Some("NSObject"), vec![]),
            ("UIScreen", Some("NSObject"), vec!["mainScreen", "bounds"]),
            (
                "UILayoutGuide",
                Some("NSObject"),
                vec![
                    "leadingAnchor",
                    "trailingAnchor",
                    "topAnchor",
                    "bottomAnchor",
                ],
            ),
            (
                "NSLayoutAnchor",
                Some("NSObject"),
                vec![
                    "constraintEqualToAnchor:",
                    "constraintEqualToAnchor:constant:",
                    "constraintEqualToAnchor:multiplier:",
                    "constraintEqualToConstant:",
                ],
            ),
            (
                "NSLayoutConstraint",
                Some("NSObject"),
                vec!["activateConstraints:", "setActive:"],
            ),
            (
                "UIImageSymbolConfiguration",
                Some("NSObject"),
                vec!["configurationWithPointSize:weight:"],
            ),
            ("UIImage", Some("NSObject"), vec!["systemImageNamed:"]),
            (
                "UIAction",
                Some("NSObject"),
                vec!["actionWithTitle:image:identifier:handler:"],
            ),
            (
                "NSBundle",
                Some("NSObject"),
                vec![
                    "mainBundle",
                    "bundleIdentifier",
                    "bundlePath",
                    "pathForResource:ofType:",
                ],
            ),
            (
                "NSDecimalNumber",
                Some("NSNumber"),
                vec!["decimalNumberWithString:", "stringValue"],
            ),
            (
                "NSDate",
                Some("NSObject"),
                vec![
                    "date",
                    "dateWithTimeIntervalSince1970:",
                    "timeIntervalSince1970",
                ],
            ),
            (
                "NSTimeZone",
                Some("NSObject"),
                vec![
                    "localTimeZone",
                    "systemTimeZone",
                    "secondsFromGMT",
                    "abbreviation",
                ],
            ),
            (
                "UIDevice",
                Some("NSObject"),
                vec![
                    "currentDevice",
                    "batteryMonitoringEnabled",
                    "setBatteryMonitoringEnabled:",
                    "batteryLevel",
                    "batteryState",
                ],
            ),
            (
                "NSURL",
                Some("NSObject"),
                vec![
                    "URLWithString:",
                    "scheme",
                    "host",
                    "path",
                    "query",
                    "absoluteString",
                ],
            ),
            (
                "NSURLRequest",
                Some("NSObject"),
                vec![
                    "requestWithURL:",
                    "URL",
                    "HTTPMethod",
                    "allHTTPHeaderFields",
                    "HTTPBody",
                ],
            ),
            (
                "NSMutableURLRequest",
                Some("NSURLRequest"),
                vec![
                    "setHTTPMethod:",
                    "setValue:forHTTPHeaderField:",
                    "setHTTPBody:",
                ],
            ),
            (
                "NSURLSession",
                Some("NSObject"),
                vec!["sharedSession", "dataTaskWithURL:", "dataTaskWithRequest:"],
            ),
            (
                "NSURLSessionDataTask",
                Some("NSObject"),
                vec!["resume", "cancel", "response", "data", "error"],
            ),
            (
                "NSHTTPURLResponse",
                Some("NSObject"),
                vec!["statusCode", "allHeaderFields"],
            ),
            ("NSData", Some("NSObject"), vec!["length", "bytes"]),
            (
                "NSError",
                Some("NSObject"),
                vec!["code", "localizedDescription"],
            ),
            (
                "UIApplication",
                Some("UIResponder"),
                vec!["sharedApplication", "run", "delegate"],
            ),
            (
                "UIView",
                Some("UIResponder"),
                vec![
                    "initWithFrame:",
                    "setFrame:",
                    "addSubview:",
                    "setBackgroundColor:",
                    "setTintColor:",
                    "setClipsToBounds:",
                    "setTranslatesAutoresizingMaskIntoConstraints:",
                    "safeAreaLayoutGuide",
                    "leadingAnchor",
                    "trailingAnchor",
                    "topAnchor",
                    "bottomAnchor",
                    "widthAnchor",
                    "heightAnchor",
                    "layer",
                    "setTag:",
                    "tag",
                    "setNeedsDisplay",
                ],
            ),
            (
                "UIStackView",
                Some("UIView"),
                vec![
                    "setAxis:",
                    "setSpacing:",
                    "setDistribution:",
                    "setAlignment:",
                    "addArrangedSubview:",
                    "arrangedSubviews",
                ],
            ),
            (
                "UIWindow",
                Some("UIView"),
                vec![
                    "initWithFrame:",
                    "setRootViewController:",
                    "makeKeyAndVisible",
                ],
            ),
            (
                "UILabel",
                Some("UIView"),
                vec![
                    "initWithFrame:",
                    "setText:",
                    "setTextColor:",
                    "setFont:",
                    "setTextAlignment:",
                    "setAdjustsFontSizeToFitWidth:",
                    "setMinimumScaleFactor:",
                ],
            ),
            (
                "UIButton",
                Some("UIView"),
                vec![
                    "buttonWithType:",
                    "setTitle:forState:",
                    "setTitleColor:forState:",
                    "titleLabel",
                    "setImage:forState:",
                    "setPreferredSymbolConfiguration:forImageIn:",
                    "setContentHorizontalAlignment:",
                    "addTarget:action:forControlEvents:",
                    "addAction:forControlEvents:",
                ],
            ),
            (
                "UIViewController",
                Some("UIResponder"),
                vec!["viewDidLoad", "view"],
            ),
            ("NSLog", Some("NSObject"), vec![]),
        ] {
            r.register_class(name, sup, methods.iter().map(|s| s.to_string()).collect());
        }
        r
    }

    pub fn register_class(
        &mut self,
        name: &str,
        superclass: Option<&str>,
        methods: Vec<String>,
    ) -> u64 {
        if let Some(&h) = self.class_handles.get(name) {
            return h;
        }
        let handle = self.next_class_handle;
        self.next_class_handle += 8;
        self.classes.insert(
            name.to_string(),
            ClassInfo {
                name: name.to_string(),
                superclass: superclass.map(|s| s.to_string()),
                methods,
                guest_methods: HashMap::new(),
            },
        );
        self.class_handles.insert(name.to_string(), handle);
        self.handle_to_class.insert(handle, name.to_string());
        self.protocols.add_class(name, superclass, &[]);
        handle
    }

    pub fn allocate_class_pair(&mut self, superclass: &str, name: &str) -> u64 {
        self.register_class(name, Some(superclass), Vec::new())
    }

    pub fn register_class_pair(&mut self, _class_handle: u64) {
        // Already visible in registry.
    }

    pub fn add_method(&mut self, class_handle: u64, selector: u64, imp: u64) -> bool {
        let Some(class_name) = self.handle_to_class.get(&class_handle).cloned() else {
            return false;
        };
        let Some(sel_name) = self.selector_names.get(&selector).cloned() else {
            return false;
        };
        if let Some(info) = self.classes.get_mut(&class_name) {
            info.guest_methods.insert(sel_name, imp);
            return true;
        }
        false
    }

    pub fn lookup_guest_imp(&self, class_name: &str, selector: &str) -> Option<u64> {
        let mut cur = Some(class_name);
        for _ in 0..16 {
            let name = cur?;
            let info = self.classes.get(name)?;
            if let Some(&imp) = info.guest_methods.get(selector) {
                return Some(imp);
            }
            cur = info.superclass.as_deref();
        }
        None
    }

    pub fn is_subclass_of(&self, class_name: &str, target: &str) -> bool {
        let mut cur = Some(class_name);
        for _ in 0..16 {
            let name = match cur {
                Some(n) => n,
                None => return false,
            };
            if name == target {
                return true;
            }
            cur = self.classes.get(name).and_then(|c| c.superclass.as_deref());
        }
        false
    }

    pub fn class_handle(&self, name: &str) -> Option<u64> {
        self.class_handles.get(name).copied()
    }

    pub fn class_name_for_handle(&self, handle: u64) -> Option<&str> {
        self.handle_to_class.get(&handle).map(|s| s.as_str())
    }

    pub fn class_info(&self, name: &str) -> Option<&ClassInfo> {
        self.classes.get(name)
    }
    /// `conformsToProtocol:` from the declarations the runtime actually has:
    /// every class `register_class` saw, plus whatever `add_protocol` recorded.
    pub fn conforms_to_protocol(&self, class: &str, protocol: &str) -> bool {
        self.protocols.conforms_bool(class, protocol)
    }

    /// Record `@interface C <P>`, i.e. `class_addProtocol(C, @protocol(P))`.
    pub fn add_protocol(&mut self, class: &str, protocol: &str) -> bool {
        let _ = self.protocols.declare_protocol(protocol, &[]);
        self.protocols.class_add_protocol(class, protocol)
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
    /// Register an existing guest-memory address as an instance of a class
    /// (for objects whose storage lives in guest memory, e.g. a delegate
    /// instance allocated by the UIApplicationMain stub).
    pub fn alloc_object_at(&mut self, addr: u64, class_name: &str) -> u64 {
        if !self.has_class(class_name) {
            self.register_class(class_name, Some("NSObject"), Vec::new());
        }
        self.objects.insert(
            addr,
            ObjcObject {
                id: addr,
                class_name: class_name.to_string(),
            },
        );
        addr
    }

    pub fn object_class(&self, id: u64) -> Option<&str> {
        self.objects.get(&id).map(|o| o.class_name.as_str())
    }

    pub fn dispatch(&mut self, receiver: u64, selector: &str, args: &[u64]) -> u64 {
        let line = format!(
            "objc_msgSend(receiver=0x{receiver:x}, sel={selector:?}, args={args:?}) class={:?}",
            self.object_class(receiver)
        );
        self.dispatch_log.push(line);
        receiver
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
        assert!(r.is_subclass_of("UILabel", "UIView"));
        assert!(r.is_subclass_of("UIWindow", "UIView"));
        let out = r.dispatch(obj, "setText:", &[0x1234]);
        assert_eq!(out, obj);
        assert_eq!(r.dispatch_log.len(), 1);
        assert!(r.dispatch_log[0].contains("setText:"));
    }

    #[test]
    fn guest_class_pair_and_imp_lookup() {
        let mut r = ObjcRuntime::new();
        let cls = r.allocate_class_pair("UIViewController", "CalcVC");
        let sel = r.intern_selector("onTap:");
        assert!(r.add_method(cls, sel, 0x1_0000_4200));
        r.register_class_pair(cls);
        assert_eq!(r.lookup_guest_imp("CalcVC", "onTap:"), Some(0x1_0000_4200));
        let inst = r.alloc_object("CalcVC");
        assert_eq!(r.object_class(inst), Some("CalcVC"));
        assert!(r.is_subclass_of("CalcVC", "UIViewController"));
    }
}
