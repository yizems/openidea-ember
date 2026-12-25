//! Ember-aware static analysis for classic `extend()` / `Mixin.create()` objects.
//!
//! Everything here is pure (no host calls), so it can be unit tested with `cargo test`
//! and runs comfortably inside the ~50 ms editor provider budget.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use openidea_plugin::{Location, Position, Range, text};

/// Fast, dependency-free content fingerprint for cache keys.
pub fn fingerprint(src: &str) -> u64 {
    let mut hash = 0xcbf29ce484222325u64;
    for &b in src.as_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

/// Byte offsets of every line start, including a leading 0.
pub fn line_starts(src: &str) -> Vec<usize> {
    let mut starts = Vec::new();
    starts.push(0);
    for (i, _) in src.match_indices('\n') {
        starts.push(i + 1);
    }
    starts
}

fn utf16_len(s: &str) -> u32 {
    s.chars().map(|c| c.len_utf16() as u32).sum()
}

/// Range of `len` bytes starting at `offset` on `line_no` (UTF-16 columns).
fn range_on_line(line_no: u32, line_start: usize, src: &str, offset: usize, len: usize) -> Range {
    let col = utf16_len(&src[line_start..offset]);
    let end_col = col + utf16_len(&src[offset..offset + len]);
    Range::new(Position::new(line_no, col), Position::new(line_no, end_col))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Ident,
    Str,
    Punct,
    Other,
}

#[derive(Clone, Debug)]
pub struct Token {
    pub kind: TokenKind,
    /// Unescaped string contents when the literal contained escapes; otherwise `None`.
    unescaped: Option<String>,
    /// Byte offsets of the token text in the source (for `Str`, excludes the quotes).
    pub start: usize,
    pub end: usize,
    /// Byte offsets including the quotes of a string literal.
    pub raw_start: usize,
    pub raw_end: usize,
}

impl Token {
    fn at(&self, line_starts: &[usize], src: &str) -> Range {
        let start_line = line_starts.partition_point(|&s| s <= self.start).saturating_sub(1);
        let end_line = line_starts.partition_point(|&s| s <= self.end).saturating_sub(1);
        let start = range_on_line(start_line as u32, line_starts[start_line], src, self.start, 0).start;
        let end = range_on_line(end_line as u32, line_starts[end_line], src, self.end, 0).start;
        Range::new(start, end)
    }

    pub fn text<'a>(&'a self, src: &'a str) -> Cow<'a, str> {
        match &self.unescaped {
            Some(s) => Cow::Borrowed(s.as_str()),
            None => Cow::Borrowed(&src[self.start..self.end]),
        }
    }

    fn is(&self, src: &str, s: &str) -> bool {
        self.kind != TokenKind::Str && &src[self.start..self.end] == s
    }
}

pub fn tokenize(src: &str) -> Vec<Token> {
    let bytes = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < src.len() {
        let c = bytes[i];
        if c.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        // Comments
        if c == b'/' && i + 1 < src.len() && bytes[i + 1] == b'/' {
            i += 2;
            while i < src.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if c == b'/' && i + 1 < src.len() && bytes[i + 1] == b'*' {
            i += 2;
            while i + 1 < src.len() && !(bytes[i] == b'*' && bytes[i + 1] == b'/') {
                i += 1;
            }
            i = (i + 2).min(src.len());
            continue;
        }
        // Strings (single, double, template). Template interpolations are opaque.
        if matches!(c, b'\'' | b'"' | b'`') {
            let quote = c;
            let raw_start = i;
            i += 1;
            let content_start = i;
            let mut copied_up_to = i;
            let mut unescaped = String::new();
            while i < src.len() {
                let b = bytes[i];
                if b == b'\\' {
                    unescaped.push_str(&src[copied_up_to..i]);
                    i += 1;
                    let Some(esc) = src[i..].chars().next() else { break };
                    i += esc.len_utf8();
                    match esc {
                        'n' => unescaped.push('\n'),
                        't' => unescaped.push('\t'),
                        'r' => unescaped.push('\r'),
                        '0' => unescaped.push('\0'),
                        other => unescaped.push(other),
                    }
                    copied_up_to = i;
                    continue;
                }
                if b == quote {
                    break;
                }
                i += 1;
            }
            let content_end = i.min(src.len());
            let unescaped = (copied_up_to != content_start).then(|| {
                unescaped.push_str(&src[copied_up_to..content_end]);
                unescaped
            });
            if i < src.len() {
                i += 1;
            }
            out.push(Token {
                kind: TokenKind::Str,
                unescaped,
                start: content_start,
                end: content_end,
                raw_start,
                raw_end: i,
            });
            continue;
        }
        // Identifiers (ASCII fast path; UTF-8 names are decoded only when present)
        if c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80 {
            let ch = src[i..].chars().next().unwrap();
            if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' || (!ch.is_ascii() && ch.is_alphabetic()) {
                let start = i;
                i += ch.len_utf8();
                while i < src.len() {
                    let b = bytes[i];
                    if b.is_ascii_alphanumeric() || b == b'_' || b == b'$' {
                        i += 1;
                        continue;
                    }
                    if b >= 0x80 {
                        let next = src[i..].chars().next().unwrap();
                        if next.is_alphanumeric() {
                            i += next.len_utf8();
                            continue;
                        }
                    }
                    break;
                }
                out.push(Token {
                    kind: TokenKind::Ident,
                    unescaped: None,
                    start,
                    end: i,
                    raw_start: start,
                    raw_end: i,
                });
                continue;
            }
        }
        let start = i;
        let ch = src[i..].chars().next().unwrap();
        i += ch.len_utf8();
        let kind = if ch.is_ascii() && "{}[]()<>.,:;?=+-*/%!&|^~".contains(ch) {
            TokenKind::Punct
        } else {
            TokenKind::Other
        };
        out.push(Token {
            kind,
            unescaped: None,
            start,
            end: i,
            raw_start: start,
            raw_end: i,
        });
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MemberKind {
    Property,
    Method,
    Action,
    Service,
}

impl MemberKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Property => "property",
            Self::Method => "method",
            Self::Action => "action",
            Self::Service => "service",
        }
    }
}

