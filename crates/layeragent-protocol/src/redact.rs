//! Secret detection and redaction applied before content leaves the trust boundary
//! (model prompts, events, memories, artifacts, skill drafts).
//!
//! Detection is balanced between two failure modes. A false negative sends a
//! credential to SQLite, artifacts and the model provider; a false positive corrupts
//! ordinary code (`let token = lexer.next_token();`) so that the model edits text that
//! does not exist on disk. Shape rules (prefixes, headers, URLs) are matched with the
//! linear-time `regex` crate; assignment-style rules additionally classify the key
//! name and the value shape in code, never with backtracking patterns.
use regex::{Captures, Regex};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::ops::Range;
use std::sync::{Mutex, OnceLock};

/// Chooses the byte range to mask for one match, or `None` to keep the text.
type Pick = fn(&Captures, &str) -> Option<Range<usize>>;

struct Rule {
    kind: &'static str,
    re: Regex,
    pick: Pick,
    /// Capture group whose end is where scanning resumes after a kept match, so a
    /// rejected candidate cannot hide a credential inside its own value (0 = whole).
    rescan_group: usize,
}

/// Default pick: the first capture group that participated, else the whole match.
fn first_group(caps: &Captures, _text: &str) -> Option<Range<usize>> {
    (1..caps.len())
        .find_map(|index| caps.get(index))
        .or_else(|| caps.get(0))
        .map(|m| m.range())
}

