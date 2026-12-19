//! Conservative proof for a neutral ES 1.00 texture composite.
//! This is not a GLSL compiler: it only lowers when every effect branch
//! is demonstrably inactive and the surviving program is a texture sample.

use std::collections::{BTreeMap, HashSet};

const MAX_SOURCE: usize = 65_536;
const MAX_TOKENS: usize = 16_384;
const MAX_NESTING: usize = 24;
const MAX_CONDITIONS: usize = 48;
const MAX_GUARD_TOKENS: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Uniform {
    Bool(bool),
    Float([f32; 4], usize),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Proof {
    pub(super) uv: String,
    pub(super) sampler: String,
    guards: Vec<Guard>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Type {
    Bool,
    Float(usize),
    Sampler2D,
    Other,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Global {
    Uniform(Type),
    Varying(Type),
    Other,
}

#[derive(Clone, Debug, PartialEq)]
enum Scalar {
    Float(f32),
    Bool(bool),
    Uniform {
        name: String,
        boolean: bool,
        lanes: usize,
        lane: usize,
    },
}

impl Scalar {
    fn is_bool(&self) -> bool {
        matches!(self, Self::Bool(_) | Self::Uniform { boolean: true, .. })
    }

    fn evaluate(
        &self,
        read: &mut impl FnMut(&str, bool, usize) -> Option<Uniform>,
    ) -> Option<Scalar> {
        match self {
            Self::Uniform {
                name,
                boolean,
                lanes,
                lane,
            } => match read(name, *boolean, *lanes)? {
                Uniform::Bool(v) if *boolean => Some(Self::Bool(v)),
                Uniform::Float(v, width)
                    if !boolean && width == *lanes && precision_invariant(v[*lane]) =>
                {
                    Some(Self::Float(v[*lane]))
                }
                _ => None,
            },
            Self::Float(v) if !precision_invariant(*v) => None,
            _ => Some(self.clone()),
        }
    }
}

// Only compare numbers exactly representable at the minimum ES lowp
// precision. This is conservative for mediump/highp shaders too: do not
// prove a branch dead if two different precision paths could disagree.
fn precision_invariant(v: f32) -> bool {
    v.abs() < 2.0 && (v * 256.0).fract() == 0.0
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Compare {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Debug, PartialEq)]
enum Guard {
    Bool(Scalar),
    Compare(Scalar, Compare, Scalar),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
}

impl Guard {
    fn evaluate(
        &self,
        read: &mut impl FnMut(&str, bool, usize) -> Option<Uniform>,
    ) -> Option<bool> {
        Some(match self {
            Self::Bool(s) => match s.evaluate(read)? {
                Scalar::Bool(v) => v,
                _ => return None,
            },
            Self::Compare(a, op, b) => match (a.evaluate(read)?, b.evaluate(read)?) {
                (Scalar::Float(a), Scalar::Float(b)) => match op {
                    Compare::Eq => a == b,
                    Compare::Ne => a != b,
                    Compare::Lt => a < b,
                    Compare::Le => a <= b,
                    Compare::Gt => a > b,
                    Compare::Ge => a >= b,
                },
                (Scalar::Bool(a), Scalar::Bool(b)) => match op {
                    Compare::Eq => a == b,
                    Compare::Ne => a != b,
                    _ => return None,
                },
                _ => return None,
            },
            Self::Not(a) => !a.evaluate(read)?,
            Self::And(a, b) => a.evaluate(read)? && b.evaluate(read)?,
            Self::Or(a, b) => a.evaluate(read)? || b.evaluate(read)?,
        })
    }
}

impl Proof {
    pub(super) fn neutral(
        &self,
        mut read: impl FnMut(&str, bool, usize) -> Option<Uniform>,
    ) -> bool {
        self.guards
            .iter()
            .all(|guard| guard.evaluate(&mut read) == Some(false))
    }
}

pub(super) fn prove(source: &str) -> Option<Proof> {
    let source = remove_comments(source)?;
    let high = analyze(&preprocess(&source, true)?)?;
    // A precision-only branch is fine. Never assume a feature define if
    // choosing a different branch could change the supported behavior.
    let medium = analyze(&preprocess(&source, false)?)?;
    (high == medium).then_some(high)
}

fn remove_comments(mut source: &str) -> Option<String> {
    if !source.is_ascii() || source.len() > MAX_SOURCE || source.contains(['\0', '\\', '"', '\'']) {
        return None;
    }
    let mut out = String::new();
    while !source.is_empty() {
        if let Some(tail) = source.strip_prefix("//") {
            source = tail.find('\n').map_or("", |n| &tail[n..]);
        } else if let Some(tail) = source.strip_prefix("/*") {
            let (comment, remaining) = tail.split_once("*/")?;
            out.push(' ');
            out.extend(comment.bytes().filter(|b| *b == b'\n').map(|_| '\n'));
            source = remaining;
        } else {
            out.push(source.as_bytes()[0] as char);
            source = &source[1..];
        }
    }
    Some(out)
}

fn name(s: &str) -> bool {
    s.len() <= 64
        && !s.starts_with("gl_")
        && !matches!(s, "texture2D" | "true" | "false")
        && s.as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

fn precision(s: &str) -> bool {
    matches!(s, "lowp" | "mediump" | "highp")
}

fn lex<'a>(mut s: &'a str, tokens: &mut Vec<&'a str>) {
    while !s.is_empty() {
        s = s.trim_start();
        if s.is_empty() {
            break;
        }
        let bytes = s.as_bytes();
        let size = if bytes[0].is_ascii_digit()
            || (bytes[0] == b'.' && bytes.get(1).is_some_and(u8::is_ascii_digit))
        {
            let mut end = 1;
            while end < bytes.len()
                && matches!(bytes[end], b'0'..=b'9' | b'.' | b'e' | b'E' | b'+' | b'-')
            {
                if matches!(bytes[end], b'+' | b'-') && !matches!(bytes[end - 1], b'e' | b'E') {
                    break;
                }
                end += 1;
            }
            end
        } else if bytes[0].is_ascii_alphabetic() || bytes[0] == b'_' {
            bytes
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count()
        } else if matches!(
            bytes.get(..2),
            Some(b"==" | b"!=" | b"<=" | b">=" | b"||" | b"&&")
        ) {
            2
        } else {
            1
        };
        let (token, tail) = s.split_at(size);
        tokens.push(token);
        s = tail;
    }
}

fn preprocess(source: &str, high_precision: bool) -> Option<Vec<&str>> {
    let mut tokens = Vec::new();
    let mut macros = BTreeMap::<&str, Option<&str>>::new();
    let mut stack = Vec::<(bool, bool, bool)>::new();
    let mut live = true;
    let mut saw_version = false;

    for line in source.lines() {
        let line = line.trim();
        if line.ends_with('\\') {
            return None;
        }
        if let Some(directive) = line.strip_prefix('#') {
            let parts: Vec<_> = directive.split_ascii_whitespace().collect();
            match parts.as_slice() {
                ["version", "100"]
                    if live && stack.is_empty() && tokens.is_empty() && !saw_version =>
                {
                    saw_version = true;
                }
                ["ifdef" | "ifndef", key] => {
                    let defined = match *key {
                        "GL_ES" => true,
                        "GL_FRAGMENT_PRECISION_HIGH" => high_precision,
                        _ if macros.contains_key(key) => true,
                        _ => return None,
                    };
                    if stack.len() >= MAX_NESTING {
                        return None;
                    }
                    let matched = defined == (parts[0] == "ifdef");
                    stack.push((live, matched, false));
                    live &= matched;
                }
                ["else"] => {
                    let (parent, matched, seen_else) = stack.last_mut()?;
                    if *seen_else {
                        return None;
                    }
                    *seen_else = true;
                    live = *parent && !*matched;
                }
                ["endif"] => live = stack.pop()?.0,
                ["define", key, tail @ ..] if name(key) && tail.len() <= 1 => {
                    let item = tail.first().copied();
                    if item.is_some_and(|s| !precision(s) && number(s).is_none()) {
                        return None;
                    }
                    if live && (macros.len() >= 32 || macros.insert(key, item).is_some()) {
                        return None;
                    }
                }
                _ => return None,
            }
        } else if live {
            if line.contains('#') {
                return None;
            }
            let mut row = Vec::new();
            lex(line, &mut row);
            tokens.extend(
                row.into_iter()
                    .filter_map(|s| macros.get(s).copied().unwrap_or(Some(s))),
            );
            if tokens.len() > MAX_TOKENS {
                return None;
            }
        }
    }
    stack.is_empty().then_some(tokens)
}

fn number(s: &str) -> Option<f32> {
    if !s
        .as_bytes()
        .iter()
        .all(|b| b.is_ascii_digit() || matches!(b, b'.' | b'+' | b'-' | b'e' | b'E'))
    {
        return None;
    }
    let n: f32 = s.parse().ok()?;
    n.is_finite().then_some(n)
}

struct Tokens<'a> {
    left: &'a [&'a str],
}

impl<'a> Tokens<'a> {
    fn peek(&self) -> Option<&'a str> {
        self.left.first().copied()
    }
    fn next(&mut self) -> Option<&'a str> {
        let (&item, left) = self.left.split_first()?;
        self.left = left;
        Some(item)
    }
    fn take(&mut self, expect: &str) -> bool {
        if self.peek() == Some(expect) {
            self.next();
            true
        } else {
            false
        }
    }
    fn expect(&mut self, expect: &str) -> Option<()> {
        self.take(expect).then_some(())
    }

    fn balanced(&mut self, open: &'a str, close: &'a str, limit: usize) -> Option<&'a [&'a str]> {
        self.expect(open)?;
        let start = self.left;
        let mut endings = vec![close];
        while let Some(t) = self.next() {
            if start.len() - self.left.len() > limit {
                return None;
            }
            match t {
                "(" => endings.push(")"),
                "{" => endings.push("}"),
                "[" => endings.push("]"),
                ")" | "}" | "]" => {
                    if endings.pop()? != t {
                        return None;
                    }
                    if endings.is_empty() {
                        return Some(&start[..start.len() - self.left.len() - 1]);
                    }
                }
                _ => {}
            }
            if endings.len() > MAX_NESTING {
                return None;
            }
        }
        None
    }
}