#[derive(Clone, Debug)]
pub struct Member {
    pub name: String,
    pub range: Range,
    pub kind: MemberKind,
    /// Service name passed to `service('name')`, if this is a service injection.
    pub service_name: Option<String>,
    /// Members of an inline object literal value (`config: { apiUrl: '…' }`).
    pub nested: Vec<Member>,
    pub origin: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct Import {
    pub local: String,
    pub path: String,
}

#[derive(Clone, Debug)]
pub struct ObjectBody {
    pub start: usize,
    pub end: usize,
    pub members: Vec<Member>,
    pub mixins: Vec<String>,
    pub decl_name: Option<String>,
}

#[derive(Clone, Debug)]
pub struct DocumentModel {
    pub path: String,
    pub text: String,
    pub tokens: Vec<Token>,
    pub bodies: Vec<ObjectBody>,
    pub imports: Vec<Import>,
    pub fingerprint: u64,
    pub line_starts: Vec<usize>,
}

/// Index of the closing delimiter matching the opener at `open`, or `None`.
fn matching(tokens: &[Token], src: &str, open: usize, opener: &str, closer: &str) -> Option<usize> {
    let mut depth = 0usize;
    for j in open..tokens.len() {
        if tokens[j].is(src, opener) {
            depth += 1;
        } else if tokens[j].is(src, closer) {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

/// Splits token range `[start, end)` by top-level commas (bracket depth 0).
fn split_args(tokens: &[Token], src: &str, start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut item = start;
    for k in start..end {
        let t = tokens[k].text(src);
        match t.as_ref() {
            "(" | "{" | "[" => depth += 1,
            ")" | "}" | "]" => depth -= 1,
            "," if depth == 0 => {
                if item < k {
                    out.push((item, k));
                }
                item = k + 1;
            }
            _ => {}
        }
    }
    if item < end {
        out.push((item, end));
    }
    out
}

fn parse_imports(tokens: &[Token], src: &str) -> Vec<Import> {
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        if !tokens[i].is(src, "import") || (i > 0 && tokens[i - 1].kind == TokenKind::Ident) {
            continue;
        }
        let mut j = i + 1;
        let mut locals = Vec::new();
        let mut path: Option<String> = None;
        while j < tokens.len() && !tokens[j].is(src, ";") {
            if tokens[j].kind == TokenKind::Str {
                path = Some(tokens[j].text(src).into_owned());
                break;
            }
            if tokens[j].is(src, "from") {
                j += 1;
                continue;
            }
            if tokens[j].is(src, "*") {
                if j + 2 < tokens.len() && tokens[j + 1].is(src, "as") && tokens[j + 2].kind == TokenKind::Ident {
                    locals.push(tokens[j + 2].text(src).into_owned());
                    j += 3;
                    continue;
                }
            } else if tokens[j].is(src, "{") {
                let Some(close) = matching(tokens, src, j, "{", "}") else { break };
                for (a, b) in split_args(tokens, src, j + 1, close) {
                    if b - a >= 3 && tokens[a + 1].is(src, "as") {
                        locals.push(tokens[a + 2].text(src).into_owned());
                    } else if b - a >= 1 && tokens[a].kind == TokenKind::Ident {
                        locals.push(tokens[a].text(src).into_owned());
                    }
                }
                j = close + 1;
                continue;
            } else if tokens[j].kind == TokenKind::Ident && !tokens[j].is(src, "from") {
                locals.push(tokens[j].text(src).into_owned());
            }
            j += 1;
        }
        if let Some(path) = path {
            for local in locals {
                out.push(Import { local, path: path.clone() });
            }
        }
    }
    out
}

/// Classifies one `key: value` / class field / class method entry.
fn object_member(
    tokens: &[Token],
    src: &str,
    lines: &[usize],
    path: &str,
    origin: &str,
    name: String,
    range: Range,
    value_start: usize,
    value_end: usize,
    decorator_service: bool,
) -> Vec<Member> {
    let value = &tokens[value_start..value_end];
    let has_function = value.iter().any(|t| t.is(src, "function") || t.is(src, "=>"));
    let service_call = (value.len() >= 2
        && matches!(value[0].text(src).as_ref(), "service" | "inject")
        && value[1].is(src, "("))
        || value
            .windows(4)
            .any(|w| w[0].is(src, "inject") && w[1].is(src, "(") && w[2].is(src, "service") && w[3].is(src, "("));

    if service_call || decorator_service {
        let strings: Vec<Cow<'_, str>> = value
            .iter()
            .filter(|t| t.kind == TokenKind::Str)
            .map(|t| t.text(src))
            .collect();
        let service_name = match strings.as_slice() {
            [first, other, ..] if first == "service" => other.as_ref().to_owned(),
            [first, ..] => first.as_ref().to_owned(),
            [] => name.clone(),
        };
        return vec![Member {
            name,
            range,
            kind: MemberKind::Service,
            service_name: Some(service_name),
            nested: Vec::new(),
            origin: origin.to_owned(),
            path: path.to_owned(),
        }];
    }

    let mut out = Vec::new();
    let mut nested = Vec::new();
    if value.len() >= 2 && value[0].is(src, "{") {
        if let Some(close) = matching(tokens, src, value_start, "{", "}") {
            if close + 1 == value_end {
                let sub_origin = if name == "actions" {
                    format!("{origin}.actions")
                } else {
                    format!("{origin}.{name}")
                };
                nested = parse_members(tokens, src, lines, path, &sub_origin, value_start + 1, close);
                if name == "actions" {
                    for item in &nested {
                        out.push(Member { kind: MemberKind::Action, ..item.clone() });
                    }
                }
            }
        }
    }

    let computed = value.first().is_some_and(|t| t.is(src, "computed"));
    let kind = if has_function && !computed { MemberKind::Method } else { MemberKind::Property };
    out.push(Member {
        name,
        range,
        kind,
        service_name: None,
        nested,
        origin: origin.to_owned(),
        path: path.to_owned(),
    });
    out
}

/// Parses top-level `key: value` entries of an object literal body `[start, end)`.
fn parse_members(tokens: &[Token], src: &str, lines: &[usize], path: &str, origin: &str, start: usize, end: usize) -> Vec<Member> {
    let mut members = Vec::new();
    for (a, b) in split_args(tokens, src, start, end) {
        let mut k = a;
        let mut decorator_service = false;
        while k < b && tokens[k].is(src, "@") {
            if k + 1 < b && tokens[k + 1].text(src).contains("service") {
                decorator_service = true;
            }
            k += 2;
        }
        if k >= b {
            continue;
        }
        let key_token = &tokens[k];
        let (name, range, value_start) = if key_token.kind == TokenKind::Ident || key_token.kind == TokenKind::Str {
            if k + 1 < b && tokens[k + 1].is(src, ":") {
                (key_token.text(src).into_owned(), key_token.at(lines, src), k + 2)
            } else if k + 1 < b && tokens[k + 1].is(src, "(") {
                // Shorthand method `foo() { ... }`
                (key_token.text(src).into_owned(), key_token.at(lines, src), k + 1)
            } else {
                // Shorthand property `foo,`
                (key_token.text(src).into_owned(), key_token.at(lines, src), b)
            }
        } else {
            continue;
        };
        members.extend(object_member(tokens, src, lines, path, origin, name, range, value_start, b, decorator_service));
    }
    members
}

/// Parses class body entries (`@service api;`, `foo = …`, `bar() { … }`).
fn parse_class_members(tokens: &[Token], src: &str, lines: &[usize], path: &str, origin: &str, start: usize, end: usize) -> Vec<Member> {
    let mut members = Vec::new();
    let mut i = start;
    while i < end {
        let mut decorator_service = false;
        let decorator_start = i;
        while i < end && tokens[i].is(src, "@") {
            if i + 1 < end && tokens[i + 1].text(src).contains("service") {
                decorator_service = true;
            }
            i += 2;
            while i < end && tokens[i].is(src, "(") {
                if let Some(close) = matching(tokens, src, i, "(", ")") {
                    i = close + 1;
                } else {
                    break;
                }
            }
        }
        let entry_start = i;
        if i >= end || tokens[i].kind != TokenKind::Ident {
            i += 1;
            continue;
        }
        let key = &tokens[i];
        let name = key.text(src).into_owned();
        let range = key.at(lines, src);
        i += 1;

        if i < end && tokens[i].is(src, "=") {
            i += 1;
            let value_start = i;
            let mut depth = 0i32;
            while i < end {
                match tokens[i].text(src).as_ref() {
                    "(" | "{" | "[" => depth += 1,
                    ")" | "}" | "]" => depth -= 1,
                    ";" if depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            let value_end = i;
            members.extend(object_member(
                tokens, src, lines, path, origin, name, range, value_start, value_end, decorator_service,
            ));
            if i < end && tokens[i].is(src, ";") {
                i += 1;
            }
        } else if i < end && tokens[i].is(src, "(") {
            if let Some(close) = matching(tokens, src, i, "(", ")") {
                i = close + 1;
                if i < end && tokens[i].is(src, "{") {
                    if let Some(body_close) = matching(tokens, src, i, "{", "}") {
                        i = body_close + 1;
                    }
                }
            }
            for mut m in object_member(tokens, src, lines, path, origin, name, range, i, i, decorator_service) {
                m.kind = MemberKind::Method;
                members.push(m);
            }
        } else {
            // Field declaration without initializer (`@service api;` or `@service('mail') mailer;`)
            members.extend(object_member(
                tokens, src, lines, path, origin, name, range, decorator_start, entry_start, decorator_service,
            ));
            if i < end && tokens[i].is(src, ";") {
                i += 1;
            }
        }
    }
    members
}

/// Expression chain before `.extend` / `.create`, e.g. `Component` or `Ember.Component`.
fn call_label(tokens: &[Token], src: &str, dot_index: usize) -> String {
    let mut parts = Vec::new();
    let mut j = dot_index;
    while j >= 2 && tokens[j - 1].is(src, ".") && tokens[j - 2].kind == TokenKind::Ident {
        parts.push(tokens[j - 2].text(src).into_owned());
        j -= 2;
    }
    if parts.is_empty() {
        "object".to_owned()
    } else {
        parts.reverse();
        parts.join(".")
    }
}

pub fn parse_model(path: &str, src: &str) -> DocumentModel {
    let tokens = tokenize(src);
    let lines = line_starts(src);
    let imports = parse_imports(&tokens, src);
    let mut bodies = Vec::new();

    for i in 0..tokens.len() {
        let method = tokens[i].text(src);
        if !matches!(method.as_ref(), "extend" | "create" | "reopen" | "reopenClass")
            || tokens[i].kind != TokenKind::Ident
            || i + 1 >= tokens.len()
            || !tokens[i + 1].is(src, "(")
        {
            continue;
        }
        let Some(close) = matching(&tokens, src, i + 1, "(", ")") else { continue };
        let label = if i >= 2 && tokens[i - 1].is(src, ".") {
            Cow::Owned(call_label(&tokens, src, i))
        } else {
            Cow::Borrowed(method.as_ref())
        };
        let mut mixins = Vec::new();
        let mut members = Vec::new();
        let mut body_span: Option<(usize, usize)> = None;
        for (a, b) in split_args(&tokens, src, i + 2, close) {
            if tokens[a].is(src, "{") {
                let Some(obj_close) = matching(&tokens, src, a, "{", "}") else { continue };
                if obj_close + 1 != b {
                    continue;
                }
                body_span = Some((tokens[a].raw_start, tokens[obj_close].raw_end));
                members = parse_members(&tokens, src, &lines, path, &format!("{label}.{method}"), a + 1, obj_close);
            } else if b - a == 1 && tokens[a].kind == TokenKind::Ident {
                mixins.push(tokens[a].text(src).into_owned());
            } else if tokens[a].kind == TokenKind::Ident
                && tokens[a].text(src) != "function"
                && !tokens[a..b].iter().any(|t| t.is(src, "(") || t.is(src, "{") || t.is(src, "="))
            {
                // `Mixin` / `Another.Mixin` expression argument
                mixins.push(tokens[a].text(src).into_owned());
            }
        }
        if let Some((start, end)) = body_span {
            bodies.push(ObjectBody { start, end, members, mixins, decl_name: None });
        }
    }

    // Native classes: `export default class Demo extends Component { ... }`
    for i in 0..tokens.len() {
        if !tokens[i].is(src, "class") {
            continue;
        }
        let mut j = i + 1;
        let class_name = if j < tokens.len() && tokens[j].kind == TokenKind::Ident {
            let name = tokens[j].text(src).into_owned();
            j += 1;
            name
        } else {
            "class".to_owned()
        };
        if j < tokens.len() && tokens[j].is(src, "extends") {
            j += 1;
            while j < tokens.len() && tokens[j].kind == TokenKind::Ident {
                j += 1;
                if j + 1 < tokens.len() && tokens[j].is(src, ".") && tokens[j + 1].kind == TokenKind::Ident {
                    j += 2;
                } else {
                    break;
                }
            }
        }
        if j >= tokens.len() || !tokens[j].is(src, "{") {
            continue;
        }
        let Some(close) = matching(&tokens, src, j, "{", "}") else { continue };
        let label = format!("class {class_name}");
        let members = parse_class_members(&tokens, src, &lines, path, &label, j + 1, close);
        bodies.push(ObjectBody {
            start: tokens[j].raw_start,
            end: tokens[close].raw_end,
            members,
            mixins: Vec::new(),
            decl_name: Some(class_name),
        });
    }

    // Associate `const MyMixin = Mixin.create({ ... })` with its body.
    for i in 0..tokens.len() {
        if !matches!(tokens[i].text(src).as_ref(), "const" | "let" | "var") || i + 2 >= tokens.len() {
            continue;
        }
        if tokens[i + 1].kind != TokenKind::Ident || !tokens[i + 2].is(src, "=") {
            continue;
        }
        let name = tokens[i + 1].text(src).into_owned();
        let after_eq = tokens[i + 2].raw_end;
        if let Some(body) = bodies.iter_mut().find(|b| b.decl_name.is_none() && b.start >= after_eq) {
            body.decl_name = Some(name);
        }
    }

    DocumentModel {
        path: path.to_owned(),
        text: src.to_owned(),
        tokens,
        bodies,
        imports,
        fingerprint: fingerprint(src),
        line_starts: lines,
    }
}

impl DocumentModel {
    /// Innermost `extend`/`create` object body enclosing `offset`.
    pub fn body_at(&self, offset: usize) -> Option<&ObjectBody> {
        self.bodies
            .iter()
            .filter(|b| b.start < offset && offset <= b.end)
            .max_by_key(|b| b.start)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ThisRefKind {
    /// `this.foo` / `this.foo()`
    Member,
    /// `this.get('foo')` / `get(this, 'foo')` / `this.getWithDefault('foo', …)`
    Get,
    /// `this.set('foo', …)` / `this.toggleProperty('foo')`
    Set,
    /// `this.send('foo')` / `this.actions.foo`
    Send,
    /// `{{t "foo.bar"}}` translation key
    Translation,
}

#[derive(Clone, Debug)]
pub struct ThisRef {
    pub key: String,
    pub range: Range,
    pub kind: ThisRefKind,
    /// Base member for chained expressions such as `this.api.fetchUser()` or
    /// `this.get('api').fetchUser()`; the key is resolved inside that member.
    pub receiver: Option<String>,
    /// Range of the last dot-separated segment, for completion replacement.
    pub completion_range: Range,
}

impl ThisRef {
    fn new(key: impl Into<String>, range: Range, kind: ThisRefKind) -> Self {
        let key = key.into();
        let completion_range = match key.rfind('.') {
            Some(at) => {
                let col = range.start.character.saturating_add((at + 1) as u32).min(range.end.character);
                Range::new(Position::new(range.start.line, col), range.end)
            }
            None => range,
        };
        Self { key, range, kind, receiver: None, completion_range }
    }

    fn with_receiver(mut self, receiver: impl Into<String>) -> Self {
        self.receiver = Some(receiver.into());
        self
    }
}

const GET_METHODS: &[&str] = &["get", "getWithDefault", "cacheFor", "getProperties"];
const SET_METHODS: &[&str] = &["set", "setProperties", "toggleProperty", "notifyPropertyChange", "incrementProperty", "decrementProperty"];
const SEND_METHODS: &[&str] = &["send", "sendAction"];

fn token_index_at(tokens: &[Token], offset: usize) -> Option<usize> {
    let mut chosen = None;
    for (i, t) in tokens.iter().enumerate() {
        if t.raw_start <= offset && offset < t.raw_end {
            return Some(i);
        }
        if t.raw_end <= offset {
            chosen = Some(i);
        }
    }
    chosen
}

/// Detects an Ember `this` reference at `at` (definition or completion caret).
pub fn this_ref_at(doc: &DocumentModel, at: Position) -> Option<ThisRef> {
    let offset = text::offset(&doc.text, at)?;
    let ti = token_index_at(&doc.tokens, offset)?;
    let tokens = &doc.tokens;
    let src = &doc.text;
    let lines = &doc.line_starts;

    // `this.actions.<name>` (caret anywhere on the expression)
    for name_idx in 4..tokens.len() {
        if tokens[name_idx].kind == TokenKind::Ident
            && tokens[name_idx - 1].is(src, ".")
            && tokens[name_idx - 2].is(src, "actions")
            && tokens[name_idx - 3].is(src, ".")
            && tokens[name_idx - 4].is(src, "this")
            && (name_idx - 4..=name_idx).contains(&ti)
        {
            return Some(ThisRef::new(tokens[name_idx].text(src).into_owned(), tokens[name_idx].at(lines, src), ThisRefKind::Send));
        }
    }

    // `this.get('key')`, `this.set('key', …)`, `this.send('action')`
    for method_idx in 4..tokens.len().saturating_sub(2) {
        if tokens[method_idx].kind != TokenKind::Ident
            || !tokens[method_idx - 1].is(src, ".")
            || !tokens[method_idx - 2].is(src, "this")
            || !tokens[method_idx + 1].is(src, "(")
            || tokens[method_idx + 2].kind != TokenKind::Str
        {
            continue;
        }
        let method = tokens[method_idx].text(src);
        let kind = if GET_METHODS.contains(&method.as_ref()) {
            ThisRefKind::Get
        } else if SET_METHODS.contains(&method.as_ref()) {
            ThisRefKind::Set
        } else if SEND_METHODS.contains(&method.as_ref()) {
            ThisRefKind::Send
        } else {
            continue;
        };
        let str_idx = method_idx + 2;
        if (method_idx - 2..=str_idx).contains(&ti) {
            return Some(ThisRef::new(tokens[str_idx].text(src).into_owned(), tokens[str_idx].at(lines, src), kind));
        }
        // `this.get('api').fetchUser()` — caret on the chained member or after the dot.
        if GET_METHODS.contains(&method.as_ref())
            && str_idx + 3 < tokens.len()
            && tokens[str_idx + 1].is(src, ")")
            && tokens[str_idx + 2].is(src, ".")
            && tokens[str_idx + 3].kind == TokenKind::Ident
        {
            let dot_idx = str_idx + 2;
            let member_idx = str_idx + 3;
            let base = tokens[str_idx].text(src).into_owned();
            if ti == dot_idx && offset >= tokens[dot_idx].raw_start {
                let pos = text::position(src, tokens[dot_idx].raw_end);
                return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member).with_receiver(base));
            }
            if ti == member_idx {
                return Some(
                    ThisRef::new(tokens[member_idx].text(src).into_owned(), tokens[member_idx].at(lines, src), ThisRefKind::Member)
                        .with_receiver(base),
                );
            }
        }
    }

    // `get(this, 'key')` / `set(this, 'key', …)` and `get(this, 'api').fetchUser()`
    for fn_idx in 0..tokens.len().saturating_sub(4) {
        if tokens[fn_idx].kind != TokenKind::Ident
            || !matches!(tokens[fn_idx].text(src).as_ref(), "get" | "set")
            || !tokens[fn_idx + 1].is(src, "(")
            || !tokens[fn_idx + 2].is(src, "this")
            || !tokens[fn_idx + 3].is(src, ",")
            || tokens[fn_idx + 4].kind != TokenKind::Str
        {
            continue;
        }
        let str_idx = fn_idx + 4;
        if (fn_idx..=str_idx).contains(&ti) {
            let kind = if tokens[fn_idx].is(src, "get") { ThisRefKind::Get } else { ThisRefKind::Set };
            return Some(ThisRef::new(tokens[str_idx].text(src).into_owned(), tokens[str_idx].at(lines, src), kind));
        }
        if tokens[fn_idx].is(src, "get")
            && str_idx + 3 < tokens.len()
            && tokens[str_idx + 1].is(src, ")")
            && tokens[str_idx + 2].is(src, ".")
            && tokens[str_idx + 3].kind == TokenKind::Ident
        {
            let dot_idx = str_idx + 2;
            let member_idx = str_idx + 3;
            let base = tokens[str_idx].text(src).into_owned();
            if ti == dot_idx && offset >= tokens[dot_idx].raw_start {
                let pos = text::position(src, tokens[dot_idx].raw_end);
                return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member).with_receiver(base));
            }
            if ti == member_idx {
                return Some(
                    ThisRef::new(tokens[member_idx].text(src).into_owned(), tokens[member_idx].at(lines, src), ThisRefKind::Member)
                        .with_receiver(base),
                );
            }
        }
    }

    // `this.<field>.<member>` — caret on the chained member or right after `this.<field>.`
    for field_idx in 2..tokens.len().saturating_sub(2) {
        if tokens[field_idx].kind != TokenKind::Ident
            || !tokens[field_idx - 1].is(src, ".")
            || !tokens[field_idx - 2].is(src, "this")
            || !tokens[field_idx + 1].is(src, ".")
            || tokens[field_idx + 2].kind != TokenKind::Ident
        {
            continue;
        }
        let dot_idx = field_idx + 1;
        let member_idx = field_idx + 2;
        let base = tokens[field_idx].text(src).into_owned();
        if ti == dot_idx && offset >= tokens[dot_idx].raw_start {
            let pos = text::position(src, tokens[dot_idx].raw_end);
            return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member).with_receiver(base));
        }
        if ti == member_idx {
            return Some(
                ThisRef::new(tokens[member_idx].text(src).into_owned(), tokens[member_idx].at(lines, src), ThisRefKind::Member)
                    .with_receiver(base),
            );
        }
    }

    // `this.<name>` (caret anywhere on the expression, also partial names for completion)
    for name_idx in 2..tokens.len() {
        if tokens[name_idx].kind == TokenKind::Ident
            && tokens[name_idx - 1].is(src, ".")
            && tokens[name_idx - 2].is(src, "this")
            && (name_idx - 2..=name_idx).contains(&ti)
        {
            return Some(ThisRef::new(tokens[name_idx].text(src).into_owned(), tokens[name_idx].at(lines, src), ThisRefKind::Member));
        }
    }

    // Completion right after `this.`
    if ti >= 1 && tokens[ti].is(src, ".") && tokens[ti - 1].is(src, "this") && offset >= tokens[ti].raw_start {
        let pos = text::position(src, tokens[ti].raw_end);
        return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member));
    }

    None
}

