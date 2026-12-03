use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::config::{CustomClientConfig, ServiceConfig};
use crate::laravel::{
    count_newlines, read_ident, read_php_string, skip_php_arguments, skip_php_string, skip_ws,
    strip_php_comments_preserving_lines,
};
use crate::model::HttpMethod;
use crate::request::{Argument, ArgumentType, HttpRequestEvidence, RequestSection};
use crate::url::{
    is_absolute_http_url, matching_http_url, resolve_custom_client_url, resolve_url_with_base,
};

/// URL values and deferred environment lookups keyed by Laravel's dotted config paths.
pub type PhpConfigMap = BTreeMap<String, String>;

/// Workspace inputs for the PHP consumer extractor.
#[derive(Debug, Clone, Copy)]
pub struct PhpExtractContext<'a> {
    pub services: &'a [ServiceConfig],
    pub clients: &'a [CustomClientConfig],
    pub env: &'a BTreeMap<String, String>,
    pub config_values: &'a PhpConfigMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpHttpCall {
    pub service: String,
    pub method: HttpMethod,
    pub normalized_path: String,
    pub line: usize,
    pub snippet: String,
    #[serde(default)]
    pub request: HttpRequestEvidence,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpFieldRead {
    pub service: String,
    pub method: HttpMethod,
    pub normalized_path: String,
    pub field_path: String,
    pub line: usize,
    pub call_line: usize,
    pub snippet: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpUnresolvedCall {
    pub line: usize,
    pub snippet: String,
    pub reason: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PhpFileExtraction {
    pub calls: Vec<PhpHttpCall>,
    pub field_reads: Vec<PhpFieldRead>,
    pub unresolved_calls: Vec<PhpUnresolvedCall>,
    pub incomplete: bool,
}

impl PhpFileExtraction {
    /// Removes original source lines before persisting extracted facts.
    pub fn clear_snippets(&mut self) {
        for call in &mut self.calls {
            call.snippet.clear();
        }
        for read in &mut self.field_reads {
            read.snippet.clear();
        }
        for call in &mut self.unresolved_calls {
            call.snippet.clear();
        }
    }
}

const DYNAMIC_URL: &str = "dynamic URL expression cannot be resolved statically";
const UNMAPPED_ENV: &str = "unmapped environment variable (configure under [env] in laine.toml)";
const UNMAPPED_CONFIG: &str = "unmapped PHP config value (configure under [env] in laine.toml)";
const MISSING_BASE: &str = "relative URL on HTTP client without static base_url";
const MAX_NESTING: usize = 96;

#[derive(Debug)]
struct Token<'a> {
    text: &'a str,
    line: usize,
    inner: Option<Vec<Token<'a>>>,
}

impl<'a> Token<'a> {
    // Return the group contents when the opening delimiter matches.
    fn group(&self, delimiter: &str) -> Option<&[Token<'a>]> {
        (self.text == delimiter)
            .then_some(self.inner.as_deref())
            .flatten()
    }
}

// Mask opaque PHP text before the shared comment stripper scans its contents.
fn clean_source(source: &str) -> String {
    let bytes = source.as_bytes();
    let mut masked = bytes.to_vec();
    let mut i = 0;
    if source.starts_with('\u{feff}') {
        i = '\u{feff}'.len_utf8();
        mask_span(&mut masked[..i]);
    }
    let mut in_php = !source[i..].trim_start().starts_with('<');
    while i < bytes.len() {
        if !in_php {
            let start = i;
            i = bytes[i..]
                .windows(2)
                .position(|part| part == b"<?")
                .map_or(bytes.len(), |offset| i + offset);
            mask_span(&mut masked[start..i]);
            in_php = true;
            continue;
        }
        if bytes[i..].starts_with(b"?>") {
            mask_span(&mut masked[i..i + 2]);
            masked[i] = b';';
            i += 2;
            in_php = false;
            continue;
        }
        if bytes[i..].starts_with(b"<?") {
            let len = if bytes[i..]
                .get(..5)
                .is_some_and(|tag| tag.eq_ignore_ascii_case(b"<?php"))
            {
                5
            } else if bytes.get(i + 2) == Some(&b'=') {
                3
            } else {
                2
            };
            mask_span(&mut masked[i..i + len]);
            i += len;
            continue;
        }
        if bytes[i] == b'"' {
            i = mask_nested_interpolation(bytes, &mut masked, i);
            continue;
        }
        if bytes[i] == b'\'' {
            i = skip_php_string(bytes, i).0;
            continue;
        }
        if bytes[i..].starts_with(b"/*") {
            i = bytes[i + 2..]
                .windows(2)
                .position(|part| part == b"*/")
                .map_or(bytes.len(), |offset| i + 4 + offset);
            continue;
        }
        if bytes[i..].starts_with(b"//") || (bytes[i] == b'#' && bytes.get(i + 1) != Some(&b'[')) {
            let end = bytes[i..]
                .iter()
                .position(|&byte| byte == b'\n')
                .map_or(bytes.len(), |offset| i + offset);
            if let Some(offset) = bytes[i..end].windows(2).position(|part| part == b"?>") {
                let close = i + offset;
                mask_span(&mut masked[i..close]);
                i = close;
            } else {
                i = end;
            }
            continue;
        }
        let opaque_end = if bytes[i..].starts_with(b"<<<") {
            heredoc_end(&source[i + 3..]).map(|end| i + 3 + end)
        } else if bytes[i] == 0x60 {
            Some(skip_php_string(bytes, i).0)
        } else {
            None
        };
        if let Some(end) = opaque_end {
            mask_span(&mut masked[i..end]);
            masked[i] = b'~';
            i = end;
        } else {
            i += 1;
        }
    }
    let masked = String::from_utf8_lossy(&masked);
    let stripped = strip_php_comments_preserving_lines(&masked);
    String::from_utf8_lossy(&stripped).into_owned()
}

// Preserve all original line offsets within masked spans.
fn mask_span(bytes: &mut [u8]) {
    for byte in bytes {
        if *byte != b'\n' {
            *byte = b' ';
        }
    }
}

// Hide expressions inside PHP string interpolation from the shared string scanner.
fn mask_nested_interpolation(bytes: &[u8], masked: &mut [u8], start: usize) -> usize {
    let mut i = start + 1;
    while let Some(&byte) = bytes.get(i) {
        match (byte, bytes.get(i + 1)) {
            (b'\\', Some(_)) => i += 2,
            (b'"', _) => return i + 1,
            (b'{', Some(b'$')) | (b'$', Some(b'{')) => {
                let expression = i + 2;
                let mut end = expression;
                let mut depth = 1;
                while let Some(&token) = bytes.get(end) {
                    match token {
                        b'}' => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        b'{' => depth += 1,
                        b'\'' | b'"' => {
                            end = skip_php_string(bytes, end).0;
                            continue;
                        }
                        _ => {}
                    }
                    end += 1;
                }
                if end == bytes.len() {
                    mask_span(&mut masked[expression..end]);
                    return end;
                }
                if !bytes[expression..end]
                    .iter()
                    .all(|byte| is_name_byte(*byte))
                {
                    mask_span(&mut masked[expression..end]);
                    masked[expression] = b'{';
                }
                i = end + 1;
            }
            _ => i += 1,
        }
    }
    i
}

// Find a heredoc or nowdoc closing label, allowing PHP's flexible indentation.
fn heredoc_end(source: &str) -> Option<usize> {
    let (header, body) = source.split_once('\n')?;
    let mut offset = header.len() + 1;
    let header = header.trim();
    let label = header
        .strip_prefix('\'')
        .and_then(|value| value.strip_suffix('\''))
        .or_else(|| {
            header
                .strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
        })
        .unwrap_or(header);
    if !is_identifier(label) {
        return None;
    }
    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start_matches([' ', '\t']);
        if let Some(tail) = trimmed.strip_prefix(label)
            && !tail
                .as_bytes()
                .first()
                .is_some_and(|byte| is_name_byte(*byte))
        {
            return Some(offset + line.len() - trimmed.len() + label.len());
        }
        offset += line.len();
    }
    Some(source.len())
}

// Identify PHP names, which permit non-ASCII bytes as well as ASCII identifiers.
fn is_identifier(text: &str) -> bool {
    text.as_bytes()
        .first()
        .is_some_and(|byte| byte.is_ascii_alphabetic() || *byte == b'_' || !byte.is_ascii())
        && text.bytes().all(is_name_byte)
}

// Recognize an identifier continuation, including non-ASCII PHP name bytes.
fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || !byte.is_ascii()
}

// Tokenize literal strings and balanced groups without interpreting PHP code.
fn tokenize<'a>(
    source: &'a str,
    offset: &mut usize,
    line: &mut usize,
    closing: Option<u8>,
    depth: usize,
) -> Option<Vec<Token<'a>>> {
    if depth > MAX_NESTING {
        return None;
    }
    let bytes = source.as_bytes();
    let mut tokens = Vec::new();
    loop {
        let (start, newlines) = skip_ws(bytes, *offset);
        *line += newlines;
        *offset = start;
        let Some(&byte) = bytes.get(start) else {
            return closing.is_none().then_some(tokens);
        };
        if closing == Some(byte) {
            *offset += 1;
            return Some(tokens);
        }
        let token_line = *line;
        if bytes[start..].starts_with(b"#[")
            && let Some((end, _)) = skip_php_arguments(bytes, start + 1)
        {
            *offset = end;
            *line += count_newlines(&bytes[start..end]);
            continue;
        }
        let end_group = match byte {
            b'(' => Some(b')'),
            b'[' => Some(b']'),
            b'{' => Some(b'}'),
            _ => None,
        };
        let mut inner = None;
        let end = if let Some(close) = end_group {
            *offset += 1;
            if let Some(group) = tokenize(source, offset, line, Some(close), depth + 1) {
                inner = Some(group);
            } else if closing.is_some() {
                return None;
            } else {
                // Keep complete top-level statements before an incomplete group.
                *offset = start;
                return Some(tokens);
            }
            start + 1
        } else {
            let end = token_end(source, start);
            *line += count_newlines(&bytes[start..end]);
            *offset = end;
            end
        };
        tokens.push(Token {
            text: &source[start..end],
            line: token_line,
            inner,
        });
    }
}

