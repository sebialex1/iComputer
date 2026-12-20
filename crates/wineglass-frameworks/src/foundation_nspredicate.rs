//! NSPredicate format-string parsing and evaluation.
//!
//! Covered call set (documented Foundation semantics):
//! `+predicateWithFormat:`, `+predicateWithValue:`, `-predicateFormat`,
//! `-evaluateWithObject:`. Everything else is answered with the safe default
//! (nil / NO) and recorded in the ranked missing-API log below.
//!
//! The evaluator is a self-contained parser plus a trait-based object model so
//! the grammar and comparison semantics are unit-testable without guest
//! memory. Values are read only from objects the runtime already models:
//! NSString, NSArray, NSDictionary, NSDate (as a number) and NSData length.
//! There is no NSNumber storage in this runtime, so numeric literals compare
//! against numbers only when the object model can produce one.
//!
//! Unsupported constructs (substitution variables, `%@`/`%K` tokens, block
//! predicates, `[n]` modifiers, regex quantifier ranges) never guess: the
//! predicate fails and one ranked missing-API line is logged per selector.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

/// Bound on a predicate format string, matching the NSString format budget.
const MAX_FORMAT: usize = 16 * 1024;
/// Bound on recursive descent so a hostile format cannot exhaust the stack.
const MAX_DEPTH: usize = 64;
const LOG_LIMIT: usize = 128;

// ---------------------------------------------------------------------------
// Object model
// ---------------------------------------------------------------------------

/// Read access to the objects a predicate can observe. Implemented by the
/// runtime for guest objects and by tests for plain in-memory values.
pub(super) trait Model {
    /// Text of an NSString-like object.
    fn text(&self, id: u64) -> Option<&str>;
    /// Elements of an NSArray-like object.
    fn children(&self, id: u64) -> Option<Vec<u64>>;
    /// Value stored for `key` in an NSDictionary-like object.
    fn get(&self, id: u64, key: &str) -> Option<u64>;
    /// Numeric value (NSDate is the only modelled source today).
    fn number(&self, id: u64) -> Option<f64>;
    /// Element count for collections and strings.
    fn count(&self, id: u64) -> Option<usize>;
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Value {
    Nil,
    Bool(bool),
    Number(f64),
    Text(String),
    List(Vec<Value>),
    Object(u64),
}

// ---------------------------------------------------------------------------
// Grammar
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Expr {
    SelfRef,
    Key(String),
    Literal(Value),
    List(Vec<Expr>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum StrOp {
    BeginsWith,
    EndsWith,
    Contains,
    Like,
    Matches,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Mods {
    pub(super) caseless: bool,
    pub(super) diacritic: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Quant {
    Any,
    All,
    None,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Test {
    Compare(Cmp, Mods, Expr),
    Str(StrOp, Mods, Expr),
    In(Expr),
    Between(Expr, Expr),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Pred {
    True,
    False,
    And(Box<Pred>, Box<Pred>),
    Or(Box<Pred>, Box<Pred>),
    Not(Box<Pred>),
    Test(Expr, Test),
    Quantified(Quant, Expr, Expr, Test),
}

/// Parse a predicate format string. `Err` carries the reason recorded in the
/// missing-API line.
pub(super) fn parse(format: &str) -> Result<Pred, &'static str> {
    if format.len() > MAX_FORMAT {
        return Err("format-too-long");
    }
    let mut p = Parser {
        chars: format.chars().collect(),
        pos: 0,
        depth: 0,
    };
    let pred = p.predicate()?;
    p.ws();
    if p.pos != p.chars.len() {
        return Err("trailing-tokens");
    }
    Ok(pred)
}

struct Parser {
    chars: Vec<char>,
    pos: usize,
    depth: usize,
}

impl Parser {
    fn ws(&mut self) {
        while matches!(self.peek(), Some(c) if c.is_whitespace()) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn peek_at(&self, n: usize) -> Option<char> {
        self.chars.get(self.pos + n).copied()
    }

    fn eat(&mut self, c: char) -> bool {
        self.ws();
        if self.peek() == Some(c) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn enter(&mut self) -> Result<(), &'static str> {
        self.depth += 1;
        if self.depth > MAX_DEPTH {
            return Err("nesting-too-deep");
        }
        Ok(())
    }

    fn predicate(&mut self) -> Result<Pred, &'static str> {
        self.enter()?;
        let mut left = self.conjunction()?;
        loop {
            self.ws();
            if self.keyword("OR") {
                let right = self.conjunction()?;
                left = Pred::Or(Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        self.depth -= 1;
        Ok(left)
    }

    fn conjunction(&mut self) -> Result<Pred, &'static str> {
        let mut left = self.unary()?;
        loop {
            self.ws();
            if self.keyword("AND") {
                let right = self.unary()?;
                left = Pred::And(Box::new(left), Box::new(right));
            } else {
                break;
            }
        }
        Ok(left)
    }

    fn unary(&mut self) -> Result<Pred, &'static str> {
        self.enter()?;
        self.ws();
        let out = if self.keyword("NOT") {
            Pred::Not(Box::new(self.unary()?))
        } else {
            self.primary()?
        };
        self.depth -= 1;
        Ok(out)
    }

    /// Consume `word` only when it stands alone as an identifier.
    fn keyword(&mut self, word: &str) -> bool {
        self.ws();
        let start = self.pos;
        let mut i = 0;
        for want in word.chars() {
            if self.peek_at(i) != Some(want) {
                self.pos = start;
                return false;
            }
            i += 1;
        }
        if matches!(self.peek_at(i), Some(c) if c.is_alphanumeric() || c == '_' || c == '.') {
            self.pos = start;
            return false;
        }
        self.pos += i;
        true
    }

    fn primary(&mut self) -> Result<Pred, &'static str> {
        self.ws();
        if self.eat('(') {
            let inner = self.predicate()?;
            if !self.eat(')') {
                return Err("expected-close-paren");
            }
            return Ok(inner);
        }
        if self.keyword("TRUEPREDICATE") {
            return Ok(Pred::True);
        }
        if self.keyword("FALSEPREDICATE") {
            return Ok(Pred::False);
        }
        if let Some(quant) = self.quantifier() {
            return self.quantified(quant);
        }
        self.comparison()
    }

    fn quantifier(&mut self) -> Option<Quant> {
        for (word, quant) in [
            ("ANY", Quant::Any),
            ("SOME", Quant::Any),
            ("ALL", Quant::All),
            ("NONE", Quant::None),
        ] {
            if self.keyword(word) {
                return Some(quant);
            }
        }
        None
    }

    /// `ANY <collection>[.<attribute>] <op> <value>`. The collection is the
    /// key path minus its last component; a single component means the
    /// collection itself and each element is compared via SELF.
    fn quantified(&mut self, quant: Quant) -> Result<Pred, &'static str> {
        let left = self.expr()?;
        let (collection, element) = match left {
            Expr::SelfRef => (Expr::SelfRef, Expr::SelfRef),
            Expr::List(items) => (Expr::List(items), Expr::SelfRef),
            Expr::Key(path) => match path.rsplit_once('.') {
                Some((head, tail)) if !tail.is_empty() && !head.is_empty() => {
                    (Expr::Key(head.to_owned()), Expr::Key(tail.to_owned()))
                }
                _ => (Expr::Key(path), Expr::SelfRef),
            },
            Expr::Literal(_) => return Err("aggregate-over-literal"),
        };
        let test = self.test_tail()?;
        Ok(Pred::Quantified(quant, collection, element, test))
    }

    fn comparison(&mut self) -> Result<Pred, &'static str> {
        let left = self.expr()?;
        let test = self.test_tail()?;
        Ok(Pred::Test(left, test))
    }

    /// Operator plus right-hand side, shared by plain and quantified forms.
    fn test_tail(&mut self) -> Result<Test, &'static str> {
        self.ws();
        if let Some(op) = self.symbol_op() {
            // String options also apply to equality and ordering operators.
            let mods = self.modifiers()?;
            let right = self.expr()?;
            return Ok(Test::Compare(op, mods, right));
        }
        if self.keyword("BETWEEN") {
            if !self.eat('{') {
                return Err("between-needs-list");
            }
            let lo = self.expr()?;
            if !self.eat(',') {
                return Err("between-needs-two-bounds");
            }
            let hi = self.expr()?;
            if !self.eat('}') {
                return Err("between-needs-close-brace");
            }
            return Ok(Test::Between(lo, hi));
        }
        if self.keyword("IN") {
            let right = self.expr()?;
            return Ok(Test::In(right));
        }
        for (word, op) in [
            ("BEGINSWITH", StrOp::BeginsWith),
            ("ENDSWITH", StrOp::EndsWith),
            ("CONTAINS", StrOp::Contains),
            ("LIKE", StrOp::Like),
            ("MATCHES", StrOp::Matches),
        ] {
            if self.keyword(word) {
                let mods = self.modifiers()?;
                let right = self.expr()?;
                return Ok(Test::Str(op, mods, right));
            }
        }
        Err("expected-operator")
    }

    fn symbol_op(&mut self) -> Option<Cmp> {
        let two = (self.peek(), self.peek_at(1));
        let op = match two {
            (Some('='), Some('=')) => (Cmp::Eq, 2),
            (Some('!'), Some('=')) => (Cmp::Ne, 2),
            (Some('<'), Some('>')) => (Cmp::Ne, 2),
            (Some('<'), Some('=')) => (Cmp::Le, 2),
            (Some('>'), Some('=')) => (Cmp::Ge, 2),
            (Some('='), _) => (Cmp::Eq, 1),
            (Some('<'), _) => (Cmp::Lt, 1),
            (Some('>'), _) => (Cmp::Gt, 1),
            _ => return None,
        };
        self.pos += op.1;
        Some(op.0)
    }

    /// `[c]`, `[d]`, `[cd]` string-comparison options. `[n]` is documented but
    /// unimplemented, so it is reported instead of approximated.
    fn modifiers(&mut self) -> Result<Mods, &'static str> {
        self.ws();
        if !self.eat('[') {
            return Ok(Mods::default());
        }
        let mut mods = Mods::default();
        loop {
            self.ws();
            match self.peek() {
                Some('c') => {
                    mods.caseless = true;
                    self.pos += 1;
                }
                Some('d') => {
                    mods.diacritic = true;
                    self.pos += 1;
                }
                Some('n') => return Err("modifier-n-unsupported"),
                Some(']') => {
                    self.pos += 1;
                    return Ok(mods);
                }
                _ => return Err("bad-string-modifier"),
            }
        }
    }

    fn expr(&mut self) -> Result<Expr, &'static str> {
        self.enter()?;
        self.ws();
        let out = match self.peek() {
            Some('\'') | Some('"') => Expr::Literal(Value::Text(self.quoted()?)),
            Some('{') => {
                self.pos += 1;
                let mut items = Vec::new();
                if !self.eat('}') {
                    loop {
                        items.push(self.expr()?);
                        if self.eat(',') {
                            continue;
                        }
                        if self.eat('}') {
                            break;
                        }
                        return Err("bad-list-literal");
                    }
                }
                Expr::List(items)
            }
            Some('$') => return Err("substitution-variable"),
            Some('%') => return Err("format-substitution"),
            Some(c) if c == '-' || c == '+' || c.is_ascii_digit() => {
                Expr::Literal(Value::Number(self.number()?))
            }
            Some(c) if c.is_alphabetic() || c == '_' || c == '@' => {
                let word = self.ident();
                match word.as_str() {
                    "YES" | "TRUE" | "true" => Expr::Literal(Value::Bool(true)),
                    "NO" | "FALSE" | "false" => Expr::Literal(Value::Bool(false)),
                    "NIL" | "nil" | "NULL" | "null" => Expr::Literal(Value::Nil),
                    "SELF" => Expr::SelfRef,
                    _ => match word.strip_prefix("SELF.") {
                        Some(rest) if !rest.is_empty() => Expr::Key(rest.to_owned()),
                        _ => Expr::Key(word),
                    },
                }
            }
            _ => return Err("unexpected-token"),
        };
        self.depth -= 1;
        Ok(out)
    }

    fn ident(&mut self) -> String {
        let start = self.pos;
        while matches!(self.peek(), Some(c) if c.is_alphanumeric() || matches!(c, '_' | '.' | '@'))
        {
            self.pos += 1;
        }
        self.chars[start..self.pos].iter().collect()
    }

    fn number(&mut self) -> Result<f64, &'static str> {
        let start = self.pos;
        if matches!(self.peek(), Some('-') | Some('+')) {
            self.pos += 1;
        }
        if self.peek() == Some('0') && matches!(self.peek_at(1), Some('x') | Some('X')) {
            self.pos += 2;
            let digits_start = self.pos;
            while matches!(self.peek(), Some(c) if c.is_ascii_hexdigit()) {
                self.pos += 1;
            }
            let text: String = self.chars[start..self.pos].iter().collect();
            return i64::from_str_radix(&text, 16)
                .or_else(|_| {
                    u64::from_str_radix(text.trim_start_matches("0x"), 16).map(|v| v as i64)
                })
                .map(|v| v as f64)
                .map_err(|_| {
                    self.pos = digits_start;
                    "bad-number"
                });
        }
        let mut seen_digit = false;
        while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
            seen_digit = true;
            self.pos += 1;
        }
        if self.peek() == Some('.') {
            self.pos += 1;
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                seen_digit = true;
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some('e') | Some('E')) {
            self.pos += 1;
            if matches!(self.peek(), Some('-') | Some('+')) {
                self.pos += 1;
            }
            while matches!(self.peek(), Some(c) if c.is_ascii_digit()) {
                self.pos += 1;
            }
        }
        if !seen_digit {
            return Err("bad-number");
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        text.parse::<f64>().map_err(|_| "bad-number")
    }