/// Project files needed for cross-file mixins and service injections.
pub trait ProjectAccess {
    /// Absolute path -> file text, when available.
    fn read_file(&self, path: &str) -> Option<String>;
    /// Parsed document model, cached by the host when available.
    fn model(&self, path: &str) -> Option<Rc<DocumentModel>> {
        let text = self.read_file(path)?;
        Some(Rc::new(parse_model(path, &text)))
    }
    /// Expanded members of an object body (following mixins), cached by the host when available.
    fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member>;
    /// Absolute path of the service file for `name`, e.g. `app/services/api.js`.
    fn find_service(&self, name: &str) -> Option<String>;
}

pub fn default_body_members(
    doc: &DocumentModel,
    body: &ObjectBody,
    project: &dyn ProjectAccess,
    root: &str,
) -> Vec<Member> {
    collect_members(doc, body, project, root, &mut HashSet::new(), 0)
}

pub struct EmptyProject;

impl ProjectAccess for EmptyProject {
    fn read_file(&self, _: &str) -> Option<String> {
        None
    }
    fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
        default_body_members(doc, body, self, root)
    }
    fn find_service(&self, _: &str) -> Option<String> {
        None
    }
}

#[derive(Clone, Debug)]
pub struct Resolved {
    pub location: Location,
    pub detail: String,
}

/// Candidate absolute file paths for a relative, classic app-tree, or `node_modules` import.
/// The IDE's project index excludes `node_modules`, so addon files are probed directly by path.
pub fn resolve_import_candidates(from_path: &str, import_path: &str, root: &str) -> Vec<String> {
    let root = root.trim_end_matches('/');
    let mut bases = Vec::new();
    if let Some(rel) = import_path.strip_prefix('.') {
        if let Some(base) = std::path::Path::new(from_path).parent() {
            bases.push(base.join(rel.trim_start_matches('/')).to_string_lossy().into_owned());
        }
    } else {
        let parts: Vec<&str> = import_path.split('/').collect();
        if parts.len() > 1 {
            // `my-app/mixins/foo` -> `app/mixins/foo`
            bases.push(format!("{root}/app/{}", parts[1..].join("/")));
        }
        bases.push(format!("{root}/app/{import_path}"));
        bases.push(format!("{root}/{import_path}"));
        // Addon packages in node_modules: `my-addon/mixins/foo`, `@scope/addon/mixins/foo`.
        bases.push(format!("{root}/node_modules/{import_path}"));
        if parts.len() > 1 {
            let pkg = if import_path.starts_with('@') && parts.len() > 2 {
                format!("{}/{}", parts[0], parts[1])
            } else {
                parts[0].to_owned()
            };
            let rest = import_path.strip_prefix(&pkg).unwrap_or(import_path).trim_start_matches('/');
            bases.push(format!("{root}/node_modules/{pkg}/addon/{rest}"));
            bases.push(format!("{root}/node_modules/{pkg}/src/{rest}"));
            bases.push(format!("{root}/node_modules/{pkg}/app/{rest}"));
        }
    }
    let mut out = Vec::new();
    for base in bases {
        for ext in ["js", "ts"] {
            out.push(format!("{base}.{ext}"));
            out.push(format!("{base}/index.{ext}"));
        }
    }
    out
}

/// Converts `myApi` / `my-api` to `my-api`, and `api` to `api`.
pub fn dashify(name: &str) -> String {
    let mut out = String::new();
    for (i, ch) in name.chars().enumerate() {
        if ch.is_uppercase() && i > 0 && !out.ends_with('-') {
            out.push('-');
        }
        out.extend(ch.to_lowercase());
    }
    out
}

pub fn collect_members(
    doc: &DocumentModel,
    body: &ObjectBody,
    project: &dyn ProjectAccess,
    root: &str,
    visited: &mut HashSet<String>,
    depth: usize,
) -> Vec<Member> {
    let mut out = body.members.clone();
    if depth >= 3 {
        return out;
    }
    let mut mixin_names = body.mixins.clone();
    for decl in &doc.bodies {
        if let Some(name) = &decl.decl_name
            && mixin_names.contains(name)
            && visited.insert(format!("{}#{name}", doc.path))
        {
            for mut m in collect_members(doc, decl, project, root, visited, depth + 1) {
                m.origin = name.clone();
                out.push(m);
            }
        }
    }
    for name in mixin_names.drain(..) {
        let Some(import) = doc.imports.iter().find(|i| i.local == name) else { continue };
        for file in resolve_import_candidates(&doc.path, &import.path, root) {
            if !visited.insert(file.clone()) {
                continue;
            }
            let Some(other) = project.model(&file) else { continue };
            for other_body in &other.bodies {
                for mut m in collect_members(&other, other_body, project, root, visited, depth + 1) {
                    m.origin = name.clone();
                    out.push(m);
                }
            }
            break;
        }
    }
    out
}

/// Loads a service's document, following `export { default } from '…'` re-exports.
fn load_service_model(path: &str, project: &dyn ProjectAccess, root: &str) -> Option<(String, Rc<DocumentModel>)> {
    let mut current = path.to_owned();
    let mut visited = HashSet::new();
    for _ in 0..3 {
        if !visited.insert(current.clone()) {
            return None;
        }
        let model = project.model(&current)?;
        let src = &model.text;
        if model.bodies.first().is_some() {
            let rel = current.trim_start_matches(root).trim_start_matches('/').to_owned();
            return Some((rel, model));
        }
        let spec = model.tokens.windows(2).find(|w| {
            w[0].kind != TokenKind::Str && w[0].text(src) == "from" && w[1].kind == TokenKind::Str
        }).map(|w| w[1].text(src).into_owned())?;
        current = resolve_import_candidates(&current, &spec, root)
            .into_iter()
            .find(|c| c != &current && project.read_file(c).is_some())?;
    }
    None
}

/// Members of the service referenced by an injection `Member`.
fn service_members(
    injection: &Member,
    project: &dyn ProjectAccess,
    root: &str,
) -> Option<(String, Vec<Member>)> {
    let service_name = injection.service_name.as_deref().unwrap_or(&injection.name);
    let path = project.find_service(&dashify(service_name))?;
    let (rel, service) = load_service_model(&path, project, root)?;
    let service_body = service.bodies.first()?;
    let members = project.body_members(&service, service_body, root);
    Some((rel, members))
}

/// Members of the service referenced by `this.<receiver>` / `this.get('<receiver>')`.
fn receiver_members(
    doc: &DocumentModel,
    body: &ObjectBody,
    receiver: &str,
    project: &dyn ProjectAccess,
    root: &str,
) -> Option<(String, Vec<Member>)> {
    let current = project.body_members(doc, body, root);
    let injection = current.iter().find(|m| m.name == receiver && m.kind == MemberKind::Service)?;
    service_members(injection, project, root)
}

/// Resolves the Ember symbol at `at` to a definition target.
#[cfg(test)]
pub fn resolve_definition(
    doc: &DocumentModel,
    at: Position,
    project: &dyn ProjectAccess,
    root: &str,
) -> Option<Resolved> {
    let r = this_ref_at(doc, at)?;
    if r.key.is_empty() {
        return None;
    }
    resolve_key(doc, at, &r, project, root)
}

#[cfg(test)]
pub fn resolve_key(
    doc: &DocumentModel,
    at: Position,
    r: &ThisRef,
    project: &dyn ProjectAccess,
    root: &str,
) -> Option<Resolved> {
    let offset = text::offset(&doc.text, at)?;
    let body = doc.body_at(offset)?;
    resolve_in_body(doc, body, r, project, root)
}