fn dtype(s: &str) -> Option<Type> {
    Some(match s {
        "bool" => Type::Bool,
        "float" => Type::Float(1),
        "vec2" => Type::Float(2),
        "vec3" => Type::Float(3),
        "vec4" => Type::Float(4),
        "sampler2D" => Type::Sampler2D,
        "int" | "ivec2" | "ivec3" | "ivec4" | "bvec2" | "bvec3" | "bvec4" | "mat2" | "mat3"
        | "mat4" | "samplerCube" => Type::Other,
        _ => return None,
    })
}

fn analyze(tokens: &[&str]) -> Option<Proof> {
    // Conservatively reject discard even inside an inactive branch rather
    // than supporting output suppression in this limited drawing path.
    if tokens.contains(&"discard") {
        return None;
    }
    let mut t = Tokens { left: tokens };
    let mut globals = BTreeMap::new();
    let mut helpers = HashSet::new();
    while let Some(head) = t.next() {
        match head {
            "precision" => {
                if !precision(t.next()?) {
                    return None;
                }
                dtype(t.next()?)?;
                t.expect(";")?;
            }
            "uniform" | "varying" | "const" => {
                let mut kind = t.next()?;
                if precision(kind) {
                    kind = t.next()?;
                }
                let ty = dtype(kind)?;
                let symbol = t.next()?;
                if !name(symbol) || helpers.contains(symbol) {
                    return None;
                }
                let value = match head {
                    "uniform" => Global::Uniform(ty),
                    "varying" => Global::Varying(ty),
                    _ => {
                        t.expect("=")?;
                        let mut saw_operand = false;
                        let mut depth = 0usize;
                        while let Some(token) = t.next() {
                            match token {
                                ";" if depth == 0 => break,
                                "(" => depth += 1,
                                ")" => depth = depth.checked_sub(1)?,
                                "," | "+" | "-" | "*" | "/" => (),
                                "vec2" | "vec3" | "vec4" | "mat2" | "mat3" | "mat4" => (),
                                value if number(value).is_some() => saw_operand = true,
                                _ => return None,
                            }
                            if depth > MAX_NESTING {
                                return None;
                            }
                        }
                        if !saw_operand {
                            return None;
                        }
                        Global::Other
                    }
                };
                if globals.insert(symbol, value).is_some() {
                    return None;
                }
                if head != "const" {
                    t.expect(";")?;
                }
            }
            kind if kind == "void" || dtype(kind).is_some() => {
                let symbol = t.next()?;
                if symbol == "main" {
                    if kind != "void" {
                        return None;
                    }
                    t.expect("(")?;
                    t.expect(")")?;
                    let body = t.balanced("{", "}", MAX_TOKENS)?;
                    if t.peek().is_some() {
                        return None;
                    }
                    return analyze_main(body, &globals);
                }
                // Opaque unreachable helpers cannot shadow the built-in
                // texture2D or a uniform, nor can the surviving path call them.
                if !name(symbol) || globals.contains_key(symbol) || !helpers.insert(symbol) {
                    return None;
                }
                t.balanced("(", ")", MAX_GUARD_TOKENS)?;
                t.balanced("{", "}", MAX_TOKENS)?;
            }
            _ => return None,
        }
    }
    None
}

