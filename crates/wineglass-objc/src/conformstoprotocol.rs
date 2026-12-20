//! `conformsToProtocol:` for guest classes.
//!
//! The documented rule (Apple's `NSObject.conforms(to:)` discussion) has three parts, and
//! all three are easy to get subtly wrong: a class conforms if it adopts the protocol,
//! *or* inherits from a class that adopts it, *or* adopts or inherits a protocol that
//! incorporates the target protocol. Conformance is decided from declarations alone — the
//! runtime does not check that the methods were actually implemented.
//!
//! Because conformance is observable beyond its return value, this module also models the
//! use that makes it matter: the runtime and app code gate optional delegate callbacks on
//! conformance, so a wrong answer changes which of the guest's methods get invoked. See
//! [`gate`] and the `delegate_gate_changes_which_guest_methods_run` test.

use std::collections::{HashMap, HashSet, VecDeque};

/// A formal protocol as the guest declared it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProtocolInfo {
    /// Protocols this one incorporates, from the `<...>` list in its declaration.
    pub incorporates: Vec<String>,
    /// Methods the adopting class must implement.
    pub required_methods: Vec<String>,
    /// Methods the adopting class may implement.
    pub optional_methods: Vec<String>,
}

impl ProtocolInfo {
    /// Every method the protocol declares, required and optional together.
    pub fn declares(&self, selector: &str) -> bool {
        self.required_methods.iter().any(|m| m == selector)
            || self.optional_methods.iter().any(|m| m == selector)
    }
}

/// One class in the hierarchy, with the protocols it declared in angle brackets.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ClassInfo {
    /// Superclass name; `None` for a root class.
    pub superclass: Option<String>,
    /// Protocols adopted directly by this class, not counting inherited ones.
    pub adopts: Vec<String>,
}

/// Why a `conformsToProtocol:` answer came out the way it did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Conformance {
    /// The class does not conform.
    No,
    /// A class in the chain adopts the protocol directly. `via` names that class.
    Adopted { via: String },
    /// A class in the chain adopts a protocol that incorporates the target. `via` names
    /// the adopted protocol, `chain` the incorporating path from adopted to target.
    Incorporated { via: String, chain: Vec<String> },
}

impl Conformance {
    /// Whether the guest's `conformsToProtocol:` returns YES.
    pub fn is_conformant(&self) -> bool {
        !matches!(self, Conformance::No)
    }

    /// Diagnostic explaining the answer, for the dispatch trace.
    pub fn log_line(&self, class: &str, protocol: &str) -> String {
        match self {
            Conformance::No => format!("[objc:conforms] {class} !<{protocol}> -> NO"),
            Conformance::Adopted { via } => {
                format!("[objc:conforms] {class} <{protocol}> via adoption by {via} -> YES")
            }
            Conformance::Incorporated { via, chain } => format!(
                "[objc:conforms] {class} <{protocol}> via {via} incorporating {} -> YES",
                chain.join(" -> ")
            ),
        }
    }
}

/// Protocol and class declarations for the guest image.
#[derive(Debug, Default, Clone)]
pub struct ProtocolRegistry {
    protocols: HashMap<String, ProtocolInfo>,
    classes: HashMap<String, ClassInfo>,
}

impl ProtocolRegistry {
    /// A registry with the `NSObject` root class, which adopts the `NSObject` protocol.
    ///
    /// Apple's documentation states that `NSObject` adopts the `NSObject` protocol, and
    /// that subclasses inherit protocols their ancestors adopt, so every class registered
    /// against this root conforms to `NSObject` without saying so.
    pub fn new() -> Self {
        let mut r = Self::default();
        r.classes.insert(
            "NSObject".to_string(),
            ClassInfo {
                superclass: None,
                adopts: vec!["NSObject".to_string()],
            },
        );
        r.protocols.insert(
            "NSObject".to_string(),
            ProtocolInfo {
                incorporates: Vec::new(),
                required_methods: vec![
                    "isEqual:".to_string(),
                    "hash".to_string(),
                    "class".to_string(),
                    "conformsToProtocol:".to_string(),
                ],
                optional_methods: Vec::new(),
            },
        );
        r
    }