/// Resolves a `this` reference against a known object/class body.
pub fn resolve_in_body(
    doc: &DocumentModel,
    body: &ObjectBody,
    r: &ThisRef,
    project: &dyn ProjectAccess,
    root: &str,
) -> Option<Resolved> {
    let members = project.body_members(doc, body, root);

    // Chain of segments: `this.get('translations.locale')` -> ["translations", "locale"],
    // `this.api.fetchUser()` -> ["api", "fetchUser"].
    let mut segments: Vec<&str> = Vec::new();
    if let Some(base) = &r.receiver {
        segments.push(base.as_str());
    }
    segments.extend(r.key.split('.').filter(|s| !s.is_empty()));
    let first = *segments.first()?;

    let is_action = r.kind == ThisRefKind::Send && r.receiver.is_none();
    let pick = |prefer_action: bool| {
        members
            .iter()
            .find(|m| m.name == first && (m.kind == MemberKind::Action) == prefer_action)
    };
    let mut current = if is_action {
        pick(true).or_else(|| pick(false))
    } else {
        pick(false).or_else(|| pick(true))
    }?
    .clone();

    let mut location = if current.kind == MemberKind::Service {
        let service_name = current.service_name.as_deref().unwrap_or(&current.name);
        match project.find_service(&dashify(service_name)) {
            Some(path) => (
                Location { path: path.clone(), range: Range::default() },
                format!(
                    "**{}** · service `{}` → `{}`",
                    current.name,
                    service_name,
                    path.trim_start_matches(root).trim_start_matches('/')
                ),
            ),
            None => (
                Location { path: current.path.clone(), range: current.range },
                format!("**{}** · service `{}` injection", current.name, service_name),
            ),
        }
    } else {
        (
            Location { path: current.path.clone(), range: current.range },
            format!("**{}** · {} in `{}`", current.name, current.kind.label(), current.origin),
        )
    };

    let mut via = vec![first.to_owned()];
    for &seg in &segments[1..] {
        let next = if current.kind == MemberKind::Service {
            let Some((rel, svc_members)) = service_members(&current, project, root) else { break };
            let Some(next) = svc_members.iter().find(|m| m.name == seg && m.kind != MemberKind::Action) else {
                break;
            };
            location = (
                Location { path: next.path.clone(), range: next.range },
                format!(
                    "**{}** · {} in `{}` (via `{}`)",
                    next.name,
                    next.kind.label(),
                    rel,
                    via.join(".")
                ),
            );
            next.clone()
        } else {
            let Some(next) = current.nested.iter().find(|m| m.name == seg) else { break };
            location = (
                Location { path: next.path.clone(), range: next.range },
                format!(
                    "**{}** · {} in `{}` (via `{}`)",
                    next.name,
                    next.kind.label(),
                    next.origin,
                    via.join(".")
                ),
            );
            next.clone()
        };
        via.push(seg.to_owned());
        current = next;
    }
    Some(Resolved { location: location.0, detail: location.1 })
}

/// Member names visible from `this` at `at`, for completion.
#[cfg(test)]
pub fn this_members(
    doc: &DocumentModel,
    at: Position,
    project: &dyn ProjectAccess,
    root: &str,
) -> Vec<Member> {
    let Some(offset) = text::offset(&doc.text, at) else { return Vec::new() };
    let Some(body) = doc.body_at(offset) else { return Vec::new() };
    let r = this_ref_at(doc, at);
    this_members_in_body(doc, body, r.as_ref(), project, root)
}

/// Member names visible from `this` for a known body and `ThisRef` (also used by templates).
pub fn this_members_in_body(
    doc: &DocumentModel,
    body: &ObjectBody,
    r: Option<&ThisRef>,
    project: &dyn ProjectAccess,
    root: &str,
) -> Vec<Member> {
    let mut out = match r {
        Some(r) if r.receiver.is_some() => {
            let base = r.receiver.as_deref().unwrap();
            receiver_members(doc, body, base, project, root).map(|(_, m)| m).unwrap_or_default()
        }
        Some(r) if r.key.contains('.') => {
            let (base, _) = r.key.split_once('.').unwrap();
            let current = project.body_members(doc, body, root);
            current
                .iter()
                .find(|m| m.name == base)
                .map(|m| {
                    if m.kind == MemberKind::Service {
                        service_members(m, project, root).map(|(_, list)| list).unwrap_or_default()
                    } else {
                        m.nested.clone()
                    }
                })
                .unwrap_or_default()
        }
        _ => project.body_members(doc, body, root),
    };
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name && a.kind == b.kind);
    out
}

/// Handlebars helpers and syntax keywords that are not controller properties.
const TEMPLATE_KEYWORDS: &[&str] = &[
    "if", "unless", "each", "with", "let", "else", "as", "in", "eq", "ne", "gt", "gte", "lt", "lte",
    "and", "or", "not", "get", "set", "action", "outlet", "render", "link-to", "component", "fn",
    "hash", "array", "yield", "has-block", "has-block-params", "query-params", "true", "false",
    "null", "undefined", "log", "debugger", "concat", "on", "t", "intl",
];

fn template_action_ref(tokens: &[Token], src: &str, lines: &[usize], ti: usize) -> Option<ThisRef> {
    if ti >= 1 && tokens[ti].kind == TokenKind::Str && tokens[ti - 1].is(src, "action") {
        return Some(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Send));
    }
    if tokens[ti].is(src, "action") && ti + 1 < tokens.len() && tokens[ti + 1].kind == TokenKind::Str {
        return Some(ThisRef::new(tokens[ti + 1].text(src).into_owned(), tokens[ti + 1].at(lines, src), ThisRefKind::Send));
    }
    // `{{t "demo.heading"}}` / `{{intl "demo.heading"}}`
    if ti >= 1 && tokens[ti].kind == TokenKind::Str && matches!(tokens[ti - 1].text(src).as_ref(), "t" | "intl") {
        return Some(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Translation));
    }
    if matches!(tokens[ti].text(src).as_ref(), "t" | "intl")
        && ti + 1 < tokens.len()
        && tokens[ti + 1].kind == TokenKind::Str
    {
        return Some(ThisRef::new(tokens[ti + 1].text(src).into_owned(), tokens[ti + 1].at(lines, src), ThisRefKind::Translation));
    }
    None
}

fn template_bare_ref(tokens: &[Token], src: &str, lines: &[usize], ti: usize, at_member: bool) -> Option<ThisRef> {
    if tokens[ti].kind != TokenKind::Ident
        || tokens[ti].text(src) == "this"
        || TEMPLATE_KEYWORDS.contains(&tokens[ti].text(src).as_ref())
        || ti == 0
        || tokens[ti - 1].is(src, ".")
        || tokens[ti - 1].is(src, "<")
        || tokens[ti - 1].is(src, "/")
        || tokens.get(ti + 1).is_some_and(|t| t.is(src, "(") || t.is(src, "="))
    {
        return None;
    }
    let base = tokens[ti].text(src).into_owned();
    if at_member
        && ti + 2 < tokens.len()
        && tokens[ti + 1].is(src, ".")
        && tokens[ti + 2].kind == TokenKind::Ident
    {
        let member = tokens[ti + 2].text(src).into_owned();
        return Some(ThisRef::new(format!("{base}.{member}"), tokens[ti + 2].at(lines, src), ThisRefKind::Member));
    }
    Some(ThisRef::new(base, tokens[ti].at(lines, src), ThisRefKind::Member))
}

/// Detects `this.foo` / `get this "foo"` / `{{action 'foo'}}` / bare `settings.locale` in a template.
pub fn template_ref_at(doc: &DocumentModel, at: Position) -> Option<ThisRef> {
    let offset = text::offset(&doc.text, at)?;
    let ti = token_index_at(&doc.tokens, offset)?;
    let tokens = &doc.tokens;
    let src = &doc.text;
    let lines = &doc.line_starts;

    if let Some(r) = template_action_ref(tokens, src, lines, ti) {
        return Some(r);
    }

    // `{{get this "foo"}}` / `{{get this.api "foo"}}`
    if tokens[ti].kind == TokenKind::Str && ti >= 2 {
        let base = tokens[ti].text(src).into_owned();
        if tokens[ti - 1].is(src, "this") {
            return Some(ThisRef::new(base, tokens[ti].at(lines, src), ThisRefKind::Get));
        }
        if ti >= 4
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].kind == TokenKind::Ident
            && tokens[ti - 3].is(src, ".")
            && tokens[ti - 4].is(src, "this")
        {
            return Some(
                ThisRef::new(base, tokens[ti].at(lines, src), ThisRefKind::Get)
                    .with_receiver(tokens[ti - 2].text(src).into_owned()),
            );
        }
    }

    // `this.<name>` (also completion right after `this.`)
    for name_idx in 2..tokens.len() {
        if tokens[name_idx].kind == TokenKind::Ident
            && tokens[name_idx - 1].is(src, ".")
            && tokens[name_idx - 2].is(src, "this")
            && (name_idx - 2..=name_idx).contains(&ti)
        {
            return Some(ThisRef::new(tokens[name_idx].text(src).into_owned(), tokens[name_idx].at(lines, src), ThisRefKind::Member));
        }
    }
    if ti >= 1 && tokens[ti].is(src, ".") && tokens[ti - 1].is(src, "this") && offset >= tokens[ti].raw_start {
        let pos = text::position(src, tokens[ti].raw_end);
        return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member));
    }
    // Bare property paths: `settings.locale`, `{{action 'handleClick'}}` handled above.
    if ti >= 2
        && tokens[ti - 1].is(src, ".")
        && tokens[ti - 2].kind == TokenKind::Ident
    {
        if let Some(r) = template_bare_ref(tokens, src, lines, ti - 2, true) {
            return Some(r);
        }
    }
    template_bare_ref(tokens, src, lines, ti, false)
}

/// Project-relative path derived from an absolute path (no host calls needed).
fn rel_path(path: &str) -> String {
    let p = path.replace('\\', "/");
    if let Some(i) = p.find("/app/") {
        p[i + 1..].to_owned()
    } else if let Some(i) = p.find("node_modules/") {
        p[i..].to_owned()
    } else {
        p.trim_start_matches('/').to_owned()
    }
}

/// Logical Ember service name for a service implementation file.
fn service_scope(path: &str) -> Option<String> {
    let rel = rel_path(path);
    if !rel.ends_with(".js") && !rel.ends_with(".ts") {
        return None;
    }
    let (dir, file) = rel.rsplit_once('/')?;
    if !dir.ends_with("/services") && !dir.ends_with("/services/") && dir != "app/services" && !dir.contains("/services/") {
        return None;
    }
    let stem = file.split('.').next().unwrap_or("");
    let name = if stem == "service" { dir.rsplit('/').next().unwrap_or("") } else { stem };
    if name.is_empty() { None } else { Some(format!("service:{}", dashify(name))) }
}

/// Logical Ember route/component name for template/controller/route/component files.
fn template_scope(path: &str) -> Option<String> {
    let rel = rel_path(path);
    let stem = rel.rsplit('/').next()?.split('.').next().unwrap_or("");
    let parent = rel.rsplit_once('/').map(|(d, _)| d.rsplit('/').next()).flatten();
    let name = match stem {
        "controller" | "route" | "component" | "template" => parent?,
        "service" | "mixins" | "helper" | "transform" | "adapter" | "model" | "serializer" => return None,
        other => other,
    };
    if name.is_empty() || name == "index" && parent == Some("app") {
        return None;
    }
    Some(name.to_owned())
}

