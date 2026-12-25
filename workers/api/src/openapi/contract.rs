use std::sync::LazyLock;

use serde_json::{Map, Value};

static COMPONENTS: LazyLock<Value> = LazyLock::new(|| {
    let mut spec = super::document("Example").unwrap();
    let source = spec.clone();
    flatten_all_of(&mut spec, &source);
    close_objects(&mut spec);
    spec
});

pub(super) fn resolve<'a>(spec: &'a Value, schema: &'a Value) -> &'a Value {
    match schema["$ref"].as_str() {
        Some(reference) => resolve(
            spec,
            spec.pointer(reference.strip_prefix('#').unwrap())
                .unwrap_or_else(|| panic!("unresolved {reference}")),
        ),
        None => schema,
    }
}

/// Merges `allOf` object parts so closing each object cannot reject a sibling part's fields.
fn flatten_all_of(node: &mut Value, spec: &Value) {
    match node {
        Value::Object(object) => {
            if let Some(Value::Array(parts)) = object.remove("allOf") {
                let mut properties = Map::new();
                let mut required = Vec::new();
                for part in &parts {
                    let mut part = resolve(spec, part).clone();
                    flatten_all_of(&mut part, spec);
                    assert_eq!(part["type"], "object", "allOf parts must be objects");
                    assert!(part.get("additionalProperties").is_none());
                    properties.extend(part["properties"].as_object().unwrap().clone());
                    required.extend(part["required"].as_array().cloned().unwrap_or_default());
                }
                object.insert("type".into(), "object".into());
                object.insert("properties".into(), properties.into());
                object.insert("required".into(), required.into());
            }
            object
                .values_mut()
                .for_each(|value| flatten_all_of(value, spec));
        }
        Value::Array(items) => items
            .iter_mut()
            .for_each(|value| flatten_all_of(value, spec)),
        _ => {}
    }
}

fn close_objects(node: &mut Value) {
    match node {
        Value::Object(object) => {
            let object_type = match object.get("type") {
                Some(Value::String(kind)) => kind == "object",
                Some(Value::Array(kinds)) => kinds.iter().any(|kind| kind == "object"),
                _ => false,
            };
            if object_type
                && object.get("properties").is_some_and(Value::is_object)
                && !object.contains_key("additionalProperties")
            {
                object.insert("additionalProperties".into(), false.into());
            }
            object.values_mut().for_each(close_objects);
        }
        Value::Array(items) => items.iter_mut().for_each(close_objects),
        _ => {}
    }
}

pub(crate) fn assert_response(method: &str, path: &str, status: u16, body: &Value) {
    let spec = &*COMPONENTS;
    let operation = &spec["paths"][path][method];
    assert!(operation.is_object(), "{method} {path} is not documented");
    let response = resolve(spec, &operation["responses"][status.to_string()]);
    let schema = &response["content"]["application/json"]["schema"];
    assert!(
        schema.is_object(),
        "{method} {path} {status} documents no JSON body"
    );
    let mut root = schema.clone();
    root["$schema"] = "https://json-schema.org/draft/2020-12/schema".into();
    root["components"] = spec["components"].clone();
    let validator = jsonschema::options()
        .should_validate_formats(true)
        .build(&root)
        .unwrap_or_else(|error| panic!("{method} {path} {status} schema: {error}"));
    let errors: Vec<_> = validator
        .iter_errors(body)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect();
    assert!(
        errors.is_empty(),
        "{method} {path} {status} drifted from the spec:\n{}\nbody: {body:#}",
        errors.join("\n")
    );
}

mod job_write_contract {
    use std::collections::{BTreeMap, BTreeSet};

    use serde_json::Value;

    const MAX_DEPTH: usize = 32;
    const CONTRACT_FILE: &str = "workers/api/job-contract.ts";
    const ROUTES: [&str; 2] = ["/v1/jobs", "/v1/jobs/{id}/retry"];
    const STRICT_STATUSES: [u16; 2] = [422, 429];

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum Token {
        Ident(String),
        Str(String),
        Num(String),
        Template,
        Punct(u8),
    }