    /// Declare a protocol. Returns false if the name was already declared, since a second
    /// declaration would silently change the meaning of earlier conformance answers.
    pub fn declare_protocol(&mut self, name: &str, incorporates: &[&str]) -> bool {
        if self.protocols.contains_key(name) {
            return false;
        }
        self.protocols.insert(
            name.to_string(),
            ProtocolInfo {
                incorporates: incorporates.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
        );
        true
    }

    /// Declare a method on a protocol. `required` chooses which list it joins; an unknown
    /// protocol is an error so a typo cannot quietly create a method nobody declares.
    pub fn declare_method(
        &mut self,
        protocol: &str,
        selector: &str,
        required: bool,
    ) -> Result<(), String> {
        let info = self
            .protocols
            .get_mut(protocol)
            .ok_or_else(|| format!("unknown protocol {protocol}"))?;
        let list = if required {
            &mut info.required_methods
        } else {
            &mut info.optional_methods
        };
        if !list.iter().any(|m| m == selector) {
            list.push(selector.to_string());
        }
        Ok(())
    }

    /// Register a class with its superclass and the protocols it adopts directly.
    pub fn add_class(&mut self, name: &str, superclass: Option<&str>, adopts: &[&str]) -> bool {
        if self.classes.contains_key(name) {
            return false;
        }
        self.classes.insert(
            name.to_string(),
            ClassInfo {
                superclass: superclass.map(|s| s.to_string()),
                adopts: adopts.iter().map(|s| s.to_string()).collect(),
            },
        );
        true
    }

    /// Protocol declaration, if the protocol exists.
    pub fn protocol_info(&self, name: &str) -> Option<&ProtocolInfo> {
        self.protocols.get(name)
    }

    /// Whether `protocol` declares `selector`, counting protocols it incorporates.
    ///
    /// A delegate that conforms to `UITableViewDelegate` also answers the scroll-view
    /// callbacks, because those arrive through the incorporated `UIScrollViewDelegate`; so
    /// a selector lookup has to follow the same incorporation edges conformance does.
    pub fn declares(&self, protocol: &str, selector: &str) -> bool {
        if self
            .protocols
            .get(protocol)
            .is_some_and(|i| i.declares(selector))
        {
            return true;
        }
        self.incorporation_paths(protocol)
            .keys()
            .any(|p| self.protocols.get(p).is_some_and(|i| i.declares(selector)))
    }

    /// Class declaration, if the class exists.
    pub fn class_info(&self, name: &str) -> Option<&ClassInfo> {
        self.classes.get(name)
    }

    /// The class chain from `class` to its root, outermost first.
    fn class_chain(&self, class: &str) -> Vec<String> {
        let mut chain = Vec::new();
        let mut current = Some(class.to_string());
        let mut guard = 0;
        while let Some(name) = current {
            if chain.iter().any(|c| *c == name) || guard > 64 {
                break; // a cyclic superclass chain is malformed; stop rather than spin
            }
            guard += 1;
            chain.push(name.clone());
            current = self.classes.get(&name).and_then(|i| i.superclass.clone());
        }
        chain
    }

    /// Protocols a protocol incorporates, transitively, with the shortest introduction
    /// path for each. Cycle-safe: a protocol that incorporates itself through a loop is
    /// visited once.
    fn incorporation_paths(&self, protocol: &str) -> HashMap<String, Vec<String>> {
        let mut found: HashMap<String, Vec<String>> = HashMap::new();
        let mut queue: VecDeque<(String, Vec<String>)> = VecDeque::new();
        queue.push_back((protocol.to_string(), Vec::new()));
        let mut seen: HashSet<String> = HashSet::new();
        seen.insert(protocol.to_string());
        while let Some((name, path)) = queue.pop_front() {
            let Some(info) = self.protocols.get(&name) else {
                continue;
            };
            for parent in info.incorporates.iter() {
                let mut next = path.clone();
                next.push(parent.clone());
                if seen.insert(parent.clone()) {
                    found.insert(parent.clone(), next.clone());
                    queue.push_back((parent.clone(), next));
                }
            }
        }
        found
    }

    /// `conformsToProtocol:` for a class or object of that class.
    ///
    /// Apple's rule, in order: a class conforms if a class in its chain adopts the protocol
    /// (itself or an ancestor), or if a protocol adopted anywhere in that chain
    /// incorporates the target. An unknown class or protocol answers NO, matching a guest
    /// asking about a protocol it never declared.
    ///
    /// Nothing here consults method implementations on purpose: the documented behaviour is
    /// that conformance rests on the formal declarations only.
    pub fn conforms(&self, class: &str, protocol: &str) -> Conformance {
        if !self.protocols.contains_key(protocol) || !self.classes.contains_key(class) {
            return Conformance::No;
        }
        for name in self.class_chain(class) {
            let Some(info) = self.classes.get(&name) else {
                continue;
            };
            for adopted in info.adopts.iter() {
                if adopted == protocol {
                    return Conformance::Adopted { via: name };
                }
            }
            for adopted in info.adopts.iter() {
                let paths = self.incorporation_paths(adopted);
                if let Some(chain) = paths.get(protocol) {
                    return Conformance::Incorporated {
                        via: adopted.clone(),
                        chain: chain.clone(),
                    };
                }
            }
        }
        Conformance::No
    }

    /// Whether `class` conforms, as the guest's boolean answer.
    pub fn conforms_bool(&self, class: &str, protocol: &str) -> bool {
        self.conforms(class, protocol).is_conformant()
    }

    /// `protocol_conformsToProtocol(proto, other)`.
    ///
    /// Apple's implementation settles the corners that a reading of the documentation alone
    /// leaves open: a nil argument answers NO, a protocol conforms to itself by name, and
    /// conformance follows incorporation edges recursively. The documented meaning is that
    /// every protocol listed in `<...>` "is considered part of" the declaring protocol, which
    /// is why a delegate can answer the callbacks of a protocol it merely incorporates.
    ///
    /// One deliberate difference: Apple's recursion carries no visited set, so a cyclic
    /// incorporation graph would recurse without bound. Here the walk is breadth-first with a
    /// visited set, so a cycle terminates and answers consistently.
    pub fn protocol_conforms_to_protocol(&self, proto: Option<&str>, other: Option<&str>) -> bool {
        let (Some(proto), Some(other)) = (proto, other) else {
            return false;
        };
        if proto == other {
            return true;
        }
        if !self.protocols.contains_key(proto) || !self.protocols.contains_key(other) {
            return false;
        }
        self.incorporation_paths(proto).contains_key(other)
    }

    /// `protocol_isEqual(a, b)`: two protocols are equal when each conforms to the other.
    pub fn protocol_is_equal(&self, a: Option<&str>, b: Option<&str>) -> bool {
        self.protocol_conforms_to_protocol(a, b) && self.protocol_conforms_to_protocol(b, a)
    }

    /// `class_addProtocol(cls, proto)`: attach a protocol to a class at runtime.
    ///
    /// Returns false, attaching nothing, when the class or protocol is unknown, and also when
    /// the class already conforms — the runtime checks conformance rather than whether the
    /// class itself adopted the protocol, so adding a protocol that a superclass already
    /// supplies is a no-op that reports false. On success the class adopts the protocol
    /// directly, which is what makes a later `conformsToProtocol:` answer change.
    pub fn class_add_protocol(&mut self, class: &str, protocol: &str) -> bool {
        if !self.classes.contains_key(class) || !self.protocols.contains_key(protocol) {
            return false;
        }
        if self.conforms_bool(class, protocol) {
            return false;
        }
        let Some(info) = self.classes.get_mut(class) else {
            return false;
        };
        info.adopts.push(protocol.to_string());
        true
    }

    /// A category's protocol list. Categories can declare adoption, and the runtime counts a
    /// category's protocols when it decides whether a class conforms, so the class adopts them
    /// here just as it would from its own `@interface` line.
    ///
    /// Returns false if the class or any named protocol is unknown, so a typo cannot make a
    /// class conform to a protocol nobody declared.
    pub fn add_category(&mut self, class: &str, adopts: &[&str]) -> bool {
        if !self.classes.contains_key(class) {
            return false;
        }
        if adopts.iter().any(|p| !self.protocols.contains_key(*p)) {
            return false;
        }
        let Some(info) = self.classes.get_mut(class) else {
            return false;
        };
        for p in adopts {
            if !info.adopts.iter().any(|a| a == p) {
                info.adopts.push((*p).to_string());
            }
        }
        true
    }
}

/// One optional callback the framework may send to a delegate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateCall {
    /// Selector the framework considered sending.
    pub selector: String,
    /// Whether it was actually sent.
    pub sent: bool,
    /// Why, as a diagnostic line.
    pub reason: String,
}