/// Single-pass scan of all `this` references in a JS/TS document, for indexing.
pub fn index_this_refs(doc: &DocumentModel) -> Vec<ThisRef> {
    let tokens = &doc.tokens;
    let src = &doc.text;
    let lines = &doc.line_starts;
    let mut out = Vec::new();
    for ti in 0..tokens.len() {
        // `this.actions.<name>`
        if ti >= 4
            && tokens[ti].kind == TokenKind::Ident
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].is(src, "actions")
            && tokens[ti - 3].is(src, ".")
            && tokens[ti - 4].is(src, "this")
        {
            out.push(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Send));
            continue;
        }
        // `this.<method>('key')`
        if ti >= 4
            && tokens[ti].kind == TokenKind::Str
            && tokens[ti - 1].is(src, "(")
            && tokens[ti - 2].kind == TokenKind::Ident
            && tokens[ti - 3].is(src, ".")
            && tokens[ti - 4].is(src, "this")
        {
            let method = tokens[ti - 2].text(src);
            let kind = if GET_METHODS.contains(&method.as_ref()) {
                ThisRefKind::Get
            } else if SET_METHODS.contains(&method.as_ref()) {
                ThisRefKind::Set
            } else if SEND_METHODS.contains(&method.as_ref()) {
                ThisRefKind::Send
            } else {
                continue;
            };
            out.push(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), kind));
            continue;
        }
        // `get(this, 'key')` / `set(this, 'key', …)`
        if ti >= 4
            && tokens[ti].kind == TokenKind::Str
            && tokens[ti - 1].is(src, ",")
            && tokens[ti - 2].is(src, "this")
            && tokens[ti - 3].is(src, "(")
            && tokens[ti - 4].kind == TokenKind::Ident
            && matches!(tokens[ti - 4].text(src).as_ref(), "get" | "set")
        {
            let kind = if tokens[ti - 4].is(src, "get") { ThisRefKind::Get } else { ThisRefKind::Set };
            out.push(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), kind));
            continue;
        }
        // `this.get('api').fetchUser()` / `get(this, 'api').fetchUser()`
        if ti >= 2
            && tokens[ti].kind == TokenKind::Ident
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].kind == TokenKind::Str
        {
            let str_idx = ti - 2;
            let chained = (str_idx >= 5
                && tokens[str_idx + 1].is(src, ")")
                && tokens[str_idx - 1].is(src, "(")
                && tokens[str_idx - 2].kind == TokenKind::Ident
                && tokens[str_idx - 3].is(src, ".")
                && tokens[str_idx - 4].is(src, "this")
                && GET_METHODS.contains(&tokens[str_idx - 2].text(src).as_ref()))
                || (str_idx >= 4
                    && tokens[str_idx + 1].is(src, ")")
                    && tokens[str_idx - 1].is(src, ",")
                    && tokens[str_idx - 2].is(src, "this")
                    && tokens[str_idx - 3].is(src, "(")
                    && tokens[str_idx - 4].is(src, "get"));
            if chained {
                out.push(
                    ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Member)
                        .with_receiver(tokens[str_idx].text(src).into_owned()),
                );
                continue;
            }
        }
        // `this.<field>.<member>`
        if ti >= 4
            && tokens[ti].kind == TokenKind::Ident
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].kind == TokenKind::Ident
            && tokens[ti - 3].is(src, ".")
            && tokens[ti - 4].is(src, "this")
        {
            out.push(
                ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Member)
                    .with_receiver(tokens[ti - 2].text(src).into_owned()),
            );
            continue;
        }
        // `this.<name>`
        if ti >= 2
            && tokens[ti].kind == TokenKind::Ident
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].is(src, "this")
        {
            out.push(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Member));
        }
    }
    out
}

/// Single-pass scan of `this` references in a Handlebars template.
pub fn template_refs(doc: &DocumentModel) -> Vec<ThisRef> {
    let tokens = &doc.tokens;
    let src = &doc.text;
    let lines = &doc.line_starts;
    let mut out = Vec::new();
    for ti in 0..tokens.len() {
        if let Some(r) = template_action_ref(tokens, src, lines, ti) {
            out.push(r);
        }
        if tokens[ti].kind == TokenKind::Str && ti >= 2 {
            let base = tokens[ti].text(src).into_owned();
            if tokens[ti - 1].is(src, "this") {
                out.push(ThisRef::new(base, tokens[ti].at(lines, src), ThisRefKind::Get));
                continue;
            }
            if ti >= 4
                && tokens[ti - 1].is(src, ".")
                && tokens[ti - 2].kind == TokenKind::Ident
                && tokens[ti - 3].is(src, ".")
                && tokens[ti - 4].is(src, "this")
            {
                out.push(
                    ThisRef::new(base, tokens[ti].at(lines, src), ThisRefKind::Get)
                        .with_receiver(tokens[ti - 2].text(src).into_owned()),
                );
                continue;
            }
        }
        if ti >= 4
            && tokens[ti].kind == TokenKind::Ident
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].kind == TokenKind::Ident
            && tokens[ti - 3].is(src, ".")
            && tokens[ti - 4].is(src, "this")
        {
            out.push(
                ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Member)
                    .with_receiver(tokens[ti - 2].text(src).into_owned()),
            );
            continue;
        }
        if ti >= 2
            && tokens[ti].kind == TokenKind::Ident
            && tokens[ti - 1].is(src, ".")
            && tokens[ti - 2].is(src, "this")
        {
            out.push(ThisRef::new(tokens[ti].text(src).into_owned(), tokens[ti].at(lines, src), ThisRefKind::Member));
        }
        if ti >= 2 && tokens[ti - 1].is(src, ".") && tokens[ti - 2].kind == TokenKind::Ident {
            if let Some(r) = template_bare_ref(tokens, src, lines, ti - 2, true) {
                out.push(r);
            }
        }
        if let Some(r) = template_bare_ref(tokens, src, lines, ti, false) {
            out.push(r);
        }
    }
    out
}

fn collect_json_keys(prefix: &str, value: &serde_json::Value, out: &mut Vec<String>) {
    if let Some(map) = value.as_object() {
        for (k, v) in map {
            let full = if prefix.is_empty() { k.clone() } else { format!("{prefix}.{k}") };
            if v.is_object() {
                out.push(full.clone());
                collect_json_keys(&full, v, out);
            } else {
                out.push(full);
            }
        }
    }
}

fn parse_yaml_key(line: &str) -> Option<String> {
    let colon = line.find(':')?;
    let raw = line[..colon].trim();
    if raw.is_empty() {
        return None;
    }
    Some(raw.trim_matches('"').trim_matches('\'').to_owned())
}

/// Extracts dotted translation keys and the exact range of the final key segment.
pub fn translation_keys(path: &str, text: &str) -> Vec<(String, Range)> {
    let mut out = Vec::new();
    let starts = line_starts(text);
    if path.ends_with(".json") {
        if let Ok(value) = serde_json::from_str::<serde_json::Value>(text) {
            let mut keys = Vec::new();
            collect_json_keys("", &value, &mut keys);
            // Single pass over lines to locate the first occurrence of each quoted key.
            let mut quoted: HashMap<&str, (u32, usize)> = HashMap::new();
            for (line_no, &line_start) in starts.iter().enumerate() {
                let line_end = starts.get(line_no + 1).copied().unwrap_or(text.len());
                let line = text[line_start..line_end].trim_end_matches('\r');
                let bytes = line.as_bytes();
                let mut k = 0;
                while k < bytes.len() {
                    if bytes[k] != b'"' {
                        k += 1;
                        continue;
                    }
                    let begin = k + 1;
                    let mut end = begin;
                    while end < bytes.len() && bytes[end] != b'"' {
                        if bytes[end] == b'\\' {
                            end += 1;
                        }
                        end += 1;
                    }
                    if end < bytes.len() {
                        quoted.entry(&line[begin..end]).or_insert((line_no as u32, line_start + begin));
                    }
                    k = end + 1;
                }
            }
            for key in keys {
                let leaf = key.rsplit('.').next().unwrap_or("");
                let range = quoted
                    .get(leaf)
                    .map(|&(line_no, offset)| {
                        range_on_line(line_no, starts[line_no as usize], text, offset, leaf.len())
                    })
                    .unwrap_or_default();
                out.push((key, range));
            }
        }
        return out;
    }
    let mut stack: Vec<(usize, String)> = Vec::new();
    for (line_no, &line_start) in starts.iter().enumerate() {
        let line_end = starts.get(line_no + 1).copied().unwrap_or(text.len());
        let line = text[line_start..line_end].trim_end_matches('\r');
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('-') {
            continue;
        }
        let indent = line.len() - trimmed.len();
        let Some(key) = parse_yaml_key(trimmed) else { continue };
        while stack.last().is_some_and(|(i, _)| *i >= indent) {
            stack.pop();
        }
        stack.push((indent, key.clone()));
        let full = stack.iter().map(|(_, k)| k.as_str()).collect::<Vec<_>>().join(".");
        let range = range_on_line(line_no as u32, line_start, text, line_start + indent, key.len());
        out.push((full, range));
    }
    out
}