    fn quoted(&mut self) -> Result<String, &'static str> {
        let quote = self.peek().ok_or("unterminated-string")?;
        self.pos += 1;
        let mut out = String::new();
        loop {
            let c = self.peek().ok_or("unterminated-string")?;
            self.pos += 1;
            if c == quote {
                return Ok(out);
            }
            if c != '\\' {
                out.push(c);
                continue;
            }
            let esc = self.peek().ok_or("unterminated-string")?;
            self.pos += 1;
            match esc {
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'a' => out.push('\u{7}'),
                'b' => out.push('\u{8}'),
                'f' => out.push('\u{c}'),
                'v' => out.push('\u{b}'),
                '0' => out.push('\0'),
                '\\' | '\'' | '"' => out.push(esc),
                'u' | 'U' => {
                    let mut code = 0u32;
                    for _ in 0..4 {
                        let d = self.peek().ok_or("bad-unicode-escape")?;
                        let v = d.to_digit(16).ok_or("bad-unicode-escape")?;
                        code = code * 16 + v;
                        self.pos += 1;
                    }
                    out.push(char::from_u32(code).ok_or("bad-unicode-escape")?);
                }
                _ => return Err("bad-escape"),
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Evaluation
// ---------------------------------------------------------------------------

/// Evaluate a parsed predicate against `root`.
pub(super) fn evaluate(pred: &Pred, model: &dyn Model, root: u64) -> Result<bool, &'static str> {
    match pred {
        Pred::True => Ok(true),
        Pred::False => Ok(false),
        Pred::And(a, b) => Ok(evaluate(a, model, root)? && evaluate(b, model, root)?),
        Pred::Or(a, b) => Ok(evaluate(a, model, root)? || evaluate(b, model, root)?),
        Pred::Not(inner) => Ok(!evaluate(inner, model, root)?),
        Pred::Test(lhs, test) => {
            let value = eval_expr(lhs, model, root)?;
            apply_test(&value, test, model, root)
        }
        Pred::Quantified(quant, collection, element, test) => {
            let value = eval_expr(collection, model, root)?;
            let items = elements(&value, model)?;
            let mut any = false;
            let mut all = true;
            for item in &items {
                let subject = eval_path_from(item, element, model)?;
                let hit = apply_test(&subject, test, model, root)?;
                any |= hit;
                all &= hit;
            }
            Ok(match quant {
                Quant::Any => any,
                Quant::All => all,
                Quant::None => !any,
            })
        }
    }
}

fn eval_expr(expr: &Expr, model: &dyn Model, root: u64) -> Result<Value, &'static str> {
    match expr {
        Expr::SelfRef => Ok(Value::Object(root)),
        Expr::Literal(v) => Ok(v.clone()),
        Expr::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(eval_expr(item, model, root)?);
            }
            Ok(Value::List(values))
        }
        Expr::Key(_) => eval_path_from(&Value::Object(root), expr, model),
    }
}