fn analyze_main(body: &[&str], globals: &BTreeMap<&str, Global>) -> Option<Proof> {
    let mut t = Tokens { left: body };
    let mut aliases = BTreeMap::new();
    let mut output = None;
    let mut guards = Vec::new();

    let forward = |symbol, aliases: &BTreeMap<_, _>| {
        if globals.get(symbol) == Some(&Global::Varying(Type::Float(2))) {
            Some(symbol)
        } else {
            aliases.get(symbol).copied()
        }
    };
    while let Some(head) = t.next() {
        match head {
            "if" => loop {
                if guards.len() >= MAX_CONDITIONS {
                    return None;
                }
                let mut cond = Tokens {
                    left: t.balanced("(", ")", MAX_GUARD_TOKENS)?,
                };
                let guard = disjunction(&mut cond, globals, 0)?;
                if cond.peek().is_some() {
                    return None;
                }
                guards.push(guard);
                t.balanced("{", "}", MAX_TOKENS)?;
                if !t.take("else") {
                    break;
                }
                t.expect("if")?;
            },
            "vec2" if output.is_none() => {
                let dst = t.next()?;
                if aliases.len() >= 16
                    || !name(dst)
                    || globals.contains_key(dst)
                    || aliases.contains_key(dst)
                {
                    return None;
                }
                t.expect("=")?;
                let src = forward(t.next()?, &aliases)?;
                t.expect(";")?;
                aliases.insert(dst, src);
            }
            "gl_FragColor" if output.is_none() => {
                t.expect("=")?;
                t.expect("texture2D")?;
                t.expect("(")?;
                let sampler = t.next()?;
                if globals.get(sampler) != Some(&Global::Uniform(Type::Sampler2D)) {
                    return None;
                }
                t.expect(",")?;
                let uv = forward(t.next()?, &aliases)?;
                t.expect(")")?;
                t.expect(";")?;
                output = Some((uv.to_owned(), sampler.to_owned()));
            }
            _ => return None,
        }
    }
    let (uv, sampler) = output?;
    Some(Proof {
        uv,
        sampler,
        guards,
    })
}

