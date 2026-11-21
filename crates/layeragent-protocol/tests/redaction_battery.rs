//! Table-driven balance between false negatives (M-4: a credential reaches SQLite,
//! artifacts or the provider) and false positives (M-5: ordinary code is corrupted).
use anyhow::Result;
use layeragent_protocol::{
    Message, ToolCall,
    redact::{StreamRedactor, redact_text, redact_text_checked, redact_value, sanitize_message},
};
use serde_json::{Value, json};

/// (input, secret fragments that must not survive).
const MUST_MASK: &[(&str, &[&str])] = &[
    // URL userinfo.
    ("postgres://X:X@host/db", &["X:X"]),
    (
        "DATABASE_URL=postgres://app:p4/ss@db:5432/app",
        &["p4/ss", "p4"],
    ),
    ("redis://user:ab@cache", &[":ab@"]),
    ("redis://:onlypw@cache", &["onlypw"]),
    // Short values behind strong names.
    ("token=abc12", &["abc12"]),
    ("token=xyz", &["xyz"]),
    ("pass=hunter", &["hunter"]),
    ("pwd: s3cr", &["s3cr"]),
    ("key=AbC9xY12", &["AbC9xY12"]),
    ("sessionid=9f8e7d6c", &["9f8e7d6c"]),
    ("DB_PASS=hunterpw", &["hunterpw"]),
    ("MYSQL_PWD=topsecret", &["topsecret"]),
    ("SIGNING_KEY=k3y-material", &["k3y-material"]),
    ("ENCRYPTION_KEY=aes256material", &["aes256material"]),
    ("export PGPASSWORD=pgsecret1", &["pgsecret1"]),
    ("access_token=at-123456789", &["at-123456789"]),
    ("password=123456", &["123456"]),
    // Authorization with any scheme, Digest, cookies.
    ("Authorization: ApiKey abc123def", &["abc123def"]),
    (
        "authorization: CustomScheme opaque-value",
        &["opaque-value"],
    ),
    ("Authorization: Basic dXNlcjpwYXNz", &["dXNlcjpwYXNz"]),
    (
        "Authorization: Bearer abcdefghijklmnop1234567890",
        &["abcdefghijklmnop1234567890"],
    ),
    ("Authorization: Bearer shortone", &["shortone"]),
    (
        r#"Authorization: Digest username="admin", realm="x", nonce="n0nce", response="6629fae49393a05397450978507c4ef1""#,
        &["6629fae49393a05397450978507c4ef1", "n0nce"],
    ),
    (
        r#"response="6629fae49393a05397450978507c4ef1""#,
        &["6629fae49393a05397450978507c4ef1"],
    ),
    (
        "Cookie: sessionid=abc123; csrftoken=zzz999",
        &["abc123", "zzz999"],
    ),
    (
        "Set-Cookie: sid=s3cr3tv4l; Path=/; HttpOnly",
        &["s3cr3tv4l"],
    ),
    // Quoted values with spaces and tails after separators.
    (
        r#"password = "correct horse battery staple""#,
        &["correct horse", "staple"],
    ),
    (r#"{password: 'two words here'}"#, &["two words"]),
    ("password=ab;cd", &["ab;cd", ";cd"]),
    ("DB_PASS=ab&cd", &["&cd"]),
    ("password=first,second", &[",second"]),
    ("token=abc==", &["abc"]),
    // URL query.
    (
        "https://api.example.com/v1?key=abc&sig=def",
        &["key=abc", "sig=def"],
    ),
    (
        "https://s3.example.com/obj?X-Amz-Signature=deadbeef&x=1",
        &["deadbeef"],
    ),
    // Prefixed tokens.
    (
        "npm_abcdefghijklmnopqrstuvwxyz0123456789",
        &["npm_abcdefghijklmnopqrstuvwxyz0123456789"],
    ),
    (
        "glpat-abcdefghijklmnopqrst",
        &["glpat-abcdefghijklmnopqrst"],
    ),
    (
        "SG.abcdefghijklmnopqrstuv.abcdefghijklmnopqrstuvwxyz0123",
        &["SG.abcdefghijklmnopqrstuv"],
    ),
    (
        "ya29.a0AfH6SMBabcdefghijklmnop",
        &["a0AfH6SMBabcdefghijklmnop"],
    ),
    // YAML block and next-line values.
    (
        "db:\n  password: >\n    folded secret\n    second part\nnext: 1\n",
        &["folded secret", "second part"],
    ),
    (
        "password: |\n  literal-block-value\n",
        &["literal-block-value"],
    ),
    ("password:\n  next-line-value\n", &["next-line-value"]),
    // CLI credentials.
    ("curl -u admin:pw https://x", &[":pw "]),
    ("curl --user admin:s3cret https://x", &["s3cret"]),
    ("mysql -uroot -pPW db", &["-pPW"]),
    ("mysqldump -p'my pass' db", &["my pass"]),
    ("sshpass -p hunter2 ssh host", &["hunter2"]),
    // Already working: must stay working.
    (
        r#"{"password":"json-secret-value"}"#,
        &["json-secret-value"],
    ),
    (
        r#"{"outer":{"inner":{"api_key":"nested-secret-value"}}}"#,
        &["nested-secret-value"],
    ),
    (
        "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.c2lnbmF0dXJlLXZhbHVl",
        &["eyJzdWIiOiIxMjM0NSJ9"],
    ),
    (
        "AKIAABCDEFGHIJKLMNOP aws_secret_access_key=wJalrXUtnFEMIK7MDENGbPxRfiCY",
        &["AKIAABCDEFGHIJKLMNOP", "wJalrXUtnFEMIK7MDENGbPxRfiCY"],
    ),
    (
        "sk-ant-api03-abcdefghijklmnopqrstuvwxyz",
        &["abcdefghijklmnopqrstuvwxyz"],
    ),
    (
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789",
        &["ghp_abcdefghijklmnopqrstuvwxyz0123456789"],
    ),
    (
        "xoxb-1234567890-abcdefghij",
        &["xoxb-1234567890-abcdefghij"],
    ),
    (
        "sk_live_abcdefghijklmnop1234",
        &["sk_live_abcdefghijklmnop1234"],
    ),
    (
        "let api_key = \"literal-api-key-value\";",
        &["literal-api-key-value"],
    ),
    ("export API_KEY=\"abcd1234efgh5678\"", &["abcd1234efgh5678"]),
    ("password: hunter2hunter2", &["hunter2hunter2"]),
    ("client_secret: Zm9vYmFy", &["Zm9vYmFy"]),
    ("X-Auth-Token: tok-abc", &["tok-abc"]),
];

/// Ordinary code and prose that must reach the model byte-for-byte.
const MUST_KEEP: &[&str] = &[
    "let token = lexer.next_token();",
    "author: Shakespeare",
    "max_output_tokens: 16384000",
    "auth = OAuth2Session(client_id)",
    "fn new(token: &str, password: String) -> Self {",
    "pub struct Config { pub api_key: Option<String>, pub token: Token }",
    "def login(user: str, password: str = None):",
    "connect(user=user, password=password)",
    "password = os.environ[\"DB_PASSWORD\"]",
    "token = self.token",
    "export TOKEN=$GITHUB_TOKEN",
    "password: ${DB_PASSWORD}",
    "key: Content-Type",
    "const key = \"name\";",
    "if token == expected {",
    "session = requests.Session()",
    "PASS: test_parser_handles_unicode",
    "primary_key = True",
    "idempotency_key: mine",
    "public_key: ssh-ed25519",
    "eos_token: </s>",
    "PWD=/home/user/project",
    "http://localhost:8080/path?email=a@b.com",
    "https://example.com/docs/page",
    "cargo build finished in 3s; see src/main.rs:42",
    "max_tokens: 4096",
    "token_count: 12",
    "for (key, value) in map.iter() {",
    "let key = format!(\"{}\", id);",
    "credentials:\n  user: alice\n  role: admin\n",
    "function_signature: fn(u8) -> u8",
    "session_id: 3f1c2b7a-0d1e-4f5a-9b8c-7d6e5f4a3b2c",
    "git push -u origin main",
];

#[test]
fn false_negatives_are_masked() {
    let mut failures = Vec::new();
    for (input, secrets) in MUST_MASK {
        let clean = redact_text(input);
        if !clean.contains("[REDACTED") || secrets.iter().any(|s| clean.contains(s)) {
            failures.push(format!("{input:?} -> {clean:?}"));
        }
        // Masking is idempotent.
        assert_eq!(redact_text(&clean), clean, "not idempotent: {input:?}");
    }
    assert!(failures.is_empty(), "leaked:\n{}", failures.join("\n"));
}

#[test]
fn ordinary_code_and_prose_are_untouched() {
    let failures: Vec<_> = MUST_KEEP
        .iter()
        .filter_map(|input| {
            let clean = redact_text(input);
            (clean != *input).then(|| format!("{input:?} -> {clean:?}"))
        })
        .collect();
    assert!(failures.is_empty(), "corrupted:\n{}", failures.join("\n"));
}

#[test]
fn masking_replaces_only_the_value() {
    assert_eq!(
        redact_text("token=abc12 next"),
        "token=[REDACTED:assigned_secret] next"
    );
    assert_eq!(
        redact_text(r#"password = "a b c";"#),
        r#"password = "[REDACTED:assigned_secret]";"#
    );
    assert_eq!(
        redact_text("Authorization: ApiKey abc123def"),
        "Authorization: ApiKey [REDACTED:auth_header]"
    );
    assert_eq!(
        redact_text("url?a=1&token=t0k&b=2"),
        "url?a=1&token=[REDACTED:assigned_secret]&b=2"
    );
    assert_eq!(
        redact_text("f(token=abc)"),
        "f(token=[REDACTED:assigned_secret])"
    );
}

#[test]
fn mixed_lines_mask_secrets_hidden_behind_rejected_candidates() {
    for (input, secret) in [
        ("a=1,token=hidden1", "hidden1"),
        ("env: DB_PASS=hidden2", "hidden2"),
        ("command: --password=hidden3", "hidden3"),
        ("author: x token: hidden4", "hidden4"),
    ] {
        let clean = redact_text(input);
        assert!(!clean.contains(secret), "{input:?} -> {clean:?}");
    }
}

#[test]
fn operator_prompt_redaction_is_reported() {
    assert_eq!(
        redact_text_checked("let token = lexer.next_token();"),
        ("let token = lexer.next_token();".into(), false)
    );
    let (clean, changed) = redact_text_checked("use password=hunter2 please");
    assert!(changed);
    assert!(!clean.contains("hunter2"));
}

#[test]
fn structured_fields_follow_the_same_name_policy() {
    let mut value = json!({
        "pass": "hunter",
        "pwd": "s3cr",
        "key": "AbC9xY12",
        "sessionid": "9f8e7d6c",
        "signing_key": "material",
        "session_id": "3f1c2b7a-0d1e-4f5a-9b8c-7d6e5f4a3b2c",
        "idempotency_key": "mine",
        "signature": "provider-signature",
        "max_output_tokens": "16384000",
        "author": "Shakespeare",
        "key_name": "x",
    });
    redact_value(&mut value);
    let text = value.to_string();
    for secret in ["hunter", "s3cr", "AbC9xY12", "9f8e7d6c", "material"] {
        assert!(!text.contains(secret), "{secret} leaked: {text}");
    }
    for kept in [
        "3f1c2b7a-0d1e-4f5a-9b8c-7d6e5f4a3b2c",
        "mine",
        "provider-signature",
        "16384000",
        "Shakespeare",
    ] {
        assert!(text.contains(kept), "{kept} corrupted: {text}");
    }
}

#[test]
fn streamed_yaml_block_values_are_masked_at_every_split() {
    let text = "db:\n  password: >\n    folded secret\n    second part\nnext: visible\n";
    for split in 0..=text.len() {
        let mut stream = StreamRedactor::default();
        let output = format!(
            "{}{}{}",
            stream.push(&text[..split]),
            stream.push(&text[split..]),
            stream.finish()
        );
        assert!(!output.contains("folded"), "split {split}: {output}");
        assert!(!output.contains("second part"), "split {split}: {output}");
        assert!(output.contains("next: visible"), "split {split}: {output}");
    }
    let mut stream = StreamRedactor::default();
    let nested = "credentials:\n  user: alice\n";
    let output = format!("{}{}", stream.push(nested), stream.finish());
    assert_eq!(output, nested);
}

#[test]
fn secret_shaped_call_ids_are_substituted_and_stay_paired() -> Result<()> {
    let id = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let mut call = Message::text("assistant", "");
    call.tool_calls.push(ToolCall {
        id: id.into(),
        name: "read_file".into(),
        arguments: json!({"path": "a"}),
        provider_data: Value::Null,
    });
    call.provider_data =
        json!({"items":[{"type":"function_call","call_id":id,"name":"read_file"}]});
    let mut result = Message::text("tool", "contents");
    result.tool_call_id = Some(id.into());
    result.provider_data = json!({"type":"tool_result","tool_use_id":id});

    let call = sanitize_message(&call)?;
    let result = sanitize_message(&result)?;
    let substitute = call.tool_calls[0].id.clone();
    assert_ne!(substitute, id);
    assert!(substitute.starts_with("call_redacted_"));
    assert!(
        substitute
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
    );
    assert_eq!(result.tool_call_id.as_deref(), Some(substitute.as_str()));
    assert_eq!(
        call.provider_data["items"][0]["call_id"],
        substitute.as_str()
    );
    assert_eq!(result.provider_data["tool_use_id"], substitute.as_str());
    assert_eq!(call.tool_calls[0].name, "read_file");
    // Deterministic, and a clean id is untouched.
    assert_eq!(sanitize_message(&call)?.tool_calls[0].id, substitute);
    let mut plain = Message::text("tool", "ok");
    plain.tool_call_id = Some("toolu_01ABC".into());
    assert_eq!(
        sanitize_message(&plain)?.tool_call_id.as_deref(),
        Some("toolu_01ABC")
    );
    for message in [&call, &result] {
        assert!(!serde_json::to_string(message)?.contains(id));
    }
    Ok(())
}

#[test]
fn adversarial_inputs_stay_linear() {
    let started = std::time::Instant::now();
    for unit in [
        "a=",
        "a:",
        "x=1,",
        "token: ",
        "k=v&",
        "Cookie: a=",
        "curl -u a:",
    ] {
        let text = unit.repeat(200_000 / unit.len());
        let _ = redact_text(&text);
    }
    assert!(
        started.elapsed() < std::time::Duration::from_secs(20),
        "redaction is not linear: {:?}",
        started.elapsed()
    );
}

#[test]
fn block_scalars_keep_surrounding_yaml() {
    assert_eq!(
        redact_text("db:\n  password: >\n    folded secret\n    more\n  user: app\n"),
        "db:\n  password: >\n    [REDACTED:assigned_secret]\n  user: app\n"
    );
    assert_eq!(
        redact_text("postgres://X:X@host/db"),
        "postgres://[REDACTED:url_credentials]@host/db"
    );
}