    struct Lexer<'a> {
        bytes: &'a [u8],
        pos: usize,
    }

    impl<'a> Lexer<'a> {
        fn peek(&self) -> Option<u8> {
            self.bytes.get(self.pos).copied()
        }

        fn peek_at(&self, offset: usize) -> Option<u8> {
            self.bytes.get(self.pos + offset).copied()
        }

        fn skip_trivia(&mut self) -> Result<(), String> {
            loop {
                while self.peek().is_some_and(|b| b.is_ascii_whitespace()) {
                    self.pos += 1;
                }
                if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'/') {
                    self.pos += 2;
                    while let Some(b) = self.peek() {
                        self.pos += 1;
                        if b == b'\n' {
                            break;
                        }
                    }
                    continue;
                }
                if self.peek() == Some(b'/') && self.peek_at(1) == Some(b'*') {
                    self.pos += 2;
                    let mut closed = false;
                    while self.pos + 1 < self.bytes.len() {
                        if self.bytes[self.pos] == b'*' && self.bytes[self.pos + 1] == b'/' {
                            self.pos += 2;
                            closed = true;
                            break;
                        }
                        self.pos += 1;
                    }
                    if !closed {
                        return Err("job-contract.ts has an unterminated block comment".into());
                    }
                    continue;
                }
                return Ok(());
            }
        }

        fn read_hex_scalar(&mut self, hex: &str) -> Result<char, String> {
            let code = u32::from_str_radix(hex, 16)
                .map_err(|_| format!("job-contract.ts has invalid hex escape '{hex}'"))?;
            char::from_u32(code)
                .ok_or_else(|| format!("job-contract.ts has invalid Unicode scalar {code:#x}"))
        }

        fn read_escape(&mut self) -> Result<char, String> {
            let Some(byte) = self.peek() else {
                return Err("job-contract.ts has a trailing backslash escape".into());
            };
            self.pos += 1;
            match byte {
                b'\'' => Ok('\''),
                b'"' => Ok('"'),
                b'`' => Ok('`'),
                b'\\' => Ok('\\'),
                b'n' => Ok('\n'),
                b'r' => Ok('\r'),
                b't' => Ok('\t'),
                b'0' => Ok('\0'),
                b'x' | b'u' if byte == b'x' || self.peek() != Some(b'{') => {
                    let count = if byte == b'x' { 2 } else { 4 };
                    let end = self.pos + count;
                    let slice = self
                        .bytes
                        .get(self.pos..end)
                        .ok_or_else(|| "job-contract.ts has a truncated escape".to_owned())?;
                    let hex = std::str::from_utf8(slice)
                        .map_err(|_| "job-contract.ts has invalid UTF-8 in escape".to_owned())?;
                    self.pos = end;
                    self.read_hex_scalar(hex)
                }
                b'u' => {
                    self.pos += 1;
                    let start = self.pos;
                    while self.peek().is_some_and(|b| b != b'}') {
                        self.pos += 1;
                    }
                    if self.peek() != Some(b'}') {
                        return Err("job-contract.ts has an unterminated \\u{...} escape".into());
                    }
                    let hex = std::str::from_utf8(&self.bytes[start..self.pos])
                        .map_err(|_| "job-contract.ts has invalid UTF-8 in escape".to_owned())?;
                    self.pos += 1;
                    self.read_hex_scalar(hex)
                }
                other => Ok(char::from(other)),
            }
        }

        fn next_char(&mut self) -> Result<char, String> {
            let rest = std::str::from_utf8(&self.bytes[self.pos..])
                .map_err(|_| "job-contract.ts contains invalid UTF-8".to_owned())?;
            let ch = rest
                .chars()
                .next()
                .ok_or_else(|| "job-contract.ts ended unexpectedly".to_owned())?;
            self.pos += ch.len_utf8();
            Ok(ch)
        }

        fn read_string(&mut self, quote: u8) -> Result<String, String> {
            self.pos += 1;
            let mut out = String::new();
            while let Some(byte) = self.peek() {
                if byte == quote {
                    self.pos += 1;
                    return Ok(out);
                }
                if matches!(byte, b'\n' | b'\r') {
                    return Err("job-contract.ts has an unterminated string literal".into());
                }
                if byte == b'\\' {
                    self.pos += 1;
                    out.push(self.read_escape()?);
                } else {
                    out.push(self.next_char()?);
                }
            }
            Err("job-contract.ts has an unterminated string literal".into())
        }

        fn read_template(&mut self) -> Result<Token, String> {
            self.pos += 1;
            let mut static_text = Some(String::new());
            while let Some(byte) = self.peek() {
                if byte == b'`' {
                    self.pos += 1;
                    return Ok(static_text.map_or(Token::Template, Token::Str));
                }
                if byte == b'\\' {
                    self.pos += 1;
                    let ch = self.read_escape()?;
                    if let Some(text) = &mut static_text {
                        text.push(ch);
                    }
                } else if byte == b'$' && self.peek_at(1) == Some(b'{') {
                    self.pos += 2;
                    static_text = None;
                    let mut depth = 1usize;
                    while depth > 0 {
                        self.skip_trivia()?;
                        match self.peek() {
                            Some(b'{') => {
                                self.pos += 1;
                                depth += 1;
                            }
                            Some(b'}') => {
                                self.pos += 1;
                                depth -= 1;
                            }
                            Some(q @ (b'\'' | b'"')) => {
                                self.read_string(q)?;
                            }
                            Some(b'`') => {
                                self.read_template()?;
                            }
                            Some(_) => self.pos += 1,
                            None => {
                                return Err(
                                    "job-contract.ts has an unterminated template interpolation"
                                        .into(),
                                );
                            }
                        }
                    }
                } else {
                    let ch = self.next_char()?;
                    if let Some(text) = &mut static_text {
                        text.push(ch);
                    }
                }
            }
            Err("job-contract.ts has an unterminated template literal".into())
        }

        fn tokenize(mut self) -> Result<Vec<Token>, String> {
            let mut tokens = Vec::new();
            loop {
                self.skip_trivia()?;
                let Some(byte) = self.peek() else {
                    return Ok(tokens);
                };
                match byte {
                    b'{' | b'}' | b'(' | b')' | b'[' | b']' | b'<' | b'>' | b':' | b'?' | b'|'
                    | b'&' | b'=' | b',' | b';' | b'.' => {
                        self.pos += 1;
                        tokens.push(Token::Punct(byte));
                    }
                    b'\'' | b'"' => tokens.push(Token::Str(self.read_string(byte)?)),
                    b'`' => tokens.push(self.read_template()?),
                    b'0'..=b'9' => {
                        let start = self.pos;
                        while self
                            .peek()
                            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'.')
                        {
                            self.pos += 1;
                        }
                        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|_| "job-contract.ts contains invalid UTF-8".to_owned())?;
                        tokens.push(Token::Num(raw.replace('_', "")));
                    }
                    b'a'..=b'z' | b'A'..=b'Z' | b'_' | b'$' => {
                        let start = self.pos;
                        while self
                            .peek()
                            .is_some_and(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'$')
                        {
                            self.pos += 1;
                        }
                        let raw = std::str::from_utf8(&self.bytes[start..self.pos])
                            .map_err(|_| "job-contract.ts contains invalid UTF-8".to_owned())?;
                        tokens.push(Token::Ident(raw.to_owned()));
                    }
                    other => {
                        return Err(format!(
                            "job-contract.ts contains unexpected byte {other:#x} at offset {}",
                            self.pos
                        ));
                    }
                }
            }
        }
    }

    #[derive(Debug, Clone)]
    struct TypeParam {
        name: String,
        default: Option<TypeExpr>,
    }

    #[derive(Debug, Clone)]
    struct Member {
        key: String,
        optional: bool,
        ty: TypeExpr,
    }

    #[derive(Debug, Clone)]
    enum TypeExpr {
        Ref {
            name: String,
            args: Vec<TypeExpr>,
        },
        StrLit(String),
        NumLit(String),
        Template,
        Object(Vec<Member>),
        Union(Vec<TypeExpr>),
        Intersection(Vec<TypeExpr>),
        Array(Box<TypeExpr>),
        Indexed {
            target: Box<TypeExpr>,
            index: Box<TypeExpr>,
        },
        KeyOf(Box<TypeExpr>),
        Tuple(Vec<TypeExpr>),
    }

    #[derive(Debug, Clone)]
    struct TypeAlias {
        exported: bool,
        params: Vec<TypeParam>,
        body: TypeExpr,
    }

    #[derive(Debug, Clone)]
    struct InterfaceDecl {
        exported: bool,
        params: Vec<TypeParam>,
        extends: Vec<TypeExpr>,
        members: Vec<Member>,
    }

    #[derive(Default)]
    struct TypeEnv {
        aliases: BTreeMap<String, TypeAlias>,
        interfaces: BTreeMap<String, InterfaceDecl>,
    }

    struct Parser<'a> {
        tokens: &'a [Token],
        pos: usize,
    }

    impl<'a> Parser<'a> {
        fn peek(&self) -> Option<&'a Token> {
            self.tokens.get(self.pos)
        }

        fn eat_punct(&mut self, byte: u8) -> bool {
            if self.peek() == Some(&Token::Punct(byte)) {
                self.pos += 1;
                true
            } else {
                false
            }
        }

        fn eat_kw(&mut self, kw: &str) -> bool {
            if matches!(self.peek(), Some(Token::Ident(word)) if word == kw) {
                self.pos += 1;
                true
            } else {
                false
            }
        }

        fn expect_punct(&mut self, byte: u8) -> Result<(), String> {
            if self.eat_punct(byte) {
                Ok(())
            } else {
                Err(format!(
                    "job-contract.ts syntax error: expected '{}', found {:?}",
                    char::from(byte),
                    self.peek()
                ))
            }
        }

        fn expect_ident(&mut self) -> Result<String, String> {
            match self.tokens.get(self.pos) {
                Some(Token::Ident(name)) => {
                    self.pos += 1;
                    Ok(name.clone())
                }
                other => Err(format!(
                    "job-contract.ts syntax error: expected identifier, found {other:?}"
                )),
            }
        }

        fn parse_module(mut self) -> Result<TypeEnv, String> {
            let mut env = TypeEnv::default();
            while self.peek().is_some() {
                if self.eat_punct(b';') {
                    continue;
                }
                let exported = self.eat_kw("export");
                let _ = self.eat_kw("declare");
                if self.eat_kw("type") {
                    let name = self.expect_ident()?;
                    let params = self.parse_opt_type_params()?;
                    self.expect_punct(b'=')?;
                    let body = self.parse_type()?;
                    self.eat_punct(b';');
                    if env.aliases.contains_key(&name) || env.interfaces.contains_key(&name) {
                        return Err(format!("job-contract.ts defines duplicate type '{name}'"));
                    }
                    env.aliases.insert(
                        name,
                        TypeAlias {
                            exported,
                            params,
                            body,
                        },
                    );
                } else if self.eat_kw("interface") {
                    let name = self.expect_ident()?;
                    let params = self.parse_opt_type_params()?;
                    let mut extends = Vec::new();
                    if self.eat_kw("extends") {
                        loop {
                            extends.push(self.parse_type()?);
                            if !self.eat_punct(b',') {
                                break;
                            }
                        }
                    }
                    let members = self.parse_members()?;
                    self.eat_punct(b';');
                    if env.aliases.contains_key(&name) {
                        return Err(format!(
                            "job-contract.ts defines '{name}' as both type and interface"
                        ));
                    }
                    if let Some(existing) = env.interfaces.get_mut(&name) {
                        if existing.params.len() != params.len() {
                            return Err(format!(
                                "job-contract.ts merges interface '{name}' with mismatched type parameters"
                            ));
                        }
                        let mut keys: BTreeSet<_> =
                            existing.members.iter().map(|m| m.key.clone()).collect();
                        for member in members {
                            if !keys.insert(member.key.clone()) {
                                return Err(format!(
                                    "job-contract.ts defines duplicate property '{}' on interface '{name}'",
                                    member.key
                                ));
                            }
                            existing.members.push(member);
                        }
                        existing.extends.extend(extends);
                        existing.exported |= exported;
                    } else {
                        env.interfaces.insert(
                            name,
                            InterfaceDecl {
                                exported,
                                params,
                                extends,
                                members,
                            },
                        );
                    }
                } else {
                    return Err(format!(
                        "job-contract.ts has unsupported top-level token {:?}",
                        self.peek()
                    ));
                }
            }
            Ok(env)
        }

        fn parse_opt_type_params(&mut self) -> Result<Vec<TypeParam>, String> {
            if !self.eat_punct(b'<') {
                return Ok(Vec::new());
            }
            let mut params = Vec::new();
            while !self.eat_punct(b'>') {
                let name = self.expect_ident()?;
                if self.eat_kw("extends") {
                    self.parse_type()?;
                }
                let default = if self.eat_punct(b'=') {
                    Some(self.parse_type()?)
                } else {
                    None
                };
                params.push(TypeParam { name, default });
                if !self.eat_punct(b',') {
                    self.expect_punct(b'>')?;
                    break;
                }
            }
            Ok(params)
        }

        fn parse_members(&mut self) -> Result<Vec<Member>, String> {
            self.expect_punct(b'{')?;
            let mut members = Vec::new();
            let mut seen = BTreeSet::new();
            while !self.eat_punct(b'}') {
                if matches!(self.peek(), Some(Token::Ident(w)) if w == "readonly")
                    && !matches!(
                        self.tokens.get(self.pos + 1),
                        Some(Token::Punct(b':' | b'?'))
                    )
                {
                    self.pos += 1;
                }
                let key = match self.tokens.get(self.pos) {
                    Some(Token::Ident(s) | Token::Str(s) | Token::Num(s)) => {
                        self.pos += 1;
                        s.clone()
                    }
                    other => {
                        return Err(format!(
                            "job-contract.ts object member has unsupported key {other:?}"
                        ));
                    }
                };
                if !seen.insert(key.clone()) {
                    return Err(format!(
                        "job-contract.ts defines duplicate property '{key}'"
                    ));
                }
                let optional = self.eat_punct(b'?');
                self.expect_punct(b':')?;
                let ty = self.parse_type()?;
                let _ = self.eat_punct(b';') || self.eat_punct(b',');
                members.push(Member { key, optional, ty });
            }
            Ok(members)
        }

        fn parse_type(&mut self) -> Result<TypeExpr, String> {
            let _ = self.eat_punct(b'|');
            let first = self.parse_intersection()?;
            if !self.eat_punct(b'|') {
                return Ok(first);
            }
            let mut items = vec![first];
            loop {
                items.push(self.parse_intersection()?);
                if !self.eat_punct(b'|') {
                    return Ok(TypeExpr::Union(items));
                }
            }
        }

        fn parse_intersection(&mut self) -> Result<TypeExpr, String> {
            let _ = self.eat_punct(b'&');
            let first = self.parse_prefix()?;
            if !self.eat_punct(b'&') {
                return Ok(first);
            }
            let mut items = vec![first];
            loop {
                items.push(self.parse_prefix()?);
                if !self.eat_punct(b'&') {
                    return Ok(TypeExpr::Intersection(items));
                }
            }
        }

        fn parse_prefix(&mut self) -> Result<TypeExpr, String> {
            if self.eat_kw("readonly") {
                return self.parse_prefix();
            }
            if self.eat_kw("keyof") {
                return Ok(TypeExpr::KeyOf(Box::new(self.parse_prefix()?)));
            }
            let mut ty = self.parse_primary()?;
            while self.eat_punct(b'[') {
                if self.eat_punct(b']') {
                    ty = TypeExpr::Array(Box::new(ty));
                } else {
                    let index = self.parse_type()?;
                    self.expect_punct(b']')?;
                    ty = TypeExpr::Indexed {
                        target: Box::new(ty),
                        index: Box::new(index),
                    };
                }
            }
            Ok(ty)
        }

        fn parse_primary(&mut self) -> Result<TypeExpr, String> {
            match self.peek() {
                Some(Token::Str(s)) => {
                    self.pos += 1;
                    Ok(TypeExpr::StrLit(s.clone()))
                }
                Some(Token::Num(n)) => {
                    self.pos += 1;
                    Ok(TypeExpr::NumLit(n.clone()))
                }
                Some(Token::Template) => {
                    self.pos += 1;
                    Ok(TypeExpr::Template)
                }
                Some(Token::Punct(b'(')) => {
                    self.pos += 1;
                    let inner = self.parse_type()?;
                    self.expect_punct(b')')?;
                    Ok(inner)
                }
                Some(Token::Punct(b'{')) => Ok(TypeExpr::Object(self.parse_members()?)),
                Some(Token::Punct(b'[')) => {
                    self.pos += 1;
                    let mut items = Vec::new();
                    while !self.eat_punct(b']') {
                        items.push(self.parse_type()?);
                        if !self.eat_punct(b',') {
                            self.expect_punct(b']')?;
                            break;
                        }
                    }
                    Ok(TypeExpr::Tuple(items))
                }
                Some(Token::Ident(name)) => {
                    let mut full = name.clone();
                    self.pos += 1;
                    while self.eat_punct(b'.') {
                        full.push('.');
                        full.push_str(&self.expect_ident()?);
                    }
                    let mut args = Vec::new();
                    if self.eat_punct(b'<') {
                        while !self.eat_punct(b'>') {
                            args.push(self.parse_type()?);
                            if !self.eat_punct(b',') {
                                self.expect_punct(b'>')?;
                                break;
                            }
                        }
                    }
                    Ok(TypeExpr::Ref { name: full, args })
                }
                other => Err(format!(
                    "job-contract.ts syntax error: unexpected token {other:?} in type"
                )),
            }
        }
    }

    type Bindings = BTreeMap<String, Thunk>;

    #[derive(Debug, Clone)]
    struct Thunk {
        expr: TypeExpr,
        bindings: Bindings,
    }

    #[derive(Debug, Clone)]
    struct PropThunk {
        optional: bool,
        terms: Vec<Thunk>,
    }

    #[derive(Debug, Clone)]
    enum Resolved {
        Never,
        String,
        Number,
        Boolean,
        Null,
        Undefined,
        Unknown,
        StrLit(String),
        NumLit(String),
        Array(Box<Thunk>),
        Tuple(Vec<Thunk>),
        Object(BTreeMap<String, PropThunk>),
        Union(Vec<Resolved>),
    }

    fn branches(ty: Resolved) -> Vec<Resolved> {
        fn push(ty: Resolved, out: &mut Vec<Resolved>) {
            match ty {
                Resolved::Never => {}
                Resolved::Union(items) => items.into_iter().for_each(|item| push(item, out)),
                other => out.push(other),
            }
        }
        let mut out = Vec::new();
        push(ty, &mut out);
        out
    }

    fn make_union(items: Vec<Resolved>) -> Resolved {
        let mut flat: Vec<Resolved> = items.into_iter().flat_map(branches).collect();
        match flat.len() {
            0 => Resolved::Never,
            1 => flat.pop().unwrap(),
            _ => Resolved::Union(flat),
        }
    }

    fn assignable_atom(sub: &Resolved, sup: &Resolved) -> bool {
        match (sub, sup) {
            (Resolved::Never, _) | (_, Resolved::Unknown) => true,
            (Resolved::StrLit(a), Resolved::StrLit(b)) => a == b,
            (Resolved::StrLit(_) | Resolved::String, Resolved::String) => true,
            (Resolved::NumLit(a), Resolved::NumLit(b)) => a == b,
            (Resolved::NumLit(_) | Resolved::Number, Resolved::Number) => true,
            (Resolved::Boolean, Resolved::Boolean)
            | (Resolved::Null, Resolved::Null)
            | (Resolved::Undefined, Resolved::Undefined) => true,
            _ => false,
        }
    }

    fn intersect(left: Resolved, right: Resolved) -> Resolved {
        match (left, right) {
            (Resolved::Never, _) | (_, Resolved::Never) => Resolved::Never,
            (Resolved::Unknown, other) | (other, Resolved::Unknown) => other,
            (Resolved::Union(items), right) => make_union(
                items
                    .into_iter()
                    .map(|i| intersect(i, right.clone()))
                    .collect(),
            ),
            (left, Resolved::Union(items)) => make_union(
                items
                    .into_iter()
                    .map(|i| intersect(left.clone(), i))
                    .collect(),
            ),
            (Resolved::Object(mut a), Resolved::Object(b)) => {
                for (key, prop) in b {
                    match a.get_mut(&key) {
                        Some(existing) => {
                            existing.optional &= prop.optional;
                            existing.terms.extend(prop.terms);
                        }
                        None => {
                            a.insert(key, prop);
                        }
                    }
                }
                Resolved::Object(a)
            }
            (Resolved::StrLit(a), Resolved::StrLit(b)) if a == b => Resolved::StrLit(a),
            (Resolved::StrLit(a), Resolved::String) | (Resolved::String, Resolved::StrLit(a)) => {
                Resolved::StrLit(a)
            }
            (Resolved::NumLit(a), Resolved::NumLit(b)) if a == b => Resolved::NumLit(a),
            (Resolved::NumLit(a), Resolved::Number) | (Resolved::Number, Resolved::NumLit(a)) => {
                Resolved::NumLit(a)
            }
            (Resolved::String, Resolved::String) => Resolved::String,
            (Resolved::Number, Resolved::Number) => Resolved::Number,
            (Resolved::Boolean, Resolved::Boolean) => Resolved::Boolean,
            (Resolved::Null, Resolved::Null) => Resolved::Null,
            (Resolved::Undefined, Resolved::Undefined) => Resolved::Undefined,
            _ => Resolved::Never,
        }
    }

    fn extract_key_literals(ty: Resolved) -> Result<BTreeSet<String>, String> {
        branches(ty)
            .into_iter()
            .map(|branch| match branch {
                Resolved::StrLit(k) | Resolved::NumLit(k) => Ok(k),
                other => Err(format!(
                    "job-contract.ts expected finite literal keys, found {other:?}"
                )),
            })
            .collect()
    }

    fn bind_params(
        name: &str,
        params: &[TypeParam],
        args: &[TypeExpr],
        caller: &Bindings,
    ) -> Result<Bindings, String> {
        if args.len() > params.len() {
            return Err(format!(
                "job-contract.ts passes {} type arguments to '{name}' (expected at most {})",
                args.len(),
                params.len()
            ));
        }
        let mut bound = Bindings::new();
        for (i, param) in params.iter().enumerate() {
            let thunk = if let Some(arg) = args.get(i) {
                Thunk {
                    expr: arg.clone(),
                    bindings: caller.clone(),
                }
            } else if let Some(default) = &param.default {
                Thunk {
                    expr: default.clone(),
                    bindings: bound.clone(),
                }
            } else {
                return Err(format!(
                    "job-contract.ts omits required type argument '{}' for '{name}'",
                    param.name
                ));
            };
            bound.insert(param.name.clone(), thunk);
        }
        Ok(bound)
    }

    fn eval_prop(prop: &PropThunk, env: &TypeEnv, depth: usize) -> Result<Resolved, String> {
        let mut iter = prop.terms.iter();
        let first = iter
            .next()
            .ok_or_else(|| "job-contract.ts internal error: empty property".to_owned())?;
        let mut acc = eval_expr(&first.expr, env, &first.bindings, depth + 1)?;
        for term in iter {
            acc = intersect(acc, eval_expr(&term.expr, env, &term.bindings, depth + 1)?);
        }
        Ok(acc)
    }

    fn eval_utility(
        name: &str,
        args: &[TypeExpr],
        env: &TypeEnv,
        bindings: &Bindings,
        depth: usize,
    ) -> Result<Option<Resolved>, String> {
        let arity = |wanted: usize| {
            (args.len() == wanted).then_some(()).ok_or_else(|| {
                format!(
                    "job-contract.ts passes {} type arguments to '{name}' (expected {wanted})",
                    args.len()
                )
            })
        };
        match name {
            "Readonly" => {
                arity(1)?;
                Ok(Some(eval_expr(&args[0], env, bindings, depth + 1)?))
            }
            "Partial" | "Required" => {
                arity(1)?;
                let optional = name == "Partial";
                let target = eval_expr(&args[0], env, bindings, depth + 1)?;
                Ok(Some(make_union(
                    branches(target)
                        .into_iter()
                        .map(|branch| match branch {
                            Resolved::Object(mut props) => {
                                props.values_mut().for_each(|p| p.optional = optional);
                                Resolved::Object(props)
                            }
                            other => other,
                        })
                        .collect(),
                )))
            }
            "NonNullable" => {
                arity(1)?;
                let target = eval_expr(&args[0], env, bindings, depth + 1)?;
                Ok(Some(make_union(
                    branches(target)
                        .into_iter()
                        .filter(|b| !matches!(b, Resolved::Null | Resolved::Undefined))
                        .collect(),
                )))
            }
            "Exclude" | "Extract" => {
                arity(2)?;
                let keep_matching = name == "Extract";
                let source = branches(eval_expr(&args[0], env, bindings, depth + 1)?);
                let filter = branches(eval_expr(&args[1], env, bindings, depth + 1)?);
                Ok(Some(make_union(
                    source
                        .into_iter()
                        .filter(|item| {
                            filter.iter().any(|f| assignable_atom(item, f)) == keep_matching
                        })
                        .collect(),
                )))
            }
            "Record" => {
                arity(2)?;
                let keys = extract_key_literals(eval_expr(&args[0], env, bindings, depth + 1)?)?;
                let props = keys
                    .into_iter()
                    .map(|key| {
                        (
                            key,
                            PropThunk {
                                optional: false,
                                terms: vec![Thunk {
                                    expr: args[1].clone(),
                                    bindings: bindings.clone(),
                                }],
                            },
                        )
                    })
                    .collect();
                Ok(Some(Resolved::Object(props)))
            }
            "Pick" | "Omit" => {
                arity(2)?;
                let target = eval_expr(&args[0], env, bindings, depth + 1)?;
                let keys = extract_key_literals(eval_expr(&args[1], env, bindings, depth + 1)?)?;
                let Resolved::Object(mut props) = target else {
                    return Err(format!(
                        "job-contract.ts {name} target is not an object type"
                    ));
                };
                if name == "Pick" {
                    for key in &keys {
                        if !props.contains_key(key) {
                            return Err(format!(
                                "job-contract.ts Pick references missing property '{key}'"
                            ));
                        }
                    }
                    props.retain(|k, _| keys.contains(k));
                } else {
                    props.retain(|k, _| !keys.contains(k));
                }
                Ok(Some(Resolved::Object(props)))
            }
            _ => Ok(None),
        }
    }

    fn members_to_props(members: &[Member], bindings: &Bindings) -> BTreeMap<String, PropThunk> {
        members
            .iter()
            .map(|m| {
                (
                    m.key.clone(),
                    PropThunk {
                        optional: m.optional,
                        terms: vec![Thunk {
                            expr: m.ty.clone(),
                            bindings: bindings.clone(),
                        }],
                    },
                )
            })
            .collect()
    }

    fn eval_indexed(
        target_ty: Resolved,
        index_ty: Resolved,
        env: &TypeEnv,
        depth: usize,
    ) -> Result<Resolved, String> {
        let index_branches = branches(index_ty);
        let mut results = Vec::new();
        for branch in branches(target_ty) {
            match branch {
                Resolved::Object(props) => {
                    for idx in &index_branches {
                        let (Resolved::StrLit(key) | Resolved::NumLit(key)) = idx else {
                            return Err(format!(
                                "job-contract.ts object index must be a literal key, found {idx:?}"
                            ));
                        };
                        let prop = props.get(key).ok_or_else(|| {
                            format!("job-contract.ts indexed property '{key}' does not exist")
                        })?;
                        let value = eval_prop(prop, env, depth + 1)?;
                        results.push(if prop.optional {
                            make_union(vec![value, Resolved::Undefined])
                        } else {
                            value
                        });
                    }
                }
                Resolved::Array(elem) => {
                    for idx in &index_branches {
                        if matches!(idx, Resolved::Number | Resolved::NumLit(_)) {
                            results.push(eval_expr(&elem.expr, env, &elem.bindings, depth + 1)?);
                        } else {
                            return Err(format!(
                                "job-contract.ts array index must be numeric, found {idx:?}"
                            ));
                        }
                    }
                }
                Resolved::Tuple(items) => {
                    for idx in &index_branches {
                        match idx {
                            Resolved::Number => {
                                for item in &items {
                                    results.push(eval_expr(
                                        &item.expr,
                                        env,
                                        &item.bindings,
                                        depth + 1,
                                    )?);
                                }
                            }
                            Resolved::NumLit(raw) => {
                                let pos: usize = raw.parse().map_err(|_| {
                                    format!("job-contract.ts invalid tuple index '{raw}'")
                                })?;
                                let item = items.get(pos).ok_or_else(|| {
                                    format!("job-contract.ts tuple index {pos} out of bounds")
                                })?;
                                results.push(eval_expr(
                                    &item.expr,
                                    env,
                                    &item.bindings,
                                    depth + 1,
                                )?);
                            }
                            other => {
                                return Err(format!(
                                    "job-contract.ts tuple index must be numeric, found {other:?}"
                                ));
                            }
                        }
                    }
                }
                other => {
                    return Err(format!(
                        "job-contract.ts indexes non-indexable type {other:?}"
                    ));
                }
            }
        }
        Ok(make_union(results))
    }

    fn eval_expr(
        expr: &TypeExpr,
        env: &TypeEnv,
        bindings: &Bindings,
        depth: usize,
    ) -> Result<Resolved, String> {
        if depth > MAX_DEPTH {
            return Err("job-contract.ts type evaluation exceeded maximum depth".into());
        }
        match expr {
            TypeExpr::StrLit(s) => Ok(Resolved::StrLit(s.clone())),
            TypeExpr::NumLit(n) => Ok(Resolved::NumLit(n.clone())),
            TypeExpr::Template => Ok(Resolved::String),
            TypeExpr::Array(elem) => Ok(Resolved::Array(Box::new(Thunk {
                expr: (**elem).clone(),
                bindings: bindings.clone(),
            }))),
            TypeExpr::Tuple(items) => Ok(Resolved::Tuple(
                items
                    .iter()
                    .map(|item| Thunk {
                        expr: item.clone(),
                        bindings: bindings.clone(),
                    })
                    .collect(),
            )),
            TypeExpr::Object(members) => Ok(Resolved::Object(members_to_props(members, bindings))),
            TypeExpr::Union(items) => Ok(make_union(
                items
                    .iter()
                    .map(|item| eval_expr(item, env, bindings, depth + 1))
                    .collect::<Result<Vec<_>, _>>()?,
            )),
            TypeExpr::Intersection(items) => {
                let mut iter = items.iter();
                let first = iter
                    .next()
                    .ok_or_else(|| "job-contract.ts empty intersection".to_owned())?;
                let mut acc = eval_expr(first, env, bindings, depth + 1)?;
                for item in iter {
                    acc = intersect(acc, eval_expr(item, env, bindings, depth + 1)?);
                }
                Ok(acc)
            }
            TypeExpr::Indexed { target, index } => {
                let target_ty = eval_expr(target, env, bindings, depth + 1)?;
                let index_ty = eval_expr(index, env, bindings, depth + 1)?;
                eval_indexed(target_ty, index_ty, env, depth)
            }
            TypeExpr::KeyOf(inner) => match eval_expr(inner, env, bindings, depth + 1)? {
                Resolved::Object(props) => Ok(make_union(
                    props.into_keys().map(Resolved::StrLit).collect(),
                )),
                other => Err(format!(
                    "job-contract.ts keyof target must be an object type, found {other:?}"
                )),
            },
            TypeExpr::Ref { name, args } => {
                if let Some(bound) = bindings.get(name) {
                    if !args.is_empty() {
                        return Err(format!(
                            "job-contract.ts applies type arguments to type parameter '{name}'"
                        ));
                    }
                    return eval_expr(&bound.expr, env, &bound.bindings, depth + 1);
                }
                if args.is_empty() {
                    match name.as_str() {
                        "string" => return Ok(Resolved::String),
                        "number" => return Ok(Resolved::Number),
                        "boolean" | "true" | "false" => return Ok(Resolved::Boolean),
                        "null" => return Ok(Resolved::Null),
                        "undefined" | "void" => return Ok(Resolved::Undefined),
                        "never" => return Ok(Resolved::Never),
                        "unknown" | "any" => return Ok(Resolved::Unknown),
                        _ => {}
                    }
                }
                if let Some(resolved) = eval_utility(name, args, env, bindings, depth)? {
                    return Ok(resolved);
                }
                if let Some(alias) = env.aliases.get(name) {
                    let bound = bind_params(name, &alias.params, args, bindings)?;
                    return eval_expr(&alias.body, env, &bound, depth + 1);
                }
                if let Some(iface) = env.interfaces.get(name) {
                    let bound = bind_params(name, &iface.params, args, bindings)?;
                    let mut acc = Resolved::Object(members_to_props(&iface.members, &bound));
                    for base in &iface.extends {
                        acc = intersect(acc, eval_expr(base, env, &bound, depth + 1)?);
                    }
                    return Ok(acc);
                }
                Err(format!("job-contract.ts references unknown type '{name}'"))
            }
        }
    }

    fn require_prop<'a>(
        props: &'a BTreeMap<String, PropThunk>,
        name: &str,
        context: &str,
    ) -> Result<&'a PropThunk, String> {
        let prop = props
            .get(name)
            .ok_or_else(|| format!("{context} is missing '{name}'"))?;
        if prop.optional {
            return Err(format!("{context} '{name}' must not be optional"));
        }
        Ok(prop)
    }

    fn require_object(ty: Resolved, context: &str) -> Result<BTreeMap<String, PropThunk>, String> {
        match ty {
            Resolved::Object(props) => Ok(props),
            other => Err(format!("{context} must be an object type, found {other:?}")),
        }
    }

    struct ExtractedCodes {
        literals: BTreeSet<String>,
        unbounded_string: bool,
    }

    fn extract_error_codes(
        response: Resolved,
        env: &TypeEnv,
        context: &str,
    ) -> Result<ExtractedCodes, String> {
        let response_branches = branches(response);
        if response_branches.is_empty() {
            return Err(format!("{context} resolves to never"));
        }
        let mut literals = BTreeSet::new();
        let mut unbounded_string = false;
        for branch in response_branches {
            let envelope = require_object(branch, &format!("{context} error response branch"))?;
            let error_prop = require_prop(&envelope, "error", context)?;
            let error_branches = branches(eval_prop(error_prop, env, 0)?);
            if error_branches.is_empty() {
                return Err(format!("{context} error resolves to never"));
            }
            for error_branch in error_branches {
                let fields = require_object(error_branch, &format!("{context} error"))?;
                for (field, is_bool) in [
                    ("message", false),
                    ("retryable", true),
                    ("request_id", false),
                ] {
                    let prop = require_prop(&fields, field, &format!("{context} error"))?;
                    let ty = eval_prop(prop, env, 0)?;
                    let ok = if is_bool {
                        matches!(ty, Resolved::Boolean)
                    } else {
                        matches!(ty, Resolved::String)
                    };
                    if !ok {
                        return Err(format!(
                            "{context} error.{field} has unexpected type {ty:?}"
                        ));
                    }
                }
                let code_prop = require_prop(&fields, "code", &format!("{context} error"))?;
                let code_branches = branches(eval_prop(code_prop, env, 0)?);
                if code_branches.is_empty() {
                    return Err(format!("{context} error.code resolves to never"));
                }
                for code_branch in code_branches {
                    match code_branch {
                        Resolved::StrLit(code) => {
                            literals.insert(code);
                        }
                        Resolved::String => unbounded_string = true,
                        other => {
                            return Err(format!(
                                "{context} error.code must be a string or string literal union, found {other:?}"
                            ));
                        }
                    }
                }
            }
        }
        Ok(ExtractedCodes {
            literals,
            unbounded_string,
        })
    }

    pub(super) fn verify_job_write_refusal_codes(
        spec: &Value,
        typescript: &str,
    ) -> Result<(), String> {
        let tokens = Lexer {
            bytes: typescript.as_bytes(),
            pos: 0,
        }
        .tokenize()?;
        let env = Parser {
            tokens: &tokens,
            pos: 0,
        }
        .parse_module()?;

        let exported = env
            .interfaces
            .get("JobWriteOperations")
            .map(|decl| decl.exported)
            .or_else(|| {
                env.aliases
                    .get("JobWriteOperations")
                    .map(|decl| decl.exported)
            })
            .ok_or_else(|| {
                "workers/api/job-contract.ts must define JobWriteOperations".to_owned()
            })?;
        if !exported {
            return Err("workers/api/job-contract.ts must export JobWriteOperations".into());
        }

        let ops = require_object(
            eval_expr(
                &TypeExpr::Ref {
                    name: "JobWriteOperations".into(),
                    args: Vec::new(),
                },
                &env,
                &Bindings::new(),
                0,
            )?,
            "workers/api/job-contract.ts JobWriteOperations",
        )?;
        let error_catalog = spec["x-error-codes"]
            .as_object()
            .ok_or_else(|| "openapi.json is missing x-error-codes".to_owned())?;

        for path in ROUTES {
            let route_ctx = format!("{CONTRACT_FILE} {path}");
            let route_prop =
                require_prop(&ops, path, "workers/api/job-contract.ts JobWriteOperations")?;
            let op = require_object(eval_prop(route_prop, &env, 0)?, &route_ctx)?;

            for key in op.keys() {
                if key.parse::<u16>().is_ok() {
                    return Err(format!(
                        "{route_ctx} places HTTP status '{key}' outside responses"
                    ));
                }
            }

            let method_prop = require_prop(&op, "method", &route_ctx)?;
            match eval_prop(method_prop, &env, 0)? {
                Resolved::StrLit(method) if method == "POST" => {}
                other => {
                    return Err(format!(
                        "{route_ctx} method must be 'POST', found {other:?}"
                    ));
                }
            }

            let responses_prop = require_prop(&op, "responses", &route_ctx)?;
            let raw_responses = require_object(
                eval_prop(responses_prop, &env, 0)?,
                &format!("{route_ctx} responses"),
            )?;
            let spec_responses = spec["paths"][path]["post"]["responses"]
                .as_object()
                .ok_or_else(|| format!("openapi.json is missing POST {path} responses"))?;

            let mut responses = BTreeMap::new();
            for (raw_status, prop) in raw_responses {
                let status = raw_status.parse::<u16>().map_err(|_| {
                    format!("{route_ctx} responses has non-numeric status '{raw_status}'")
                })?;
                if prop.optional {
                    return Err(format!(
                        "{route_ctx} responses[{status}] must not be optional"
                    ));
                }
                if !spec_responses.contains_key(&status.to_string()) {
                    return Err(format!(
                        "{route_ctx} responses lists status {status}, which openapi.json does not document on POST {path}"
                    ));
                }
                if responses.insert(status, prop).is_some() {
                    return Err(format!(
                        "{route_ctx} responses defines duplicate status {status}"
                    ));
                }
            }

            for status in STRICT_STATUSES {
                if !spec_responses.contains_key(&status.to_string()) {
                    continue;
                }
                let published: BTreeSet<String> = error_catalog
                    .iter()
                    .filter(|(_, entry)| {
                        entry["statuses"]
                            .as_array()
                            .is_some_and(|statuses| statuses.contains(&status.into()))
                    })
                    .map(|(code, _)| code.clone())
                    .collect();
                let prop = responses.get(&status).ok_or_else(|| {
                    format!(
                        "{route_ctx} responses is missing status {status}; openapi.json publishes {published:?}"
                    )
                })?;
                let ctx = format!("{route_ctx} {status}");
                let extracted = extract_error_codes(eval_prop(prop, &env, 0)?, &env, &ctx)?;
                if extracted.unbounded_string {
                    return Err(format!(
                        "{ctx} error.code must enumerate exact codes {published:?}, not unbounded string"
                    ));
                }
                if extracted.literals != published {
                    let missing: Vec<_> = published.difference(&extracted.literals).collect();
                    let extra: Vec<_> = extracted.literals.difference(&published).collect();
                    return Err(format!(
                        "{ctx} refusal codes drift from openapi.json x-error-codes: missing={missing:?}, extra={extra:?}"
                    ));
                }
            }

            for (status, prop) in &responses {
                if *status < 400 || STRICT_STATUSES.contains(status) {
                    continue;
                }
                let ctx = format!("{route_ctx} {status}");
                let extracted = extract_error_codes(eval_prop(prop, &env, 0)?, &env, &ctx)?;
                for code in &extracted.literals {
                    let valid = error_catalog
                        .get(code)
                        .and_then(|entry| entry["statuses"].as_array())
                        .is_some_and(|statuses| statuses.contains(&(*status).into()));
                    if !valid {
                        return Err(format!(
                            "{ctx} lists misplaced error code '{code}', which openapi.json does not publish for status {status}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::job_write_contract::verify_job_write_refusal_codes;

    const JOB_CONTRACT_TS: &str = include_str!("../../job-contract.ts");
    const RETRY_429_LINE: &str = "409: JobApiError<'job_not_retryable'>\n      429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>";
    const CREATE_429_LINE: &str = "      429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>";

    fn assert_rejected(spec: &serde_json::Value, mutated: &str, expected: &str) {
        assert_ne!(mutated, JOB_CONTRACT_TS, "mutation produced no change");
        let error = verify_job_write_refusal_codes(spec, mutated)
            .expect_err("structural contract guard accepted defective job-contract.ts");
        assert!(
            error.contains(expected),
            "expected error containing {expected:?}, got: {error}"
        );
    }

    #[test]
    fn job_write_refusal_codes_match_openapi_structurally() {
        let spec = super::super::document("Example").unwrap();
        verify_job_write_refusal_codes(&spec, JOB_CONTRACT_TS)
            .unwrap_or_else(|error| panic!("{error}"));
    }

    #[test]
    fn job_write_contract_catches_missing_and_commented_out_codes() {
        let spec = super::super::document("Example").unwrap();

        for (mutated, expected) in [
            (
                JOB_CONTRACT_TS.replacen("'live_track_only' | ", "", 1),
                "missing=[\"live_track_only\"]",
            ),
            (
                JOB_CONTRACT_TS.replacen("'live_jobs_in_flight_limit' | ", "", 1),
                "/v1/jobs 429",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    RETRY_429_LINE,
                    "409: JobApiError<'job_not_retryable'>\n      429: JobApiError<'jobs_in_flight_limit' | 'rate_limit_exceeded'>",
                    1,
                ),
                "/v1/jobs/{id}/retry 429",
            ),
            (
                JOB_CONTRACT_TS.replacen("'live_track_only' | ", "\n        // 'live_track_only' |\n        ", 1),
                "missing=[\"live_track_only\"]",
            ),
            (
                JOB_CONTRACT_TS.replacen("'live_jobs_in_flight_limit' | ", "/* 'live_jobs_in_flight_limit' | */ ", 1),
                "missing=[\"live_jobs_in_flight_limit\"]",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    RETRY_429_LINE,
                    "409: JobApiError<'job_not_retryable'>\n      429: JobApiError<'jobs_in_flight_limit' |\n        // 'live_jobs_in_flight_limit' |\n        'rate_limit_exceeded'>",
                    1,
                ),
                "/v1/jobs/{id}/retry 429",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    CREATE_429_LINE,
                    &format!("      // {}\n      429: JobApiError<'jobs_in_flight_limit' | 'rate_limit_exceeded'>", CREATE_429_LINE.trim()),
                    1,
                ),
                "missing=[\"live_jobs_in_flight_limit\"]",
            ),
            (
                format!(
                    "/* '/v1/jobs': {{ responses: {{ 422: JobApiError<'live_track_only' | 'track_not_in_album' | 'album_has_no_tracks' | 'album_too_large' | 'playlist_has_no_tracks' | 'playlist_too_large' | 'playlist_track_unavailable' | 'track_unavailable'> 429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'> }} }} */\n{}",
                    JOB_CONTRACT_TS
                        .replacen("'live_track_only' | ", "", 1)
                        .replacen("'live_jobs_in_flight_limit' | ", "", 1)
                ),
                "missing=[\"live_track_only\"]",
            ),
        ] {
            assert_rejected(&spec, &mutated, expected);
        }
    }

    #[test]
    fn job_write_contract_isolates_creation_from_retry_and_other_routes() {
        let spec = super::super::document("Example").unwrap();
        let prefix = JOB_CONTRACT_TS
            .split_once("export interface JobWriteOperations {")
            .unwrap()
            .0;

        assert_rejected(
            &spec,
            &JOB_CONTRACT_TS.replacen(
                &format!("{CREATE_429_LINE}\n    }}\n  }}\n  '/v1/jobs/{{id}}/retry':"),
                "    };\n  };\n  '/v1/jobs/{id}/retry':",
                1,
            ),
            "/v1/jobs responses is missing status 429",
        );

        let retry_bleed = format!(
            "{prefix}export interface JobWriteOperations {{\n\
             \x20 '/v1/jobs': {{ method: 'POST'; body: CreateJobRequest; responses: {{ 202: Job; 400: JobApiError; 422: JobApiError<'live_track_only' | 'track_not_in_album' | 'album_has_no_tracks' | 'album_too_large' | 'playlist_has_no_tracks' | 'playlist_too_large' | 'playlist_track_unavailable' | 'track_unavailable'>; 429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>; }}; }};\n\
             \x20 '/v1/jobs/{{id}}/retry': {{ method: 'POST'; body?: never; responses: {{ 202: Job; 403: JobApiError<'forbidden'>; 404: JobApiError<'not_found'>; 409: JobApiError<'job_not_retryable'>; }}; }};\n\
             \x20 '/v1/other': {{ method: 'POST'; responses: {{ 429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>; }}; }};\n\
             }}\n"
        );
        assert_rejected(
            &spec,
            &retry_bleed,
            "/v1/jobs/{id}/retry responses is missing status 429",
        );

        let decoy = format!(
            "interface Decoy {{ '/v1/jobs': {{ method: 'POST'; responses: {{ 422: JobApiError<'live_track_only' | 'track_not_in_album' | 'album_has_no_tracks' | 'album_too_large' | 'playlist_has_no_tracks' | 'playlist_too_large' | 'playlist_track_unavailable' | 'track_unavailable'>; 429: JobApiError<'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'>; }}; }}; }}\n{}",
            JOB_CONTRACT_TS.replacen("'live_track_only' | ", "", 1)
        );
        assert_rejected(&spec, &decoy, "missing=[\"live_track_only\"]");

        assert_rejected(
            &spec,
            &JOB_CONTRACT_TS.replacen(
                "export interface JobWriteOperations {",
                "interface JobWriteOperations {",
                1,
            ),
            "must export JobWriteOperations",
        );

        assert_rejected(
            &spec,
            &JOB_CONTRACT_TS.replacen(
                &format!("{CREATE_429_LINE}\n    }}\n  }}\n  '/v1/jobs/{{id}}/retry':"),
                &format!(
                    "    }}\n    {}\n  }}\n  '/v1/jobs/{{id}}/retry':",
                    CREATE_429_LINE.trim()
                ),
                1,
            ),
            "outside responses",
        );
    }

    #[test]
    fn job_write_contract_catches_misplaced_refusal_codes() {
        let spec = super::super::document("Example").unwrap();

        for misplaced_retry_422 in [
            "422: JobApiError<'live_track_only'>",
            "422: JobApiError<\"live_track_only\">",
            "422: JobApiError",
            "422: JobSelectionError",
            "422?: JobApiError<'live_track_only'>",
            "'422': JobApiError<'live_track_only'>",
            "422: { error: { code: 'live_track_only'; message: string; retryable: boolean; request_id: string } }",
        ] {
            let mutated = JOB_CONTRACT_TS.replacen(
                "      409: JobApiError<'job_not_retryable'>\n",
                &format!("      409: JobApiError<'job_not_retryable'>\n      {misplaced_retry_422}\n"),
                1,
            );
            assert_rejected(&spec, &mutated, "/v1/jobs/{id}/retry");
        }

        for (mutated, expected) in [
            (
                JOB_CONTRACT_TS.replacen(
                    RETRY_429_LINE,
                    &format!("{RETRY_429_LINE} | JobApiError<'live_track_only'>"),
                    1,
                ),
                "extra=[\"live_track_only\"]",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    "'track_unavailable'>",
                    "'track_unavailable'> | JobApiError<'jobs_in_flight_limit'>",
                    1,
                ),
                "extra=[\"jobs_in_flight_limit\"]",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    "409: JobApiError<'job_not_retryable'>",
                    "409: JobApiError<'job_not_retryable' | 'live_track_only'>",
                    1,
                ),
                "misplaced error code 'live_track_only'",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    "409: JobApiError<'job_not_retryable'>",
                    "409: JobApiError<'job_not_retryable' | 'live_jobs_in_flight_limit'>",
                    1,
                ),
                "misplaced error code 'live_jobs_in_flight_limit'",
            ),
            (
                JOB_CONTRACT_TS.replacen("400: JobApiError", "400: JobApiError<'live_track_only'>", 1),
                "misplaced error code 'live_track_only'",
            ),
            (
                JOB_CONTRACT_TS.replacen(CREATE_429_LINE, "      429: JobApiError", 1),
                "unbounded string",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    CREATE_429_LINE,
                    &CREATE_429_LINE.replacen("429:", "429?:", 1),
                    1,
                ),
                "must not be optional",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    CREATE_429_LINE,
                    &format!("{CREATE_429_LINE} | null"),
                    1,
                ),
                "must be an object type",
            ),
            (
                JOB_CONTRACT_TS
                    .replacen(
                        "export interface JobWriteOperations {",
                        "type All429 = 'jobs_in_flight_limit' | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded'\nexport interface JobWriteOperations {",
                        1,
                    )
                    .replacen(
                        CREATE_429_LINE,
                        "      429: JobApiError<Exclude<All429, 'live_jobs_in_flight_limit'>>",
                        1,
                    ),
                "missing=[\"live_jobs_in_flight_limit\"]",
            ),
            (
                JOB_CONTRACT_TS.replacen(
                    CREATE_429_LINE,
                    &format!("{CREATE_429_LINE}\n      '429': JobApiError<'rate_limit_exceeded'>"),
                    1,
                ),
                "duplicate property '429'",
            ),
            (
                format!("{JOB_CONTRACT_TS}\n/* unterminated"),
                "unterminated block comment",
            ),
        ] {
            assert_rejected(&spec, &mutated, expected);
        }

        let mut spec_with_new_422 = spec.clone();
        spec_with_new_422["x-error-codes"]["future_create_refusal"] = serde_json::json!({
            "statuses": [422],
            "meaning": "Synthetic 422 code.",
            "retryable": false
        });
        let err_422 = verify_job_write_refusal_codes(&spec_with_new_422, JOB_CONTRACT_TS)
            .expect_err("guard must catch a new 422 code in openapi.json");
        assert!(err_422.contains("/v1/jobs 422") && err_422.contains("future_create_refusal"));

        let mut spec_with_new_429 = spec.clone();
        spec_with_new_429["x-error-codes"]["future_rate_limit"] = serde_json::json!({
            "statuses": [429],
            "meaning": "Synthetic 429 code.",
            "retryable": true
        });
        let err_429 = verify_job_write_refusal_codes(&spec_with_new_429, JOB_CONTRACT_TS)
            .expect_err("guard must catch a new 429 code in openapi.json");
        assert!(err_429.contains("429") && err_429.contains("future_rate_limit"));
    }

    #[test]
    fn job_write_contract_accepts_equivalent_typescript_forms() {
        let spec = super::super::document("Example").unwrap();
        let prefix = JOB_CONTRACT_TS
            .split_once("export interface JobWriteOperations {")
            .unwrap()
            .0;

        let refactored = format!(
            "{prefix}\
             type CreateRefusalCodes = [\
               `live_track_only`, \"track_not_in_album\", 'album_has_no_tracks', 'album_too_large',\
               'playlist_has_no_tracks', 'playlist_too_large', 'playlist_track_unavailable', 'track_unavailable'\
             ];\n\
             type RateLimitCode = \"jobs_in_flight_limit\" | 'live_jobs_in_flight_limit' | 'rate_limit_exceeded';\n\
             export type JobWriteOperations = {{\n\
             \x20 \"/v1/jobs/{{id}}/retry\": {{\n\
             \x20   method: \"POST\";\n\
             \x20   body?: never;\n\
             \x20   responses: {{\n\
             \x20     '429': JobWriteOperations['/v1/jobs']['responses'][429];\n\
             \x20     409: JobApiError<'job_not_retryable'>;\n\
             \x20     404: JobApiError<'not_found'>;\n\
             \x20     403: JobApiError<'forbidden'>;\n\
             \x20     202: Job;\n\
             \x20   }};\n\
             \x20 }};\n\
             \x20 \"/v1/jobs\": {{\n\
             \x20   method: 'POST';\n\
             \x20   body: CreateJobRequest;\n\
             \x20   responses: {{\n\
             \x20     202: Job;\n\
             \x20     400: JobApiError;\n\
             \x20     422: Readonly<{{ error: {{ code: CreateRefusalCodes[number]; /* unlike 'jobs_in_flight_limit' */ message: string; retryable: boolean; request_id: string }} }}>;\n\
             \x20     429: JobApiError<'jobs_in_flight_limit'> | JobApiError<Exclude<RateLimitCode, 'jobs_in_flight_limit'>>;\n\
             \x20   }};\n\
             \x20 }};\n\
             }};\n"
        );
        verify_job_write_refusal_codes(&spec, &refactored)
            .unwrap_or_else(|error| panic!("equivalent TypeScript contract rejected: {error}"));
    }
}