// Find the end of a non-group token, treating compound operators as single tokens.
fn token_end(source: &str, start: usize) -> usize {
    let bytes = source.as_bytes();
    let byte = bytes[start];
    if matches!(byte, b'\'' | b'"') {
        return skip_php_string(bytes, start).0;
    }
    if byte.is_ascii_digit()
        || (byte == b'.' && bytes.get(start + 1).is_some_and(u8::is_ascii_digit))
    {
        let mut end = start + 1;
        let mut dot = byte == b'.';
        while let Some(&next) = bytes.get(end) {
            if next == b'.' && !dot && bytes.get(end + 1).is_some_and(u8::is_ascii_digit) {
                dot = true;
            } else if !(next.is_ascii_alphanumeric()
                || next == b'_'
                || (matches!(next, b'+' | b'-') && matches!(bytes[end - 1], b'e' | b'E')))
            {
                break;
            }
            end += 1;
        }
        return end;
    }
    if is_name_byte(byte) || matches!(byte, b'$' | b'\\') {
        let mut end = start + 1;
        while let Some(&next) = bytes.get(end) {
            if !is_name_byte(next) && (next != b'\\' || byte == b'$') {
                break;
            }
            end += 1;
        }
        return end;
    }
    for operator in [
        "?->", "...", "===", "!==", "??=", "**=", "<<=", ">>=", "->", "::", "=>", "==", "!=", "<=",
        ">=", "+=", "-=", ".=", "*=", "/=", "%=", "&=", "|=", "^=", "??", "++", "--", "&&", "||",
        "**", "<<", ">>",
    ] {
        if source[start..].starts_with(operator) {
            return start + operator.len();
        }
    }
    start + 1
}

// Split a token list on a top-level separator, retaining argument positions.
fn parts<'t, 's>(
    tokens: &'t [Token<'s>],
    separator: &'t str,
) -> impl Iterator<Item = &'t [Token<'s>]> {
    tokens.split(move |token| token.text == separator)
}

// Read a complete, non-interpolated string expression.
fn literal(tokens: &[Token<'_>]) -> Option<String> {
    let [token] = tokens else { return None };
    let (text, end, _) = read_php_string(token.text.as_bytes(), 0)?;
    (end == token.text.len()).then_some(text)
}

// Read array entries in either short or long PHP syntax.
fn array<'t, 's>(tokens: &'t [Token<'s>]) -> Option<&'t [Token<'s>]> {
    match tokens {
        [group] => group.group("["),
        [name, group] if name.text.eq_ignore_ascii_case("array") => group.group("("),
        _ => None,
    }
}

// Separate an array key from its value when an explicit key is present.
fn array_pair<'t, 's>(entry: &'t [Token<'s>]) -> Option<(&'t [Token<'s>], &'t [Token<'s>])> {
    let split = entry.iter().position(|token| token.text == "=>")?;
    Some((&entry[..split], &entry[split + 1..]))
}

// Group a body's top-level statements and their optional brace-delimited bodies.
fn statements<'t, 's>(
    tokens: &'t [Token<'s>],
) -> impl Iterator<Item = (&'t [Token<'s>], Option<&'t [Token<'s>]>)> {
    let mut remaining = tokens;
    std::iter::from_fn(move || {
        if remaining.is_empty() {
            return None;
        }
        let end = remaining
            .iter()
            .position(|token| matches!(token.text, ";" | "{"))
            .unwrap_or(remaining.len());
        let head = &remaining[..end];
        let body = remaining.get(end).and_then(|token| token.group("{"));
        remaining = remaining.get(end + 1..).unwrap_or_default();
        Some((head, body))
    })
}

type UrlValue = Result<String, &'static str>;
type Bindings<'a> = BTreeMap<String, Value<'a>>;

#[derive(Clone)]
enum Value<'a> {
    Unknown,
    Url(UrlValue),
    Client(Box<Client<'a>>),
    Response(ResponseValue),
}

#[derive(Clone)]
enum ClientTarget<'a> {
    Laravel,
    Guzzle,
    Custom(&'a CustomClientConfig),
}

#[derive(Clone)]
struct Client<'a> {
    target: ClientTarget<'a>,
    base: Option<UrlValue>,
    headers: RequestSection,
    query: RequestSection,
    opaque_body: bool,
}