/// Resolve `expr` (a key path or SELF) starting from an already-evaluated value.
fn eval_path_from(base: &Value, expr: &Expr, model: &dyn Model) -> Result<Value, &'static str> {
    let Expr::Key(path) = expr else {
        if matches!(expr, Expr::SelfRef) {
            return Ok(base.clone());
        }
        return eval_expr_detached(expr, model);
    };
    let mut current = base.clone();
    for part in path.split('.') {
        if part.is_empty() {
            return Err("bad-keypath");
        }
        if let Some(op) = part.strip_prefix('@') {
            current = collection_op(&current, op, model)?;
            continue;
        }
        current = match &current {
            Value::Object(id) => match model.get(*id, part) {
                Some(value) => Value::Object(value),
                None => Value::Nil,
            },
            Value::Nil => Value::Nil,
            _ => return Err("keypath-into-non-object"),
        };
    }
    Ok(current)
}

/// Literal and list expressions do not depend on the base value.
fn eval_expr_detached(expr: &Expr, model: &dyn Model) -> Result<Value, &'static str> {
    match expr {
        Expr::Literal(v) => Ok(v.clone()),
        Expr::List(items) => {
            let mut values = Vec::with_capacity(items.len());
            for item in items {
                values.push(eval_path_from(&Value::Nil, item, model)?);
            }
            Ok(Value::List(values))
        }
        Expr::SelfRef => Ok(Value::Nil),
        Expr::Key(_) => Err("bad-keypath"),
    }
}

fn collection_op(value: &Value, op: &str, model: &dyn Model) -> Result<Value, &'static str> {
    match op {
        "count" => {
            let count = match value {
                Value::List(items) => items.len(),
                Value::Object(id) => model.count(*id).ok_or("count-of-non-collection")?,
                Value::Nil => 0,
                _ => return Err("count-of-non-collection"),
            };
            Ok(Value::Number(count as f64))
        }
        _ => Err("collection-operator-unsupported"),
    }
}

/// Elements of a collection value; a non-collection has no elements.
fn elements(value: &Value, model: &dyn Model) -> Result<Vec<Value>, &'static str> {
    match value {
        Value::List(items) => Ok(items.clone()),
        Value::Object(id) => match model.children(*id) {
            Some(ids) => Ok(ids.into_iter().map(Value::Object).collect()),
            None => Ok(Vec::new()),
        },
        Value::Nil => Ok(Vec::new()),
        _ => Ok(Vec::new()),
    }
}

fn apply_test(
    lhs: &Value,
    test: &Test,
    model: &dyn Model,
    root: u64,
) -> Result<bool, &'static str> {
    match test {
        Test::Compare(op, mods, rhs) => {
            let right = eval_expr(rhs, model, root)?;
            Ok(compare_optioned(*op, *mods, lhs, &right, model))
        }
        Test::Str(op, mods, rhs) => {
            let right = eval_expr(rhs, model, root)?;
            string_test(*op, *mods, lhs, &right, model)
        }
        Test::In(list) => {
            let right = eval_expr(list, model, root)?;
            for item in elements(&right, model)? {
                if equal(lhs, &item, model) {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        Test::Between(lo, hi) => {
            let low = eval_expr(lo, model, root)?;
            let high = eval_expr(hi, model, root)?;
            Ok(compare(Cmp::Ge, lhs, &low, model) && compare(Cmp::Le, lhs, &high, model))
        }
    }
}

/// Text form of a value, if it has one. Objects use the modelled text table.
fn as_text<'a>(value: &'a Value, model: &'a dyn Model) -> Option<Cow<'a, str>> {
    match value {
        Value::Text(s) => Some(Cow::Borrowed(s.as_str())),
        Value::Object(id) => model.text(*id).map(Cow::Borrowed),
        _ => None,
    }
}

fn as_number(value: &Value, model: &dyn Model) -> Option<f64> {
    match value {
        Value::Number(n) => Some(*n),
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Object(id) => model.number(*id),
        _ => None,
    }
}

fn is_nil(value: &Value) -> bool {
    matches!(value, Value::Nil)
}

fn equal(a: &Value, b: &Value, model: &dyn Model) -> bool {
    if is_nil(a) || is_nil(b) {
        return is_nil(a) && is_nil(b);
    }
    if let (Some(x), Some(y)) = (as_number(a, model), as_number(b, model)) {
        return x == y;
    }
    if let (Some(x), Some(y)) = (as_text(a, model), as_text(b, model)) {
        return x == y;
    }
    match (a, b) {
        (Value::List(x), Value::List(y)) => {
            x.len() == y.len() && x.iter().zip(y).all(|(l, r)| equal(l, r, model))
        }
        (Value::Object(x), Value::Object(y)) => x == y,
        _ => false,
    }
}

fn compare(op: Cmp, a: &Value, b: &Value, model: &dyn Model) -> bool {
    match op {
        Cmp::Eq => equal(a, b, model),
        Cmp::Ne => !equal(a, b, model),
        _ => {
            if is_nil(a) || is_nil(b) {
                return false;
            }
            let ordering = if let (Some(x), Some(y)) = (as_number(a, model), as_number(b, model)) {
                x.partial_cmp(&y)
            } else if let (Some(x), Some(y)) = (as_text(a, model), as_text(b, model)) {
                Some(x.as_ref().cmp(y.as_ref()))
            } else {
                None
            };
            let Some(ordering) = ordering else {
                return false;
            };
            match op {
                Cmp::Lt => ordering.is_lt(),
                Cmp::Le => ordering.is_le(),
                Cmp::Gt => ordering.is_gt(),
                Cmp::Ge => ordering.is_ge(),
                Cmp::Eq | Cmp::Ne => unreachable!(),
            }
        }
    }
}

/// Ordering/equality with `[c]`/`[d]` options applied to text operands.
fn compare_optioned(op: Cmp, mods: Mods, a: &Value, b: &Value, model: &dyn Model) -> bool {
    if (mods.caseless || mods.diacritic) && !is_nil(a) && !is_nil(b) {
        if let (Some(x), Some(y)) = (as_text(a, model), as_text(b, model)) {
            let x = normalize(&x, mods);
            let y = normalize(&y, mods);
            return match op {
                Cmp::Eq => x == y,
                Cmp::Ne => x != y,
                Cmp::Lt => x < y,
                Cmp::Le => x <= y,
                Cmp::Gt => x > y,
                Cmp::Ge => x >= y,
            };
        }
    }
    compare(op, a, b, model)
}

fn string_test(
    op: StrOp,
    mods: Mods,
    lhs: &Value,
    rhs: &Value,
    model: &dyn Model,
) -> Result<bool, &'static str> {
    // CONTAINS on a collection is membership, per NSArray semantics.
    if op == StrOp::Contains {
        if let Ok(items) = elements(lhs, model) {
            if !items.is_empty() {
                return Ok(items.iter().any(|item| {
                    as_text(item, model)
                        .zip(as_text(rhs, model))
                        .map(|(a, b)| normalize(&a, mods) == normalize(&b, mods))
                        .unwrap_or_else(|| equal(item, rhs, model))
                }));
            }
        }
    }
    let Some(left) = as_text(lhs, model) else {
        return Ok(false);
    };
    let Some(right) = as_text(rhs, model) else {
        return Ok(false);
    };
    let left = normalize(&left, mods);
    let right = normalize(&right, mods);
    Ok(match op {
        StrOp::BeginsWith => left.starts_with(right.as_ref()),
        StrOp::EndsWith => left.ends_with(right.as_ref()),
        StrOp::Contains => left.contains(right.as_ref()),
        StrOp::Like => like_matches(right.as_ref(), left.as_ref()),
        StrOp::Matches => {
            let pattern: Vec<char> = right.chars().collect();
            let alts = regex::compile(&pattern)?;
            regex::is_match(&alts, &left.chars().collect::<Vec<_>>())
        }
    })
}

fn normalize(text: &str, mods: Mods) -> Cow<'_, str> {
    if !mods.caseless && !mods.diacritic {
        return Cow::Borrowed(text);
    }
    let folded: Cow<'_, str> = if mods.diacritic {
        Cow::Owned(text.chars().map(strip_diacritic).collect())
    } else {
        Cow::Borrowed(text)
    };
    if mods.caseless {
        Cow::Owned(folded.to_lowercase())
    } else {
        folded
    }
}