fn disjunction(t: &mut Tokens, globals: &BTreeMap<&str, Global>, depth: usize) -> Option<Guard> {
    let mut result = conjunction(t, globals, depth)?;
    while t.take("||") {
        result = Guard::Or(Box::new(result), Box::new(conjunction(t, globals, depth)?));
    }
    Some(result)
}

fn conjunction(t: &mut Tokens, globals: &BTreeMap<&str, Global>, depth: usize) -> Option<Guard> {
    let mut result = predicate(t, globals, depth)?;
    while t.take("&&") {
        result = Guard::And(Box::new(result), Box::new(predicate(t, globals, depth)?));
    }
    Some(result)
}

fn predicate(t: &mut Tokens, globals: &BTreeMap<&str, Global>, depth: usize) -> Option<Guard> {
    if depth >= MAX_NESTING {
        return None;
    }
    if t.take("!") {
        return Some(Guard::Not(Box::new(predicate(t, globals, depth + 1)?)));
    }
    if t.take("(") {
        let g = disjunction(t, globals, depth + 1)?;
        t.expect(")")?;
        return Some(g);
    }

    let a = scalar(t, globals)?;
    let op = match t.peek() {
        Some("==") => Compare::Eq,
        Some("!=") => Compare::Ne,
        Some("<") => Compare::Lt,
        Some("<=") => Compare::Le,
        Some(">") => Compare::Gt,
        Some(">=") => Compare::Ge,
        _ => return a.is_bool().then_some(Guard::Bool(a)),
    };
    t.next();
    let b = scalar(t, globals)?;
    if a.is_bool() != b.is_bool() || (a.is_bool() && !matches!(op, Compare::Eq | Compare::Ne)) {
        return None;
    }
    Some(Guard::Compare(a, op, b))
}