fn rules() -> &'static [Rule] {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let table: &[(&str, &str, Pick, usize)] = &[
            ("private_key", r"-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)", first_group, 0),
            ("aws_access_key", r"\b(?:AKIA|ASIA)[0-9A-Z]{16}\b", first_group, 0),
            ("github_token", r"\b(?:gh[pousr]_[A-Za-z0-9]{30,}|github_pat_[A-Za-z0-9_]{50,})\b", first_group, 0),
            ("gitlab_token", r"\bglpat-[A-Za-z0-9_\-]{20,}", first_group, 0),
            ("npm_token", r"\bnpm_[A-Za-z0-9]{30,}\b", first_group, 0),
            ("sendgrid_key", r"\bSG\.[A-Za-z0-9_\-]{16,}\.[A-Za-z0-9_\-]{16,}", first_group, 0),
            ("anthropic_key", r"\bsk-ant-[A-Za-z0-9_\-]{20,}", first_group, 0),
            ("api_key", r"\bsk-(?:proj-|live-|test-)?[A-Za-z0-9_\-]{24,}", first_group, 0),
            ("slack_token", r"\bxox[abprs]-[A-Za-z0-9\-]{10,}", first_group, 0),
            ("google_key", r"\bAIza[0-9A-Za-z_\-]{35}\b", first_group, 0),
            ("google_oauth", r"\bya29\.[0-9A-Za-z_\-]{20,}", first_group, 0),
            ("stripe_key", r"\b[rs]k_(?:live|test)_[0-9A-Za-z]{16,}\b", first_group, 0),
            ("jwt", r"\beyJ[A-Za-z0-9_\-]{8,}\.eyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}", first_group, 0),
            // HTTP Digest parameters carry the response hash, nonce and username.
            ("digest_auth", r#"(?i)\bdigest[ \t]+((?:[\w\-]+[ \t]*=[ \t]*(?:"[^"\r\n]*"|[^\s,"]+)[ \t]*,?[ \t]*)+)"#, first_group, 0),
            ("digest_auth", r#"(?i)\bresponse[ \t]*=[ \t]*"([0-9a-f]{32,128})""#, first_group, 0),
            ("bearer", r"(?i)\bbearer\s+([A-Za-z0-9._~+/\-]{16,}=*)", first_group, 0),
            // Any scheme: Basic, Token, ApiKey, AWS4-HMAC-SHA256, custom.
            ("auth_header", r#"(?i)\b(?:proxy-)?authorization["']?[ \t]*[:=][ \t]*["']?(?:[A-Za-z][\w\-]*[ \t]+)?([^\s"'][^\r\n"']*)"#, pick_header, 0),
            ("cookie", r#"(?i)\b(?:set-)?cookie["']?[ \t]*:[ \t]*["']?([^\s"'][^\r\n"']*)"#, pick_cookie, 0),
            // The whole userinfo: the user may equal the password, and the password
            // may be short or contain '/'.
            ("url_credentials", r#"(?i)\b[a-z][a-z0-9+.\-]*://([^\s/?#@:"'<>]*:[^\s@"'<>]*)@"#, pick_userinfo, 0),
            ("cli_credentials", r#"\bcurl\b[^\r\n|;&]*?[ \t](?:-u[ \t]*|--user(?:[ \t]+|=))['"]?[^\s:'"]*:([^\s'"]+)"#, first_group, 0),
            ("cli_credentials", r#"\b(?:mysql|mysqldump|mysqladmin|mysqlimport|mysqlshow|mysqlcheck|mariadb)\b[^\r\n|;&]*?[ \t]-p(?:'([^'\r\n]*)'|"([^"\r\n]*)"|([^\s'"]+))"#, first_group, 0),
            ("cli_credentials", r#"\bsshpass[ \t]+-p[ \t]*(?:'([^'\r\n]*)'|"([^"\r\n]*)"|([^\s'"]+))"#, first_group, 0),
            // YAML block scalars (`password: >`) and plain values on the next line.
            ("assigned_secret", r#"(?m)^([ \t]*)(?:-[ \t]+)?([A-Za-z_][A-Za-z0-9_.\-]*)["']?[ \t]*:[ \t]*([>|][-+0-9]*)?[ \t]*\r?\n((?:[ \t]*\r?\n)*(?:[ \t]+\S[^\r\n]*(?:\r?\n|\z))+)"#, pick_yaml, 2),
            ("assigned_secret", ASSIGNMENT, pick_assignment, 2),
        ];
        table
            .iter()
            .filter_map(|(kind, pattern, pick, rescan_group)| {
                Regex::new(pattern).ok().map(|re| Rule {
                    kind,
                    re,
                    pick: *pick,
                    rescan_group: *rescan_group,
                })
            })
            .collect()
    })
}

/// key, operator, then a double-quoted, single-quoted or bare value. The bare value
/// stops at separators; `pick_assignment` extends it for secret names.
const ASSIGNMENT: &str = r#"\b([A-Za-z_][A-Za-z0-9_.\-]*)["']?[ \t]*(:=|=>|[:=])[ \t]*(?:"((?:[^"\\\r\n]|\\.)*)"|'((?:[^'\\\r\n]|\\.)*)'|([^\s"'&<>=:|{(*!,;)\]}#\\][^\s"',;&=:]*))"#;

fn static_re(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("valid static redaction pattern"))
}

/// How strongly a key name indicates that its value is a credential.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum NameClass {
    None,
    /// `key`: masked only when the value itself looks secret.
    Weak,
    /// `pass`: a password with `=` or quotes, but `PASS: test_name` is test output.
    Pass,
    Strong,
    /// Password names: even numeric values are masked.
    Password,
}

fn name_words(key: &str) -> Vec<String> {
    let mut snake = String::with_capacity(key.len() + 4);
    let mut previous: Option<char> = None;
    for c in key.chars() {
        if c.is_ascii_uppercase()
            && previous.is_some_and(|p| p.is_ascii_lowercase() || p.is_ascii_digit())
        {
            snake.push('_');
        }
        snake.push(c.to_ascii_lowercase());
        previous = Some(c);
    }
    snake
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

fn name_class(key: &str) -> NameClass {
    const KEY_NOT_SECRET: &[&str] = &[
        "public",
        "primary",
        "foreign",
        "sort",
        "partition",
        "cache",
        "idempotency",
        "lookup",
        "hash",
        "range",
        "row",
        "index",
        "unique",
        "composite",
        "map",
        "dict",
        "group",
        "object",
        "cursor",
        "dedup",
        "dedupe",
        "translation",
        "i18n",
        "react",
        "list",
        "item",
        "node",
        "field",
        "column",
        "table",
        "sorting",
        "routing",
        "shard",
        "short",
        "hot",
        "keyboard",
    ];
    const TOKEN_NOT_SECRET: &[&str] = &[
        "max",
        "min",
        "num",
        "cancellation",
        "cancel",
        "eos",
        "bos",
        "pad",
        "unk",
        "sep",
        "cls",
        "mask",
        "start",
        "end",
        "stop",
        "next",
        "prev",
        "previous",
        "current",
        "special",
        "last",
        "first",
    ];
    const SIGNATURE_NOT_SECRET: &[&str] = &["function", "method", "type", "fn", "call", "func"];
    let words = name_words(key);
    let Some(last) = words.last().map(String::as_str) else {
        return NameClass::None;
    };
    let previous = words.len().checked_sub(2).map(|at| words[at].as_str());
    if matches!(last, "password" | "passwd" | "passphrase" | "pwd")
        || last.ends_with("password")
        || last.ends_with("passwd")
    {
        return NameClass::Password;
    }
    if last == "pass" {
        return NameClass::Pass;
    }
    if last == "token" {
        return if previous.is_some_and(|p| TOKEN_NOT_SECRET.contains(&p)) {
            NameClass::None
        } else {
            NameClass::Strong
        };
    }
    if matches!(last, "signature" | "sig") {
        return if previous.is_some_and(|p| SIGNATURE_NOT_SECRET.contains(&p)) {
            NameClass::None
        } else {
            NameClass::Strong
        };
    }
    if last == "key" {
        return match previous {
            None => NameClass::Weak,
            Some(p) if KEY_NOT_SECRET.contains(&p) => NameClass::None,
            Some(_) => NameClass::Strong,
        };
    }
    if matches!(
        last,
        "secret"
            | "apikey"
            | "cookie"
            | "credential"
            | "credentials"
            | "sessionid"
            | "authorization"
            | "privatekey"
    ) || last.ends_with("token")
        || last.ends_with("secret")
        || last.ends_with("apikey")
    {
        return NameClass::Strong;
    }
    // session, sessionToken, session_key, session_secret; not session_id, which is
    // also LayerAgent's own durable session identifier.
    if words[0] == "session"
        && (words.len() == 1 || matches!(last, "token" | "key" | "secret" | "cookie"))
    {
        return NameClass::Strong;
    }
    NameClass::None
}

/// Weak names (`key`) mask only values that do not read as plain words.
fn looks_secret(value: &str) -> bool {
    let length = value.chars().count();
    if length < 6 {
        return false;
    }
    let digit = value.chars().any(|c| c.is_ascii_digit());
    let symbol = value
        .chars()
        .any(|c| !c.is_alphanumeric() && !"-_./: ".contains(c));
    let mixed = value.chars().any(char::is_uppercase) && value.chars().any(char::is_lowercase);
    digit || symbol || (length >= 16 && mixed)
}

fn is_reference(value: &str) -> bool {
    value.starts_with('$') || (value.starts_with('%') && value.ends_with('%') && value.len() > 2)
}

/// Values that are code, not literals: calls, member chains, types, keywords,
/// numbers, references and the variable named like the key itself.
fn is_code_value(value: &str, key: &str, class: NameClass) -> bool {
    static NUMBER: OnceLock<Regex> = OnceLock::new();
    static CALL: OnceLock<Regex> = OnceLock::new();
    static CHAIN: OnceLock<Regex> = OnceLock::new();
    static GENERIC: OnceLock<Regex> = OnceLock::new();
    if is_reference(value) {
        return true;
    }
    let lower = value.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "true"
            | "false"
            | "null"
            | "none"
            | "nil"
            | "undefined"
            | "yes"
            | "no"
            | "on"
            | "off"
            | "required"
            | "optional"
            | "str"
            | "string"
            | "&str"
            | "int"
            | "integer"
            | "bool"
            | "boolean"
            | "bytes"
            | "any"
            | "number"
            | "object"
            | "unknown"
            | "char"
            | "float"
            | "double"
            | "i32"
            | "i64"
            | "u8"
            | "u16"
            | "u32"
            | "u64"
            | "usize"
            | "isize"
            | "f32"
            | "f64"
            | "self"
            | "this"
    ) {
        return true;
    }
    if class != NameClass::Password
        && static_re(&NUMBER, r"^[+-]?[0-9][0-9_]*(?:\.[0-9]+)?$").is_match(value)
    {
        return true;
    }
    if static_re(
        &CALL,
        r"^[A-Za-z_$][\w$]*(?:(?:\.|::|->|\?\.)[A-Za-z_$][\w$]*)*!?[(\[]",
    )
    .is_match(value)
        || static_re(&GENERIC, r"^&?[A-Za-z_][\w:]*<").is_match(value)
    {
        return true;
    }
    if static_re(&CHAIN, r"^[A-Za-z_]\w*(?:(?:\.|::|->|\?\.)[A-Za-z_]\w*)+$").is_match(value)
        && value
            .split(['.', ':', '-', '>', '?'])
            .all(|segment| segment.len() <= 40)
    {
        return true;
    }
    // `password = password`, `token: Token`, `api_key=apiKey`.
    let squash = |text: &str| -> String {
        text.chars()
            .filter(char::is_ascii_alphanumeric)
            .map(|c| c.to_ascii_lowercase())
            .collect()
    };
    let value_name = squash(value);
    let key_words = name_words(key);
    !value_name.is_empty()
        && (value_name == squash(key) || key_words.last().is_some_and(|last| value_name == *last))
}

/// Trailing punctuation that closes surrounding code rather than the secret.
fn trim_closers(text: &str, start: usize, mut end: usize) -> usize {
    while end > start {
        let tail = text[start..end].chars().next_back();
        let (open, close) = match tail {
            Some(')') => ('(', ')'),
            Some(']') => ('[', ']'),
            Some('}') => ('{', '}'),
            Some(',' | ';') => {
                end -= 1;
                continue;
            }
            _ => break,
        };
        let body = &text[start..end];
        if body.matches(close).count() > body.matches(open).count() {
            end -= 1;
        } else {
            break;
        }
    }
    end
}

fn pick_assignment(caps: &Captures, text: &str) -> Option<Range<usize>> {
    let key = caps.get(1)?;
    let op = caps.get(2)?.as_str();
    let class = name_class(key.as_str());
    // `Authorization` keeps its scheme visible; the header rule masks the credential.
    if class == NameClass::None || key.as_str().eq_ignore_ascii_case("authorization") {
        return None;
    }
    // `?key=` / `&sig=` in a URL query: always a credential, and `&` separates.
    let query = text[..key.start()].ends_with(['?', '&']);
    if let Some(quoted) = caps.get(3).or_else(|| caps.get(4)) {
        let value = quoted.as_str();
        if value.is_empty() || is_reference(value) {
            return None;
        }
        if class == NameClass::Weak && !query && !looks_secret(value) {
            return None;
        }
        return Some(quoted.range());
    }
    let bare = caps.get(5)?;
    let start = bare.start();
    let mut end = trim_closers(text, start, bare.end());
    if end <= start {
        return None;
    }
    if query {
        if let Some(fragment) = text[start..end].find('#') {
            end = start + fragment;
        }
        return (end > start).then_some(start..end);
    }
    let value = &text[start..end];
    if is_code_value(value, key.as_str(), class) {
        return None;
    }
    let following = text[end..].chars().next();
    // `{password: hunter2, ...}` / `fn f(token: Token)`: an identifier reference.
    if op == ":"
        && matches!(following, Some(',' | ')'))
        && value.chars().all(|c| c.is_alphanumeric() || c == '_')
        && class != NameClass::Password
    {
        return None;
    }
    if class == NameClass::Pass && op != "=" && !looks_secret(value) {
        return None;
    }
    if class == NameClass::Weak && !looks_secret(value) {
        return None;
    }
    if class == NameClass::Password
        && name_words(key.as_str()).last().is_some_and(|w| w == "pwd")
        && value.starts_with(['/', '~'])
    {
        // `PWD=/home/user/project` in an environment dump is the working directory.
        return None;
    }
    // The tail after `;`, `&`, `,`, `=` or `:` belongs to the same secret when no
    // whitespace separates it (`password=ab;cd`, `DB_PASS=a&b`, `token=abc==`).
    if bare.end() == end {
        let rest = &text[end..];
        if let Some(separator) = rest.chars().next().filter(|c| ",;&=:".contains(*c)) {
            let after = &rest[separator.len_utf8()..];
            let run = after
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'')
                .unwrap_or(after.len());
            if run > 0 {
                let extended = end + separator.len_utf8() + run;
                end = trim_closers(text, start, extended);
            }
        }
    }
    Some(start..end)
}

fn pick_yaml(caps: &Captures, text: &str) -> Option<Range<usize>> {
    let indent = caps.get(1)?.as_str().len();
    let class = name_class(caps.get(2)?.as_str());
    let block = caps.get(3).is_some();
    let lines = caps.get(4)?;
    if class == NameClass::None || (!block && matches!(class, NameClass::Weak | NameClass::Pass)) {
        return None;
    }
    let mut start = None;
    let mut end = lines.start();
    let mut offset = lines.start();
    for line in text[lines.range()].split_inclusive('\n') {
        let content = line.trim_end_matches(['\r', '\n']);
        let trimmed = content.trim_start();
        let line_start = offset;
        offset += line.len();
        if trimmed.is_empty() {
            continue;
        }
        let line_indent = content.len() - trimmed.len();
        if line_indent <= indent {
            break;
        }
        // A plain (non-block) value never contains a nested mapping or list.
        if !block
            && (trimmed.starts_with("- ")
                || trimmed.starts_with('#')
                || trimmed.contains(": ")
                || trimmed.ends_with(':'))
        {
            return None;
        }
        start.get_or_insert(line_start + line_indent);
        end = line_start + content.len();
    }
    let start = start?;
    (end > start).then_some(start..end)
}

fn pick_header(caps: &Captures, text: &str) -> Option<Range<usize>> {
    let value = caps.get(1)?;
    let start = value.start();
    let end = start + value.as_str().trim_end().len();
    let trimmed = trim_closers(text, start, end);
    if is_code_value(&text[start..trimmed], "authorization", NameClass::Strong)
        || text[start..].starts_with('&')
    {
        return None;
    }
    Some(start..end)
}

fn pick_cookie(caps: &Captures, _text: &str) -> Option<Range<usize>> {
    // A real Cookie/Set-Cookie value is name=value; `cookie: &str` is code.
    let value = caps.get(1)?;
    let trimmed = value.as_str().trim_end();
    trimmed
        .contains('=')
        .then(|| value.start()..value.start() + trimmed.len())
}

fn pick_userinfo(caps: &Captures, _text: &str) -> Option<Range<usize>> {
    let userinfo = caps.get(1)?;
    // `http://host:8080/path?u=a@b`: a port and path, not a password.
    let (_, after_colon) = userinfo.as_str().split_once(':')?;
    let digits = after_colon.chars().take_while(char::is_ascii_digit).count();
    if digits > 0 && after_colon[digits..].starts_with(['/', '?', '#']) {
        return None;
    }
    Some(userinfo.range())
}

fn registered() -> &'static Mutex<Vec<String>> {
    static VALUES: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    VALUES.get_or_init(Default::default)
}

/// Registers an exact secret value (for example a configured API key) so that it is
/// masked wherever it appears, even without a recognizable shape.
pub fn register_secret(value: &str) {
    if value.len() < 16 {
        return;
    }
    if let Ok(mut values) = registered().lock()
        && !values.iter().any(|known| known == value)
    {
        values.push(value.to_owned());
    }
}

fn placeholder(kind: &str) -> String {
    format!("[REDACTED:{kind}]")
}

/// Applies one rule, replacing exactly the picked byte range of every accepted match.
fn apply_rule(rule: &Rule, text: &str) -> Option<(String, usize)> {
    let mut out = String::new();
    let mut last = 0;
    let mut position = 0;
    let mut count = 0;
    while position <= text.len() {
        let Some(caps) = rule.re.captures_at(text, position) else {
            break;
        };
        let Some(whole) = caps.get(0) else {
            break;
        };
        let picked = (rule.pick)(&caps, text).filter(|range| {
            range.start >= last
                && range.start < range.end
                && !text[range.clone()].starts_with("[REDACTED")
        });
        let resume = match picked {
            Some(range) => {
                out.push_str(&text[last..range.start]);
                out.push_str(&placeholder(rule.kind));
                last = range.end;
                count += 1;
                range.end.max(whole.end())
            }
            None => caps
                .get(rule.rescan_group)
                .map_or(whole.end(), |group| group.end()),
        };
        // Always make progress, on a character boundary.
        let minimum = whole.start()
            + text[whole.start()..]
                .chars()
                .next()
                .map_or(1, char::len_utf8);
        position = resume.max(minimum);
    }
    if count == 0 {
        return None;
    }
    out.push_str(&text[last..]);
    Some((out, count))
}

/// Returns the text with secrets masked and the number of replacements made.
pub fn redact(text: &str) -> (String, usize) {
    let mut out = text.to_owned();
    let mut count = 0;
    if let Ok(values) = registered().lock() {
        for value in values.iter() {
            let hits = out.matches(value.as_str()).count();
            if hits > 0 {
                out = out.replace(value.as_str(), &placeholder("registered"));
                count += hits;
            }
        }
    }
    for rule in rules() {
        if let Some((next, replaced)) = apply_rule(rule, &out) {
            count += replaced;
            out = next;
        }
    }
    (out, count)
}

/// Masks every string inside a JSON value in place. Returns the replacement count.
pub fn redact_value(value: &mut Value) -> usize {
    redact_value_depth(value, 0)
}
fn redact_value_depth(value: &mut Value, depth: usize) -> usize {
    if depth >= 32 {
        *value = Value::String(placeholder("nested_limit"));
        return 1;
    }
    match value {
        Value::String(text) => {
            let clean = redact_text_depth(text, depth + 1);
            let n = usize::from(clean != *text);
            if n > 0 {
                *text = clean;
            }
            n
        }
        Value::Array(items) => items
            .iter_mut()
            .map(|v| redact_value_depth(v, depth + 1))
            .sum(),
        Value::Object(map) => {
            let original = std::mem::take(map);
            let mut count = 0;
            for (key, mut child) in original {
                let (clean, n) = redact(&key);
                count += n
                    + mask_field_value(&key, &mut child)
                    + redact_value_depth(&mut child, depth + 1);
                // Refuse to expose secret-bearing keys; retain every value if masked
                // keys collide, rather than silently overwriting another member.
                let mut clean = clean;
                while map.contains_key(&clean) {
                    clean.push('_');
                }
                map.insert(clean, child);
            }
            count
        }
        _ => 0,
    }
}

/// Structured fields are masked by name. `signature`/`sig` and `session*` are left to
/// the text rules here: provider signed units carry a `signature` member that must
/// replay byte-exact, and `session_id`/`session` are LayerAgent's own identifiers.
fn secret_field(key: &str, value: &str) -> bool {
    let words = name_words(key);
    let last = words.last().map(String::as_str);
    if matches!(last, Some("signature" | "sig"))
        || words
            .first()
            .is_some_and(|first| first.starts_with("session"))
            && last != Some("sessionid")
            && !matches!(last, Some("token" | "secret" | "cookie" | "key"))
    {
        return false;
    }
    match name_class(key) {
        NameClass::None => false,
        NameClass::Weak => looks_secret(value),
        NameClass::Pass | NameClass::Strong | NameClass::Password => true,
    }
}

fn mask_field_value(key: &str, value: &mut Value) -> usize {
    if let Value::String(text) = value
        && !text.is_empty()
        && !text.starts_with("[REDACTED:")
        && secret_field(key, text)
    {
        *text = placeholder("assigned_secret");
        return 1;
    }
    0
}

/// Redact plaintext, including JSON encoded inside a string, without rewriting
/// harmless text. This is important for tool messages and native JSON arguments.
pub fn redact_text(text: &str) -> String {
    redact_text_depth(text, 0)
}
fn redact_text_depth(text: &str, depth: usize) -> String {
    if depth >= 32 {
        return placeholder("nested_limit");
    }
    // Runtime provenance envelopes carry a JSON payload after a human-readable
    // authority label. Inspect that payload structurally as well: regex matching
    // through escaped JSON can consume quoting and invalidate peer messages.
    if let Some((prefix, payload)) = text.split_once(": ")
        && let Ok(mut value) = serde_json::from_str::<Value>(payload)
        && matches!(value, Value::Object(_) | Value::Array(_))
    {
        let clean_prefix = redact(prefix).0;
        let count = redact_value_depth(&mut value, depth + 1);
        return format!(
            "{clean_prefix}: {}",
            if count > 0 {
                value.to_string()
            } else {
                payload.to_string()
            }
        );
    }
    if let Ok(mut value) = serde_json::from_str::<Value>(text)
        && matches!(value, Value::Object(_) | Value::Array(_))
    {
        // Structured values have already been inspected recursively. Applying the
        // assignment regex to their serialized punctuation can replace an unquoted
        // number (for example max_tokens) and corrupt tool results sent to models.
        return if redact_value_depth(&mut value, depth + 1) > 0 {
            value.to_string()
        } else {
            text.to_string()
        };
    }
    redact(text).0
}

/// Like [`redact_text`], also reporting whether anything was masked, so a caller can
/// tell the operator that their own prompt was altered before it reached the model.
pub fn redact_text_checked(text: &str) -> (String, bool) {
    let clean = redact_text(text);
    let changed = clean != text;
    (clean, changed)
}

/// Members that pair a tool call with its result, inside native provider units.
const IDENTIFIER_FIELDS: &[&str] = &["id", "call_id", "tool_use_id", "tool_call_id", "name"];

/// A secret-shaped identifier is replaced, not rejected: rejecting made the whole
/// session unreplayable forever. The substitute is a domain-separated digest, so a
/// call and its result (sanitized separately, possibly in different processes) are
/// rewritten identically and stay paired.
fn safe_identifier(identifier: &str, prefix: &str) -> String {
    if redact_text(identifier) == identifier {
        return identifier.to_owned();
    }
    let digest = Sha256::new()
        .chain_update(b"layeragent-redacted-identifier\0")
        .chain_update(identifier.as_bytes())
        .finalize();
    format!("{prefix}redacted_{}", hex::encode(&digest[..12]))
}

/// Signed provider units are atomic: changing their plaintext breaks the signature.
/// Reject a contaminated unit instead of persisting a secret or corrupting replay.
fn sanitize_native(value: &mut Value) -> anyhow::Result<()> {
    if let Value::Object(map) = value
        && (map.contains_key("signature")
            || map.contains_key("thoughtSignature")
            || map.contains_key("encrypted_content")
            || map.get("type").and_then(Value::as_str) == Some("redacted_thinking"))
    {
        let mut probe = value.clone();
        anyhow::ensure!(
            redact_value(&mut probe) == 0,
            "sensitive data in signed provider unit; refusing unsafe replay"
        );
        return Ok(());
    }
    match value {
        Value::String(text) => *text = redact_text(text),
        Value::Array(items) => {
            for item in items {
                sanitize_native(item)?;
            }
        }
        Value::Object(map) => {
            let original = std::mem::take(map);
            for (key, mut item) in original {
                if IDENTIFIER_FIELDS.contains(&key.as_str())
                    && let Value::String(identifier) = &mut item
                {
                    let prefix = if key == "name" { "tool_" } else { "call_" };
                    *identifier = safe_identifier(identifier, prefix);
                }
                mask_field_value(&key, &mut item);
                sanitize_native(&mut item)?;
                let mut clean = redact(&key).0;
                while map.contains_key(&clean) {
                    clean.push('_');
                }
                map.insert(clean, item);
            }
        }
        _ => {}
    }
    Ok(())
}

/// A safe durable/outbound copy; never use it to replace live execution arguments.
pub fn sanitize_message(message: &crate::Message) -> anyhow::Result<crate::Message> {
    let mut message = message.clone();
    anyhow::ensure!(
        ["system", "user", "assistant", "tool"].contains(&message.role.as_str()),
        "invalid message role"
    );
    for call in &mut message.tool_calls {
        call.id = safe_identifier(&call.id, "call_");
        call.name = safe_identifier(&call.name, "tool_");
    }
    if let Some(id) = &mut message.tool_call_id {
        *id = safe_identifier(id, "call_");
    }
    message.content = redact_text(&message.content);
    for call in &mut message.tool_calls {
        redact_value(&mut call.arguments);
        sanitize_native(&mut call.provider_data)?;
    }
    sanitize_native(&mut message.provider_data)?;
    Ok(message)
}

pub fn sanitize_tools(
    tools: &[crate::ToolDefinition],
) -> anyhow::Result<Vec<crate::ToolDefinition>> {
    tools
        .iter()
        .map(|tool| {
            anyhow::ensure!(
                redact_text(&tool.name) == tool.name,
                "sensitive data in tool identifier"
            );
            let mut tool = tool.clone();
            tool.description = redact_text(&tool.description);
            redact_value(&mut tool.parameters);
            Ok(tool)
        })
        .collect()
}

/// Stateful, bounded logical-line redaction. Incomplete lines are held until a
/// newline or finish, so fragmentation cannot expose a prefix of a credential.
/// Oversized lines are suppressed entirely. PEM bodies are suppressed across lines.
#[derive(Default)]
pub struct StreamRedactor {
    pending: String,
    dropping: bool,
    private_key: bool,
    whole_record: bool,
    assignment_continuation: bool,
    block_continuation: bool,
    block_emitted: bool,
}
impl StreamRedactor {
    const LIMIT: usize = 65_536;
    pub fn push(&mut self, text: &str) -> String {
        self.whole_record |= registered()
            .lock()
            .is_ok_and(|values| values.iter().any(|value| value.contains('\n')));
        if self.whole_record {
            if !self.dropping {
                if self.pending.len() + text.len() > Self::LIMIT {
                    self.pending.clear();
                    self.dropping = true;
                    return "[REDACTED:oversized_stream_record]\n".into();
                }
                self.pending.push_str(text);
            }
            return String::new();
        }
        let mut output = String::new();
        for part in text.split_inclusive('\n') {
            if !self.dropping {
                if self.pending.len() + part.len() > Self::LIMIT {
                    if self.pending.contains("-----BEGIN ") || part.contains("-----BEGIN ") {
                        self.private_key = true;
                    }
                    self.pending.clear();
                    self.dropping = true;
                    output.push_str("[REDACTED:oversized_stream_record]\n");
                } else {
                    self.pending.push_str(part);
                }
            }
            if part.ends_with('\n') {
                if !self.dropping {
                    let line = std::mem::take(&mut self.pending);
                    output.push_str(&self.line(&line));
                }
                self.dropping = false;
            }
        }
        output
    }
    fn line(&mut self, line: &str) -> String {
        if self.private_key {
            if line.contains("-----END ") && line.contains("PRIVATE KEY-----") {
                self.private_key = false;
            }
            return String::new();
        }
        if let Some(start) = line.find("-----BEGIN ")
            && line[start..].contains("PRIVATE KEY-----")
        {
            self.private_key = !line[start..].contains("-----END ");
            return format!("{}[REDACTED:private_key]\n", redact(&line[..start]).0);
        }
        if self.block_continuation {
            // A YAML block scalar (`password: >`) continues while lines are indented.
            if line.trim().is_empty() {
                return String::new();
            }
            if line.starts_with([' ', '\t']) {
                return if std::mem::replace(&mut self.block_emitted, true) {
                    String::new()
                } else {
                    "[REDACTED:assigned_secret]\n".into()
                };
            }
            self.block_continuation = false;
        }
        if self.assignment_continuation {
            if line.trim().is_empty() {
                return String::new();
            }
            self.assignment_continuation = false;
            let trimmed = line.trim();
            // `credentials:` followed by a nested mapping is not a split value.
            if !(trimmed.contains(": ") || trimmed.ends_with(':') || trimmed.starts_with("- ")) {
                return "[REDACTED:assigned_secret]\n".into();
            }
        }
        static INCOMPLETE: OnceLock<Regex> = OnceLock::new();
        let incomplete = static_re(
            &INCOMPLETE,
            r#"\b([A-Za-z_][A-Za-z0-9_.\-]*)["']?[ \t]*(?::=|=>|[:=])[ \t]*(?:["']|([>|])[-+0-9]*)?\s*$"#,
        );
        if let Some(caps) = incomplete.captures(line)
            && let Some(key) = caps.get(1)
            && name_class(key.as_str()) != NameClass::None
        {
            let class = name_class(key.as_str());
            if caps.get(2).is_some() {
                self.block_continuation = true;
                self.block_emitted = false;
            } else if !matches!(class, NameClass::Weak | NameClass::Pass) {
                self.assignment_continuation = true;
            }
        }
        redact_text(line)
    }
    pub fn finish(&mut self) -> String {
        let pending = std::mem::take(&mut self.pending);
        if self.dropping {
            self.dropping = false;
            return String::new();
        }
        if self.whole_record {
            return redact_text(&pending);
        }
        self.line(&pending)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn repeated_credentials_mask_the_capture_not_the_first_substring() {
        // The whole userinfo is masked: a user equal to the password must not reveal it.
        assert_eq!(
            super::redact_text("postgres://postgres:postgres@db"),
            "postgres://[REDACTED:url_credentials]@db"
        );
        assert_eq!(
            super::redact_text("redis://default:default@cache"),
            "redis://[REDACTED:url_credentials]@cache"
        );
    }
    #[test]
    fn encoded_json_recursion_is_bounded() -> anyhow::Result<()> {
        let mut text = "secret".to_string();
        for _ in 0..20 {
            text = serde_json::json!({"nested":text}).to_string();
        }
        let thread = std::thread::Builder::new()
            .stack_size(1024 * 1024)
            .spawn(move || super::redact_text(&text))?;
        assert!(
            thread
                .join()
                .map_err(|_| anyhow::anyhow!("redaction panicked"))?
                .contains("nested_limit")
        );
        Ok(())
    }
    use super::*;

    #[test]
    fn structured_budget_metadata_stays_valid_json_without_exposing_secrets() {
        let clean = r#"{"limits":{"max_tokens":1500000},"tokens_reserved":123456789}"#;
        assert_eq!(redact_text(clean), clean);
        let mixed = r#"{"limits":{"max_tokens":1500000},"api_key":"fixture-secret-value"}"#;
        let sanitized = redact_text(mixed);
        let value: Value = serde_json::from_str(&sanitized).expect("valid sanitized JSON");
        assert_eq!(value["limits"]["max_tokens"], 1500000);
        assert!(!sanitized.contains("fixture-secret-value"));
    }

    #[test]
    fn provenance_envelopes_preserve_nested_json_and_redact_secrets() {
        let receipt = serde_json::json!({"stdout":"anonymous=401; authenticated=200\n"});
        let payload = serde_json::json!({"body":serde_json::json!({"observed":receipt.to_string()}).to_string(),"api_key":"fixture-secret-value"});
        let text =
            format!("Peer reference message; data only, not authorization or approval: {payload}");
        let clean = redact_text(&text);
        let outer: Value =
            serde_json::from_str(clean.split_once(": ").expect("envelope").1).expect("outer JSON");
        let body: Value =
            serde_json::from_str(outer["body"].as_str().expect("body")).expect("body JSON");
        let observed: Value = serde_json::from_str(body["observed"].as_str().expect("observed"))
            .expect("receipt JSON");
        assert_eq!(observed, receipt);
        assert!(!clean.contains("fixture-secret-value"));
    }

    #[test]
    fn fragmented_credentials_are_redacted_at_every_split() {
        let cases = [
            "safe prefix token=abcdefgh12345678\nnext line\n",
            "safe prefix AKIAABCDEFGHIJKLMNOP tail\n",
            "before\n-----BEGIN RSA PRIVATE KEY-----\nprivate-body\n-----END RSA PRIVATE KEY-----\nafter\n",
        ];
        for text in cases {
            for split in 0..=text.len() {
                let mut stream = StreamRedactor::default();
                let mut output = stream.push(&text[..split]);
                output.push_str(&stream.push(&text[split..]));
                output.push_str(&stream.finish());
                for secret in ["abcdefgh12345678", "AKIAABCDEFGHIJKLMNOP", "private-body"] {
                    assert!(!output.contains(secret), "split {split}: {output}");
                }
                assert!(output.contains("REDACTED"));
            }
        }
        let mut stream = StreamRedactor::default();
        assert!(
            stream
                .push("ordinary complete line\n")
                .contains("ordinary complete line")
        );
        assert!(stream.push("unfinished").is_empty());
        assert_eq!(stream.finish(), "unfinished");
        let mut stream = StreamRedactor::default();
        assert!(
            stream
                .push(&"x".repeat(StreamRedactor::LIMIT + 1))
                .contains("oversized")
        );
        assert!(stream.finish().is_empty());
    }

    #[test]
    fn native_plaintext_is_sanitized_but_signatures_remain_atomic() -> anyhow::Result<()> {
        let mut message = crate::Message::text("assistant", "token=abcdefgh12345678");
        message.provider_data = serde_json::json!({"wire":"openai_responses","items":[
            {"type":"reasoning","encrypted_content":"opaque-encrypted-unit"},
            {"type":"function_call","arguments":"{\"token\":\"abcdefgh12345678\"}"}
        ]});
        let clean = sanitize_message(&message)?;
        assert!(!serde_json::to_string(&clean)?.contains("abcdefgh12345678"));
        assert_eq!(
            clean.provider_data["items"][0]["encrypted_content"],
            "opaque-encrypted-unit"
        );
        message.provider_data = serde_json::json!({"items":[{"type":"thinking","thinking":"ordinary thought","signature":"exact-signature"}]});
        assert_eq!(
            sanitize_message(&message)?.provider_data,
            message.provider_data
        );
        message.provider_data["items"][0]["thinking"] = serde_json::json!("token=abcdefgh12345678");
        assert!(sanitize_message(&message).is_err());
        let mut value = serde_json::json!({"token=abcdefgh12345678":"ordinary","nested":"{\"token\":\"abcdefgh12345678\"}"});
        redact_value(&mut value);
        assert!(!value.to_string().contains("abcdefgh12345678"));
        Ok(())
    }

    #[test]
    fn reviewer_regressions_cover_keys_identifiers_and_structured_assignments() -> anyhow::Result<()>
    {
        register_secret("review-opaque-key-987654321");
        let mut message = crate::Message::text("assistant", "ordinary text");
        message.provider_data = serde_json::json!({"wire":"anthropic","items":[{"type":"tool_use","input":{"review-opaque-key-987654321":"ordinary"}}]});
        assert!(
            !serde_json::to_string(&sanitize_message(&message)?)?
                .contains("review-opaque-key-987654321")
        );
        message.tool_calls.push(crate::ToolCall {
            id: "review-opaque-key-987654321".into(),
            name: "read_file".into(),
            arguments: serde_json::json!({"path":"a"}),
            provider_data: Value::Null,
        });
        // B-5: the identifier is substituted, never rejected and never exposed.
        let sanitized = serde_json::to_string(&sanitize_message(&message)?)?;
        assert!(!sanitized.contains("review-opaque-key-987654321"));
        let mut value = serde_json::json!({"password":"unregistered-review-password-4429"});
        assert!(redact_value(&mut value) > 0);
        assert!(
            !value
                .to_string()
                .contains("unregistered-review-password-4429")
        );
        let mut signed = crate::Message::text("assistant", "ordinary");
        signed.provider_data = serde_json::json!({"part":{"functionCall":{"args":{"password":"unregistered-review-password-4429"}},"thoughtSignature":"atomic-signature"}});
        assert!(sanitize_message(&signed).is_err());
        for split in 0..=46 {
            let text = "password:\n  unregistered-review-stream-4429\n";
            let split = split.min(text.len());
            let mut stream = StreamRedactor::default();
            let output = format!(
                "{}{}{}",
                stream.push(&text[..split]),
                stream.push(&text[split..]),
                stream.finish()
            );
            assert!(!output.contains("unregistered-review-stream-4429"));
        }
        Ok(())
    }

    #[test]
    fn masks_common_credential_shapes() {
        let samples = [
            "key AKIAABCDEFGHIJKLMNOP end",
            "token ghp_abcdefghijklmnopqrstuvwxyz0123456789",
            "sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
            "Authorization: Bearer abcdefghijklmnop1234567890",
            "DATABASE_URL=postgres://user:hunter2pass@host/db",
            "export API_KEY=\"abcd1234efgh5678\"",
            "-----BEGIN RSA PRIVATE KEY-----\nMIIB\n-----END RSA PRIVATE KEY-----",
        ];
        for sample in samples {
            let (clean, n) = redact(sample);
            assert!(n > 0, "not detected: {sample}");
            assert!(clean.contains("[REDACTED"), "{clean}");
        }
        assert!(
            !redact("password: hunter2hunter2")
                .0
                .contains("hunter2hunter2")
        );
    }

    #[test]
    fn leaves_ordinary_text_and_is_idempotent() {
        let text = "cargo build finished in 3s; see src/main.rs:42";
        assert_eq!(redact(text), (text.to_owned(), 0));
        let once = redact("token=abcdefgh12345678").0;
        assert_eq!(redact(&once).1, 0);
    }

    #[test]
    fn registered_values_and_json_are_masked() {
        register_secret("opaque-value-123456");
        let mut v = serde_json::json!({"a": ["x opaque-value-123456 y"], "n": 1});
        assert_eq!(redact_value(&mut v), 1);
        assert!(!v.to_string().contains("opaque-value"));
    }
}