/// Latin-1 Supplement and Latin Extended-A letters that games' data uses.
/// Anything outside the table is compared unchanged.
fn strip_diacritic(c: char) -> char {
    match c {
        'A'..='Z' | 'a'..='z' | '0'..='9' => c,
        '\u{c0}'..='\u{c5}' | '\u{100}' | '\u{102}' | '\u{104}' | '\u{1cd}' => 'A',
        '\u{e0}'..='\u{e5}' | '\u{101}' | '\u{103}' | '\u{105}' | '\u{1ce}' => 'a',
        '\u{c7}' | '\u{106}' | '\u{10c}' => 'C',
        '\u{e7}' | '\u{107}' | '\u{10d}' => 'c',
        '\u{10e}' | '\u{110}' | '\u{1d0}' => 'D',
        '\u{10f}' | '\u{111}' | '\u{1d1}' => 'd',
        '\u{c8}'..='\u{cb}' | '\u{112}' | '\u{114}' | '\u{116}' | '\u{118}' | '\u{11a}' => 'E',
        '\u{e8}'..='\u{eb}' | '\u{113}' | '\u{115}' | '\u{117}' | '\u{119}' | '\u{11b}' => 'e',
        '\u{11c}' | '\u{11e}' | '\u{120}' | '\u{122}' => 'G',
        '\u{11d}' | '\u{11f}' | '\u{121}' | '\u{123}' => 'g',
        '\u{124}' | '\u{126}' => 'H',
        '\u{125}' | '\u{127}' => 'h',
        '\u{cc}'..='\u{cf}' | '\u{128}' | '\u{12a}' | '\u{12c}' | '\u{12e}' | '\u{130}' => 'I',
        '\u{ec}'..='\u{ef}' | '\u{129}' | '\u{12b}' | '\u{12d}' | '\u{12f}' | '\u{131}' => 'i',
        '\u{132}' => 'I',
        '\u{133}' => 'i',
        '\u{136}' => 'J',
        '\u{137}' => 'j',
        '\u{139}' => 'K',
        '\u{13a}' => 'k',
        '\u{13b}' | '\u{13d}' | '\u{13f}' | '\u{141}' => 'L',
        '\u{13c}' | '\u{13e}' | '\u{140}' | '\u{142}' => 'l',
        '\u{d1}' | '\u{143}' | '\u{145}' | '\u{147}' | '\u{14a}' => 'N',
        '\u{f1}' | '\u{144}' | '\u{146}' | '\u{148}' | '\u{14b}' => 'n',
        '\u{d2}'..='\u{d6}'
        | '\u{d8}'
        | '\u{150}'
        | '\u{152}'
        | '\u{154}'
        | '\u{156}'
        | '\u{158}' => 'O',
        '\u{f2}'..='\u{f6}'
        | '\u{f8}'
        | '\u{151}'
        | '\u{153}'
        | '\u{155}'
        | '\u{157}'
        | '\u{159}' => 'o',
        '\u{15a}' | '\u{15c}' | '\u{15e}' => 'S',
        '\u{15b}' | '\u{15d}' | '\u{15f}' => 's',
        '\u{160}' | '\u{162}' | '\u{164}' => 'T',
        '\u{161}' | '\u{163}' | '\u{165}' => 't',
        '\u{d9}'..='\u{dc}'
        | '\u{168}'
        | '\u{16a}'
        | '\u{16c}'
        | '\u{16e}'
        | '\u{170}'
        | '\u{172}' => 'U',
        '\u{f9}'..='\u{fc}'
        | '\u{169}'
        | '\u{16b}'
        | '\u{16d}'
        | '\u{16f}'
        | '\u{171}'
        | '\u{173}' => 'u',
        '\u{dd}' | '\u{176}' | '\u{178}' => 'Y',
        '\u{fd}' | '\u{ff}' | '\u{177}' | '\u{179}' => 'y',
        '\u{17b}' | '\u{17d}' => 'Z',
        '\u{17c}' | '\u{17e}' => 'z',
        _ => c,
    }
}

/// LIKE wildcards: `*` any sequence, `?` one character, `\` escapes.
fn like_matches(pattern: &str, text: &str) -> bool {
    #[derive(Clone, Copy)]
    enum Tok {
        Lit(char),
        Any,
        Star,
    }
    let mut tokens = Vec::new();
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => tokens.push(Tok::Star),
            '?' => tokens.push(Tok::Any),
            '\\' => match chars.next() {
                Some(esc) => tokens.push(Tok::Lit(esc)),
                None => tokens.push(Tok::Lit('\\')),
            },
            _ => tokens.push(Tok::Lit(c)),
        }
    }
    let text: Vec<char> = text.chars().collect();
    let (mut p, mut t) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while t < text.len() {
        match tokens.get(p) {
            Some(Tok::Lit(c)) if *c == text[t] => {
                p += 1;
                t += 1;
            }
            Some(Tok::Any) => {
                p += 1;
                t += 1;
            }
            Some(Tok::Star) => {
                star = Some(p);
                p += 1;
                mark = t;
            }
            _ => match star {
                Some(s) => {
                    p = s + 1;
                    mark += 1;
                    t = mark;
                }
                None => return false,
            },
        }
    }
    while matches!(tokens.get(p), Some(Tok::Star)) {
        p += 1;
    }
    p == tokens.len()
}

// ---------------------------------------------------------------------------
// Minimal regex engine for MATCHES
// ---------------------------------------------------------------------------

/// Documented NSPredicate MATCHES behaviour is a full-string ICU match.
/// This subset covers literals, `.`, escapes (`\d \w \s`), character classes
/// with ranges and negation, groups, alternation, `* + ?` and `^`/`$`.
/// Anything else is reported as unsupported instead of being approximated.
mod regex {
    #[derive(Clone, Debug)]
    pub(super) enum Node {
        Char(char),
        Any,
        Class {
            negated: bool,
            items: Vec<(char, char)>,
        },
        Group(Vec<Vec<Node>>),
        Start,
        End,
        Star(Box<Node>),
        Plus(Box<Node>),
        Opt(Box<Node>),
    }