fn scalar(t: &mut Tokens, globals: &BTreeMap<&str, Global>) -> Option<Scalar> {
    let item = t.next()?;
    if item == "-" || item == "+" {
        let n = number(t.next()?)?;
        return Some(Scalar::Float(if item == "-" { -n } else { n }));
    }
    if let Some(n) = number(item) {
        return Some(Scalar::Float(n));
    }
    if matches!(item, "true" | "false") {
        return Some(Scalar::Bool(item == "true"));
    }

    let (boolean, lanes) = match globals.get(item)? {
        Global::Uniform(Type::Bool) => (true, 1),
        Global::Uniform(Type::Float(n)) => (false, *n),
        _ => return None,
    };
    let lane = if t.take(".") {
        if boolean || lanes == 1 {
            return None;
        }
        let component = match t.next()? {
            "x" | "r" | "s" => 0,
            "y" | "g" | "t" => 1,
            "z" | "b" | "p" => 2,
            "w" | "a" | "q" => 3,
            _ => return None,
        };
        if component >= lanes {
            return None;
        }
        component
    } else {
        if lanes != 1 {
            return None;
        }
        0
    };
    Some(Scalar::Uniform {
        name: item.into(),
        boolean,
        lanes,
        lane,
    })
}
#[cfg(test)]
mod tests {
    use super::*;

