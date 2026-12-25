//! Ember-aware static analysis for classic `extend()` / `Mixin.create()` objects.
//!
//! Everything here is pure (no host calls), so it can be unit tested with `cargo test`
//! and runs comfortably inside the ~50 ms editor provider budget.

use std::collections::HashSet;

use openidea_plugin::{Location, Position, Range, text};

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
    /// For `Str`, the unescaped string contents; otherwise the source text.
    pub text: String,
    /// Byte offsets of `text` in the source (for `Str`, excludes the quotes).
    pub start: usize,
    pub end: usize,
    /// Byte offsets including the quotes of a string literal.
    pub raw_start: usize,
    pub raw_end: usize,
}

impl Token {
    fn at(&self, src: &str) -> Range {
        Range::new(text::position(src, self.start), text::position(src, self.end))
    }

    fn is(&self, s: &str) -> bool {
        self.kind != TokenKind::Str && self.text == s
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
            let quote = c as char;
            let raw_start = i;
            i += 1;
            let content_start = i;
            let mut unescaped = String::new();
            while i < src.len() {
                let ch = src[i..].chars().next().unwrap();
                if ch == '\\' {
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
                    continue;
                }
                if ch == quote {
                    break;
                }
                unescaped.push(ch);
                i += ch.len_utf8();
            }
            let content_end = i.min(src.len());
            if i < src.len() {
                i += 1;
            }
            out.push(Token {
                kind: TokenKind::Str,
                text: unescaped,
                start: content_start,
                end: content_end,
                raw_start,
                raw_end: i,
            });
            continue;
        }
        // Identifiers
        let ch = src[i..].chars().next().unwrap();
        if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' || (!ch.is_ascii() && ch.is_alphabetic()) {
            let start = i;
            i += ch.len_utf8();
            while i < src.len() {
                let next = src[i..].chars().next().unwrap();
                if next.is_ascii_alphanumeric() || next == '_' || next == '$' || (!next.is_ascii() && next.is_alphanumeric()) {
                    i += next.len_utf8();
                } else {
                    break;
                }
            }
            out.push(Token {
                kind: TokenKind::Ident,
                text: src[start..i].to_owned(),
                start,
                end: i,
                raw_start: start,
                raw_end: i,
            });
            continue;
        }
        let start = i;
        i += ch.len_utf8();
        let kind = if "{}[]()<>.,:;?=+-*/%!&|^~".contains(ch) {
            TokenKind::Punct
        } else {
            TokenKind::Other
        };
        out.push(Token {
            kind,
            text: ch.to_string(),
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
}

/// Index of the closing delimiter matching the opener at `open`, or `None`.
fn matching(tokens: &[Token], open: usize, opener: &str, closer: &str) -> Option<usize> {
    let mut depth = 0usize;
    for j in open..tokens.len() {
        if tokens[j].is(opener) {
            depth += 1;
        } else if tokens[j].is(closer) {
            depth -= 1;
            if depth == 0 {
                return Some(j);
            }
        }
    }
    None
}

/// Splits token range `[start, end)` by top-level commas (bracket depth 0).
fn split_args(tokens: &[Token], start: usize, end: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut item = start;
    for k in start..end {
        let t = &tokens[k].text;
        match t.as_str() {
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

fn parse_imports(tokens: &[Token]) -> Vec<Import> {
    let mut out = Vec::new();
    for i in 0..tokens.len() {
        if !tokens[i].is("import") || (i > 0 && tokens[i - 1].kind == TokenKind::Ident) {
            continue;
        }
        let mut j = i + 1;
        let mut locals = Vec::new();
        let mut path: Option<String> = None;
        while j < tokens.len() && !tokens[j].is(";") {
            if tokens[j].kind == TokenKind::Str {
                path = Some(tokens[j].text.clone());
                break;
            }
            if tokens[j].is("from") {
                j += 1;
                continue;
            }
            if tokens[j].is("*") {
                if j + 2 < tokens.len() && tokens[j + 1].is("as") && tokens[j + 2].kind == TokenKind::Ident {
                    locals.push(tokens[j + 2].text.clone());
                    j += 3;
                    continue;
                }
            } else if tokens[j].is("{") {
                let Some(close) = matching(tokens, j, "{", "}") else { break };
                for (a, b) in split_args(tokens, j + 1, close) {
                    if b - a >= 3 && tokens[a + 1].is("as") {
                        locals.push(tokens[a + 2].text.clone());
                    } else if b - a >= 1 && tokens[a].kind == TokenKind::Ident {
                        locals.push(tokens[a].text.clone());
                    }
                }
                j = close + 1;
                continue;
            } else if tokens[j].kind == TokenKind::Ident && !tokens[j].is("from") {
                locals.push(tokens[j].text.clone());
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
    path: &str,
    origin: &str,
    name: String,
    range: Range,
    value_start: usize,
    value_end: usize,
    decorator_service: bool,
) -> Vec<Member> {
    let value = &tokens[value_start..value_end];
    let has_function = value.iter().any(|t| t.is("function") || t.is("=>"));
    let service_call = (value.len() >= 2
        && matches!(value[0].text.as_str(), "service" | "inject")
        && value[1].is("("))
        || value
            .windows(4)
            .any(|w| w[0].is("inject") && w[1].is("(") && w[2].is("service") && w[3].is("("));

    if service_call || decorator_service {
        let strings: Vec<&str> = value
            .iter()
            .filter(|t| t.kind == TokenKind::Str)
            .map(|t| t.text.as_str())
            .collect();
        let service_name = match strings.as_slice() {
            ["service", other, ..] => (*other).to_owned(),
            [first, ..] => (*first).to_owned(),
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
    if value.len() >= 2 && value[0].is("{") {
        if let Some(close) = matching(tokens, value_start, "{", "}") {
            if close + 1 == value_end {
                let sub_origin = if name == "actions" {
                    format!("{origin}.actions")
                } else {
                    format!("{origin}.{name}")
                };
                nested = parse_members(tokens, src, path, &sub_origin, value_start + 1, close);
                if name == "actions" {
                    for item in &nested {
                        out.push(Member { kind: MemberKind::Action, ..item.clone() });
                    }
                }
            }
        }
    }

    let computed = value.first().is_some_and(|t| t.is("computed"));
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
fn parse_members(tokens: &[Token], src: &str, path: &str, origin: &str, start: usize, end: usize) -> Vec<Member> {
    let mut members = Vec::new();
    for (a, b) in split_args(tokens, start, end) {
        let mut k = a;
        let mut decorator_service = false;
        while k < b && tokens[k].is("@") {
            if k + 1 < b && tokens[k + 1].text.contains("service") {
                decorator_service = true;
            }
            k += 2;
        }
        if k >= b {
            continue;
        }
        let key_token = &tokens[k];
        let (name, range, value_start) = if key_token.kind == TokenKind::Ident || key_token.kind == TokenKind::Str {
            if k + 1 < b && tokens[k + 1].is(":") {
                (key_token.text.clone(), key_token.at(src), k + 2)
            } else if k + 1 < b && tokens[k + 1].is("(") {
                // Shorthand method `foo() { ... }`
                (key_token.text.clone(), key_token.at(src), k + 1)
            } else {
                // Shorthand property `foo,`
                (key_token.text.clone(), key_token.at(src), b)
            }
        } else {
            continue;
        };
        members.extend(object_member(tokens, src, path, origin, name, range, value_start, b, decorator_service));
    }
    members
}

/// Parses class body entries (`@service api;`, `foo = …`, `bar() { … }`).
fn parse_class_members(tokens: &[Token], src: &str, path: &str, origin: &str, start: usize, end: usize) -> Vec<Member> {
    let mut members = Vec::new();
    let mut i = start;
    while i < end {
        let mut decorator_service = false;
        let decorator_start = i;
        while i < end && tokens[i].is("@") {
            if i + 1 < end && tokens[i + 1].text.contains("service") {
                decorator_service = true;
            }
            i += 2;
            while i < end && tokens[i].is("(") {
                if let Some(close) = matching(tokens, i, "(", ")") {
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
        let name = key.text.clone();
        let range = key.at(src);
        i += 1;

        if i < end && tokens[i].is("=") {
            i += 1;
            let value_start = i;
            let mut depth = 0i32;
            while i < end {
                match tokens[i].text.as_str() {
                    "(" | "{" | "[" => depth += 1,
                    ")" | "}" | "]" => depth -= 1,
                    ";" if depth == 0 => break,
                    _ => {}
                }
                i += 1;
            }
            let value_end = i;
            members.extend(object_member(
                tokens, src, path, origin, name, range, value_start, value_end, decorator_service,
            ));
            if i < end && tokens[i].is(";") {
                i += 1;
            }
        } else if i < end && tokens[i].is("(") {
            if let Some(close) = matching(tokens, i, "(", ")") {
                i = close + 1;
                if i < end && tokens[i].is("{") {
                    if let Some(body_close) = matching(tokens, i, "{", "}") {
                        i = body_close + 1;
                    }
                }
            }
            for mut m in object_member(tokens, src, path, origin, name, range, i, i, decorator_service) {
                m.kind = MemberKind::Method;
                members.push(m);
            }
        } else {
            // Field declaration without initializer (`@service api;` or `@service('mail') mailer;`)
            members.extend(object_member(
                tokens, src, path, origin, name, range, decorator_start, entry_start, decorator_service,
            ));
            if i < end && tokens[i].is(";") {
                i += 1;
            }
        }
    }
    members
}

/// Expression chain before `.extend` / `.create`, e.g. `Component` or `Ember.Component`.
fn call_label(tokens: &[Token], dot_index: usize) -> String {
    let mut parts = Vec::new();
    let mut j = dot_index;
    while j >= 2 && tokens[j - 1].is(".") && tokens[j - 2].kind == TokenKind::Ident {
        parts.push(tokens[j - 2].text.clone());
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
    let imports = parse_imports(&tokens);
    let mut bodies = Vec::new();

    for i in 0..tokens.len() {
        let method = tokens[i].text.as_str();
        if !matches!(method, "extend" | "create" | "reopen" | "reopenClass")
            || tokens[i].kind != TokenKind::Ident
            || i + 1 >= tokens.len()
            || !tokens[i + 1].is("(")
        {
            continue;
        }
        let Some(close) = matching(&tokens, i + 1, "(", ")") else { continue };
        let label = if i >= 2 && tokens[i - 1].is(".") {
            call_label(&tokens, i)
        } else {
            method.to_owned()
        };
        let mut mixins = Vec::new();
        let mut members = Vec::new();
        let mut body_span: Option<(usize, usize)> = None;
        for (a, b) in split_args(&tokens, i + 2, close) {
            if tokens[a].is("{") {
                let Some(obj_close) = matching(&tokens, a, "{", "}") else { continue };
                if obj_close + 1 != b {
                    continue;
                }
                body_span = Some((tokens[a].raw_start, tokens[obj_close].raw_end));
                members = parse_members(&tokens, src, path, &format!("{label}.{method}"), a + 1, obj_close);
            } else if b - a == 1 && tokens[a].kind == TokenKind::Ident {
                mixins.push(tokens[a].text.clone());
            } else if tokens[a].kind == TokenKind::Ident
                && tokens[a].text != "function"
                && !tokens[a..b].iter().any(|t| t.is("(") || t.is("{") || t.is("="))
            {
                // `Mixin` / `Another.Mixin` expression argument
                mixins.push(tokens[a].text.clone());
            }
        }
        if let Some((start, end)) = body_span {
            bodies.push(ObjectBody { start, end, members, mixins, decl_name: None });
        }
    }

    // Native classes: `export default class Demo extends Component { ... }`
    for i in 0..tokens.len() {
        if !tokens[i].is("class") {
            continue;
        }
        let mut j = i + 1;
        let class_name = if j < tokens.len() && tokens[j].kind == TokenKind::Ident {
            let name = tokens[j].text.clone();
            j += 1;
            name
        } else {
            "class".to_owned()
        };
        if j < tokens.len() && tokens[j].is("extends") {
            j += 1;
            while j < tokens.len() && tokens[j].kind == TokenKind::Ident {
                j += 1;
                if j + 1 < tokens.len() && tokens[j].is(".") && tokens[j + 1].kind == TokenKind::Ident {
                    j += 2;
                } else {
                    break;
                }
            }
        }
        if j >= tokens.len() || !tokens[j].is("{") {
            continue;
        }
        let Some(close) = matching(&tokens, j, "{", "}") else { continue };
        let label = format!("class {class_name}");
        let members = parse_class_members(&tokens, src, path, &label, j + 1, close);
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
        if !matches!(tokens[i].text.as_str(), "const" | "let" | "var") || i + 2 >= tokens.len() {
            continue;
        }
        if tokens[i + 1].kind != TokenKind::Ident || !tokens[i + 2].is("=") {
            continue;
        }
        let name = tokens[i + 1].text.clone();
        let after_eq = tokens[i + 2].raw_end;
        if let Some(body) = bodies.iter_mut().find(|b| b.decl_name.is_none() && b.start >= after_eq) {
            body.decl_name = Some(name);
        }
    }

    DocumentModel { path: path.to_owned(), text: src.to_owned(), tokens, bodies, imports }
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

    // `this.actions.<name>` (caret anywhere on the expression)
    for name_idx in 4..tokens.len() {
        if tokens[name_idx].kind == TokenKind::Ident
            && tokens[name_idx - 1].is(".")
            && tokens[name_idx - 2].is("actions")
            && tokens[name_idx - 3].is(".")
            && tokens[name_idx - 4].is("this")
            && (name_idx - 4..=name_idx).contains(&ti)
        {
            return Some(ThisRef::new(tokens[name_idx].text.clone(), tokens[name_idx].at(src), ThisRefKind::Send));
        }
    }

    // `this.get('key')`, `this.set('key', …)`, `this.send('action')`
    for method_idx in 4..tokens.len().saturating_sub(2) {
        if tokens[method_idx].kind != TokenKind::Ident
            || !tokens[method_idx - 1].is(".")
            || !tokens[method_idx - 2].is("this")
            || !tokens[method_idx + 1].is("(")
            || tokens[method_idx + 2].kind != TokenKind::Str
        {
            continue;
        }
        let method = tokens[method_idx].text.as_str();
        let kind = if GET_METHODS.contains(&method) {
            ThisRefKind::Get
        } else if SET_METHODS.contains(&method) {
            ThisRefKind::Set
        } else if SEND_METHODS.contains(&method) {
            ThisRefKind::Send
        } else {
            continue;
        };
        let str_idx = method_idx + 2;
        if (method_idx - 2..=str_idx).contains(&ti) {
            return Some(ThisRef::new(tokens[str_idx].text.clone(), tokens[str_idx].at(src), kind));
        }
        // `this.get('api').fetchUser()` — caret on the chained member or after the dot.
        if GET_METHODS.contains(&method)
            && str_idx + 3 < tokens.len()
            && tokens[str_idx + 1].is(")")
            && tokens[str_idx + 2].is(".")
            && tokens[str_idx + 3].kind == TokenKind::Ident
        {
            let dot_idx = str_idx + 2;
            let member_idx = str_idx + 3;
            let base = tokens[str_idx].text.clone();
            if ti == dot_idx && offset >= tokens[dot_idx].raw_start {
                let pos = text::position(src, tokens[dot_idx].raw_end);
                return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member).with_receiver(base));
            }
            if ti == member_idx {
                return Some(
                    ThisRef::new(tokens[member_idx].text.clone(), tokens[member_idx].at(src), ThisRefKind::Member)
                        .with_receiver(base),
                );
            }
        }
    }

    // `get(this, 'key')` / `set(this, 'key', …)` and `get(this, 'api').fetchUser()`
    for fn_idx in 0..tokens.len().saturating_sub(4) {
        if tokens[fn_idx].kind != TokenKind::Ident
            || !matches!(tokens[fn_idx].text.as_str(), "get" | "set")
            || !tokens[fn_idx + 1].is("(")
            || !tokens[fn_idx + 2].is("this")
            || !tokens[fn_idx + 3].is(",")
            || tokens[fn_idx + 4].kind != TokenKind::Str
        {
            continue;
        }
        let str_idx = fn_idx + 4;
        if (fn_idx..=str_idx).contains(&ti) {
            let kind = if tokens[fn_idx].is("get") { ThisRefKind::Get } else { ThisRefKind::Set };
            return Some(ThisRef::new(tokens[str_idx].text.clone(), tokens[str_idx].at(src), kind));
        }
        if tokens[fn_idx].is("get")
            && str_idx + 3 < tokens.len()
            && tokens[str_idx + 1].is(")")
            && tokens[str_idx + 2].is(".")
            && tokens[str_idx + 3].kind == TokenKind::Ident
        {
            let dot_idx = str_idx + 2;
            let member_idx = str_idx + 3;
            let base = tokens[str_idx].text.clone();
            if ti == dot_idx && offset >= tokens[dot_idx].raw_start {
                let pos = text::position(src, tokens[dot_idx].raw_end);
                return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member).with_receiver(base));
            }
            if ti == member_idx {
                return Some(
                    ThisRef::new(tokens[member_idx].text.clone(), tokens[member_idx].at(src), ThisRefKind::Member)
                        .with_receiver(base),
                );
            }
        }
    }

    // `this.<field>.<member>` — caret on the chained member or right after `this.<field>.`
    for field_idx in 2..tokens.len().saturating_sub(2) {
        if tokens[field_idx].kind != TokenKind::Ident
            || !tokens[field_idx - 1].is(".")
            || !tokens[field_idx - 2].is("this")
            || !tokens[field_idx + 1].is(".")
            || tokens[field_idx + 2].kind != TokenKind::Ident
        {
            continue;
        }
        let dot_idx = field_idx + 1;
        let member_idx = field_idx + 2;
        let base = tokens[field_idx].text.clone();
        if ti == dot_idx && offset >= tokens[dot_idx].raw_start {
            let pos = text::position(src, tokens[dot_idx].raw_end);
            return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member).with_receiver(base));
        }
        if ti == member_idx {
            return Some(
                ThisRef::new(tokens[member_idx].text.clone(), tokens[member_idx].at(src), ThisRefKind::Member)
                    .with_receiver(base),
            );
        }
    }

    // `this.<name>` (caret anywhere on the expression, also partial names for completion)
    for name_idx in 2..tokens.len() {
        if tokens[name_idx].kind == TokenKind::Ident
            && tokens[name_idx - 1].is(".")
            && tokens[name_idx - 2].is("this")
            && (name_idx - 2..=name_idx).contains(&ti)
        {
            return Some(ThisRef::new(tokens[name_idx].text.clone(), tokens[name_idx].at(src), ThisRefKind::Member));
        }
    }

    // Completion right after `this.`
    if ti >= 1 && tokens[ti].is(".") && tokens[ti - 1].is("this") && offset >= tokens[ti].raw_start {
        let pos = text::position(src, tokens[ti].raw_end);
        return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member));
    }

    None
}

/// Project files needed for cross-file mixins and service injections.
pub trait ProjectAccess {
    /// Absolute path -> file text, when available.
    fn read_file(&self, path: &str) -> Option<String>;
    /// Absolute path of the service file for `name`, e.g. `app/services/api.js`.
    fn find_service(&self, name: &str) -> Option<String>;
}

#[cfg(test)]
pub struct EmptyProject;

#[cfg(test)]
impl ProjectAccess for EmptyProject {
    fn read_file(&self, _: &str) -> Option<String> {
        None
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

fn collect_members(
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
            let Some(text) = project.read_file(&file) else { continue };
            let other = parse_model(&file, &text);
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
fn load_service_model(path: &str, project: &dyn ProjectAccess, root: &str) -> Option<(String, DocumentModel)> {
    let mut current = path.to_owned();
    let mut visited = HashSet::new();
    for _ in 0..3 {
        if !visited.insert(current.clone()) {
            return None;
        }
        let text = project.read_file(&current)?;
        let model = parse_model(&current, &text);
        if model.bodies.first().is_some() {
            let rel = current.trim_start_matches(root).trim_start_matches('/').to_owned();
            return Some((rel, model));
        }
        let tokens = tokenize(&text);
        let spec = tokens.windows(2).find(|w| {
            w[0].kind != TokenKind::Str && w[0].text == "from" && w[1].kind == TokenKind::Str
        }).map(|w| w[1].text.clone())?;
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
    let members = collect_members(&service, service_body, project, root, &mut HashSet::new(), 0);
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
    let current = collect_members(doc, body, project, root, &mut HashSet::new(), 0);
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
    let members = collect_members(doc, body, project, root, &mut HashSet::new(), 0);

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
            let current = collect_members(doc, body, project, root, &mut HashSet::new(), 0);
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
        _ => collect_members(doc, body, project, root, &mut HashSet::new(), 0),
    };
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out.dedup_by(|a, b| a.name == b.name && a.kind == b.kind);
    out
}

/// Detects `this.foo` / `get this "foo"` inside a Handlebars template.
pub fn template_ref_at(doc: &DocumentModel, at: Position) -> Option<ThisRef> {
    let offset = text::offset(&doc.text, at)?;
    let ti = token_index_at(&doc.tokens, offset)?;
    let tokens = &doc.tokens;
    let src = &doc.text;

    // `{{get this "foo"}}` / `{{get this.api "foo"}}`
    if tokens[ti].kind == TokenKind::Str && ti >= 2 {
        let base = tokens[ti].text.clone();
        if tokens[ti - 1].is("this") {
            return Some(ThisRef::new(base, tokens[ti].at(src), ThisRefKind::Get));
        }
        if ti >= 4
            && tokens[ti - 1].is(".")
            && tokens[ti - 2].kind == TokenKind::Ident
            && tokens[ti - 3].is(".")
            && tokens[ti - 4].is("this")
        {
            return Some(
                ThisRef::new(base, tokens[ti].at(src), ThisRefKind::Get)
                    .with_receiver(tokens[ti - 2].text.clone()),
            );
        }
    }

    // `this.<name>` (also completion right after `this.`)
    for name_idx in 2..tokens.len() {
        if tokens[name_idx].kind == TokenKind::Ident
            && tokens[name_idx - 1].is(".")
            && tokens[name_idx - 2].is("this")
            && (name_idx - 2..=name_idx).contains(&ti)
        {
            return Some(ThisRef::new(tokens[name_idx].text.clone(), tokens[name_idx].at(src), ThisRefKind::Member));
        }
    }
    if ti >= 1 && tokens[ti].is(".") && tokens[ti - 1].is("this") && offset >= tokens[ti].raw_start {
        let pos = text::position(src, tokens[ti].raw_end);
        return Some(ThisRef::new("", Range::new(pos, pos), ThisRefKind::Member));
    }
    None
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
    fn caret_on_injected_field_still_goes_to_service() {
        let doc = parse_model("/app/components/demo.js", CHAIN);
        let at = caret_in(CHAIN, "this.api.fetchUser()", "this.".len() + 1);
        let got = resolve_definition(&doc, at, &ChainProject, "").unwrap();
        assert_eq!(got.location.path, "/app/services/api.js");
    }
}