    struct Parser<'a> {
        chars: &'a [char],
        pos: usize,
    }

    pub(super) fn compile(pattern: &[char]) -> Result<Vec<Vec<Node>>, &'static str> {
        let mut p = Parser {
            chars: pattern,
            pos: 0,
        };
        let alts = p.alternation()?;
        if p.pos != p.chars.len() {
            return Err("regex-unbalanced-group");
        }
        Ok(alts)
    }

    impl<'a> Parser<'a> {
        fn peek(&self) -> Option<char> {
            self.chars.get(self.pos).copied()
        }

        fn alternation(&mut self) -> Result<Vec<Vec<Node>>, &'static str> {
            let mut alts = vec![Vec::new()];
            loop {
                match self.peek() {
                    None | Some(')') => break,
                    Some('|') => {
                        self.pos += 1;
                        alts.push(Vec::new());
                    }
                    Some('(') => {
                        self.pos += 1;
                        let inner = self.alternation()?;
                        if self.peek() != Some(')') {
                            return Err("regex-unbalanced-group");
                        }
                        self.pos += 1;
                        let node = Node::Group(inner);
                        alts.last_mut().unwrap().push(self.quantify(node)?);
                    }
                    Some('*' | '+' | '?') | Some('{') => return Err("regex-quantifier"),
                    Some(c) => {
                        self.pos += 1;
                        let atom = match c {
                            '.' => Node::Any,
                            '^' => Node::Start,
                            '$' => Node::End,
                            '[' => self.class()?,
                            '\\' => match self.escape()? {
                                Esc::Char(c) => Node::Char(c),
                                Esc::Class(items) => Node::Class {
                                    negated: false,
                                    items,
                                },
                            },
                            c => Node::Char(c),
                        };
                        alts.last_mut().unwrap().push(self.quantify(atom)?);
                    }
                }
            }
            Ok(alts)
        }

        fn quantify(&mut self, atom: Node) -> Result<Node, &'static str> {
            Ok(match self.peek() {
                Some('*') => {
                    self.pos += 1;
                    Node::Star(Box::new(atom))
                }
                Some('+') => {
                    self.pos += 1;
                    Node::Plus(Box::new(atom))
                }
                Some('?') => {
                    self.pos += 1;
                    Node::Opt(Box::new(atom))
                }
                Some('{') => return Err("regex-quantifier"),
                _ => atom,
            })
        }

        fn escape(&mut self) -> Result<Esc, &'static str> {
            let c = self.peek().ok_or("regex-bad-escape")?;
            self.pos += 1;
            Ok(match c {
                'd' => Esc::Class(vec![('0', '9')]),
                'w' => Esc::Class(vec![('a', 'z'), ('A', 'Z'), ('0', '9'), ('_', '_')]),
                's' => Esc::Class(vec![(' ', ' '), ('\t', '\t'), ('\n', '\n'), ('\r', '\r')]),
                'b' | 'B' | 'A' | 'Z' | 'z' | '1'..='9' => return Err("regex-unsupported-escape"),
                _ => Esc::Char(c),
            })
        }

        fn class(&mut self) -> Result<Node, &'static str> {
            let negated = self.peek() == Some('^');
            if negated {
                self.pos += 1;
            }
            let mut items = Vec::new();
            loop {
                let c = self.peek().ok_or("regex-unterminated-class")?;
                if c == ']' {
                    self.pos += 1;
                    break;
                }
                let start = if c == '\\' {
                    self.pos += 1;
                    match self.escape()? {
                        Esc::Char(c) => c,
                        Esc::Class(ranges) => {
                            items.extend(ranges);
                            continue;
                        }
                    }
                } else {
                    self.pos += 1;
                    c
                };
                if self.peek() == Some('-')
                    && self.peek_at(1) != Some(']')
                    && self.peek_at(1).is_some()
                {
                    self.pos += 1;
                    let end = self.peek().ok_or("regex-unterminated-class")?;
                    self.pos += 1;
                    items.push((start, end));
                } else {
                    items.push((start, start));
                }
            }
            Ok(Node::Class { negated, items })
        }

        fn peek_at(&self, n: usize) -> Option<char> {
            self.chars.get(self.pos + n).copied()
        }
    }

    enum Esc {
        Char(char),
        Class(Vec<(char, char)>),
    }

    pub(super) fn is_match(alts: &[Vec<Node>], text: &[char]) -> bool {
        alts.iter().any(|seq| {
            let mut end = |pos: usize| pos == text.len();
            match_seq(seq, text, 0, &mut end)
        })
    }

    fn matches_node(node: &Node, c: char) -> bool {
        match node {
            Node::Char(want) => *want == c,
            Node::Any => c != '\n',
            Node::Class { negated, items } => {
                let hit = items.iter().any(|(lo, hi)| c >= *lo && c <= *hi);
                hit != *negated
            }
            _ => false,
        }
    }

    fn match_seq(
        nodes: &[Node],
        text: &[char],
        pos: usize,
        cont: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        let Some((first, rest)) = nodes.split_first() else {
            return cont(pos);
        };
        match first {
            Node::Start => pos == 0 && match_seq(rest, text, pos, cont),
            Node::End => pos == text.len() && match_seq(rest, text, pos, cont),
            Node::Star(inner) => match_star(inner.as_ref(), text, pos, rest, cont),
            Node::Plus(inner) => {
                let mut next = None;
                let matched =
                    match_seq(std::slice::from_ref(inner.as_ref()), text, pos, &mut |q| {
                        if q > pos {
                            next = Some(q);
                            true
                        } else {
                            false
                        }
                    });
                if !matched {
                    return false;
                }
                match_star(inner.as_ref(), text, next.unwrap_or(pos), rest, cont)
            }
            Node::Opt(inner) => {
                if match_seq(std::slice::from_ref(inner.as_ref()), text, pos, &mut |q| {
                    match_seq(rest, text, q, cont)
                }) {
                    return true;
                }
                match_seq(rest, text, pos, cont)
            }
            Node::Group(alts) => alts
                .iter()
                .any(|alt| match_seq(alt, text, pos, &mut |q| match_seq(rest, text, q, cont))),
            atom => {
                if pos < text.len() && matches_node(atom, text[pos]) {
                    match_seq(rest, text, pos + 1, cont)
                } else {
                    false
                }
            }
        }
    }

    fn match_star(
        inner: &Node,
        text: &[char],
        start: usize,
        rest: &[Node],
        cont: &mut dyn FnMut(usize) -> bool,
    ) -> bool {
        let mut positions = vec![start];
        let mut p = start;
        loop {
            let mut next = None;
            let matched = match_seq(std::slice::from_ref(inner), text, p, &mut |q| {
                if q > p {
                    next = Some(q);
                    true
                } else {
                    false
                }
            });
            match (matched, next) {
                (true, Some(q)) => {
                    positions.push(q);
                    p = q;
                }
                _ => break,
            }
        }
        for q in positions.into_iter().rev() {
            if match_seq(rest, text, q, cont) {
                return true;
            }
        }
        false
    }
}

// ---------------------------------------------------------------------------
// Ranked missing-API accounting
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct Note {
    hits: u64,
    reason: &'static str,
}

static MISSING: Mutex<BTreeMap<String, Note>> = Mutex::new(BTreeMap::new());
static LOGS: AtomicUsize = AtomicUsize::new(0);

/// One line per selector the first time it is hit, then every 32 calls, with
/// the selector's current rank among all recorded misses (highest hit count
/// first, ties by name). Ranking is computed from live counters so the log
/// stays honest about what the guest actually exercises.
fn note_missing(selector: &str, reason: &'static str) {
    let (hits, rank) = {
        let mut map = MISSING.lock().unwrap_or_else(|e| e.into_inner());
        let hits = {
            let entry = map
                .entry(selector.to_owned())
                .or_insert(Note { hits: 0, reason });
            entry.hits += 1;
            entry.reason = reason;
            entry.hits
        };
        (hits, rank_of(&map, selector))
    };
    if (hits == 1 || hits % 32 == 0) && LOGS.fetch_add(1, Ordering::Relaxed) < LOG_LIMIT {
        eprintln!(
            "[wineglass:nspredicate] missing-api rank={rank} sel={selector:?} reason={reason} hits={hits}"
        );
    }
}

fn rank_of(map: &BTreeMap<String, Note>, selector: &str) -> usize {
    let Some(own) = map.get(selector) else {
        return map.len() + 1;
    };
    let ahead = map
        .iter()
        .filter(|(name, note)| {
            note.hits > own.hits || (note.hits == own.hits && name.as_str() < selector)
        })
        .count();
    ahead + 1
}

// ---------------------------------------------------------------------------
// Guest integration
// ---------------------------------------------------------------------------

use super::FrameworkState;
use wineglass_runtime::stubs::{StubArgs, StubOutcome};
use wineglass_runtime::GuestMemory;

fn is_predicate_class(g: &FrameworkState, class: &str) -> bool {
    class == "NSPredicate" || g.objc.is_subclass_of(class, "NSPredicate")
}

fn is_generic(sel: &str) -> bool {
    matches!(
        sel,
        "alloc"
            | "new"
            | "init"
            | "class"
            | "description"
            | "hash"
            | "retain"
            | "release"
            | "autorelease"
            | "isEqual:"
            | "isKindOfClass:"
            | "isMemberOfClass:"
            | "respondsToSelector:"
    )
}