/// Decide whether a framework callback is sent, the way `UIKit` guards optional delegate
/// methods: only an object whose class conforms to the delegate protocol, and whose protocol
/// declares the selector, receives the message.
///
/// This is the part of `conformsToProtocol:` that the guest can observe: a wrong answer
/// silently removes callbacks the app expects, or delivers callbacks it never guards for.
pub fn gate(registry: &ProtocolRegistry, class: &str, protocol: &str, selector: &str) -> GateCall {
    let conformance = registry.conforms(class, protocol);
    if !conformance.is_conformant() {
        return GateCall {
            selector: selector.to_string(),
            sent: false,
            reason: conformance.log_line(class, protocol),
        };
    }
    match registry.declares(protocol, selector) {
        true => GateCall {
            selector: selector.to_string(),
            sent: true,
            reason: format!(
                "{} send {}",
                conformance.log_line(class, protocol),
                selector
            ),
        },
        false => GateCall {
            selector: selector.to_string(),
            sent: false,
            reason: format!(
                "[objc:conforms] {class} <{protocol}> conforms but {selector} is not declared"
            ),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A registry shaped like the table-view delegate stack the port cares about.
    fn table_registry() -> ProtocolRegistry {
        let mut r = ProtocolRegistry::new();
        assert!(r.declare_protocol("UIScrollViewDelegate", &[]));
        assert!(r.declare_protocol("UITableViewDelegate", &["UIScrollViewDelegate"]));
        assert!(r.declare_protocol("UITableViewDataSource", &[]));
        r.declare_method(
            "UITableViewDelegate",
            "tableView:didSelectRowAtIndexPath:",
            false,
        )
        .unwrap();
        r.declare_method("UIScrollViewDelegate", "scrollViewDidScroll:", false)
            .unwrap();
        r.declare_method(
            "UITableViewDataSource",
            "tableView:numberOfRowsInSection:",
            true,
        )
        .unwrap();
        assert!(r.add_class("UIResponder", Some("NSObject"), &[]));
        assert!(r.add_class("UIView", Some("UIResponder"), &[]));
        assert!(r.add_class("UITableView", Some("UIView"), &["UIScrollViewDelegate"]));
        assert!(r.add_class(
            "FeedController",
            Some("NSObject"),
            &["UITableViewDelegate", "UITableViewDataSource"]
        ));
        r
    }

    #[test]
    fn nsobject_class_conforms_to_the_nsobject_protocol() {
        let r = ProtocolRegistry::new();
        assert!(r.conforms_bool("NSObject", "NSObject"));
        let c = r.conforms("NSObject", "NSObject");
        assert_eq!(
            c,
            Conformance::Adopted {
                via: "NSObject".to_string()
            }
        );
    }

    #[test]
    fn adoption_is_inherited_by_subclasses() {
        let r = table_registry();
        // UITableView adopts UIScrollViewDelegate; nothing below it declares anything.
        assert_eq!(
            r.conforms("UITableView", "UIScrollViewDelegate"),
            Conformance::Adopted {
                via: "UITableView".to_string()
            }
        );
        // The root chain gives every class NSObject conformance without a declaration.
        assert!(r.conforms_bool("UIView", "NSObject"));
        assert_eq!(
            r.conforms("UIView", "NSObject"),
            Conformance::Adopted {
                via: "NSObject".to_string()
            },
            "conformance must come from the ancestor that declared it"
        );
    }

    #[test]
    fn incorporating_protocol_confers_conformance() {
        let r = table_registry();
        // FeedController adopts UITableViewDelegate, which incorporates
        // UIScrollViewDelegate, so it must also conform to the scroll-view protocol.
        let c = r.conforms("FeedController", "UIScrollViewDelegate");
        assert_eq!(
            c,
            Conformance::Incorporated {
                via: "UITableViewDelegate".to_string(),
                chain: vec!["UIScrollViewDelegate".to_string()]
            }
        );
        assert!(c
            .log_line("FeedController", "UIScrollViewDelegate")
            .contains("incorporating"));
    }

    #[test]
    fn transitive_incorporation_and_cycles_terminate() {
        let mut r = ProtocolRegistry::new();
        assert!(r.declare_protocol("A", &["B"]));
        assert!(r.declare_protocol("B", &["C"]));
        assert!(r.declare_protocol("C", &["A"])); // cycle on purpose
        assert!(r.add_class("Thing", Some("NSObject"), &["A"]));
        for p in ["A", "B", "C"] {
            assert!(r.conforms_bool("Thing", p), "Thing must conform to {p}");
        }
        // Unrelated protocol still answers NO, cycle notwithstanding.
        assert!(r.declare_protocol("D", &[]));
        assert!(!r.conforms_bool("Thing", "D"));
        let c = r.conforms("Thing", "C");
        assert_eq!(
            c,
            Conformance::Incorporated {
                via: "A".to_string(),
                chain: vec!["B".to_string(), "C".to_string()]
            }
        );
    }

    #[test]
    fn unknown_class_or_protocol_answers_no() {
        let r = table_registry();
        assert_eq!(
            r.conforms("NoSuchClass", "UITableViewDelegate"),
            Conformance::No
        );
        assert_eq!(
            r.conforms("FeedController", "NoSuchProtocol"),
            Conformance::No
        );
        assert_eq!(r.conforms("FeedController", "UIScrollViewDelegate"), {
            Conformance::Incorporated {
                via: "UITableViewDelegate".to_string(),
                chain: vec!["UIScrollViewDelegate".to_string()],
            }
        });
    }

    #[test]
    fn conformance_ignores_whether_methods_are_implemented() {
        // Documented: the answer rests on formal declarations only, never on the method
        // list. A class that adopts a protocol and implements nothing still conforms.
        let mut r = ProtocolRegistry::new();
        assert!(r.declare_protocol("NSCoding", &[]));
        r.declare_method("NSCoding", "encodeWithCoder:", true)
            .unwrap();
        assert!(r.add_class("Empty", Some("NSObject"), &["NSCoding"]));
        assert!(r.conforms_bool("Empty", "NSCoding"));
        // Optional methods declared but unused do not subtract from conformance either.
        assert!(r.declare_protocol("Optional", &[]));
        r.declare_method("Optional", "maybeDoSomething:", false)
            .unwrap();
        assert!(r.add_class("Bare", Some("NSObject"), &["Optional"]));
        assert!(r.conforms_bool("Bare", "Optional"));
    }

    #[test]
    fn delegate_gate_changes_which_guest_methods_run() {
        // The guest-visible effect: the same three framework callbacks are offered to two
        // delegates, and what actually reaches each object differs.
        let mut r = table_registry();
        assert!(r.add_class("ConformingDelegate", Some("FeedController"), &[]));
        assert!(r.add_class("PlainObject", Some("NSObject"), &[]));

        let offered = ["tableView:didSelectRowAtIndexPath:", "scrollViewDidScroll:"];
        let mut conforming_calls = Vec::new();
        let mut plain_calls = Vec::new();
        for selector in offered {
            let call = gate(&r, "ConformingDelegate", "UITableViewDelegate", selector);
            if call.sent {
                conforming_calls.push(selector);
            }
            let call = gate(&r, "PlainObject", "UITableViewDelegate", selector);
            if call.sent {
                plain_calls.push(selector);
            }
        }
        assert_eq!(
            conforming_calls,
            vec!["tableView:didSelectRowAtIndexPath:", "scrollViewDidScroll:"],
            "a subclass of a conforming class must still receive the delegate callbacks"
        );
        assert!(
            plain_calls.is_empty(),
            "a non-conforming object must receive nothing: {plain_calls:?}"
        );
    }

    #[test]
    fn gate_reports_why_a_callback_was_withheld() {
        let r = table_registry();
        let not_conforming = gate(
            &r,
            "NSObject",
            "UITableViewDataSource",
            "tableView:numberOfRowsInSection:",
        );
        assert!(!not_conforming.sent);
        assert!(
            not_conforming.reason.contains("-> NO"),
            "{}",
            not_conforming.reason
        );

        let declared = gate(
            &r,
            "FeedController",
            "UITableViewDataSource",
            "tableView:numberOfRowsInSection:",
        );
        assert!(declared.sent);
        assert!(declared.reason.contains("YES send"));

        // Conforming but the selector belongs to a different protocol: withheld, and the
        // reason says so rather than pretending the class does not conform.
        let undeclared = gate(
            &r,
            "FeedController",
            "UITableViewDataSource",
            "scrollViewDidScroll:",
        );
        assert!(!undeclared.sent);
        assert!(
            undeclared.reason.contains("is not declared"),
            "{}",
            undeclared.reason
        );
    }

    #[test]
    fn duplicate_declarations_are_refused() {
        // Re-declaring would let a later adoption change an earlier conformance answer, so
        // both duplicates are refused and the original stands.
        let mut r = ProtocolRegistry::new();
        assert!(r.declare_protocol("P", &[]));
        assert!(!r.declare_protocol("P", &["Q"]));
        assert!(r.add_class("K", Some("NSObject"), &["P"]));
        assert!(!r.add_class("K", Some("NSObject"), &[]));
        assert!(r.declare_method("Missing", "x", true).is_err());
    }

    #[test]
    fn log_lines_are_stable() {
        let r = table_registry();
        assert_eq!(
            r.conforms("FeedController", "UIScrollViewDelegate")
                .log_line("FeedController", "UIScrollViewDelegate"),
            "[objc:conforms] FeedController <UIScrollViewDelegate> via UITableViewDelegate \
             incorporating UIScrollViewDelegate -> YES"
        );
        assert_eq!(
            r.conforms("PlainObject", "UITableViewDelegate")
                .log_line("PlainObject", "UITableViewDelegate"),
            "[objc:conforms] PlainObject !<UITableViewDelegate> -> NO"
        );
    }
    #[test]
    fn protocol_conformance_follows_incorporation_and_rejects_nil() {
        let r = table_registry();
        // A protocol conforms to itself, by name, as Apple's implementation checks first.
        assert!(r.protocol_conforms_to_protocol(
            Some("UITableViewDelegate"),
            Some("UITableViewDelegate")
        ));
        // Directly incorporated.
        assert!(r.protocol_conforms_to_protocol(
            Some("UITableViewDelegate"),
            Some("UIScrollViewDelegate")
        ));
        // Nothing the other way round, and nothing to an unrelated protocol.
        assert!(!r.protocol_conforms_to_protocol(
            Some("UIScrollViewDelegate"),
            Some("UITableViewDelegate")
        ));
        assert!(!r.protocol_conforms_to_protocol(
            Some("UITableViewDelegate"),
            Some("UITableViewDataSource")
        ));
        // A nil protocol answers NO, not YES, which is what a "nothing to check, so pass"
        // shortcut would get wrong.
        assert!(!r.protocol_conforms_to_protocol(None, Some("UITableViewDelegate")));
        assert!(!r.protocol_conforms_to_protocol(Some("UITableViewDelegate"), None));
        assert!(!r.protocol_conforms_to_protocol(None, None));
        // Unknown names have no protocol object, so they conform to nothing.
        assert!(!r.protocol_conforms_to_protocol(Some("UIGhostDelegate"), Some("NSObject")));
    }

    #[test]
    fn protocol_conformance_is_transitive_over_a_chain() {
        let mut r = ProtocolRegistry::new();
        assert!(r.declare_protocol("Base", &[]));
        assert!(r.declare_protocol("Middle", &["Base"]));
        assert!(r.declare_protocol("Top", &["Middle"]));
        assert!(r.protocol_conforms_to_protocol(Some("Top"), Some("Base")));
        assert!(!r.protocol_conforms_to_protocol(Some("Base"), Some("Top")));
    }

    #[test]
    fn cyclic_incorporation_terminates() {
        // Apple's implementation recurses without a visited set; two protocols incorporating
        // each other would not terminate there. Ours must answer and keep going.
        let mut r = ProtocolRegistry::new();
        assert!(r.declare_protocol("Ping", &["Pong"]));
        assert!(r.declare_protocol("Pong", &["Ping"]));
        assert!(r.protocol_conforms_to_protocol(Some("Ping"), Some("Pong")));
        assert!(r.protocol_conforms_to_protocol(Some("Pong"), Some("Ping")));
        assert!(r.protocol_is_equal(Some("Ping"), Some("Pong")));
    }

    #[test]
    fn protocol_equality_is_mutual_conformance() {
        let r = table_registry();
        assert!(r.protocol_is_equal(Some("UITableViewDelegate"), Some("UITableViewDelegate")));
        // One-way incorporation is not equality.
        assert!(!r.protocol_is_equal(Some("UITableViewDelegate"), Some("UIScrollViewDelegate")));
        assert!(!r.protocol_is_equal(None, Some("UITableViewDelegate")));
    }

    #[test]
    fn late_adoption_through_class_add_protocol_changes_the_answer() {
        let mut r = table_registry();
        assert!(r.add_class("PlainCell", Some("NSObject"), &[]));
        assert!(!r.conforms_bool("PlainCell", "UITableViewDataSource"));
        assert!(r.class_add_protocol("PlainCell", "UITableViewDataSource"));
        assert_eq!(
            r.conforms("PlainCell", "UITableViewDataSource"),
            Conformance::Adopted {
                via: "PlainCell".to_string()
            },
            "a class adopting a protocol at runtime conforms directly"
        );
        // Second attempt: the class already conforms, so nothing is added and it reports false.
        assert!(!r.class_add_protocol("PlainCell", "UITableViewDataSource"));
        // Unknown class or protocol adds nothing.
        assert!(!r.class_add_protocol("Ghost", "UITableViewDataSource"));
        assert!(!r.class_add_protocol("PlainCell", "GhostProtocol"));
        // A class that inherits conformance already conforms, so adoption is refused too:
        // the runtime checks conformance, not whether this class itself adopted the protocol.
        assert!(r.conforms_bool("PlainCell", "NSObject"));
        assert!(!r.class_add_protocol("PlainCell", "NSObject"));
    }

    #[test]
    fn late_adoption_opens_a_gated_optional_callback() {
        // The guest-visible effect: a framework callback guarded on conformance starts being
        // delivered once the class adopts the protocol at runtime.
        let mut r = table_registry();
        assert!(r.add_class("PlainCell", Some("NSObject"), &[]));
        let selector = "tableView:didSelectRowAtIndexPath:";
        let before = gate(&r, "PlainCell", "UITableViewDelegate", selector);
        assert!(
            !before.sent,
            "no conformance, so no callback: {}",
            before.reason
        );
        assert!(r.class_add_protocol("PlainCell", "UITableViewDelegate"));
        let after = gate(&r, "PlainCell", "UITableViewDelegate", selector);
        assert!(
            after.sent,
            "conformance after runtime adoption must deliver the callback"
        );
        assert_ne!(before.reason, after.reason);
    }

    #[test]
    fn a_categorys_protocol_list_makes_the_class_conform() {
        // Apple's runtime counts a category's protocols when deciding conformance, so a
        // category that declares adoption is enough without touching the class's own line.
        let mut r = table_registry();
        assert!(r.add_class("PlainCell", Some("NSObject"), &[]));
        assert!(!r.conforms_bool("PlainCell", "UITableViewDelegate"));
        assert!(r.add_category("PlainCell", &["UITableViewDelegate"]));
        assert_eq!(
            r.conforms("PlainCell", "UITableViewDelegate"),
            Conformance::Adopted {
                via: "PlainCell".to_string()
            }
        );
        // And the incorporated protocol comes along with it.
        assert!(r.conforms_bool("PlainCell", "UIScrollViewDelegate"));
        // A category naming an unknown protocol changes nothing.
        assert!(!r.add_category("PlainCell", &["GhostProtocol"]));
        assert!(!r.conforms_bool("PlainCell", "GhostProtocol"));
        // Unknown class: refused.
        assert!(!r.add_category("Ghost", &["UITableViewDelegate"]));
    }
}