    const POST: &str = r#"
        #ifdef GL_ES
        #ifdef GL_FRAGMENT_PRECISION_HIGH
        #define LOCAL_PRECISION highp
        #else
        #define LOCAL_PRECISION mediump
        #endif
        #else
        #define LOCAL_PRECISION
        #endif
        #define COUNT 3.0
        precision mediump float;
        varying vec2 in_uv;
        uniform sampler2D renamed_sampler;
        uniform vec2 movement;
        uniform bool tint_enabled;
        uniform LOCAL_PRECISION float zoom;
        uniform float patch_count;
        const float spacing = 1.0 / COUNT;
        float opaque_helper(vec2 p) { return length(p); }
        void main() {
            vec2 sample_at = in_uv;
            if (movement.x != 0.0 || movement.y != 0.0) {
                sample_at.x += spacing;
            }
            if ((zoom > 0.0 && !tint_enabled) || patch_count != 1.0) {
                sample_at.y = opaque_helper(sample_at);
            } else if (tint_enabled) {
                sample_at.y -= 0.25;
            }
            gl_FragColor = texture2D(renamed_sampler, sample_at);
        }
    "#;

    fn zeros_except_patch(name: &str, boolean: bool, lanes: usize) -> Option<Uniform> {
        if boolean {
            return Some(Uniform::Bool(false));
        }
        let v = if name == "patch_count" { 1.0 } else { 0.0 };
        Some(Uniform::Float([v, 0.0, 0.0, 0.0], lanes))
    }

    #[test]
    fn renamed_uniforms_and_aliases_can_compile_only_a_proven_texture_sample() {
        let p = prove(POST).expect("known syntax");
        assert_eq!(p.sampler, "renamed_sampler");
        assert_eq!(p.uv, "in_uv");
        assert!(p.neutral(zeros_except_patch));
        assert!(prove(
            "varying vec2 v; uniform sampler2D s; void main(){gl_FragColor=texture2D(s,v);}"
        )
        .unwrap()
        .neutral(|_, _, _| panic!("unconditional sample must not read uniforms")));
    }

    #[test]
    fn active_or_unknown_guard_never_draws_the_neutral_mesh() {
        let p = prove(POST).unwrap();
        assert!(!p.neutral(|name, boolean, lanes| {
            if name == "movement" {
                Some(Uniform::Float([0.0, 0.1, 0.0, 0.0], lanes))
            } else {
                zeros_except_patch(name, boolean, lanes)
            }
        }));
        assert!(!p.neutral(|name, boolean, lanes| {
            if name == "tint_enabled" {
                None
            } else {
                zeros_except_patch(name, boolean, lanes)
            }
        }));
        assert!(!p.neutral(|_, boolean, lanes| {
            if boolean {
                Some(Uniform::Bool(false))
            } else {
                Some(Uniform::Float([0.0; 4], lanes))
            }
        }));
    }

    #[test]
    fn discard_helpers_in_guard_or_surviving_output_must_be_rejected() {
        for s in [
            POST.replace("sample_at.x += spacing;", "discard;"),
            POST.replace("zoom > 0.0", "opaque_helper(sample_at) > 0.0"),
            POST.replace(
                "texture2D(renamed_sampler, sample_at)",
                "texture2D(renamed_sampler, sample_at) * 0.5",
            ),
            POST.replace(
                "vec2 sample_at = in_uv;",
                "vec2 sample_at = in_uv; sample_at.x += 1.0;",
            ),
            POST.replace("} else if (tint_enabled) {", "} else {"),
            POST.replace("float opaque_helper", "float texture2D"),
            POST.replace("#define COUNT 3.0", "#define COUNT(x) x"),
            POST.replace("sample_at.x += spacing;", "sample_at[) = spacing;"),
        ] {
            assert!(prove(&s).is_none());
        }
    }

    #[test]
    fn sampler_varying_shape_and_finite_guard_values_are_required() {
        assert!(prove(&POST.replace("varying vec2 in_uv;", "varying vec3 in_uv;")).is_none());
        assert!(prove(&POST.replace(
            "uniform sampler2D renamed_sampler;",
            "uniform float renamed_sampler;"
        ))
        .is_none());
        assert!(!prove(POST).unwrap().neutral(|name, boolean, lanes| {
            if name == "zoom" {
                Some(Uniform::Float([f32::NAN; 4], lanes))
            } else {
                zeros_except_patch(name, boolean, lanes)
            }
        }));
    }
}