/// Resolve an NSString or C string argument to owned text.
fn text_arg(g: &FrameworkState, value: u64, mem: &GuestMemory) -> Option<String> {
    if value == 0 {
        return None;
    }
    if let Some(text) = g.strings.get(&value) {
        return Some(text.clone());
    }
    mem.read_cstring(value, MAX_FORMAT).ok()
}

fn new_predicate(g: &mut FrameworkState, format: String) -> u64 {
    let id = g.objc.alloc_object("NSPredicate");
    // The format string is the predicate's only retained state: evaluation
    // re-parses it, which keeps this module free of new FrameworkState fields.
    g.strings.insert(id, format);
    id
}

pub(super) fn class_message(
    g: &mut FrameworkState,
    class: &str,
    sel: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    if !is_predicate_class(g, class) || is_generic(sel) {
        return None;
    }
    match sel {
        "predicateWithFormat:" => {
            let Some(format) = text_arg(g, a.args[2], mem) else {
                note_missing(sel, "nil-format");
                return Some(StubOutcome::Return(0));
            };
            if let Err(reason) = parse(&format) {
                note_missing(sel, reason);
                return Some(StubOutcome::Return(0));
            }
            Some(StubOutcome::Return(new_predicate(g, format)))
        }
        "predicateWithValue:" => {
            let format = if a.args[2] != 0 {
                "TRUEPREDICATE"
            } else {
                "FALSEPREDICATE"
            };
            Some(StubOutcome::Return(new_predicate(g, format.to_owned())))
        }
        "predicateWithFormat:argumentArray:" => {
            note_missing(sel, "argument-array-substitution");
            Some(StubOutcome::Return(0))
        }
        "predicateWithBlock:" => {
            note_missing(sel, "block-predicate");
            Some(StubOutcome::Return(0))
        }
        _ => {
            note_missing(sel, "unimplemented-selector");
            Some(StubOutcome::Return(0))
        }
    }
}

struct GuestModel<'a> {
    g: &'a FrameworkState,
}

impl Model for GuestModel<'_> {
    fn text(&self, id: u64) -> Option<&str> {
        self.g.strings.get(&id).map(String::as_str)
    }

    fn children(&self, id: u64) -> Option<Vec<u64>> {
        self.g.arrays.get(&id).cloned()
    }

    fn get(&self, id: u64, key: &str) -> Option<u64> {
        let pairs = self.g.dictionaries.get(&id)?;
        pairs.iter().find_map(|(k, v)| {
            let name = self.g.strings.get(k)?;
            (name == key).then_some(*v)
        })
    }

    fn number(&self, id: u64) -> Option<f64> {
        self.g.dates.get(&id).copied()
    }

    fn count(&self, id: u64) -> Option<usize> {
        self.g
            .arrays
            .get(&id)
            .map(Vec::len)
            .or_else(|| self.g.dictionaries.get(&id).map(Vec::len))
            .or_else(|| self.g.data_blobs.get(&id).map(Vec::len))
            .or_else(|| self.g.strings.get(&id).map(|s| s.chars().count()))
    }
}

pub(super) fn instance_message(
    g: &mut FrameworkState,
    receiver: u64,
    sel: &str,
    a: &StubArgs,
    mem: &GuestMemory,
) -> Option<StubOutcome> {
    let class = g.objc.object_class(receiver)?.to_owned();
    if !is_predicate_class(g, &class) || is_generic(sel) {
        return None;
    }
    let _ = mem;
    match sel {
        "evaluateWithObject:" => {
            let Some(format) = g.strings.get(&receiver).cloned() else {
                note_missing(sel, "predicate-without-format");
                return Some(StubOutcome::Return(0));
            };
            let result = parse(&format).and_then(|pred| {
                let model = GuestModel { g };
                evaluate(&pred, &model, a.args[2])
            });
            match result {
                Ok(value) => Some(StubOutcome::Return(value as u64)),
                Err(reason) => {
                    note_missing(sel, reason);
                    Some(StubOutcome::Return(0))
                }
            }
        }
        "predicateFormat" => {
            let Some(format) = g.strings.get(&receiver).cloned() else {
                note_missing(sel, "predicate-without-format");
                return Some(StubOutcome::Return(0));
            };
            let object = g.objc.alloc_object("NSString");
            g.strings.insert(object, format);
            Some(StubOutcome::Return(object))
        }
        "allowEvaluation" => Some(StubOutcome::Return(0)),
        "evaluateWithObject:substitutionVariables:" => {
            note_missing(sel, "substitution-variables");
            Some(StubOutcome::Return(0))
        }
        "predicateWithSubstitutionVariables:" => {
            note_missing(sel, "substitution-variables");
            Some(StubOutcome::Return(0))
        }
        _ => {
            note_missing(sel, "unimplemented-selector");
            Some(StubOutcome::Return(0))
        }
    }
}

#[cfg(test)]
mod guest_tests {
    use super::*;
    use std::sync::Arc;