/// Extracts `.class` selectors from CSS/SCSS/LESS files with exact name ranges.
pub fn css_classes(path: &str, text: &str) -> Vec<(String, Range)> {
    if !(path.ends_with(".css") || path.ends_with(".scss") || path.ends_with(".less")) {
        return Vec::new();
    }
    let mut out = Vec::new();
    let starts = line_starts(text);
    let mut line_idx = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut in_comment = false;
    let mut selector_start = true;
    while i < bytes.len() {
        if in_comment {
            if i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'/' {
                in_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'*' {
            in_comment = true;
            i += 2;
            continue;
        }
        if bytes[i] == b'{' {
            selector_start = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'}' || bytes[i] == b';' {
            selector_start = true;
            i += 1;
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'/' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        if !selector_start {
            i += 1;
            continue;
        }
        if bytes[i] == b'.' && i + 1 < bytes.len() {
            let start = i + 1;
            let mut end = start;
            while end < bytes.len()
                && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'-')
            {
                end += 1;
            }
            if end > start && (bytes[start].is_ascii_alphabetic() || bytes[start] == b'_') {
                let name = &text[start..end];
                while line_idx + 1 < starts.len() && starts[line_idx + 1] <= start {
                    line_idx += 1;
                }
                out.push((
                    name.to_owned(),
                    range_on_line(line_idx as u32, starts[line_idx], text, start, end - start),
                ));
                i = end;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Individual class names in a template's `class="..."` (and dynamic `class={{…}}`) attributes.
pub fn template_class_refs(doc: &DocumentModel) -> Vec<(String, Range)> {
    let tokens = &doc.tokens;
    let src = &doc.text;
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        if tokens[i].kind != TokenKind::Ident || tokens[i].text(src) != "class" {
            continue;
        }
        if i + 1 >= tokens.len() || !tokens[i + 1].is(src, "=") {
            continue;
        }
        let mut j = i + 2;
        while j < tokens.len() && !tokens[j].is(src, ">") {
            if tokens[j].kind == TokenKind::Str {
                let base = tokens[j].start;
                let content = &tokens[j].text(src);
                let mut start = 0usize;
                for (idx, ch) in content.char_indices() {
                    if ch.is_whitespace() {
                        if idx > start {
                            let name = &content[start..idx];
                            out.push((
                                name.to_owned(),
                                Range::new(text::position(src, base + start), text::position(src, base + idx)),
                            ));
                        }
                        start = idx + ch.len_utf8();
                    }
                }
                if start < content.len() {
                    let name = &content[start..];
                    out.push((
                        name.to_owned(),
                        Range::new(text::position(src, base + start), text::position(src, base + content.len())),
                    ));
                }
            }
            j += 1;
        }
    }
    out
}

/// Class name under `at` inside a template `class` attribute, if any.
pub fn template_class_at(doc: &DocumentModel, at: Position) -> Option<(String, Range)> {
    let offset = text::offset(&doc.text, at)?;
    template_class_refs(doc)
        .into_iter()
        .find(|(_, r)| {
            text::offset(&doc.text, r.start).is_some_and(|start| {
                text::offset(&doc.text, r.end).is_some_and(|end| start <= offset && offset <= end)
            })
        })
}

/// Builds definition and reference anchors for the IDE's cross-file index.
/// Returns `(definitions, references)` as `(key, range)` pairs.
/// Files above this size (e.g. minified bundles) are skipped to stay within the
/// host's per-call CPU fuel budget.
pub const MAX_INDEX_BYTES: usize = 256 * 1024;
pub const MAX_INDEX_TOKENS: usize = 20_000;

pub fn index_edges(path: &str, text: &str) -> (Vec<(String, Range)>, Vec<(String, Range)>) {
    if text.len() > MAX_INDEX_BYTES
        || text
            .bytes()
            .filter(|b| matches!(b, b'(' | b'{' | b'[' | b'.'))
            .count()
            > MAX_INDEX_TOKENS
    {
        return (Vec::new(), Vec::new());
    }
    let rel = rel_path(path);
    let in_source = rel.starts_with("app/")
        || rel.starts_with("addon/")
        || rel.starts_with("tests/")
        || rel.starts_with("translations/")
        || (rel.starts_with("node_modules/")
            && (rel.contains("/addon/services/") || rel.contains("/app/services/")));
    if !in_source {
        return (Vec::new(), Vec::new());
    }
    let mut defs = Vec::new();
    let mut refs = Vec::new();
    if (rel.starts_with("translations/") || rel.starts_with("app/translations/"))
        && (rel.ends_with(".yaml") || rel.ends_with(".yml") || rel.ends_with(".json"))
    {
        for (key, range) in translation_keys(path, text) {
            defs.push((format!("ember#translation#{key}"), range));
        }
        return (defs, refs);
    }
    if path.ends_with(".css") || path.ends_with(".scss") || path.ends_with(".less") {
        for (name, range) in css_classes(path, text) {
            defs.push((format!("ember#css#{name}"), range));
        }
        return (defs, refs);
    }
    let local = format!("local:{rel}");
    let svc = service_scope(path);
    let tpl = template_scope(path);
    let is_template = rel.ends_with(".hbs") || rel.ends_with(".handlebars");
    let model = parse_model(path, text);
    if model.tokens.len() > MAX_INDEX_TOKENS {
        return (Vec::new(), Vec::new());
    }

    if is_template {
        let Some(logical) = tpl else { return (defs, refs) };
        for r in template_refs(&model) {
            if r.key.is_empty() {
                continue;
            }
            let range = r.completion_range;
            if r.kind == ThisRefKind::Translation {
                refs.push((format!("ember#translation#{}", r.key), range));
                continue;
            }
            if r.kind == ThisRefKind::Send {
                refs.push((format!("ember#template:{logical}#actions#{}", r.key), range));
                refs.push((format!("ember#template:{logical}#{}", r.key), range));
                continue;
            }
            let key = if let Some(base) = &r.receiver {
                format!("ember#service:{}#{}", dashify(base), r.key)
            } else if let Some((base, member)) = r.key.split_once('.') {
                let base_start = range.start.character.saturating_sub((member.len() + 1) as u32);
                let base_range = Range::new(Position::new(range.start.line, base_start), range.start);
                refs.push((format!("ember#template:{logical}#{base}"), base_range));
                format!("ember#service:{}#{}", dashify(base), member)
            } else {
                format!("ember#template:{logical}#{}", r.key)
            };
            refs.push((key, range));
        }
        for (name, range) in template_class_refs(&model) {
            refs.push((format!("ember#css#{name}"), range));
        }
        return (defs, refs);
    }

    for body in &model.bodies {
        for m in &body.members {
            let member_key = if m.kind == MemberKind::Action {
                format!("actions#{}", m.name)
            } else {
                m.name.clone()
            };
            defs.push((format!("ember#{local}#{member_key}"), m.range));
            for n in &m.nested {
                defs.push((format!("ember#{local}#{}.{}", m.name, n.name), n.range));
            }
            if let Some(scope) = &svc {
                defs.push((format!("ember#{scope}#{member_key}"), m.range));
                for n in &m.nested {
                    defs.push((format!("ember#{scope}#{}.{}", m.name, n.name), n.range));
                }
            }
            if let Some(logical) = &tpl {
                defs.push((format!("ember#template:{logical}#{}", m.name), m.range));
                if m.kind == MemberKind::Action {
                    defs.push((format!("ember#template:{logical}#actions#{}", m.name), m.range));
                }
                for n in &m.nested {
                    defs.push((format!("ember#template:{logical}#{}.{}", m.name, n.name), n.range));
                }
            }
        }
    }

    let body = model.bodies.iter().max_by_key(|b| b.start);
    let current = body
        .map(|b| collect_members(&model, b, &EmptyProject, "", &mut HashSet::new(), 0))
        .unwrap_or_default();
    for r in index_this_refs(&model) {
        if r.key.is_empty() {
            continue;
        }
        let range = r.completion_range;
        let first = r.key.split('.').next().unwrap_or("");
        let base_member = current.iter().find(|m| m.name == first);

        let key = if r.kind == ThisRefKind::Send {
            format!("ember#{local}#actions#{first}")
        } else if let Some(base) = &r.receiver {
            match current.iter().find(|m| m.name == *base) {
                Some(m) if m.kind == MemberKind::Service => {
                    let name = m.service_name.as_deref().unwrap_or(base);
                    format!("ember#service:{}#{}", dashify(name), r.key)
                }
                _ => format!("ember#{local}#{base}.{}", r.key),
            }
        } else if r.key.contains('.') {
            match base_member {
                Some(m) if m.kind == MemberKind::Service => {
                    let name = m.service_name.as_deref().unwrap_or(first);
                    let rest = &r.key[first.len() + 1..];
                    format!("ember#service:{}#{}", dashify(name), rest)
                }
                _ => format!("ember#{local}#{}", r.key),
            }
        } else {
            format!("ember#{local}#{first}")
        };
        refs.push((key, range));
    }
    (defs, refs)
}

/// Candidate backing JS/TS files for a classic Ember template path.
/// Kind of a sibling file in an Ember route/controller/template/component family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelatedKind {
    Route,
    Controller,
    Template,
    Component,
}

impl RelatedKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Route => "Route",
            Self::Controller => "Controller",
            Self::Template => "Template",
            Self::Component => "Component",
        }
    }
}

/// Candidate sibling paths for any router, controller, template or component file.
/// Covers classic app/addon trees and pods layout; callers filter to existing files.
pub fn related_file_candidates(path: &str, root: &str) -> Vec<(RelatedKind, String)> {
    let root = root.trim_end_matches('/');
    let rel = if root.is_empty() {
        path.trim_start_matches('/').to_owned()
    } else {
        path.strip_prefix(root).unwrap_or(path).trim_start_matches('/').to_owned()
    };
    let current = if root.is_empty() { path.to_owned() } else { format!("{root}/{rel}") };
    let (dir, file) = rel.rsplit_once('/').unwrap_or(("", rel.as_str()));
    let (stem, ext) = file.rsplit_once('.').unwrap_or((file, ""));
    let mut out = Vec::new();
    let mut push = |kind: RelatedKind, candidate: String| {
        let abs = if root.is_empty() { candidate } else { format!("{root}/{candidate}") };
        if abs != current {
            out.push((kind, abs));
        }
    };
    if !matches!(ext, "js" | "ts" | "hbs" | "handlebars") {
        return out;
    }

    // Pods layout: <dir>/{route,controller,template,component}.<ext>
    if !dir.is_empty() && matches!(stem, "route" | "controller" | "template" | "component") {
        for (kind, name, exts) in [
            (RelatedKind::Route, "route", &["js", "ts"][..]),
            (RelatedKind::Controller, "controller", &["js", "ts"][..]),
            (RelatedKind::Template, "template", &["hbs"][..]),
            (RelatedKind::Component, "component", &["js", "ts"][..]),
        ] {
            for e in exts {
                push(kind, format!("{dir}/{name}.{e}"));
            }
        }
        return out;
    }

    let strip = |prefix: &str| dir.strip_prefix(prefix).map(|s| s.trim_start_matches('/'));
    let (base, rest, is_component) = if let Some(rest) = strip("app/templates/components")
        .or_else(|| strip("addon/templates/components"))
    {
        let base = if dir.starts_with("addon/") { "addon" } else { "app" };
        (base, rest, true)
    } else if let Some(rest) = strip("app/components").or_else(|| strip("addon/components")) {
        let base = if dir.starts_with("addon/") { "addon" } else { "app" };
        (base, rest, true)
    } else if let Some(rest) = strip("app/routes")
        .or_else(|| strip("addon/routes"))
        .or_else(|| strip("app/controllers"))
        .or_else(|| strip("addon/controllers"))
        .or_else(|| strip("app/templates"))
        .or_else(|| strip("addon/templates"))
    {
        let base = if dir.starts_with("addon/") { "addon" } else { "app" };
        (base, rest, false)
    } else {
        return out;
    };
    let name = if rest.is_empty() { stem.to_owned() } else { format!("{rest}/{stem}") };

    if is_component {
        for e in ["js", "ts"] {
            push(RelatedKind::Component, format!("{base}/components/{name}.{e}"));
        }
        push(RelatedKind::Template, format!("{base}/components/{name}.hbs"));
        push(RelatedKind::Template, format!("{base}/templates/components/{name}.hbs"));
    } else {
        for e in ["js", "ts"] {
            push(RelatedKind::Route, format!("{base}/routes/{name}.{e}"));
        }
        for e in ["js", "ts"] {
            push(RelatedKind::Controller, format!("{base}/controllers/{name}.{e}"));
        }
        push(RelatedKind::Template, format!("{base}/templates/{name}.hbs"));
        push(RelatedKind::Route, format!("{base}/{name}/route.js"));
        push(RelatedKind::Controller, format!("{base}/{name}/controller.js"));
        push(RelatedKind::Template, format!("{base}/{name}/template.hbs"));
    }
    out
}

/// Candidate backing JS/TS files for a classic Ember template path.
pub fn template_backing_candidates(template_path: &str, root: &str) -> Vec<String> {
    let root = root.trim_end_matches('/');
    let rel = template_path.strip_prefix(root).unwrap_or(template_path).trim_start_matches('/');
    let mut bases = Vec::new();
    if let Some(name) = rel.strip_prefix("app/templates/components/").and_then(|p| p.strip_suffix(".hbs")) {
        bases.push(format!("app/components/{name}"));
        bases.push(format!("app/components/{name}/component"));
    } else if let Some(name) = rel.strip_prefix("app/templates/").and_then(|p| p.strip_suffix(".hbs")) {
        bases.push(format!("app/controllers/{name}"));
        bases.push(format!("app/routes/{name}"));
        bases.push(format!("app/components/{name}"));
    } else if let Some(name) = rel.strip_prefix("app/components/").and_then(|p| p.strip_suffix(".hbs")) {
        bases.push(format!("app/components/{name}"));
    } else if let Some((dir, file)) = rel.rsplit_once('/') {
        if file == "template.hbs" {
            bases.push(format!("{dir}/controller"));
            bases.push(format!("{dir}/component"));
            bases.push(format!("{dir}/route"));
        }
    }
    let mut out = Vec::new();
    for base in bases {
        for ext in ["js", "ts"] {
            out.push(format!("{root}/{base}.{ext}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pos(src: &str, needle: &str) -> Position {
        let at = src.find(needle).expect("needle");
        text::position(src, at + 1)
    }

    const COMPONENT: &str = r#"import Component from '@ember/component';
import { computed } from '@ember/object';
import { inject as service } from '@ember/service';
import SharedMixin from 'my-app/mixins/shared';

export default Component.extend(SharedMixin, {
  title: 'Hello',
  api: service(),
  mailer: service('mail'),
  full: computed('title', function() {
    return this.get('title');
  }),
  actions: {
    save() {
      this.send('refresh');
    },
    refresh() {}
  },
  run() {
    this.get('title');
    this.get('sharedProp');
    this.get('api');
    this.get('mailer');
    this.full();
    this.actions.refresh();
    this.send('save');
    get(this, 'title');
  }
});
"#;

    #[test]
    fn resolves_this_get_and_this_member_in_extend() {
        let doc = parse_model("/app/components/demo.js", COMPONENT);
        let caret = pos(COMPONENT, "this.get('title')");
        let got = resolve_definition(&doc, caret, &EmptyProject, "").unwrap();
        assert_eq!(got.location.path, "/app/components/demo.js");
        assert_eq!(got.location.range.start.line, 6);
        assert!(got.detail.contains("property"), "{}", got.detail);

        let caret = pos(COMPONENT, "this.full()");
        let got = resolve_definition(&doc, caret, &EmptyProject, "").unwrap();
        assert_eq!(got.location.range.start.line, 9);
        assert!(got.detail.contains("property"), "{}", got.detail);
    }

    #[test]
    fn resolves_actions_via_send_and_this_actions() {
        let doc = parse_model("/app/components/demo.js", COMPONENT);
        for needle in ["this.send('save')", "this.actions.refresh()"] {
            let caret = pos(COMPONENT, needle);
            let got = resolve_definition(&doc, caret, &EmptyProject, "").unwrap();
            assert!(got.detail.contains("action"), "{needle}: {}", got.detail);
            assert!(got.detail.contains("action"), "{}", got.detail);
        }
    }

    #[test]
    fn resolves_get_helper_and_computed_this() {
        let doc = parse_model("/app/components/demo.js", COMPONENT);
        let caret = pos(COMPONENT, "get(this, 'title')");
        let got = resolve_definition(&doc, caret, &EmptyProject, "").unwrap();
        assert_eq!(got.location.range.start.line, 6);

        let inside_computed = COMPONENT.find("return this.get('title')").unwrap() + "return this".len();
        let caret = text::position(COMPONENT, inside_computed);
        let got = resolve_definition(&doc, caret, &EmptyProject, "").unwrap();
        assert_eq!(got.location.range.start.line, 6);
    }

    #[test]
    fn resolves_service_injection_to_app_services_file() {
        struct Services;
        impl ProjectAccess for Services {
            fn read_file(&self, _: &str) -> Option<String> {
                None
            }
            fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
                default_body_members(doc, body, self, root)
            }
            fn find_service(&self, name: &str) -> Option<String> {
                (name == "api" || name == "mail").then(|| format!("/app/services/{name}.js"))
            }
        }
        let doc = parse_model("/app/components/demo.js", COMPONENT);
        let caret = pos(COMPONENT, "this.get('api')");
        let got = resolve_definition(&doc, caret, &Services, "").unwrap();
        assert_eq!(got.location.path, "/app/services/api.js");
        assert!(got.detail.contains("service"), "{}", got.detail);

        let caret = pos(COMPONENT, "this.get('mailer')");
        let got = resolve_definition(&doc, caret, &Services, "").unwrap();
        assert_eq!(got.location.path, "/app/services/mail.js");
    }

    #[test]
    fn follows_imported_mixin() {
        struct Mixins;
        impl ProjectAccess for Mixins {
            fn read_file(&self, path: &str) -> Option<String> {
                (path == "/app/mixins/shared.js")
                    .then(|| "import Mixin from '@ember/object/mixin';\nexport default Mixin.create({ sharedProp: 42 });\n".into())
            }
            fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
                default_body_members(doc, body, self, root)
            }
            fn find_service(&self, _: &str) -> Option<String> {
                None
            }
        }
        let doc = parse_model("/app/components/demo.js", COMPONENT);
        let caret = pos(COMPONENT, "this.get('sharedProp')");
        let got = resolve_definition(&doc, caret, &Mixins, "").unwrap();
        assert_eq!(got.location.path, "/app/mixins/shared.js");
        assert_eq!(got.location.range.start.line, 1);
        assert_eq!(got.detail.contains("SharedMixin"), true);
    }

    #[test]
    fn this_members_collect_keys_for_completion() {
        let doc = parse_model("/app/components/demo.js", COMPONENT);
        let caret = pos(COMPONENT, "this.full()");
        let members = this_members(&doc, caret, &EmptyProject, "");
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"title"));
        assert!(names.contains(&"full"));
        assert!(names.contains(&"api"));
        assert!(names.contains(&"save"));
    }

    #[test]
    fn completion_after_this_dot() {
        let src = "export default Component.extend({\n  foo() { this. }\n});\n";
        let doc = parse_model("/x.js", src);
        let at = Position::new(1, 15);
        let r = this_ref_at(&doc, at).unwrap();
        assert_eq!(r.key, "");
        assert_eq!(r.kind, ThisRefKind::Member);
    }

    #[test]
    fn dashify_normalises_service_names() {
        assert_eq!(dashify("myApi"), "my-api");
        assert_eq!(dashify("my-api"), "my-api");
        assert_eq!(dashify("api"), "api");
    }

    const SERVICE: &str = r#"import Service from '@ember/service';
export default Service.extend({
  endpoint: '/api',
  fetchUser() {},
  send() {},
  ping() {},
  meta: { version: 1 }
});
"#;

    const CHAIN: &str = r#"import Component from '@ember/component';
import { inject as service, inject } from '@ember/service';

export default Component.extend({
  api: service(),
  mailer: service('mail'),
  legacy: inject(),
  run() {
    this.api.fetchUser();
    this.api.endpoint;
    this.get('api').fetchUser();
    this.mailer.send();
    this.legacy.ping();
    this.get('api').
  }
});
"#;

    struct ChainProject;
    impl ProjectAccess for ChainProject {
        fn read_file(&self, path: &str) -> Option<String> {
            matches!(path, "/app/services/api.js" | "/app/services/mail.js" | "/app/services/legacy.js")
                .then(|| SERVICE.to_owned())
        }
        fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
            default_body_members(doc, body, self, root)
        }
        fn find_service(&self, name: &str) -> Option<String> {
            (name == "api" || name == "mail" || name == "legacy").then(|| format!("/app/services/{name}.js"))
        }
    }

    fn caret_in(src: &str, needle: &str, skip: usize) -> Position {
        let at = src.find(needle).expect("needle");
        text::position(src, at + skip)
    }

    #[test]
    fn follows_injected_service_member() {
        let doc = parse_model("/app/components/demo.js", CHAIN);
        for (expr, skip, expected_file, expected_line) in [
            ("this.api.fetchUser()", "this.api.".len(), "/app/services/api.js", 3),
            ("this.api.endpoint", "this.api.".len(), "/app/services/api.js", 2),
            ("this.get('api').fetchUser()", "this.get('api').".len(), "/app/services/api.js", 3),
            ("this.mailer.send()", "this.mailer.".len(), "/app/services/mail.js", 4),
            ("this.legacy.ping()", "this.legacy.".len(), "/app/services/legacy.js", 5),
        ] {
            let at = caret_in(CHAIN, expr, skip + 2);
            let got = resolve_definition(&doc, at, &ChainProject, "").unwrap_or_else(|| panic!("no definition for {expr}"));
            assert_eq!(got.location.path, expected_file, "{expr}");
            assert_eq!(got.location.range.start.line, expected_line, "{expr}");
            assert!(got.detail.contains("via `"), "{expr}: {}", got.detail);
        }
    }

    #[test]
    fn completion_after_service_dot_lists_service_members() {
        let doc = parse_model("/app/components/demo.js", CHAIN);
        let at = caret_in(CHAIN, "this.get('api').", "this.get('api').".len());
        let members = this_members(&doc, at, &ChainProject, "");
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"fetchUser"), "{names:?}");
        assert!(names.contains(&"endpoint"), "{names:?}");
        assert!(!names.contains(&"api"), "{names:?}");
    }

    #[test]
    fn follows_mixin_imports_in_node_modules() {
        struct Addons;
        impl ProjectAccess for Addons {
            fn read_file(&self, path: &str) -> Option<String> {
                match path {
                    "/app/node_modules/my-addon/addon/mixins/shared.js" => {
                        Some("export default Mixin.create({ addonProp: 7 });".into())
                    }
                    "/app/node_modules/@scope/ui/src/mixins/scoped.js" => {
                        Some("export default Mixin.create({ scopedProp: 9 });".into())
                    }
                    _ => None,
                }
            }
            fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
                default_body_members(doc, body, self, root)
            }
            fn find_service(&self, _: &str) -> Option<String> {
                None
            }
        }
        let src = r#"import Component from '@ember/component';