impl<'a> Client<'a> {
    // Start with a client that has no base or request options.
    fn new(target: ClientTarget<'a>) -> Self {
        Self {
            target,
            base: None,
            headers: RequestSection::absent(),
            query: RequestSection::absent(),
            opaque_body: false,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseKind {
    Laravel,
    Guzzle,
    Body,
    Json,
}

#[derive(Clone)]
struct ResponseValue {
    call_id: usize,
    kind: ResponseKind,
    path: String,
    read_line: Option<usize>,
}

// Identify a local variable or the name of a property on the current instance.
fn variable_key(tokens: &[Token<'_>]) -> Option<String> {
    match tokens {
        [token] if token.text.strip_prefix('$').is_some_and(is_identifier) => {
            Some(token.text.to_owned())
        }
        [this, arrow, name]
            if this.text == "$this" && arrow.text == "->" && is_identifier(name.text) =>
        {
            Some(format!("$this->{}", name.text))
        }
        _ => None,
    }
}

// Read the name and arguments from a simple function call.
fn function_call<'t, 's>(tokens: &'t [Token<'s>]) -> Option<(&'s str, &'t [Token<'s>])> {
    let [name, group] = tokens else { return None };
    Some((name.text.trim_start_matches('\\'), group.group("(")?))
}

// Recognize environment lookups and keep the optional literal fallback.
fn env_lookup(tokens: &[Token<'_>]) -> Option<(String, Option<String>)> {
    if let [name, key] = tokens
        && matches!(name.text, "$_ENV" | "$_SERVER")
    {
        return Some((literal(key.group("[")?)?, None));
    }
    let (function, args) = function_call(tokens)?;
    if !function.eq_ignore_ascii_case("env") && !function.eq_ignore_ascii_case("getenv") {
        return None;
    }
    let mut args = parts(args, ",");
    Some((literal(args.next()?)?, args.next().and_then(literal)))
}

// Resolve a stored config value, including a deferred environment lookup.
fn mapped_config(value: &str, env: &BTreeMap<String, String>) -> UrlValue {
    if value.starts_with("env('")
        && let Some((name, end, _)) = read_php_string(value.as_bytes(), 4)
        && &value[end..] == ")"
    {
        return env.get(&name).cloned().ok_or(UNMAPPED_ENV);
    }
    Ok(value.to_owned())
}

// Evaluate the subset of PHP expressions that can supply a static URL or URL template.
fn eval_url(tokens: &[Token<'_>], bindings: &Bindings<'_>, ctx: PhpExtractContext<'_>) -> UrlValue {
    if let Some(value) = literal(tokens) {
        return Ok(value);
    }
    if let Some(key) = variable_key(tokens)
        && let Some(Value::Url(value)) = bindings.get(&key)
    {
        return value.clone();
    }
    if let Some((key, default)) = env_lookup(tokens) {
        return ctx.env.get(&key).cloned().or(default).ok_or(UNMAPPED_ENV);
    }
    if let [token] = tokens {
        if let Some(inner) = token.group("(") {
            return eval_url(inner, bindings, ctx);
        }
        if token.text.starts_with('"') && token.text.contains('$') {
            return interpolate(token.text, bindings);
        }
    }
    if let Some((function, args)) = function_call(tokens) {
        let mut args = parts(args, ",");
        if function.eq_ignore_ascii_case("config") {
            let key = args.next().and_then(literal).ok_or(DYNAMIC_URL)?;
            if let Some(value) = ctx.env.get(&key) {
                return Ok(value.clone());
            }
            let mapped = ctx
                .config_values
                .get(&key)
                .map_or(Err(UNMAPPED_CONFIG), |value| mapped_config(value, ctx.env));
            return mapped.or_else(|reason| args.next().and_then(literal).ok_or(reason));
        }
        if function.eq_ignore_ascii_case("sprintf") {
            let format = args.next().and_then(literal).ok_or(DYNAMIC_URL)?;
            let mut segments = format.split('%');
            let mut url = segments.next().unwrap_or_default().to_owned();
            while let Some(segment) = segments.next() {
                if segment.is_empty() {
                    url.push('%');
                    url.push_str(segments.next().ok_or(DYNAMIC_URL)?);
                } else {
                    let suffix = segment.strip_prefix('s').ok_or(DYNAMIC_URL)?;
                    let arg = args.next().ok_or(DYNAMIC_URL)?;
                    append_url_part(&mut url, eval_url(arg, bindings, ctx), variable_key(arg))?;
                    url.push_str(suffix);
                }
            }
            return Ok(url);
        }
    }
    let mut segments = parts(tokens, ".");
    let first = segments.next().ok_or(DYNAMIC_URL)?;
    if first.len() < tokens.len() {
        let mut url = eval_url(first, bindings, ctx)?;
        for segment in segments {
            append_url_part(
                &mut url,
                eval_url(segment, bindings, ctx),
                variable_key(segment),
            )?;
        }
        return Ok(url);
    }
    Err(DYNAMIC_URL)
}

// Insert placeholders only after the URL's origin or relative path is known.
fn append_url_part(
    url: &mut String,
    value: UrlValue,
    variable: Option<String>,
) -> Result<(), &'static str> {
    match value {
        Ok(value) => url.push_str(&value),
        Err(DYNAMIC_URL) if !url.trim().is_empty() && variable.is_some() => {
            if is_absolute_http_url(url)
                && !url
                    .split_once("://")
                    .is_some_and(|(_, rest)| rest.contains(['/', '?', '#']))
            {
                return Err(DYNAMIC_URL);
            }
            let variable = variable.as_deref().unwrap_or_default();
            url.push(':');
            url.push_str(
                variable
                    .trim_start_matches("$this->")
                    .trim_start_matches('$'),
            );
        }
        Err(reason) => return Err(reason),
    }
    Ok(())
}

// Evaluate simple variables inside a double-quoted PHP URL.
fn interpolate(raw: &str, bindings: &Bindings<'_>) -> UrlValue {
    let text = raw
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .ok_or(DYNAMIC_URL)?;
    let bytes = text.as_bytes();
    let mut literal_start = 0;
    let mut offset = 0;
    let mut url = String::new();
    while offset < bytes.len() {
        if bytes[offset] == b'\\' {
            offset = (offset + 2).min(bytes.len());
            continue;
        }
        let braced = bytes[offset..].starts_with(b"{$");
        let dollar = offset + usize::from(braced);
        if bytes[dollar] != b'$' {
            offset += 1;
            continue;
        }
        let (name, end) = read_ident(bytes, dollar + 1);
        if !is_identifier(&name) {
            if bytes
                .get(dollar + 1)
                .is_some_and(|byte| *byte == b'{' || !byte.is_ascii())
            {
                return Err(DYNAMIC_URL);
            }
            offset = dollar + 1;
            continue;
        }
        if bytes.get(end).is_some_and(|byte| !byte.is_ascii())
            || braced && bytes.get(end) != Some(&b'}')
            || !braced && (bytes[end..].starts_with(b"->") || bytes.get(end) == Some(&b'['))
        {
            return Err(DYNAMIC_URL);
        }
        append_literal(&mut url, &text[literal_start..offset])?;
        let key = ["$", &name].concat();
        let value = match bindings.get(&key) {
            Some(Value::Url(value)) => value.clone(),
            _ => Err(DYNAMIC_URL),
        };
        append_url_part(&mut url, value, Some(key))?;
        offset = end + usize::from(braced);
        literal_start = offset;
    }
    append_literal(&mut url, &text[literal_start..])?;
    Ok(url)
}

// Decode the static fragment with the shared PHP string reader.
fn append_literal(url: &mut String, fragment: &str) -> Result<(), &'static str> {
    let quoted = format!("\"{fragment}\"");
    let (decoded, end, _) = read_php_string(quoted.as_bytes(), 0).ok_or(DYNAMIC_URL)?;
    if end != quoted.len() {
        return Err(DYNAMIC_URL);
    }
    url.push_str(&decoded);
    Ok(())
}

/// Extracts dotted values from the returned array of a Laravel config file.
pub fn extract_php_config_file(
    file_path: &str,
    source: &str,
    env: &BTreeMap<String, String>,
) -> PhpConfigMap {
    let mut path = file_path.rsplit(['/', '\\']);
    let mut result = PhpConfigMap::new();
    let Some(stem) = path.next().and_then(|name| name.strip_suffix(".php")) else {
        return result;
    };
    if path.next() != Some("config") || stem.is_empty() {
        return result;
    }
    let source = clean_source(source);
    let tokens = tokenize(&source, &mut 0, &mut 1, None, 0).unwrap_or_default();
    let ctx = PhpExtractContext {
        services: &[],
        clients: &[],
        env,
        config_values: &PhpConfigMap::new(),
    };
    for (head, body) in statements(&tokens) {
        if body.is_none()
            && let Some((first, value)) = head.split_first()
            && first.text.eq_ignore_ascii_case("return")
        {
            collect_config_values(stem, value, ctx, &mut result);
            break;
        }
    }
    result
}

// Walk static config keys and retain only values that can participate in URL resolution.
fn collect_config_values(
    key: &str,
    value: &[Token<'_>],
    ctx: PhpExtractContext<'_>,
    result: &mut PhpConfigMap,
) {
    if let Some(entries) = array(value) {
        for entry in parts(entries, ",") {
            if let Some((child, value)) = array_pair(entry)
                && let Some(child) = literal(child)
            {
                let path = format!("{key}.{child}");
                result.remove(&path);
                remove_descendants(result, &path);
                collect_config_values(&path, value, ctx, result);
            }
        }
    } else {
        match eval_url(value, &Bindings::new(), ctx) {
            Ok(url) => {
                if let Some(url) =
                    matching_http_url(&url).or_else(|| config_route_prefix(key, &url))
                {
                    result.insert(key.to_owned(), url);
                }
            }
            Err(UNMAPPED_ENV) => {
                if let Some((name, _)) = env_lookup(value) {
                    let name = name.replace('\\', "\\\\").replace('\'', "\\'");
                    result.insert(key.to_owned(), format!("env('{name}')"));
                }
            }
            _ => {}
        }
    }
}

// Keep simple route prefixes while excluding filesystem roots, filenames, and regex syntax.
fn config_route_prefix(key: &str, value: &str) -> Option<String> {
    let name = key.rsplit('.').next()?.to_ascii_lowercase();
    if !matches!(
        name.as_str(),
        "url" | "base_url" | "base_uri" | "prefix" | "path_prefix" | "route_prefix" | "url_prefix"
    ) {
        return None;
    }
    let path = value.split(['?', '#']).next()?.trim();
    let segments = path.strip_prefix('/')?.trim_end_matches('/');
    let root = segments.split('/').next()?;
    if path.contains("//")
        || matches!(
            root,
            "bin"
                | "dev"
                | "etc"
                | "home"
                | "mnt"
                | "opt"
                | "proc"
                | "root"
                | "run"
                | "srv"
                | "sys"
                | "tmp"
                | "usr"
                | "var"
                | "Users"
                | "Volumes"
        )
    {
        return None;
    }
    segments
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'-' | b'_'))
        .then(|| path.to_owned())
}

// Classify a PHP literal, retaining its type without storing the value.
fn argument_type(value: &[Token<'_>]) -> Option<ArgumentType> {
    if let Some(entries) = array(value) {
        let mut kind = Some(ArgumentType::Array);
        for (index, entry) in parts(entries, ",")
            .filter(|entry| !entry.is_empty())
            .enumerate()
        {
            if let Some((key, _)) = array_pair(entry) {
                if let Some(key) = array_index(key) {
                    if kind.is_some() && key != index.to_string() {
                        return Some(ArgumentType::Object);
                    }
                } else if literal(key).is_some() {
                    return Some(ArgumentType::Object);
                } else {
                    kind = None;
                }
            } else if entry[0].text == "..." {
                kind = None;
            }
        }
        return kind;
    }
    let text = match value {
        [token] if token.inner.is_none() => token.text,
        [sign, number] if matches!(sign.text, "-" | "+") => number.text,
        _ => return None,
    };
    if text.starts_with(['\'', '"']) {
        return Some(ArgumentType::String);
    }
    match text.to_ascii_lowercase().as_str() {
        "true" | "false" => Some(ArgumentType::Boolean),
        "null" => Some(ArgumentType::Null),
        text => {
            let number = text.replace('_', "");
            if integer_literal(&number) {
                Some(ArgumentType::Integer)
            } else if number.parse::<f64>().is_ok_and(f64::is_finite) {
                Some(ArgumentType::Number)
            } else {
                None
            }
        }
    }
}

// Recognize decimal and prefixed integer literals.
fn integer_literal(value: &str) -> bool {
    let (digits, radix) = if let Some(digits) = value.strip_prefix("0x") {
        (digits, 16)
    } else if let Some(digits) = value.strip_prefix("0b") {
        (digits, 2)
    } else if let Some(digits) = value.strip_prefix("0o") {
        (digits, 8)
    } else {
        (value, 10)
    };
    !digits.is_empty() && digits.chars().all(|character| character.is_digit(radix))
}

// Decode a static integer array index for shape and field comparisons.
fn array_index(key: &[Token<'_>]) -> Option<String> {
    let value = literal(key).or_else(|| {
        let [token] = key else { return None };
        Some(token.text.to_owned())
    })?;
    let index = value.parse::<i64>().ok()?;
    let text = index.to_string();
    (value == text).then_some(text)
}

// Record JSON shape for bodies and wire value types for query or header members.
fn request_section(value: &[Token<'_>], wire: bool, headers: bool) -> RequestSection {
    let mut section = RequestSection::absent();
    let Some(first) = value.first() else {
        return RequestSection::default();
    };
    let kind = argument_type(value);
    section.root = Some(Argument::new(first.line, kind));
    section.complete = kind.is_some() && (!wire || array(value).is_some());
    if let Some(entries) = array(value)
        && (wire || kind != Some(ArgumentType::Array))
    {
        collect_request_fields(&mut section, entries, "", wire, headers);
    }
    section
}

// Flatten nested object fields and conservatively handle dynamic keys and unpacking.
fn collect_request_fields(
    section: &mut RequestSection,
    entries: &[Token<'_>],
    parent: &str,
    wire: bool,
    headers: bool,
) {
    for (index, entry) in parts(entries, ",")
        .filter(|entry| !entry.is_empty())
        .enumerate()
    {
        let (key, value) = match array_pair(entry) {
            Some((key, value)) => (literal(key).or_else(|| array_index(key)), value),
            None if entry.first().is_some_and(|token| token.text == "...") => (None, entry),
            None => (Some(index.to_string()), entry),
        };
        let (Some(key), Some(first)) = (key, value.first()) else {
            section.complete = false;
            section
                .fields
                .values_mut()
                .for_each(|argument| argument.types.clear());
            continue;
        };
        let key = if headers {
            key.to_ascii_lowercase()
        } else {
            key
        };
        let path = if parent.is_empty() {
            key
        } else {
            format!("{parent}.{key}")
        };
        let kind = argument_type(value);
        remove_descendants(&mut section.fields, &path);
        let argument = if wire {
            wire_argument(value, first.line, kind)
        } else {
            Argument::new(first.line, kind)
        };
        section.fields.insert(path.clone(), argument);
        if !wire
            && kind == Some(ArgumentType::Object)
            && let Some(children) = array(value)
        {
            collect_request_fields(section, children, &path, false, false);
        }
    }
}

// Classify scalar wire values without storing their original text.
fn wire_argument(tokens: &[Token<'_>], line: usize, kind: Option<ArgumentType>) -> Argument {
    match kind {
        Some(ArgumentType::String) => literal(tokens).map_or_else(
            || Argument::new(line, None),
            |value| Argument::wire_text(line, &value),
        ),
        // All integer spellings produce the same set of wire types.
        Some(ArgumentType::Integer) => Argument::wire_text(line, "0"),
        Some(ArgumentType::Number) => {
            let value = tokens
                .iter()
                .map(|token| token.text)
                .collect::<String>()
                .replace('_', "");
            Argument::wire_text(line, &value)
        }
        Some(ArgumentType::Boolean) => Argument::wire_text(line, tokens[0].text),
        _ => Argument::new(line, None),
    }
}

// Merge client options with later values taking precedence for matching keys.
fn merge_section(section: &mut RequestSection, next: RequestSection) {
    if !next.complete {
        section
            .fields
            .values_mut()
            .for_each(|argument| argument.types.clear());
    }
    section.complete &= next.complete;
    if next.root.is_some() {
        section.root = next.root;
    }
    for (key, value) in next.fields {
        remove_descendants(&mut section.fields, &key);
        section.fields.insert(key, value);
    }
}

// Remove stale flattened fields under a member replaced by a later PHP array entry.
fn remove_descendants<V>(fields: &mut BTreeMap<String, V>, path: &str) {
    let prefix = format!("{path}.");
    let children: Vec<_> = fields
        .range(prefix.clone()..)
        .map(|(key, _)| key)
        .take_while(|key| key.starts_with(&prefix))
        .cloned()
        .collect();
    for key in children {
        fields.remove(&key);
    }
}

// Read statically named entries in a client options array.
fn options<'t, 's>(
    entries: &'t [Token<'s>],
) -> impl Iterator<Item = Option<(String, &'t [Token<'s>])>> {
    parts(entries, ",")
        .filter(|entry| !entry.is_empty())
        .map(|entry| {
            let (key, value) = array_pair(entry)?;
            Some((literal(key)?, value))
        })
}

// Interpret Laravel send and Guzzle request options, marking opaque encodings incomplete.
fn apply_options(request: &mut HttpRequestEvidence, tokens: &[Token<'_>]) {
    let Some(entries) = array(tokens) else {
        request.body = RequestSection::default();
        merge_section(&mut request.query, RequestSection::default());
        merge_section(&mut request.headers, RequestSection::default());
        return;
    };
    let mut opaque_body = false;
    for entry in options(entries) {
        let Some((option, value)) = entry else {
            opaque_body = true;
            merge_section(&mut request.query, RequestSection::default());
            merge_section(&mut request.headers, RequestSection::default());
            continue;
        };
        match option.as_str() {
            "json" => request.body = request_section(value, false, false),
            "query" => merge_section(&mut request.query, request_section(value, true, false)),
            "headers" => merge_section(&mut request.headers, request_section(value, true, true)),
            "body" | "form_params" | "multipart" => opaque_body = true,
            _ => {}
        }
    }
    if opaque_body {
        request.body = RequestSection::default();
    }
}

/// Finds HTTP calls and response field reads in a PHP source file without executing it.
pub fn extract_php_file(
    _file_path: &str,
    source: &str,
    ctx: PhpExtractContext<'_>,
) -> PhpFileExtraction {
    let clean = clean_source(source);
    let mut offset = 0;
    let tokens = tokenize(&clean, &mut offset, &mut 1, None, 0).unwrap_or_default();
    let mut extractor = Extractor {
        ctx,
        lines: source.lines().collect(),
        aliases: BTreeMap::new(),
        reads: BTreeSet::new(),
        result: PhpFileExtraction {
            incomplete: offset < clean.len(),
            ..PhpFileExtraction::default()
        },
    };
    extractor.visit_block(&tokens, &mut Bindings::new(), &Bindings::new());
    extractor.result.calls.sort_by_key(|call| call.line);
    extractor.result.field_reads.sort_by_key(|read| read.line);
    extractor
        .result
        .unresolved_calls
        .sort_by_key(|call| call.line);
    extractor.result
}

struct Extractor<'a, 's> {
    ctx: PhpExtractContext<'a>,
    lines: Vec<&'s str>,
    aliases: BTreeMap<String, String>,
    reads: BTreeSet<(usize, String, usize)>,
    result: PhpFileExtraction,
}

impl<'a> Extractor<'a, '_> {
    // Visit a lexical block, giving each function a fresh variable environment.
    fn visit_block(
        &mut self,
        tokens: &[Token<'_>],
        bindings: &mut Bindings<'a>,
        properties: &Bindings<'a>,
    ) {
        for (head, body) in statements(tokens) {
            if let Some(body) = body {
                if is_class_header(head) {
                    self.visit_class(body);
                } else if is_function_header(head) {
                    self.visit_block(body, &mut properties.clone(), properties);
                } else if starts_with(head, "namespace") {
                    let aliases = std::mem::take(&mut self.aliases);
                    self.visit_block(body, &mut Bindings::new(), &Bindings::new());
                    self.aliases = aliases;
                } else {
                    self.visit_statement(head, bindings);
                    self.visit_block(body, &mut bindings.clone(), properties);
                }
            } else if starts_with(head, "use") {
                self.import_names(&head[1..]);
            } else if starts_with(head, "namespace") {
                self.aliases.clear();
            } else {
                self.visit_statement(head, bindings);
            }
        }
    }

    // Seed each method with constructor properties while isolating method-local variables.
    fn visit_class(&mut self, tokens: &[Token<'_>]) {
        let members: Vec<_> = statements(tokens).collect();
        let mut properties = Bindings::new();
        for (head, body) in &members {
            if let Some(body) = body
                && is_constructor(head)
            {
                self.visit_block(body, &mut properties, &Bindings::new());
            }
        }
        properties.retain(|key, _| key.starts_with("$this->"));
        for (head, body) in members {
            if let Some(body) = body
                && !is_constructor(head)
            {
                if is_class_header(head) {
                    self.visit_class(body);
                } else {
                    self.visit_block(body, &mut properties.clone(), &properties);
                }
            }
        }
    }

    // Resolve simple class imports and aliases for facade and constructor recognition.
    fn import_names(&mut self, tokens: &[Token<'_>]) {
        for entry in parts(tokens, ",") {
            let (name, alias) = match entry {
                [name] => (name.text, name.text.rsplit('\\').next().unwrap_or_default()),
                [name, keyword, alias] if keyword.text.eq_ignore_ascii_case("as") => {
                    (name.text, alias.text)
                }
                _ => continue,
            };
            self.aliases.insert(
                alias.to_ascii_lowercase(),
                name.trim_start_matches('\\').to_owned(),
            );
        }
    }

    // Check a PHP class name against explicit imports and the expected qualified name.
    fn names_class(&self, name: &str, short: &str, qualified: &str) -> bool {
        let name = name.trim_start_matches('\\');
        if let Some(imported) = self.aliases.get(&name.to_ascii_lowercase()) {
            imported.eq_ignore_ascii_case(qualified)
        } else {
            name.eq_ignore_ascii_case(short) || name.eq_ignore_ascii_case(qualified)
        }
    }

    // Track simple assignments and scan other expressions for their evidence.
    fn visit_statement(&mut self, tokens: &[Token<'_>], bindings: &mut Bindings<'a>) {
        if let Some(index) = tokens.iter().position(|token| {
            matches!(
                token.text,
                "=" | ".="
                    | "+="
                    | "-="
                    | "*="
                    | "/="
                    | "%="
                    | "&="
                    | "|="
                    | "^="
                    | "??="
                    | "**="
                    | "<<="
                    | ">>="
            )
        }) && let Some(name) = variable_key(&tokens[..index])
        {
            let rhs = &tokens[index + 1..];
            let evaluated = self.scan_expr(rhs, bindings);
            let value = if tokens[index].text != "=" {
                Value::Unknown
            } else if matches!(evaluated, Value::Unknown) {
                Value::Url(eval_url(rhs, bindings, self.ctx))
            } else {
                evaluated
            };
            bindings.insert(name, value);
        } else {
            self.scan_expr(tokens, bindings);
        }
    }

    // Scan expression chains and return a binding only for an entire recognized expression.
    fn scan_expr(&mut self, tokens: &[Token<'_>], bindings: &Bindings<'a>) -> Value<'a> {
        let mut tokens = tokens;
        while let [cast, tail @ ..] = tokens
            && let Some([name]) = cast.group("(")
            && name.text.eq_ignore_ascii_case("string")
            && !tail.is_empty()
        {
            tokens = tail;
        }
        let mut offset = 0;
        while offset < tokens.len() {
            if let Some(body) = tokens[offset].group("{") {
                let head = &tokens[..offset];
                let mut locals = expression_block_bindings(head, bindings);
                self.visit_block(body, &mut locals, &Bindings::new());
                offset += 1;
                continue;
            }
            let (count, mut value) = self.scan_chain(&tokens[offset..], bindings);
            if let Value::Response(response) = &mut value
                && let Some(line) = response.read_line.take()
            {
                self.record_read(response, line);
            }
            if offset == 0 && count == tokens.len() {
                return value;
            }
            offset += count;
        }
        Value::Unknown
    }

    // Walk calls, member accesses, and subscripts from a single receiver.
    fn scan_chain(&mut self, tokens: &[Token<'_>], bindings: &Bindings<'a>) -> (usize, Value<'a>) {
        let first = &tokens[0];
        let mut offset = 1;
        let mut value = Value::Unknown;

        if is_new_client(tokens) {
            offset = 2;
            let name = tokens[1].text;
            let args = tokens.get(2).and_then(|token| token.group("("));
            if let Some(args) = args {
                self.scan_args(args, bindings);
                offset += 1;
            }
            if self.names_class(name, "Client", "GuzzleHttp\\Client") {
                let mut client = Client::new(ClientTarget::Guzzle);
                if let Some(config) = args.and_then(|args| parts(args, ",").next())
                    && !config.is_empty()
                {
                    self.configure_guzzle(&mut client, config, bindings);
                }
                value = Value::Client(Box::new(client));
            }
        } else if first.text == "$this"
            && let Some(member) = tokens.get(..3)
            && let Some(key) = variable_key(member)
            && tokens.get(3).is_none_or(|token| token.text != "(")
        {
            offset = 3;
            value = bindings.get(&key).cloned().unwrap_or(Value::Unknown);
        } else if let Some(args) = tokens.get(1).and_then(|token| token.group("("))
            && is_callable_name(first.text)
        {
            offset = 2;
            let values = self.scan_args(args, bindings);
            value = self.eval_function(first, args, &values, bindings);
        } else if let Some(inner) = &first.inner {
            value = self.scan_expr(inner, bindings);
            if first.text != "(" {
                value = Value::Unknown;
            }
        } else if let Some(binding) = bindings.get(first.text) {
            value = binding.clone();
        } else if tokens.get(1).is_some_and(|token| token.text == "::")
            && self.names_class(first.text, "Http", "Illuminate\\Support\\Facades\\Http")
        {
            value = Value::Client(Box::new(Client::new(ClientTarget::Laravel)));
        }

        while let Some(token) = tokens.get(offset) {
            if let Some(index) = token.group("[") {
                self.scan_expr(index, bindings);
                value = match value {
                    Value::Response(mut response)
                        if matches!(response.kind, ResponseKind::Laravel | ResponseKind::Json) =>
                    {
                        let key = array_index(index)
                            .map(|_| "[]".to_owned())
                            .or_else(|| literal(index));
                        attach_field(&mut response, key, token.line)
                    }
                    _ => Value::Unknown,
                };
                offset += 1;
                continue;
            }
            if !matches!(token.text, "->" | "?->" | "::") {
                break;
            }
            let Some(member) = tokens.get(offset + 1) else {
                break;
            };
            if let Some(args) = tokens.get(offset + 2).and_then(|token| token.group("(")) {
                let values = self.scan_args(args, bindings);
                if offset == 1 && matches!(value, Value::Unknown | Value::Url(_)) {
                    if token.text == "::"
                        && self.names_class(first.text, "Arr", "Illuminate\\Support\\Arr")
                        && member.text.eq_ignore_ascii_case("get")
                    {
                        value = accessor(args, &values, member.line);
                    } else if let Some(client) = self.custom_client(first.text, Some(member.text)) {
                        value = self.invoke_client(
                            Client::new(ClientTarget::Custom(client)),
                            member,
                            args,
                            bindings,
                        );
                    }
                } else {
                    value = match value {
                        Value::Client(client) => {
                            self.invoke_client(*client, member, args, bindings)
                        }
                        Value::Response(response) => response_method(response, member, args),
                        _ => Value::Unknown,
                    };
                }
                offset += 3;
            } else {
                value = match value {
                    Value::Response(mut response)
                        if response.kind == ResponseKind::Json && is_identifier(member.text) =>
                    {
                        attach_field(&mut response, Some(member.text.to_owned()), member.line)
                    }
                    _ => Value::Unknown,
                };
                offset += 2;
            }
        }
        (offset, value)
    }

    // Scan each argument, preserving the value of wrappers' positional operands.
    fn scan_args(&mut self, args: &[Token<'_>], bindings: &Bindings<'a>) -> Vec<Value<'a>> {
        parts(args, ",")
            .map(|arg| self.scan_expr(arg, bindings))
            .collect()
    }

    // Recognize JSON helpers and configured function-style clients.
    fn eval_function(
        &mut self,
        name: &Token<'_>,
        args: &[Token<'_>],
        values: &[Value<'a>],
        bindings: &Bindings<'a>,
    ) -> Value<'a> {
        match name
            .text
            .trim_start_matches('\\')
            .to_ascii_lowercase()
            .as_str()
        {
            "data_get" => accessor(args, values, name.line),
            "json_decode" => match values.first() {
                Some(Value::Response(response)) if response.kind == ResponseKind::Body => {
                    let mut response = response.clone();
                    response.kind = ResponseKind::Json;
                    Value::Response(response)
                }
                _ => Value::Unknown,
            },
            _ => self
                .custom_client(name.text, None)
                .map_or(Value::Unknown, |custom| {
                    self.emit_call(
                        Client::new(ClientTarget::Custom(custom)),
                        Some(HttpMethod::Get),
                        name.line,
                        &parts(args, ",").collect::<Vec<_>>(),
                        bindings,
                        false,
                    )
                }),
        }
    }

    // Find a configured PHP client by receiver and optional exact method.
    fn custom_client(
        &self,
        receiver: &str,
        member: Option<&str>,
    ) -> Option<&'a CustomClientConfig> {
        self.ctx.clients.iter().find(|client| {
            let (root, method) = client
                .callee
                .split_once("->")
                .or_else(|| client.callee.split_once("::"))
                .or_else(|| client.callee.split_once('.'))
                .map_or((client.callee.as_str(), None), |(root, method)| {
                    (root, Some(method))
                });
            root.trim_start_matches(['$', '\\'])
                .eq_ignore_ascii_case(receiver.trim_start_matches(['$', '\\']))
                && member.map_or(method.is_none(), |member| {
                    method.map_or_else(
                        || {
                            HttpMethod::parse(member).is_some()
                                || ["request", "send", "fetch"]
                                    .iter()
                                    .any(|name| member.eq_ignore_ascii_case(name))
                        },
                        |method| member.eq_ignore_ascii_case(method),
                    )
                })
        })
    }

    // Read the Guzzle base and default headers and query values.
    fn configure_guzzle(
        &self,
        client: &mut Client<'_>,
        config: &[Token<'_>],
        bindings: &Bindings<'_>,
    ) {
        let Some(entries) = array(config) else {
            client.base = Some(Err(DYNAMIC_URL));
            client.headers.complete = false;
            client.query.complete = false;
            return;
        };
        for entry in options(entries) {
            let Some((name, value)) = entry else {
                client.base = Some(Err(DYNAMIC_URL));
                client.headers = RequestSection::default();
                client.query = RequestSection::default();
                continue;
            };
            match name.as_str() {
                "base_uri" => client.base = Some(eval_url(value, bindings, self.ctx)),
                "headers" => client.headers = request_section(value, true, true),
                "query" => client.query = request_section(value, true, false),
                _ => {}
            }
        }
    }

    // Apply a fluent Laravel modifier or dispatch a Laravel, Guzzle, or custom request.
    fn invoke_client(
        &mut self,
        mut client: Client<'a>,
        name: &Token<'_>,
        args: &[Token<'_>],
        bindings: &Bindings<'a>,
    ) -> Value<'a> {
        let args: Vec<_> = parts(args, ",").collect();
        let first = args.first().copied().unwrap_or_default();
        let name_lower = name.text.to_ascii_lowercase();
        if matches!(client.target, ClientTarget::Laravel) {
            match name_lower.as_str() {
                "baseurl" | "withbaseurl" => {
                    client.base = Some(eval_url(first, bindings, self.ctx))
                }
                "withheaders" => {
                    merge_section(&mut client.headers, request_section(first, true, true))
                }
                "withqueryparameters" => {
                    merge_section(&mut client.query, request_section(first, true, false))
                }
                "withtoken" => {
                    client.headers.fields.insert(
                        "authorization".to_owned(),
                        Argument::new(name.line, Some(ArgumentType::String)),
                    );
                }
                "asform" | "asmultipart" => client.opaque_body = true,
                "asjson" => client.opaque_body = false,
                "acceptjson" => {
                    client.headers.fields.insert(
                        "accept".to_owned(),
                        Argument::new(name.line, Some(ArgumentType::String)),
                    );
                }
                "timeout" | "retry" | "creatependingrequest" => {}
                _ => return self.invoke_http(client, &name_lower, name.line, &args, bindings),
            }
            Value::Client(Box::new(client))
        } else {
            self.invoke_http(client, &name_lower, name.line, &args, bindings)
        }
    }

    // Identify the HTTP method and argument convention for a request.
    fn invoke_http(
        &mut self,
        client: Client<'a>,
        method_name: &str,
        line: usize,
        args: &[&[Token<'_>]],
        bindings: &Bindings<'a>,
    ) -> Value<'a> {
        let explicit = match client.target {
            ClientTarget::Laravel => method_name == "send",
            ClientTarget::Guzzle => matches!(method_name, "request" | "requestasync"),
            ClientTarget::Custom(_) => matches!(method_name, "request" | "send"),
        };
        if explicit {
            let method = args
                .first()
                .and_then(|arg| literal(arg))
                .and_then(|verb| HttpMethod::parse(&verb));
            return self.emit_call(
                client,
                method,
                line,
                args.get(1..).unwrap_or_default(),
                bindings,
                true,
            );
        }
        let name = if matches!(client.target, ClientTarget::Guzzle) {
            method_name.strip_suffix("async").unwrap_or(method_name)
        } else {
            method_name
        };
        if let Some(method) = HttpMethod::parse(name) {
            return self.emit_call(client, Some(method), line, args, bindings, false);
        }
        if matches!(client.target, ClientTarget::Custom(_)) {
            return self.emit_call(client, custom_http_method(args), line, args, bindings, true);
        }
        Value::Unknown
    }

    // Resolve the target through the shared URL resolvers and store sanitized call evidence.
    fn emit_call(
        &mut self,
        client: Client<'a>,
        method: Option<HttpMethod>,
        line: usize,
        args: &[&[Token<'_>]],
        bindings: &Bindings<'a>,
        uses_options: bool,
    ) -> Value<'a> {
        let Some(method) = method else {
            return self.unresolved(line, "dynamic or unsupported HTTP method");
        };
        let url_tokens = args.first().copied().unwrap_or_default();
        let raw_url = match eval_url(url_tokens, bindings, self.ctx) {
            Ok(url) => url,
            Err(reason) => return self.unresolved(line, reason),
        };
        let endpoint = match client.target {
            ClientTarget::Custom(custom) => resolve_custom_client_url(
                &raw_url,
                &custom.target_service,
                custom.path_prefix.as_deref(),
                self.ctx.services,
            ),
            _ => {
                let base = client.base.as_ref().map_or(Err(MISSING_BASE), |base| {
                    let base = base.as_deref().map_err(|error| *error)?;
                    matching_http_url(base)
                        .is_some()
                        .then_some(base)
                        .ok_or(MISSING_BASE)
                });
                resolve_url_with_base(&raw_url, base, self.ctx.services)
            }
        };
        let endpoint = match endpoint {
            Ok(Some(endpoint)) => endpoint,
            Ok(None) => return Value::Unknown,
            Err(reason) => return self.unresolved(line, reason),
        };
        let guzzle = matches!(client.target, ClientTarget::Guzzle);
        let mut request = HttpRequestEvidence {
            body: RequestSection::absent(),
            query: client.query,
            headers: client.headers,
        };
        if let Some(data) = args.get(1).filter(|arg| !arg.is_empty()) {
            if guzzle || uses_options {
                apply_options(&mut request, data);
            } else if matches!(method, HttpMethod::Get | HttpMethod::Head) {
                merge_section(&mut request.query, request_section(data, true, false));
            } else if matches!(
                method,
                HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch | HttpMethod::Delete
            ) {
                request.body = request_section(data, false, false);
            }
        }
        if client.opaque_body
            && (uses_options
                || matches!(
                    method,
                    HttpMethod::Post | HttpMethod::Put | HttpMethod::Patch | HttpMethod::Delete
                ))
        {
            request.body = RequestSection::default();
        }
        request.query.add_url_query(
            &raw_url,
            url_tokens.first().map_or(line, |token| token.line),
        );
        let call_id = self.result.calls.len();
        self.result.calls.push(PhpHttpCall {
            service: endpoint.service,
            method,
            normalized_path: endpoint.normalized_path,
            line,
            snippet: self.snippet(line),
            request,
        });
        Value::Response(ResponseValue {
            call_id,
            kind: if guzzle {
                ResponseKind::Guzzle
            } else {
                ResponseKind::Laravel
            },
            path: String::new(),
            read_line: None,
        })
    }

    // Record an unresolved request without retaining its raw URL or arguments in the reason.
    fn unresolved(&mut self, line: usize, reason: impl Into<String>) -> Value<'a> {
        self.result.unresolved_calls.push(PhpUnresolvedCall {
            line,
            snippet: self.snippet(line),
            reason: reason.into(),
        });
        Value::Unknown
    }

    // Attach a terminal field read to the endpoint that produced the response.
    fn record_read(&mut self, response: &ResponseValue, line: usize) {
        if !self
            .reads
            .insert((response.call_id, response.path.clone(), line))
        {
            return;
        }
        let call = &self.result.calls[response.call_id];
        self.result.field_reads.push(PhpFieldRead {
            service: call.service.clone(),
            method: call.method,
            normalized_path: call.normalized_path.clone(),
            field_path: response.path.clone(),
            line,
            call_line: call.line,
            snippet: self.snippet(line),
        });
    }

    // Retrieve the original source line for display evidence.
    fn snippet(&self, line: usize) -> String {
        self.lines
            .get(line.saturating_sub(1))
            .copied()
            .unwrap_or_default()
            .trim()
            .to_owned()
    }
}

// Give closures their own locals and copy only captured variables and instance properties.
fn expression_block_bindings<'a>(head: &[Token<'_>], bindings: &Bindings<'a>) -> Bindings<'a> {
    if !is_function_header(head) {
        return bindings.clone();
    }
    let captures = head.windows(2).find_map(|pair| {
        pair[0]
            .text
            .eq_ignore_ascii_case("use")
            .then(|| pair[1].group("("))
            .flatten()
    });
    bindings
        .iter()
        .filter(|(key, _)| {
            key.starts_with("$this->")
                || captures.is_some_and(|tokens| tokens.iter().any(|token| token.text == *key))
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

// Read the last explicit method option or use GET for URL-first custom wrappers.
fn custom_http_method(args: &[&[Token<'_>]]) -> Option<HttpMethod> {
    let Some(entries) = args.get(1).and_then(|arg| array(arg)) else {
        return Some(HttpMethod::Get);
    };
    let mut method = Some(HttpMethod::Get);
    for entry in options(entries) {
        match entry {
            Some((key, value)) if key == "method" => {
                method = literal(value).and_then(|verb| HttpMethod::parse(&verb));
            }
            None => method = None,
            _ => {}
        }
    }
    method
}

// Compare the first token to a case-insensitive PHP keyword.
fn starts_with(tokens: &[Token<'_>], keyword: &str) -> bool {
    tokens
        .first()
        .is_some_and(|token| token.text.eq_ignore_ascii_case(keyword))
}

// Identify named class-like scopes without confusing class constants for declarations.
fn is_class_header(tokens: &[Token<'_>]) -> bool {
    tokens.windows(2).any(|pair| {
        matches!(
            pair[0].text.to_ascii_lowercase().as_str(),
            "class" | "trait" | "enum" | "interface"
        ) && is_identifier(pair[1].text)
    })
}

// Recognize function headers, including closures.
fn is_function_header(tokens: &[Token<'_>]) -> bool {
    tokens
        .iter()
        .any(|token| token.text.eq_ignore_ascii_case("function"))
}

// Find a class constructor before scanning methods that use its properties.
fn is_constructor(tokens: &[Token<'_>]) -> bool {
    let mut tokens = tokens
        .iter()
        .skip_while(|token| !token.text.eq_ignore_ascii_case("function"));
    tokens.next().is_some()
        && tokens
            .next()
            .is_some_and(|token| token.text.eq_ignore_ascii_case("__construct"))
}

// Recognize a named constructor expression.
fn is_new_client(tokens: &[Token<'_>]) -> bool {
    starts_with(tokens, "new")
        && tokens
            .get(1)
            .is_some_and(|name| is_callable_name(name.text))
}

// Recognize qualified PHP names and variables that can begin a call.
fn is_callable_name(name: &str) -> bool {
    name.trim_start_matches(['$', '\\'])
        .split('\\')
        .all(is_identifier)
}

// Update a response with a single property, dotted key, or list index.
fn attach_field(response: &mut ResponseValue, key: Option<String>, line: usize) -> Value<'static> {
    let Some(key) = key.filter(|key| !key.is_empty()) else {
        return Value::Unknown;
    };
    if !response.path.is_empty() && key != "[]" {
        response.path.push('.');
    }
    response.path.push_str(&key);
    response.kind = ResponseKind::Json;
    response.read_line = Some(line);
    Value::Response(response.clone())
}

// Recognize JSON response transformations on the corresponding client response.
fn response_method(
    mut response: ResponseValue,
    member: &Token<'_>,
    args: &[Token<'_>],
) -> Value<'static> {
    match (response.kind, member.text.to_ascii_lowercase().as_str()) {
        (ResponseKind::Laravel, "json" | "object") => {
            response.kind = ResponseKind::Json;
            if let Some(key) = parts(args, ",").next().filter(|key| !key.is_empty()) {
                return attach_field(&mut response, literal(key), member.line);
            }
        }
        (ResponseKind::Guzzle, "getbody") => response.kind = ResponseKind::Body,
        (ResponseKind::Guzzle, "wait") | (ResponseKind::Body, "getcontents") => {}
        _ => return Value::Unknown,
    }
    Value::Response(response)
}

// Evaluate a dotted key lookup on a response or an extracted JSON payload.
fn accessor(args: &[Token<'_>], values: &[Value<'_>], line: usize) -> Value<'static> {
    let Some(Value::Response(response)) = values.first() else {
        return Value::Unknown;
    };
    if !matches!(response.kind, ResponseKind::Laravel | ResponseKind::Json) {
        return Value::Unknown;
    }
    let key = parts(args, ",").nth(1).and_then(literal);
    attach_field(&mut response.clone(), key, line)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Build a minimal service configuration for URL matching.
    fn service(name: &str, base: &str) -> ServiceConfig {
        serde_json::from_value(serde_json::json!({
            "name": name,
            "path": name,
            "base_urls": [base],
        }))
        .unwrap()
    }

    // Extract a file against the shared test service.
    fn extract(source: &str) -> PhpFileExtraction {
        extract_php_file(
            "app/Example.php",
            source,
            PhpExtractContext {
                services: &[service("billing", "https://api.example.test/v1")],
                clients: &[],
                env: &BTreeMap::new(),
                config_values: &PhpConfigMap::new(),
            },
        )
    }

    // Direct verbs and Laravel request data are extracted with source line evidence.
    #[test]
    fn extracts_laravel_verbs_and_types_without_retaining_values() {
        let facts = extract(
            r#"<?php
Http::get('https://api.example.test/v1/orders?limit=2', ['active' => true]);
Http::head('https://api.example.test/v1/orders', ['region' => 'Panamá']);
Http::delete('https://api.example.test/v1/orders', ['dryRun' => false]);
Http::post('https://api.example.test/v1/orders', [
    'profile' => ['name' => 'PRIVATE_NAME', 'score' => 3.14],
    'count' => 42, 'tags' => ['first', 'second'],
    'empty' => null, 'active' => true, 'unknown' => $dynamic,
]);
Http::put('https://api.example.test/v1/orders', [1, 2]);
Http::patch('https://api.example.test/v1/orders', []);
Http::options('https://api.example.test/v1/orders');
"#,
        );
        use ArgumentType::*;
        use HttpMethod::*;
        assert_eq!(
            facts
                .calls
                .iter()
                .map(|call| call.method)
                .collect::<Vec<_>>(),
            [Get, Head, Delete, Post, Put, Patch, Options]
        );
        assert!(facts.unresolved_calls.is_empty());
        assert!(
            facts
                .calls
                .iter()
                .all(|call| call.service == "billing" && call.normalized_path == "/orders")
        );
        assert_eq!(
            facts.calls[0].request.query.fields["limit"].types,
            [String, Integer]
        );
        assert_eq!(
            facts.calls[0].request.query.fields["active"].types,
            [String, Boolean]
        );
        assert_eq!(
            facts.calls[1].request.query.fields["region"].types,
            [String]
        );
        assert_eq!(
            facts.calls[2].request.body.fields["dryRun"].types,
            [Boolean]
        );
        assert!(facts.calls[2].request.query.fields.is_empty());
        let body = &facts.calls[3].request.body;
        assert!(body.complete);
        assert_eq!(body.root, Some(Argument::new(5, Some(Object))));
        for (key, kind) in [
            ("profile", Object),
            ("profile.name", String),
            ("profile.score", Number),
            ("count", Integer),
            ("tags", Array),
            ("empty", Null),
            ("active", Boolean),
        ] {
            assert_eq!(body.fields[key].types, [kind], "{key}");
        }
        assert_eq!(body.fields["profile.name"].line, 6);
        assert!(body.fields["unknown"].types.is_empty());
        assert_eq!(
            facts.calls[4].request.body.root.as_ref().unwrap().types,
            [Array]
        );
        assert!(
            !serde_json::to_string(body)
                .unwrap()
                .contains("PRIVATE_NAME")
        );
    }

    // Query and header scalars accept each compatible wire interpretation.
    #[test]
    fn classifies_request_scalars_as_wire_text() {
        use crate::request::ArgumentCompatibility::Compatible;
        let facts = extract(
            r#"<?php
Http::withHeaders(['X-Revision' => '42', 'X-Count' => 42])
    ->get('https://api.example.test/v1/orders', [
        'page' => '42', 'region' => 42, 'ratio' => -1.5, 'opaque' => "$value",
    ]);
"#,
        );
        let request = &facts.calls[0].request;
        for (section, field, kind) in [
            (&request.query, "page", "integer"),
            (&request.query, "region", "string"),
            (&request.query, "ratio", "number"),
            (&request.headers, "x-revision", "integer"),
            (&request.headers, "x-count", "string"),
        ] {
            assert_eq!(section.compare(Some(field), true, kind, 2), Compatible);
        }
        assert!(request.query.fields["opaque"].types.is_empty());
    }

    // Static external requests are ignored even when a client has a dynamic base.
    #[test]
    fn ignores_static_external_urls_and_reports_relative_urls_without_a_base() {
        let facts = extract(
            r#"<?php
Http::get('https://external.example.test/status');
Http::baseUrl('https://external.example.test')->get('/status');
Http::baseUrl(env('MISSING'))->get('https://external.example.test/status');
Http::get('/orders');
Http::get($dynamic);
Http::baseUrl(env('MISSING'))->get('/orders');
Http::baseUrl('/v1')->get('/orders');
"#,
        );
        assert!(facts.calls.is_empty());
        assert_eq!(
            facts
                .unresolved_calls
                .iter()
                .map(|call| (call.line, call.reason.as_str()))
                .collect::<Vec<_>>(),
            [
                (5, MISSING_BASE),
                (6, DYNAMIC_URL),
                (7, UNMAPPED_ENV),
                (8, MISSING_BASE)
            ]
        );
    }

    // Config facts keep a matching origin and route prefix while dropping private data.
    #[test]
    fn sanitizes_php_config_urls_and_route_prefixes() {
        let facts = extract_php_config_file(
            "config/services.php",
            r#"<?php return [
    'api' => ['url' => 'https://user:PRIVATE_PASSWORD@api.example.test/v1?token=PRIVATE_QUERY#PRIVATE_FRAGMENT'],
    'prefix' => '/api/v1?token=PRIVATE_ROUTE#PRIVATE_FRAGMENT',
    'secret' => 'PRIVATE_VALUE',
    'storage_path' => '/workspace/PRIVATE_PATH',
    'disk' => ['url' => '/var/lib/PRIVATE_PATH'],
    'regex' => ['prefix' => '/^PRIVATE_REGEX$/'],
    'description' => ['prefix' => '/PRIVATE  DESCRIPTION'],
    'network' => ['url' => '//example.test/PRIVATE_NETWORK'],
];"#,
            &BTreeMap::new(),
        );
        assert_eq!(
            facts,
            BTreeMap::from([
                (
                    "services.api.url".into(),
                    "https://api.example.test/v1".into()
                ),
                ("services.prefix".into(), "/api/v1".into()),
            ])
        );
    }

    // Pending requests retain fluent settings across assignments and are reusable.
    #[test]
    fn tracks_pending_requests_and_laravel_send_options() {
        let facts = extract(
            r#"<?php
use Illuminate\Support\Facades\Http as Facade;
$request = Facade::createPendingRequest()
    ->withBaseUrl('https://api.example.test/v1')
    ->withHeaders(['X-Tenant' => 'private tenant'])
    ->withQueryParameters(['page' => 1])
    ->withToken($secret)->acceptJson()->asJson()->timeout(2)->retry(3);
$request->get('/orders?sort=desc', ['limit' => 4]);
$request->send('POST', '/orders', ['json' => ['status' => 'new'], 'query' => ['source' => 'api']]);
Facade::baseUrl('https://api.example.test/v1')->asForm()->post('/form', ['password' => 'private']);
Facade::baseUrl('https://api.example.test/v1')->asMultipart()->put('/upload', $file);
Facade::baseUrl('https://api.example.test/v1')->asForm()->delete('/form', ['reason' => 'duplicate']);
"#,
        );
        assert_eq!(facts.calls.len(), 5);
        assert!(facts.unresolved_calls.is_empty());
        let list = &facts.calls[0].request;
        assert_eq!(
            list.query
                .fields
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["limit", "page", "sort"]
        );
        assert_eq!(
            list.headers
                .fields
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["accept", "authorization", "x-tenant"]
        );
        assert_eq!(facts.calls[0].line, 8);
        let send = &facts.calls[1];
        assert_eq!(send.method, HttpMethod::Post);
        assert_eq!(
            send.request.body.fields["status"].types,
            [ArgumentType::String]
        );
        assert!(send.request.query.fields.contains_key("source"));
        assert!(
            facts.calls[2..]
                .iter()
                .all(|call| !call.request.body.complete && call.request.body.fields.is_empty())
        );
        assert!(facts.calls[4].request.query.fields.is_empty());
    }

    // Config and environment sources resolve in their documented precedence order.
    #[test]
    fn resolves_config_files_and_environment_lookups() {
        let env = BTreeMap::from([
            ("BILLING_URL".into(), "https://api.example.test/v1".into()),
            (
                "services.override.url".into(),
                "https://api.example.test/v1/env".into(),
            ),
        ]);
        let config_source = r#"<?php
return [
    'billing' => ['url' => env('BILLING_URL', 'https://fallback.test')],
    'backup' => array('url' => env('NO_BACKUP', 'https://api.example.test/v1')),
    'override' => ['url' => 'https://not-used.test'],
    'pending' => ['url' => env('MISSING')],
    'ignored' => build_url(),
    'password' => 'unrelated-private-config',
];
"#;
        let config = extract_php_config_file(
            r"repo\config\services.php",
            &format!("\u{feff}{config_source}"),
            &env,
        );
        assert_eq!(
            config["services.billing.url"],
            "https://api.example.test/v1"
        );
        assert_eq!(config["services.backup.url"], "https://api.example.test/v1");
        assert_eq!(config["services.pending.url"], "env('MISSING')");
        assert!(!config.contains_key("services.ignored"));
        assert!(!config.contains_key("services.password"));
        assert!(extract_php_config_file("app/services.php", config_source, &env).is_empty());

        let facts = extract_php_file(
            "app/Example.php",
            r#"<?php
Http::baseUrl(config('services.billing.url'))->get('/config');
Http::baseUrl(config('services.backup.url'))->get('/backup');
Http::baseUrl(config('services.override.url', 'https://wrong.test'))->get('/override');
Http::baseUrl(config('services.pending.url', 'https://api.example.test/v1'))->get('/fallback');
Http::baseUrl(config('services.invalid.url', 'https://api.example.test/v1'))->get('/missing-fallback');
Http::baseUrl(config('services.pending.url'))->get('/pending');
Http::baseUrl(env('MISSING'))->get('/missing');
Http::baseUrl(env('MISSING', 'https://api.example.test/v1'))->get('/default');
Http::baseUrl(getenv('BILLING_URL'))->get('/getenv');
Http::baseUrl($_ENV['BILLING_URL'])->get('/env');
Http::baseUrl($_SERVER['BILLING_URL'])->get('/server');
Http::baseUrl(config('services.invalid.url'))->get('/unmapped-config');
"#,
            PhpExtractContext {
                services: &[service("billing", "https://api.example.test/v1")],
                clients: &[],
                env: &env,
                config_values: &config,
            },
        );
        assert_eq!(
            facts
                .calls
                .iter()
                .map(|call| call.normalized_path.as_str())
                .collect::<Vec<_>>(),
            [
                "/config",
                "/backup",
                "/env/override",
                "/fallback",
                "/missing-fallback",
                "/default",
                "/getenv",
                "/env",
                "/server"
            ]
        );
        assert_eq!(
            facts
                .unresolved_calls
                .iter()
                .map(|call| call.reason.as_str())
                .collect::<Vec<_>>(),
            [UNMAPPED_ENV, UNMAPPED_ENV, UNMAPPED_CONFIG]
        );
    }

    // Interpolation, concatenation, and sprintf preserve static bases and template segments.
    #[test]
    fn evaluates_static_url_templates_conservatively() {
        let facts = extract(
            r#"<?php
$base = 'https://api.example.test/v1';
Http::get("$base/customers/$id");
Http::get("{$base}/customers/{$id}");
Http::get($base . '/customers/' . $id);
Http::get(sprintf('%s/customers/%s', $base, $id));
Http::get("{$base}/café/\$literal");
Http::get("$unknown/customers/$id");
Http::get("https://{$host}/v1/customers/$id");
Http::get(env('MISSING') . '/customers/' . $id);
Http::baseUrl(env('MISSING'))->get('https://api.example.test/v1/override');
"#,
        );
        assert_eq!(facts.calls.len(), 6);
        assert!(
            facts.calls[..4]
                .iter()
                .all(|call| call.normalized_path == "/customers/:id")
        );
        assert_eq!(facts.calls[4].normalized_path, "/café/$literal");
        assert_eq!(facts.calls[5].normalized_path, "/override");
        assert_eq!(
            facts
                .unresolved_calls
                .iter()
                .map(|call| call.reason.as_str())
                .collect::<Vec<_>>(),
            [DYNAMIC_URL, DYNAMIC_URL, UNMAPPED_ENV]
        );
    }

    // Guzzle requests retain typed options and trace decoded streams back to requests.
    #[test]
    fn tracks_guzzle_requests_and_json_decoding() {
        let facts = extract(
            r#"<?php
use GuzzleHttp\Client;
$client = new Client(['base_uri' => 'https://api.example.test/v1']);
$res = $client->request('POST', '/orders', [
    'json' => ['quantity' => 2],
    'query' => ['region' => 'US'],
    'headers' => ['X-Trace' => 'private'],
]);
$data = json_decode($res->getBody()->getContents(), true);
$name = $data['items'][0]['name'];
$alias = new \GuzzleHttp\Client(['base_uri' => 'https://api.example.test/v1']);
$async = $alias->getAsync('/orders');
$status = json_decode((string) $async->wait()->getBody(), true)['status'];
$client->put('/form', ['form_params' => ['secret' => 'private']]);
$client->patch('/raw', ['body' => 'private']);
"#,
        );
        assert_eq!(
            facts
                .calls
                .iter()
                .map(|call| call.method)
                .collect::<Vec<_>>(),
            [
                HttpMethod::Post,
                HttpMethod::Get,
                HttpMethod::Put,
                HttpMethod::Patch
            ]
        );
        assert!(facts.unresolved_calls.is_empty());
        let req = &facts.calls[0].request;
        assert_eq!(req.body.fields["quantity"].types, [ArgumentType::Integer]);
        assert_eq!(req.query.fields["region"].types, [ArgumentType::String]);
        assert_eq!(req.headers.fields["x-trace"].types, [ArgumentType::String]);
        assert!(
            facts.calls[2..]
                .iter()
                .all(|call| !call.request.body.complete)
        );
        assert_eq!(
            facts
                .field_reads
                .iter()
                .map(|read| (read.method, read.field_path.as_str()))
                .collect::<Vec<_>>(),
            [
                (HttpMethod::Post, "items[].name"),
                (HttpMethod::Get, "status")
            ]
        );
    }

    // Constructors can follow callers in the file, and instance bindings stay within their class.
    #[test]
    fn isolates_properties_locals_and_nested_brace_scopes() {
        let facts = extract(
            r#"<?php
use GuzzleHttp\Client as Remote;
class Billing {
    function one() {
        $res = Http::get('https://api.example.test/v1/one');
        $res['first'];
        if ($flag) {
            $local = Http::get('https://api.example.test/v1/inside');
            $local['reachable'];
        }
        $local['outOfScope'];
    }
    function two() {
        $res['stale'];
        $res = $this->client->request('GET', '/two');
        json_decode((string) $res->getBody(), true)['second'];
    }
    function __construct() {
        $this->client = new Remote(['base_uri' => 'https://api.example.test/v1']);
    }
}
class Unrelated {
    function run() {
        $this->client->get('/ignored');
        $res['stale'];
    }
}
"#,
        );
        assert_eq!(
            facts
                .calls
                .iter()
                .map(|call| call.normalized_path.as_str())
                .collect::<Vec<_>>(),
            ["/one", "/inside", "/two"]
        );
        assert_eq!(
            facts
                .field_reads
                .iter()
                .map(|read| (read.normalized_path.as_str(), read.field_path.as_str()))
                .collect::<Vec<_>>(),
            [
                ("/one", "first"),
                ("/inside", "reachable"),
                ("/two", "second")
            ]
        );
    }

    // All supported Laravel JSON accessors retain the originating endpoint and field path.
    #[test]
    fn tracks_laravel_json_object_array_and_dotted_accessors() {
        let facts = extract(
            r#"<?php
$res = Http::get('https://api.example.test/v1/profile');
$res->json('fullName');
$res->json('address.city');
$res->json()['email'];
$data = $res->json();
$data['phone'];
$data['items'][0]['name'];
$res['role'];
$res->object()->settings->theme;
Arr::get($data, 'a.b');
data_get($data, 'c.d');
$alias = $data['nested'];
$alias['id'];
Http::get('https://api.example.test/v1/status')->json('name');
"#,
        );
        assert_eq!(facts.calls.len(), 2);
        assert_eq!(
            facts
                .field_reads
                .iter()
                .map(|read| read.field_path.as_str())
                .collect::<Vec<_>>(),
            [
                "fullName",
                "address.city",
                "email",
                "phone",
                "items[].name",
                "role",
                "settings.theme",
                "a.b",
                "c.d",
                "nested",
                "nested.id",
                "name"
            ]
        );
        assert_eq!(facts.field_reads[0].line, 3);
        assert_eq!(facts.field_reads.last().unwrap().normalized_path, "/status");
    }

    // Custom clients use their prefix for relative requests and shared matching for absolute overrides.
    #[test]
    fn matches_custom_clients_and_shared_url_resolution() {
        let clients = [CustomClientConfig {
            consumer_service: None,
            callee: "apiClient".into(),
            target_service: "configured".into(),
            path_prefix: Some("/prefix".into()),
        }];
        let output = extract_php_file(
            "consumer.php",
            r#"<?php
$apiClient->get('/items');
ApiClient::post('/items', ['id' => 2]);
apiClient('/items?trace=9');
apiClient('https://private:credentials@api.example.test/v1/orders?token=private#secret');
apiClient('https://api.example.test/tie/orders');
Http::send($verb, 'https://api.example.test/v1/orders');
Http::get($unknownUrl);
"#,
            PhpExtractContext {
                services: &[
                    service("root", "https://api.example.test"),
                    service("billing", "https://api.example.test/v1"),
                    service("zeta", "https://api.example.test/tie"),
                    service("alpha", "https://api.example.test/tie"),
                ],
                clients: &clients,
                env: &BTreeMap::new(),
                config_values: &PhpConfigMap::new(),
            },
        );
        assert_eq!(output.calls.len(), 4);
        assert!(output.calls[..3].iter().all(|call| call.service == "configured" && call.normalized_path == "/prefix/items"));
        assert_eq!(output.calls[1].method, HttpMethod::Post);
        assert_eq!(output.calls[3].service, "billing");
        assert_eq!(output.calls[3].normalized_path, "/orders");
        assert_eq!(
            output
                .unresolved_calls
                .iter()
                .map(|call| call.reason.as_str())
                .collect::<Vec<_>>(),
            [
                "ambiguous service base URL (candidates: alpha, zeta)",
                "dynamic or unsupported HTTP method",
                DYNAMIC_URL
            ]
        );
    }

    // Explicit custom wrappers accept PHP and dotted callees with optional HTTP methods.
    #[test]
    fn resolves_configured_non_verb_client_methods() {
        for callee in ["apiClient.fetch", "apiClient->fetch", "ApiClient::call"] {
            let client = CustomClientConfig {
                consumer_service: None,
                callee: callee.into(),
                target_service: "billing".into(),
                path_prefix: None,
            };
            let wrapper = if callee == "ApiClient::call" {
                "ApiClient::call"
            } else {
                "$apiClient->fetch"
            };
            let output = extract_php_file(
                "consumer.php",
                &format!(
                    "<?php {wrapper}('/customers/1'); {wrapper}('/customers/2', ['method' => 'POST']); {wrapper}('/customers/3', ['method' => $verb]);"
                ),
                PhpExtractContext {
                    services: &[],
                    clients: &[client],
                    env: &BTreeMap::new(),
                    config_values: &PhpConfigMap::new(),
                },
            );
            assert_eq!(
                output
                    .calls
                    .iter()
                    .map(|call| (call.method, call.normalized_path.as_str()))
                    .collect::<Vec<_>>(),
                [
                    (HttpMethod::Get, "/customers/1"),
                    (HttpMethod::Post, "/customers/2")
                ]
            );
            assert_eq!(output.unresolved_calls.len(), 1);
            assert_eq!(
                output.unresolved_calls[0].reason,
                "dynamic or unsupported HTTP method"
            );
        }
    }

    // Response assignments inside callback arguments remain usable only in the callback.
    #[test]
    fn tracks_response_bindings_in_closure_arguments() {
        let facts = extract(
            r#"<?php
$base = 'https://api.example.test/v1';
$outside = Http::get($base . '/outside');
collect($ids)->each(function ($id) use ($base) {
    $local = Http::get($base . '/customers/' . $id);
    $local->json('fullName');
    $outside->json('uncaptured');
});
$local->json('outOfScope');
$outside->json('retained');
"#,
        );
        assert!(facts.unresolved_calls.is_empty());
        assert_eq!(
            facts
                .field_reads
                .iter()
                .map(|read| (read.normalized_path.as_str(), read.field_path.as_str()))
                .collect::<Vec<_>>(),
            [("/customers/:id", "fullName"), ("/outside", "retained")]
        );
    }

    // Source snippets tolerate zero and out-of-range line numbers.
    #[test]
    fn indexes_snippets_without_underflow() {
        let extractor = Extractor {
            ctx: PhpExtractContext {
                services: &[],
                clients: &[],
                env: &BTreeMap::new(),
                config_values: &PhpConfigMap::new(),
            },
            lines: vec!["  first line  "],
            aliases: BTreeMap::new(),
            reads: BTreeSet::new(),
            result: PhpFileExtraction::default(),
        };
        assert_eq!(extractor.snippet(0), "first line");
        assert_eq!(extractor.snippet(1), "first line");
        assert_eq!(extractor.snippet(2), "");
    }

    // Attribute groups, comments, and opaque PHP strings leave evidence lines intact.
    #[test]
    fn skips_php_attributes_comments_heredocs_and_inline_html() {
        let source = concat!(
            "<h1>Http::get('https://api.example.test/v1/html');</h1>\n",
            "<?php\n",
            "# Http::get('https://api.example.test/v1/hash');\n",
            "#[SomeAttribute(\n",
            "    '/é'\n",
            ")] function run() {\n",
            "    $value = <<<'ÉDOC'\n",
            "       Http::get('https://api.example.test/v1/nowdoc'); /* \"\n",
            "       ÉDOC;\n",
            "    $other = <<<DOC\n",
            "    Http::get('https://api.example.test/v1/heredoc'); # \n",
            "    DOC;\n",
            "    $cmd = \x60Http::get('https://api.example.test/v1/shell');\x60;\n",
            "    /* Http::get('https://api.example.test/v1/comment') */\n",
            "    $res = Http::get('https://api.example.test/v1/actual');\n",
            "    $res->json()['name']; // ?>\n",
            "    Http::get('https://api.example.test/v1/html2');\n",
            "<?php }\n",
        );
        let facts = extract(&source.replace('\n', "\r\n"));
        assert!(facts.unresolved_calls.is_empty());
        assert_eq!(facts.calls.len(), 1);
        assert_eq!(facts.calls[0].normalized_path, "/actual");
        assert_eq!(facts.calls[0].line, 15);
        assert_eq!(facts.field_reads.len(), 1);
        assert_eq!(facts.field_reads[0].line, 16);
    }

    // Complex string interpolation must not look like executable PHP to the scanner.
    #[test]
    fn ignores_fake_calls_inside_complex_string_interpolation() {
        let facts = extract(
            r#"<?php
$ignored = "{$fields["Http::get('https://api.example.test/v1/fake')"]}";
Http::get("https://api.example.test/v1/{$fields["dynamic"]}");
Http::get('https://api.example.test/v1/actual');
"#,
        );
        assert_eq!(facts.calls.len(), 1);
        assert_eq!(facts.calls[0].line, 4);
        assert_eq!(facts.calls[0].normalized_path, "/actual");
        assert_eq!(facts.unresolved_calls.len(), 1);
        assert_eq!(facts.unresolved_calls[0].line, 3);
        assert_eq!(facts.unresolved_calls[0].reason, DYNAMIC_URL);
    }

    // Opaque request entries may supply or replace any key before static overrides.
    #[test]
    fn keeps_dynamic_array_entries_and_client_options_unverified() {
        let facts = extract(
            r#"<?php
Http::post('https://api.example.test/v1/orders', [...$data]);
Http::post('https://api.example.test/v1/orders', [
    'changed' => 'unknown', ...$data, 'known' => 2,
]);
$client = new Client(['base_uri' => 'https://api.example.test/v1', ...$config]);
$client->get('/orders');
$client->get('https://api.example.test/v1/orders', $options);
"#,
        );
        assert_eq!(facts.calls.len(), 3);
        assert_eq!(facts.unresolved_calls.len(), 1);
        assert_eq!(facts.unresolved_calls[0].reason, DYNAMIC_URL);
        let dynamic = &facts.calls[0].request.body;
        assert!(!dynamic.complete);
        assert!(dynamic.root.as_ref().unwrap().types.is_empty());
        let mixed = &facts.calls[1].request.body;
        assert!(!mixed.complete);
        assert!(mixed.fields["changed"].types.is_empty());
        assert_eq!(mixed.fields["known"].types, [ArgumentType::Integer]);
        let opaque = &facts.calls[2].request;
        assert!(!opaque.body.complete && !opaque.query.complete && !opaque.headers.complete);
    }

    // Cache serialization can remove every raw source line from all evidence categories.
    #[test]
    fn clears_all_snippets_and_never_serializes_request_values() {
        let mut facts = extract(
            r#"<?php
$res = Http::withToken('TOKEN_SECRET')->get('https://user:CREDENTIAL_SECRET@api.example.test/v1/orders?auth=QUERY_SECRET');
$res->json('displayName'); // FIELD_LINE_SECRET
Http::get($UNRESOLVED_SECRET);
"#,
        );
        let before = serde_json::to_string(&facts).unwrap();
        assert_eq!(
            (
                facts.calls.len(),
                facts.field_reads.len(),
                facts.unresolved_calls.len()
            ),
            (1, 1, 1)
        );
        assert!(
            before.contains("TOKEN_SECRET")
                && before.contains("FIELD_LINE_SECRET")
                && before.contains("UNRESOLVED_SECRET")
        );
        facts.clear_snippets();
        let after = serde_json::to_string(&facts).unwrap();
        assert!(!after.contains("_SECRET"));
        assert!(
            facts.calls[0].snippet.is_empty()
                && facts.field_reads[0].snippet.is_empty()
                && facts.unresolved_calls[0].snippet.is_empty()
        );
        assert_eq!(
            serde_json::from_str::<PhpFileExtraction>(&after).unwrap(),
            facts
        );
    }
}