    fn args(a2: u64) -> StubArgs<'static> {
        StubArgs {
            name: "objc_msgSend",
            args: [0, 0, a2, 0, 0, 0, 0, 0],
            fp: [0; 8],
            call_site: 0x1000,
            guest_pc: 0,
            on_main_thread: true,
            sp: 0,
            all_regs: [0; 31],
            addr_names: Arc::new(Default::default()),
        }
    }

    fn returned(outcome: Option<StubOutcome>) -> u64 {
        match outcome {
            Some(StubOutcome::Return(value)) => value,
            other => panic!("expected a value, got {other:?}"),
        }
    }

    fn nsstring(g: &mut FrameworkState, text: &str) -> u64 {
        let id = g.objc.alloc_object("NSString");
        g.strings.insert(id, text.to_owned());
        id
    }

    fn nsdict(g: &mut FrameworkState, pairs: &[(&str, u64)]) -> u64 {
        let id = g.objc.alloc_object("NSDictionary");
        let entries = pairs.iter().map(|(k, v)| (nsstring(g, k), *v)).collect();
        g.dictionaries.insert(id, entries);
        id
    }

    fn nsarray(g: &mut FrameworkState, items: &[u64]) -> u64 {
        let id = g.objc.alloc_object("NSArray");
        g.arrays.insert(id, items.to_vec());
        id
    }

    fn make(g: &mut FrameworkState, format: &str) -> u64 {
        let text = nsstring(g, format);
        let mem = GuestMemory::new();
        returned(class_message(
            g,
            "NSPredicate",
            "predicateWithFormat:",
            &args(text),
            &mem,
        ))
    }

    fn evaluate(g: &mut FrameworkState, predicate: u64, object: u64) -> bool {
        let mem = GuestMemory::new();
        returned(instance_message(
            g,
            predicate,
            "evaluateWithObject:",
            &args(object),
            &mem,
        )) != 0
    }

    #[test]
    fn guest_predicate_with_format_evaluates_dictionary_keys() {
        let mut g = FrameworkState::new();
        let hp = nsstring(&mut g, "5");
        let level = nsstring(&mut g, "high");
        let dict = nsdict(&mut g, &[("hp", hp), ("level", level)]);
        let predicate = make(&mut g, "hp == '5' AND level == 'high'");
        assert_ne!(predicate, 0);
        assert_eq!(g.objc.object_class(predicate), Some("NSPredicate"));
        assert!(evaluate(&mut g, predicate, dict));
        let wrong = make(&mut g, "hp != '5'");
        assert!(!evaluate(&mut g, wrong, dict));
    }

    #[test]
    fn guest_creates_predicates_visible_through_predicate_format() {
        let mut g = FrameworkState::new();
        let predicate = make(&mut g, "name BEGINSWITH[c] 'boss'");
        let mem = GuestMemory::new();
        let format = returned(instance_message(
            &mut g,
            predicate,
            "predicateFormat",
            &args(0),
            &mem,
        ));
        assert_eq!(g.get_string(format), Some("name BEGINSWITH[c] 'boss'"));
        assert_eq!(g.objc.object_class(format), Some("NSString"));
    }

    #[test]
    fn guest_predicate_with_value_answers_a_constant_predicate() {
        let mut g = FrameworkState::new();
        let mem = GuestMemory::new();
        let truthy = returned(class_message(
            &mut g,
            "NSPredicate",
            "predicateWithValue:",
            &args(1),
            &mem,
        ));
        let falsy = returned(class_message(
            &mut g,
            "NSPredicate",
            "predicateWithValue:",
            &args(0),
            &mem,
        ));
        let object = nsstring(&mut g, "anything");
        assert!(evaluate(&mut g, truthy, object));
        assert!(!evaluate(&mut g, falsy, object));
        assert_eq!(g.get_string(truthy), Some("TRUEPREDICATE"));
        assert_eq!(g.get_string(falsy), Some("FALSEPREDICATE"));
    }

    #[test]
    fn guest_quantifier_over_array_of_dictionaries() {
        let mut g = FrameworkState::new();
        let one = nsstring(&mut g, "1");
        let four = nsstring(&mut g, "4");
        let first = nsdict(&mut g, &[("qty", one)]);
        let second = nsdict(&mut g, &[("qty", four)]);
        let items = nsarray(&mut g, &[first, second]);
        let root = nsdict(&mut g, &[("items", items)]);
        // NSNumber is not modelled, so `qty` reads as NSString text and the
        // documented string comparison applies. Numbers compare numerically.
        let any = make(&mut g, "ANY items.qty IN {'4'}");
        assert!(evaluate(&mut g, any, root));
        let none = make(&mut g, "NONE items.qty == '9'");
        assert!(evaluate(&mut g, none, root));
        let count = make(&mut g, "items.@count == 2");
        assert!(evaluate(&mut g, count, root));
    }

    #[test]
    fn guest_unsupported_paths_answer_safe_defaults() {
        let mut g = FrameworkState::new();
        let mem = GuestMemory::new();
        let text = nsstring(&mut g, "SELF == 'x'");
        // Block predicates cannot run inside the interpreter.
        assert_eq!(
            returned(class_message(
                &mut g,
                "NSPredicate",
                "predicateWithBlock:",
                &args(text),
                &mem
            )),
            0
        );
        // Argument-array substitution is not implemented: nil, not a guess.
        assert_eq!(
            returned(class_message(
                &mut g,
                "NSPredicate",
                "predicateWithFormat:argumentArray:",
                &args(text),
                &mem
            )),
            0
        );
        // A format that cannot be parsed yields nil rather than a predicate
        // that would silently answer NO.
        let bad = nsstring(&mut g, "hp > $MIN");
        assert_eq!(
            returned(class_message(
                &mut g,
                "NSPredicate",
                "predicateWithFormat:",
                &args(bad),
                &mem
            )),
            0
        );
        // The nil format path is reported, not dereferenced.
        assert_eq!(
            returned(class_message(
                &mut g,
                "NSPredicate",
                "predicateWithFormat:",
                &args(0),
                &mem
            )),
            0
        );
        let predicate = make(&mut g, "SELF == 'x'");
        assert_eq!(
            returned(instance_message(
                &mut g,
                predicate,
                "evaluateWithObject:substitutionVariables:",
                &args(0),
                &mem
            )),
            0
        );
        assert_eq!(
            returned(instance_message(
                &mut g,
                predicate,
                "predicateWithSubstitutionVariables:",
                &args(0),
                &mem
            )),
            0
        );
    }

    #[test]
    fn guest_other_classes_are_not_intercepted() {
        let mut g = FrameworkState::new();
        let mem = GuestMemory::new();
        let text = nsstring(&mut g, "abc");
        assert!(class_message(
            &mut g,
            "NSString",
            "predicateWithFormat:",
            &args(text),
            &mem
        )
        .is_none());
        let string = nsstring(&mut g, "abc");
        assert!(instance_message(&mut g, string, "evaluateWithObject:", &args(0), &mem).is_none());
    }

    #[test]
    fn guest_date_key_path_orders_numerically() {
        let mut g = FrameworkState::new();
        let early = g.objc.alloc_object("NSDate");
        g.dates.insert(early, 1000.0);
        let late = g.objc.alloc_object("NSDate");
        g.dates.insert(late, 2000.0);
        let root = nsdict(&mut g, &[("start", early), ("end", late)]);
        let ascending = make(&mut g, "start < end");
        assert!(evaluate(&mut g, ascending, root));
        let descending = make(&mut g, "start > end");
        assert!(!evaluate(&mut g, descending, root));
    }
}