import Shared from 'my-addon/mixins/shared';
import Scoped from '@scope/ui/mixins/scoped';
export default Component.extend(Shared, Scoped, {
  run() { this.get('addonProp'); this.scopedProp; }
});
"#;
        let doc = parse_model("/app/components/demo.js", src);
        let at = caret_in(src, "this.get('addonProp')", "this.get(".len() + 1);
        let got = resolve_definition(&doc, at, &Addons, "/app").unwrap();
        assert_eq!(got.location.path, "/app/node_modules/my-addon/addon/mixins/shared.js");
        let at = caret_in(src, "this.scopedProp", "this.".len() + 1);
        let got = resolve_definition(&doc, at, &Addons, "/app").unwrap();
        assert_eq!(got.location.path, "/app/node_modules/@scope/ui/src/mixins/scoped.js");
    }

    #[test]
    fn resolves_dotted_get_path_into_service() {
        const I18N_SERVICE: &str = "import Ember from \"ember\";\nconst Parent = Ember.Service || Ember.Object;\nexport default Parent.extend(Evented, {\n  locale: null,\n  locales: computed(getLocales),\n  t(key) {}\n});\n";
        struct I18n;
        impl ProjectAccess for I18n {
            fn read_file(&self, path: &str) -> Option<String> {
                match path {
                    "/app/app/services/translations.js" => Some("export { default } from 'ember-translations/services/translations';".into()),
                    "/app/node_modules/ember-translations/addon/services/translations.js" => Some(I18N_SERVICE.into()),
                    _ => None,
                }
            }
            fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
                default_body_members(doc, body, self, root)
            }
            fn find_service(&self, name: &str) -> Option<String> {
                (name == "translations").then(|| "/app/app/services/translations.js".to_owned())
            }
        }
        let src = r#"import Component from '@ember/component';
export default Component.extend({
  translations: service(),
  getLang() {
    let value = this.get('translations.locale');
    this.set('translations.locale', 'en');
    this.get('translations.');
  }
});
"#;
        let doc = parse_model("/app/components/demo.js", src);
        let at = caret_in(src, "this.get('translations.locale')", "this.get('translations.".len());
        let r = this_ref_at(&doc, at).unwrap();
        assert_eq!(r.completion_range.start.character - r.range.start.character, "translations.".len() as u32);
        let got = resolve_definition(&doc, at, &I18n, "/app").unwrap();
        assert_eq!(got.location.path, "/app/node_modules/ember-translations/addon/services/translations.js");
        assert_eq!(got.location.range.start.line, 3);
        assert!(got.detail.contains("via `translations`"), "{}", got.detail);

        let at = caret_in(src, "this.set('translations.locale'", "this.set('translations.".len());
        let got = resolve_definition(&doc, at, &I18n, "/app").unwrap();
        assert_eq!(got.location.range.start.line, 3);

        let at = caret_in(src, "this.get('translations.')", "this.get('translations.".len());
        let members = this_members(&doc, at, &I18n, "/app");
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert!(names.contains(&"locale"), "{names:?}");
    }

    #[test]
    fn native_class_service_fields_and_methods() {
        const SERVICE_SRC: &str = "import Service from '@ember/service';\nexport default Service.extend({\n  fetchUser() {}\n});\n";
        struct DemoProject;
        impl ProjectAccess for DemoProject {
            fn read_file(&self, path: &str) -> Option<String> {
                (path == "/app/services/api.js").then(|| SERVICE_SRC.to_owned())
            }
            fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
                default_body_members(doc, body, self, root)
            }
            fn find_service(&self, name: &str) -> Option<String> {
                (name == "api").then(|| "/app/services/api.js".to_owned())
            }
        }
        let src = r#"import Component from '@ember/component';
import { service } from '@ember/service';
export default class Demo extends Component {
  @service api;
  @service('mail') mailer;
  title = 'Hello';
  run() {
    this.api.fetchUser();
    this.get('title');
    this.get('mailer');
  }
}
"#;
        let doc = parse_model("/app/components/demo.js", src);
        let at = caret_in(src, "this.api.fetchUser()", "this.api.".len() + 2);
        let got = resolve_definition(&doc, at, &DemoProject, "/app").unwrap();
        assert_eq!(got.location.path, "/app/services/api.js");
        assert_eq!(got.location.range.start.line, 2);

        let at = caret_in(src, "this.get('title')", "this.get(".len() + 1);
        let got = resolve_definition(&doc, at, &DemoProject, "/app").unwrap();
        assert_eq!(got.location.range.start.line, 5);

        let at = caret_in(src, "this.get('mailer')", "this.get(".len() + 1);
        let got = resolve_definition(&doc, at, &DemoProject, "/app").unwrap();
        assert!(got.detail.contains("service `mail`"), "{}", got.detail);
    }

    #[test]
    fn nested_object_literal_path_and_completion() {
        let src = r#"import Component from '@ember/component';
export default Component.extend({
  config: {
    apiUrl: '/api',
    timeout: 100
  },
  run() {
    this.get('config.apiUrl');
    this.get('config.');
  }
});
"#;
        let doc = parse_model("/app/components/demo.js", src);
        let at = caret_in(src, "this.get('config.apiUrl')", "this.get('config.".len());
        let got = resolve_definition(&doc, at, &EmptyProject, "").unwrap();
        assert_eq!(got.location.range.start.line, 3);
        assert!(got.detail.contains("via `config`"), "{}", got.detail);

        let at = caret_in(src, "this.get('config.')", "this.get('config.".len());
        let members = this_members(&doc, at, &EmptyProject, "");
        let names: Vec<&str> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, vec!["apiUrl", "timeout"]);
    }

    #[test]
    fn template_this_refs_and_backing_candidates() {
        let tpl = "<div>{{this.title}}</div>\n{{get this \"api\"}}\n{{this.";
        let doc = parse_model("/app/app/templates/demo.hbs", tpl);
        let at = caret_in(tpl, "{{this.title}}", "{{this.".len() + 1);
        let r = template_ref_at(&doc, at).unwrap();
        assert_eq!(r.key, "title");
        let at = caret_in(tpl, "{{get this \"api\"}}", "{{get this \"".len() + 1);
        let r = template_ref_at(&doc, at).unwrap();
        assert_eq!(r.key, "api");
        assert_eq!(r.kind, ThisRefKind::Get);
        let at = text::position(tpl, tpl.rfind("{{this.").unwrap() + "{{this.".len());
        let r = template_ref_at(&doc, at).unwrap();
        assert_eq!(r.key, "");
        let candidates = template_backing_candidates("/app/app/templates/demo.hbs", "/app");
        assert_eq!(candidates[0], "/app/app/controllers/demo.js");
    }

    #[test]
    fn index_edges_link_definitions_and_this_references() {
        let src = r#"import Component from '@ember/component';
export default Component.extend({
  title: 'Hello',
  api: service(),
  config: { apiUrl: '/api' },
  actions: { save() {} },
  load() { this.title; },
  run() {
    this.load();
    this.get('config.apiUrl');
    this.api.fetchUser();
    this.get('api.fetchUser');
    this.send('save');
  }
});
"#;
        let (defs, refs) = index_edges("/project/app/components/demo.js", src);
        let has_def = |key: &str| defs.iter().any(|(k, _)| k == key);
        let has_ref = |key: &str| refs.iter().any(|(k, _)| k == key);
        assert!(has_def("ember#local:app/components/demo.js#load"));
        assert!(has_ref("ember#local:app/components/demo.js#load"));
        assert!(has_def("ember#local:app/components/demo.js#config.apiUrl"));
        assert!(has_ref("ember#local:app/components/demo.js#config.apiUrl"));
        assert!(has_def("ember#local:app/components/demo.js#actions#save"));
        assert!(has_ref("ember#local:app/components/demo.js#actions#save"));
        assert!(has_ref("ember#service:api#fetchUser"));
        assert!(has_ref("ember#service:api#fetchUser"));
        // Anchors cover exactly the name, not quotes or dots.
        for (_, range) in &refs {
            assert_eq!(range.start.line, range.end.line);
            assert!(range.end.character > range.start.character);
        }
    }

    #[test]
    fn index_edges_link_service_and_template_definitions() {
        let svc = "import Service from '@ember/service';\nexport default Service.extend({\n  locale: null,\n  fetchUser() {}\n});\n";
        let (defs, _) = index_edges("/project/app/services/translations.js", svc);
        assert!(defs.iter().any(|(k, _)| k == "ember#service:translations#locale"));
        assert!(defs.iter().any(|(k, _)| k == "ember#service:translations#fetchUser"));

        let ctrl = "export default Controller.extend({\n  title: 'Hello',\n  translations: service()\n});\n";
        let (cdefs, _) = index_edges("/project/app/controllers/demo.js", ctrl);
        assert!(cdefs.iter().any(|(k, _)| k == "ember#template:demo#title"));

        let tpl = "<div>{{this.title}}</div>\n{{this.translations.locale}}\n";
        let (_, trefs) = index_edges("/project/app/templates/demo.hbs", tpl);
        assert!(trefs.iter().any(|(k, _)| k == "ember#template:demo#title"));
        assert!(trefs.iter().any(|(k, _)| k == "ember#service:translations#locale"));
    }

    #[test]
    fn template_action_and_bare_service_path() {
        const TPL: &str = "<button {{action 'handleClick'}}>Run</button>\n{{#if (eq settings.locale 'XX')}}ok{{/if}}\n";
        const CTRL: &str = "export default Controller.extend({\n  settings: service(),\n  actions: {\n    handleClick() {}\n  }\n});\n";
        const SETTINGS_SVC: &str = "export default Service.extend({\n  locale: null\n});\n";
        struct Demo;
        impl ProjectAccess for Demo {
            fn read_file(&self, path: &str) -> Option<String> {
                (path == "/app/services/settings.js").then(|| SETTINGS_SVC.to_owned())
            }
            fn body_members(&self, doc: &DocumentModel, body: &ObjectBody, root: &str) -> Vec<Member> {
                default_body_members(doc, body, self, root)
            }
            fn find_service(&self, name: &str) -> Option<String> {
                (name == "settings").then(|| "/app/services/settings.js".to_owned())
            }
        }
        let tpl_doc = parse_model("/app/app/templates/demo/page.hbs", TPL);
        let ctrl = parse_model("/app/app/controllers/demo/page.js", CTRL);
        let body = ctrl.bodies.first().unwrap();

        let at = caret_in(TPL, "action 'handleClick'", "action '".len() + 1);
        let r = template_ref_at(&tpl_doc, at).unwrap();
        assert_eq!(r.key, "handleClick");
        assert_eq!(r.kind, ThisRefKind::Send);
        let got = resolve_in_body(&ctrl, body, &r, &Demo, "/app").unwrap();
        assert_eq!(got.location.range.start.line, 3);

        let at = caret_in(TPL, "settings.locale", 1);
        let r = template_ref_at(&tpl_doc, at).unwrap();
        assert_eq!(r.key, "settings");
        let got = resolve_in_body(&ctrl, body, &r, &Demo, "/app").unwrap();
        assert_eq!(got.location.path, "/app/services/settings.js");

        let at = caret_in(TPL, "settings.locale", "settings.".len() + 1);
        let r = template_ref_at(&tpl_doc, at).unwrap();
        assert_eq!(r.key, "settings.locale");
        let got = resolve_in_body(&ctrl, body, &r, &Demo, "/app").unwrap();
        assert_eq!(got.location.path, "/app/services/settings.js");
        assert_eq!(got.location.range.start.line, 1);

        let (cdefs, _) = index_edges("/app/app/controllers/demo/page.js", CTRL);
        assert!(cdefs.iter().any(|(k, _)| k == "ember#template:page#actions#handleClick"));
        assert!(cdefs.iter().any(|(k, _)| k == "ember#template:page#settings"));
        let (_, trefs) = index_edges("/app/app/templates/demo/page.hbs", TPL);
        assert!(trefs.iter().any(|(k, _)| k == "ember#template:page#actions#handleClick"));
        assert!(trefs.iter().any(|(k, _)| k == "ember#template:page#settings"));
        assert!(trefs.iter().any(|(k, _)| k == "ember#service:settings#locale"));
    }

    #[test]
    fn translation_helper_navigation_and_index() {
        let yaml = "demo:\n  heading: Hello\n  body: Text\nother:\n  label: Bye\n";
        let tpl = "<h1 @title={{t \"demo.heading\"}}>Hi</h1>\n";
        let doc = parse_model("/app/app/templates/demo/page.hbs", tpl);
        let at = caret_in(tpl, "t \"demo.heading\"", "t \"".len() + 1);
        let r = template_ref_at(&doc, at).unwrap();
        assert_eq!(r.key, "demo.heading");
        assert_eq!(r.kind, ThisRefKind::Translation);

        let keys = translation_keys("/app/translations/en.yaml", yaml);
        let found = keys.iter().find(|(k, _)| k == "demo.heading").unwrap();
        assert_eq!(found.1.start.line, 1);
        assert_eq!(found.1.start.character, 2);
        assert_eq!(found.1.end.character, 9);

        let (defs, _) = index_edges("/app/translations/en.yaml", yaml);
        assert!(defs.iter().any(|(k, _)| k == "ember#translation#demo.heading"));
        let (_, refs) = index_edges("/app/app/templates/demo/page.hbs", tpl);
        assert!(refs.iter().any(|(k, _)| k == "ember#translation#demo.heading"));

        let json = "{\"demo\": {\"heading\": \"Hello\"}}";
        let jkeys = translation_keys("/app/translations/en.json", json);
        assert!(jkeys.iter().any(|(k, r)| k == "demo.heading" && r.start.line == 0));
    }

    #[test]
    fn template_class_navigation_and_index() {
        let css = ".demo-group {\n  color: red;\n}\n.contact-numbers { display: flex; }\n";
        let tpl = "<div class=\"demo-group contact-numbers\">\n  <span class={{if this.isPhone \"contact-numbers\"}}>x</span>\n</div>\n";
        let doc = parse_model("/app/app/templates/demo/page.hbs", tpl);
        let at = caret_in(tpl, "class=\"demo-group", "class=\"demo-".len() + 1);
        let (name, range) = template_class_at(&doc, at).unwrap();
        assert_eq!(name, "demo-group");
        assert_eq!(range.start.line, 0);

        let classes = css_classes("/app/app/styles/app.css", css);
        assert!(classes.iter().any(|(n, r)| n == "demo-group" && r.start.line == 0));
        let (defs, _) = index_edges("/app/app/styles/app.css", css);
        assert!(defs.iter().any(|(k, _)| k == "ember#css#demo-group"));
        let (_, refs) = index_edges("/app/app/templates/demo/page.hbs", tpl);
        assert!(refs.iter().any(|(k, _)| k == "ember#css#demo-group"));
        assert!(refs.iter().any(|(k, _)| k == "ember#css#contact-numbers"));
    }

    #[test]
    fn oversized_documents_are_skipped() {
        let huge = "x".repeat(MAX_INDEX_BYTES + 1);
        assert_eq!(index_edges("/app/app/components/huge.js", &huge), (Vec::new(), Vec::new()));
        let dense = "(".repeat(MAX_INDEX_TOKENS + 1);
        assert_eq!(index_edges("/app/app/components/dense.js", &dense), (Vec::new(), Vec::new()));
    }

    #[test]
    fn caret_on_injected_field_still_goes_to_service() {
        let doc = parse_model("/app/components/demo.js", CHAIN);
        let at = caret_in(CHAIN, "this.api.fetchUser()", "this.".len() + 1);
        let got = resolve_definition(&doc, at, &ChainProject, "").unwrap();
        assert_eq!(got.location.path, "/app/services/api.js");
    }

    #[test]
    fn translation_keys_report_exact_ranges_with_crlf_and_utf16() {
        let yaml = "demo:\r\n  heading: Hello\r\n  café: Hi\r\n";
        let keys = translation_keys("/app/translations/en.yaml", yaml);
        assert_eq!(keys.len(), 3);
        assert_eq!(keys[1].0, "demo.heading");
        assert_eq!(keys[1].1.start, Position::new(1, 2));
        assert_eq!(keys[1].1.end, Position::new(1, 9));
        assert_eq!(keys[2].0, "demo.café");
        assert_eq!(keys[2].1.start, Position::new(2, 2));
        assert_eq!(keys[2].1.end, Position::new(2, 6));

        let json = "{\"a\":{\"title\":\"x\"},\"b\":{\"title\":\"y\"}}";
        let keys = translation_keys("/app/translations/en.json", json);
        assert_eq!(keys.len(), 4);
        assert_eq!(keys[1].1.start, Position::new(0, 7));
        assert_eq!(keys[1].1.end, Position::new(0, 12));
    }

    #[test]
    fn related_file_candidates_follow_classic_and_pods_conventions() {
        let route = related_file_candidates("/app/app/routes/posts/detail.js", "/app");
        assert!(route.contains(&(RelatedKind::Controller, "/app/app/controllers/posts/detail.js".into())));
        assert!(route.contains(&(RelatedKind::Template, "/app/app/templates/posts/detail.hbs".into())));
        assert!(!route.iter().any(|(_, p)| p == "/app/app/routes/posts/detail.js"));

        let tpl = related_file_candidates("/app/app/templates/posts/detail.hbs", "/app");
        assert!(tpl.contains(&(RelatedKind::Route, "/app/app/routes/posts/detail.js".into())));
        assert!(tpl.contains(&(RelatedKind::Controller, "/app/app/controllers/posts/detail.ts".into())));

        let ctrl = related_file_candidates("/app/app/controllers/posts/detail.ts", "/app");
        assert_eq!(ctrl.first().unwrap().0, RelatedKind::Route);
        assert!(ctrl.contains(&(RelatedKind::Template, "/app/app/templates/posts/detail.hbs".into())));

        let pods = related_file_candidates("/app/app/pods/posts/controller.js", "/app");
        assert!(pods.contains(&(RelatedKind::Route, "/app/app/pods/posts/route.js".into())));
        assert!(pods.contains(&(RelatedKind::Template, "/app/app/pods/posts/template.hbs".into())));

        let comp = related_file_candidates("/app/app/templates/components/demo-card.hbs", "/app");
        assert!(comp.contains(&(RelatedKind::Component, "/app/app/components/demo-card.js".into())));
        assert!(comp.contains(&(RelatedKind::Template, "/app/app/components/demo-card.hbs".into())));

        assert!(related_file_candidates("/app/package.json", "/app").is_empty());
    }

    #[test]
    fn token_text_avoids_allocation_for_plain_strings() {
        let src = "import { foo as bar } from 'my-app/services/api';\nfoo('a\\nb');\n";
        let tokens = tokenize(src);
        assert_eq!(tokens[1].text(src).as_ref(), "{");
        let escaped = tokens.iter().find(|t| t.kind == TokenKind::Str && t.text(src).as_ref() == "a\nb");
        assert!(escaped.is_some());
        let model = parse_model("/app/components/demo.js", src);
        assert_eq!(model.imports.len(), 1);
        assert_eq!(model.imports[0].local, "bar");
    }
}