// ---- integration glue end ----

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// In-memory object graph: ids map to text, dictionaries and arrays.
    #[derive(Default)]
    struct Fake {
        texts: HashMap<u64, String>,
        dicts: HashMap<u64, Vec<(String, u64)>>,
        arrays: HashMap<u64, Vec<u64>>,
        numbers: HashMap<u64, f64>,
        next: u64,
    }

    impl Fake {
        fn mk_text(&mut self, text: &str) -> u64 {
            let id = self.alloc();
            self.texts.insert(id, text.to_owned());
            id
        }

        fn mk_number(&mut self, n: f64) -> u64 {
            let id = self.alloc();
            self.numbers.insert(id, n);
            id
        }

        fn mk_dict(&mut self, pairs: &[(&str, u64)]) -> u64 {
            let id = self.alloc();
            self.dicts.insert(
                id,
                pairs.iter().map(|(k, v)| ((*k).to_owned(), *v)).collect(),
            );
            id
        }

        fn mk_array(&mut self, items: &[u64]) -> u64 {
            let id = self.alloc();
            self.arrays.insert(id, items.to_vec());
            id
        }

        fn alloc(&mut self) -> u64 {
            self.next += 1;
            self.next
        }
    }

    impl Model for Fake {
        fn text(&self, id: u64) -> Option<&str> {
            self.texts.get(&id).map(String::as_str)
        }
        fn children(&self, id: u64) -> Option<Vec<u64>> {
            self.arrays.get(&id).cloned()
        }
        fn get(&self, id: u64, key: &str) -> Option<u64> {
            self.dicts
                .get(&id)?
                .iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| *v)
        }
        fn number(&self, id: u64) -> Option<f64> {
            self.numbers.get(&id).copied()
        }
        fn count(&self, id: u64) -> Option<usize> {
            self.arrays
                .get(&id)
                .map(Vec::len)
                .or_else(|| self.dicts.get(&id).map(Vec::len))
                .or_else(|| self.texts.get(&id).map(|s| s.chars().count()))
        }
    }

    fn run(format: &str, model: &Fake, root: u64) -> bool {
        let pred = parse(format).expect(format);
        evaluate(&pred, model, root).expect(format)
    }

    #[test]
    fn boolean_literals_and_precedence() {
        let fake = Fake::default();
        assert!(run("TRUEPREDICATE", &fake, 0));
        assert!(!run("FALSEPREDICATE", &fake, 0));
        assert!(run(
            "TRUEPREDICATE OR FALSEPREDICATE AND FALSEPREDICATE",
            &fake,
            0
        ));
        assert!(!run(
            "(TRUEPREDICATE OR FALSEPREDICATE) AND FALSEPREDICATE",
            &fake,
            0
        ));
        assert!(run("NOT FALSEPREDICATE", &fake, 0));
        assert!(run("NOT (FALSEPREDICATE OR FALSEPREDICATE)", &fake, 0));
        assert!(run("1 < 2 AND 2 <= 2 AND 3 > 2 AND 3 >= 3", &fake, 0));
    }

    #[test]
    fn comparison_operators() {
        let mut fake = Fake::default();
        let five = fake.mk_number(5.0);
        let ten = fake.mk_number(10.0);
        let dict = fake.mk_dict(&[("hp", five), ("mp", ten)]);
        assert!(run("hp == 5", &fake, dict));
        assert!(run("hp = 5", &fake, dict));
        assert!(run("hp != 10", &fake, dict));
        assert!(run("hp <> 10", &fake, dict));
        assert!(run("hp < mp", &fake, dict));
        assert!(!run("hp > mp", &fake, dict));
        assert!(run("mp >= 10", &fake, dict));
        assert!(run("hp <= 5", &fake, dict));
        assert!(!run("hp > 5", &fake, dict));
    }

    #[test]
    fn string_operators_and_modifiers() {
        let mut fake = Fake::default();
        let name = fake.mk_text("BossLevel");
        let accented = fake.mk_text("Café");
        let dict = fake.mk_dict(&[("name", name), ("label", accented)]);
        assert!(run("name BEGINSWITH 'Boss'", &fake, dict));
        assert!(!run("name BEGINSWITH 'boss'", &fake, dict));
        assert!(run("name BEGINSWITH[c] 'boss'", &fake, dict));
        assert!(run("name ENDSWITH 'Level'", &fake, dict));
        assert!(run("name CONTAINS 'ssLe'", &fake, dict));
        assert!(!run("name CONTAINS 'zz'", &fake, dict));
        assert!(!run("label == 'cafe'", &fake, dict));
        assert!(run("label ==[cd] 'cafe'", &fake, dict));
        assert!(run("name LIKE 'Boss*'", &fake, dict));
        assert!(run("name LIKE '*Level'", &fake, dict));
        assert!(run("name LIKE 'B?ssLevel'", &fake, dict));
        assert!(!run("name LIKE 'Boss'", &fake, dict));
        assert!(run("name MATCHES 'Boss[A-Za-z]+'", &fake, dict));
        assert!(!run("name MATCHES 'Boss'", &fake, dict));
        assert!(run("name MATCHES 'B.*'", &fake, dict));
    }

    #[test]
    fn membership_and_ranges() {
        let mut fake = Fake::default();
        let five = fake.mk_number(5.0);
        let dict = fake.mk_dict(&[("hp", five)]);
        assert!(run("hp IN {1, 3, 5}", &fake, dict));
        assert!(!run("hp IN {2, 4}", &fake, dict));
        assert!(run("hp BETWEEN {1, 10}", &fake, dict));
        assert!(!run("hp BETWEEN {6, 10}", &fake, dict));
        assert!(!run("hp IN {1, 3}", &fake, dict));
    }

    #[test]
    fn key_paths_self_and_count() {
        let mut fake = Fake::default();
        let inner = fake.mk_text("gold");
        let nested = fake.mk_dict(&[("kind", inner)]);
        let tags = fake.mk_array(&[1, 2, 3]);
        let root = fake.mk_dict(&[("item", nested), ("tags", tags)]);
        assert!(run("item.kind == 'gold'", &fake, root));
        assert!(!run("item.kind == 'silver'", &fake, root));
        assert!(run("tags.@count == 3", &fake, root));
        assert!(run("tags.@count > 2", &fake, root));
        let gold = fake.mk_text("gold");
        let self_dict = fake.mk_dict(&[("kind", gold)]);
        assert!(run("SELF.kind == 'gold'", &fake, self_dict));
        assert!(run("missing == NIL", &fake, root));
        assert!(!run("missing == 'x'", &fake, root));
    }

    #[test]
    fn quantifiers_over_collections() {
        let mut fake = Fake::default();
        let a = fake.mk_number(3.0);
        let b = fake.mk_number(7.0);
        let c = fake.mk_number(9.0);
        let slot_a = fake.mk_text("a");
        let slot_b = fake.mk_text("b");
        let slot_c = fake.mk_text("c");
        let e1 = fake.mk_dict(&[("level", a), ("slot", slot_a)]);
        let e2 = fake.mk_dict(&[("level", b), ("slot", slot_b)]);
        let e3 = fake.mk_dict(&[("level", c), ("slot", slot_c)]);
        let list = fake.mk_array(&[e1, e2, e3]);
        let root = fake.mk_dict(&[("enemies", list)]);
        assert!(run("ANY enemies.level > 5", &fake, root));
        assert!(!run("ALL enemies.level > 5", &fake, root));
        assert!(run("ALL enemies.level > 1", &fake, root));
        assert!(run("NONE enemies.level > 20", &fake, root));
        assert!(!run("NONE enemies.level > 5", &fake, root));
        assert!(run("ANY enemies.slot == 'b'", &fake, root));
        assert!(run("SOME enemies.slot == 'c'", &fake, root));
        assert!(!run("ANY enemies.slot BEGINSWITH 's'", &fake, root));
    }

    #[test]
    fn nil_equality_semantics() {
        let mut fake = Fake::default();
        let present = fake.mk_text("x");
        let nil_key = fake.mk_dict(&[("present", present)]);
        assert!(run("absent == NIL", &fake, nil_key));
        assert!(run("absent = nil", &fake, nil_key));
        assert!(run("absent != 'x'", &fake, nil_key));
        assert!(!run("absent < 5", &fake, nil_key));
        assert!(!run("absent BEGINSWITH 'x'", &fake, nil_key));
    }

    #[test]
    fn parse_failures_are_reported() {
        assert_eq!(parse("hp > $MIN"), Err("substitution-variable"));
        assert_eq!(parse("name == %@"), Err("format-substitution"));
        assert_eq!(parse("hp >"), Err("unexpected-token"));
        assert_eq!(parse("hp 5"), Err("expected-operator"));
        assert_eq!(parse("(hp > 5"), Err("expected-close-paren"));
        assert_eq!(parse("hp MATCHES[c] 'a' AND"), Err("unexpected-token"));
        assert_eq!(
            parse("name BEGINSWITH[n] 'a'"),
            Err("modifier-n-unsupported")
        );
        assert_eq!(parse("hp > 5 hp"), Err("trailing-tokens"));
        // Regex constructs are rejected at evaluation, not parse time.
        let mut fake = Fake::default();
        let text = fake.mk_text("aa");
        let root = fake.mk_dict(&[("v", text)]);
        let pred = parse("v MATCHES 'a{2}'").unwrap();
        assert_eq!(evaluate(&pred, &fake, root), Err("regex-quantifier"));
    }

    #[test]
    fn regex_subset_behaviour() {
        assert!(!run("SELF MATCHES 'a+b'", &Fake::default(), 0));
        let mut fake = Fake::default();
        let text = fake.mk_text("aaab");
        let root = fake.mk_dict(&[("v", text)]);
        assert!(run("v MATCHES 'a+b'", &fake, root));
        assert!(!run("v MATCHES 'a+c'", &fake, root));
        assert!(run("v MATCHES '^(a|b)+$'", &fake, root));
        assert!(regex::compile(&"{2}".chars().collect::<Vec<char>>()).is_err());
        let alts = regex::compile(&"\\d+".chars().collect::<Vec<char>>()).unwrap();
        assert!(regex::is_match(&alts, &"123".chars().collect::<Vec<_>>()));
        assert!(!regex::is_match(&alts, &"12a".chars().collect::<Vec<_>>()));
    }

    #[test]
    fn missing_api_ranking() {
        let mut map: BTreeMap<String, Note> = BTreeMap::new();
        map.insert(
            "b".into(),
            Note {
                hits: 3,
                reason: "x",
            },
        );
        map.insert(
            "a".into(),
            Note {
                hits: 3,
                reason: "x",
            },
        );
        map.insert(
            "c".into(),
            Note {
                hits: 9,
                reason: "x",
            },
        );
        assert_eq!(rank_of(&map, "c"), 1);
        // Equal hits order by name, so "a" outranks "b".
        assert_eq!(rank_of(&map, "a"), 2);
        assert_eq!(rank_of(&map, "b"), 3);
        assert_eq!(rank_of(&map, "zzz"), 4);
    }

    #[test]
    fn realistic_game_predicates() {
        let mut fake = Fake::default();
        let level = fake.mk_number(4.0);
        let yes = fake.mk_text("1");
        let name = fake.mk_text("Boss_Fire");
        let tag_a = fake.mk_text("fire");
        let tag_b = fake.mk_text("boss");
        let tags = fake.mk_array(&[tag_a, tag_b]);
        let root = fake.mk_dict(&[
            ("level", level),
            ("unlocked", yes),
            ("name", name),
            ("tags", tags),
        ]);
        assert!(run("level >= 3 AND unlocked == '1'", &fake, root));
        assert!(run("name BEGINSWITH[c] 'boss' OR level > 100", &fake, root));
        assert!(run("tags CONTAINS 'boss'", &fake, root));
        assert!(!run("tags CONTAINS 'ice'", &fake, root));
        assert!(run("NOT (level < 4 OR name ENDSWITH 'ice')", &fake, root));
    }
}
