//! MCP OAuth: discovered authority, PKCE, resource binding and OS-owned credentials.
//! No business request is retried here. Refresh happens before MCP dispatch.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use futures_util::StreamExt;
use layeragent_config::{McpOAuth, McpServer};
use layeragent_protocol::{new_id, now_ms, redact::register_secret};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, net::IpAddr, time::Duration};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const BODY_LIMIT: usize = 256 * 1024;
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Discovery {
    pub resource: String,
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    pub registration_endpoint: Option<String>,
    pub scopes: Vec<String>,
    pub require_issuer: bool,
    pub client_metadata_supported: bool,
    pub token_auth_methods: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Token {
    access: String,
    refresh: Option<String>,
    expires_at: Option<i64>,
    scopes: Vec<String>,
}
#[derive(Serialize, Deserialize)]
struct Record {
    discovery: Discovery,
    client_id: String,
    token: Token,
}
fn endpoint(server: &McpServer) -> Result<&str> {
    server.validate_external()?;
    server.url.as_deref().context("OAuth requires HTTP MCP")
}
fn options(server: &McpServer) -> Result<&McpOAuth> {
    server
        .external
        .as_ref()
        .and_then(|e| e.oauth.as_ref())
        .context("MCP OAuth is not configured")
}
fn identity(name: &str, server: &McpServer) -> Result<String> {
    let e = server.external.as_ref().context("MCP grant required")?;
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(&(
        name,
        endpoint(server)?,
        &e.scope,
        &e.workspace,
        options(server)?,
    ))?)))
}
fn entry(id: &str) -> Result<keyring::Entry> {
    keyring::Entry::new("layeragent-mcp-oauth", id).context("OS credential store unavailable")
}
fn load(id: &str) -> Result<Option<Record>> {
    match entry(id)?.get_password() {
        Ok(raw) => {
            let record: Record =
                serde_json::from_str(&raw).context("invalid stored OAuth session; log in again")?;
            register(&record.token);
            Ok(Some(record))
        }
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(_) => bail!("cannot read MCP OAuth from OS credential store"),
    }
}
fn register(token: &Token) {
    register_secret(&token.access);
    if let Some(value) = &token.refresh {
        register_secret(value);
    }
}
fn save(id: &str, record: &Record) -> Result<()> {
    register(&record.token);
    entry(id)?
        .set_password(&serde_json::to_string(record)?)
        .map_err(|_| anyhow::anyhow!("cannot save MCP OAuth in OS credential store"))
}
fn clear(id: &str) -> Result<()> {
    match entry(id)?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => bail!("cannot remove MCP OAuth from OS credential store"),
    }
}
async fn lock(id: &str) -> Result<std::fs::File> {
    let dirs = directories::ProjectDirs::from("org", "LayerAgent", "LayerAgent")
        .context("user cache unavailable")?;
    let path = dirs.cache_dir().join("oauth-locks");
    layeragent_config::private_dir(&path)?;
    let path = path.join(id);
    ensure!(!path.is_symlink(), "OAuth lock must not be a symlink");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    for _ in 0..200 {
        match fs2::FileExt::try_lock_exclusive(&file) {
            Ok(()) => return Ok(file),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                tokio::time::sleep(Duration::from_millis(50)).await
            }
            Err(_) => bail!("cannot lock OAuth credentials"),
        }
    }
    bail!("another OAuth operation is in progress; try again")
}

/// Non-secret record of which credential identity each connection name last
/// stored, so a login with changed options can remove the entry it replaces.
fn index_dir() -> Result<std::path::PathBuf> {
    let dirs = directories::ProjectDirs::from("org", "LayerAgent", "LayerAgent")
        .context("user cache unavailable")?;
    let path = dirs.cache_dir().join("oauth-identities");
    layeragent_config::private_dir(&path)?;
    Ok(path)
}
fn index_file(dir: &std::path::Path, name: &str) -> Result<std::path::PathBuf> {
    let path = dir.join(hex::encode(Sha256::digest(name.as_bytes())));
    ensure!(
        !path.is_symlink(),
        "OAuth identity index must not be a symlink"
    );
    Ok(path)
}
fn indexed(dir: &std::path::Path, name: &str) -> Result<Option<String>> {
    let id = match std::fs::read_to_string(index_file(dir, name)?) {
        Ok(id) => id,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => bail!("cannot read the OAuth identity index"),
    };
    // Only a well-formed identity hash may ever be passed to the credential store.
    Ok((id.len() == 64 && id.bytes().all(|b| b.is_ascii_hexdigit())).then_some(id))
}
/// Records `id` as the current identity of `name` and removes the credential of
/// the identity it replaces. The index changes only after removal succeeds, so
/// a failed removal is retried by the next login.
fn retire_replaced(
    dir: &std::path::Path,
    name: &str,
    id: &str,
    clear: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    if let Some(previous) = indexed(dir, name)?
        && previous != id
    {
        clear(&previous)?;
    }
    let path = index_file(dir, name)?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, id)?;
    std::fs::rename(&temporary, &path)?;
    Ok(())
}
fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && a != 0
                && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && (b == 18 || b == 19))
                && !(a == 192 && b == 0)
        }
        IpAddr::V6(ip) => ip
            .to_ipv4_mapped()
            .map(|v| public_ip(IpAddr::V4(v)))
            .unwrap_or_else(|| {
                (ip.segments()[0] & 0xe000) == 0x2000
                    && ip.segments()[0..2] != [0x2001, 0xdb8]
                    && ip.segments()[0] != 0x2002
                    && ip.segments()[0..2] != [0x2001, 0]
            }),
    }
}
fn validate_url(raw: &str, base: &Url) -> Result<Url> {
    let url = Url::parse(raw).context("invalid OAuth endpoint URL")?;
    ensure!(
        url.username().is_empty()
            && url.password().is_none()
            && url.fragment().is_none()
            && url.query().is_none(),
        "OAuth endpoint credentials, query and fragments are forbidden"
    );
    let local = base.scheme() == "http"
        && base.host_str() == Some("127.0.0.1")
        && url.origin() == base.origin();
    ensure!(
        url.scheme() == "https" || local,
        "OAuth endpoints require HTTPS; loopback tests must stay on their explicit origin"
    );
    ensure!(url.host_str().is_some(), "OAuth endpoint host required");
    Ok(url)
}
/// Resolve and pin public IPs on every request. Never forward ambient proxies or
/// follow redirects; private network discovery is not a credential destination.
async fn http(url: &Url, base: &Url) -> Result<reqwest::Client> {
    validate_url(url.as_str(), base)?;
    let host = url.host_str().context("OAuth host required")?;
    let addresses: Vec<_> = tokio::time::timeout(
        Duration::from_secs(10),
        tokio::net::lookup_host((
            host,
            url.port_or_known_default().context("OAuth port required")?,
        )),
    )
    .await
    .context("OAuth DNS lookup timed out")?
    .context("OAuth DNS lookup failed")?
    .collect();
    let local = base.scheme() == "http"
        && base.host_str() == Some("127.0.0.1")
        && url.origin() == base.origin();
    ensure!(
        !addresses.is_empty() && (local || addresses.iter().all(|a| public_ip(a.ip()))),
        "OAuth endpoint resolves to a prohibited network"
    );
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(20))
        .resolve_to_addrs(host, &addresses)
        .build()?)
}
async fn body(response: reqwest::Response) -> Result<Value> {
    ensure!(
        response
            .content_length()
            .is_none_or(|n| n <= BODY_LIMIT as u64),
        "OAuth response exceeds byte limit"
    );
    let mut bytes = Vec::new();
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|_| anyhow::anyhow!("OAuth response interrupted"))?;
        ensure!(
            bytes.len().saturating_add(chunk.len()) <= BODY_LIMIT,
            "OAuth response exceeds byte limit"
        );
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid OAuth JSON response"))
}
async fn metadata(url: &str, base: &Url) -> Result<Option<Value>> {
    let url = validate_url(url, base)?;
    let response = http(&url, base)
        .await?
        .get(url)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("OAuth discovery request failed"))?;
    if matches!(response.status().as_u16(), 404 | 405) {
        return Ok(None);
    }
    ensure!(
        response.status().is_success(),
        "OAuth discovery endpoint rejected the request"
    );
    Ok(Some(body(response).await?))
}
fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect()
}
fn field(value: &Value, name: &str) -> Result<String> {
    value[name]
        .as_str()
        .map(str::to_owned)
        .with_context(|| format!("OAuth metadata missing {name}"))
}
// Only consume quoted challenge attributes. Never treat a malformed pointer as
// permission to use a guessed token endpoint.
fn challenge_field(header: &str, name: &str) -> Option<String> {
    let (scheme, attributes) = header.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let mut quoted = false;
    let mut escaped = false;
    let mut start = 0;
    let mut fields = Vec::new();
    for (i, c) in attributes.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => escaped = true,
            '"' => quoted = !quoted,
            ',' if !quoted => {
                fields.push(&attributes[start..i]);
                start = i + 1;
            }
            _ => {}
        }
    }
    if quoted || escaped {
        return None;
    }
    fields.push(&attributes[start..]);
    let mut found = None;
    for field in fields {
        let Some((key, value)) = field.trim().split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case(name) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        let value = value.trim().strip_prefix('"')?.strip_suffix('"')?;
        if value.contains(['\\', '\r', '\n', '"']) {
            return None;
        }
        found = Some(value.to_owned());
    }
    found
}
fn form_component(value: &str) -> String {
    let mut result = String::new();
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                result.push(byte as char)
            }
            b' ' => result.push('+'),
            _ => {
                result.push('%');
                result.push(char::from(b"0123456789ABCDEF"[(byte >> 4) as usize]));
                result.push(char::from(b"0123456789ABCDEF"[(byte & 15) as usize]));
            }
        }
    }
    result
}

pub async fn discover(server: &McpServer) -> Result<Discovery> {
    let base = Url::parse(endpoint(server)?)?;
    let client = http(&base, &base).await?;
    let response = client.post(base.clone()).header("Accept","application/json, text/event-stream")
        .json(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"LayerAgent","version":env!("CARGO_PKG_VERSION")}}}))
        .send().await.map_err(|_| anyhow::anyhow!("MCP authorization discovery failed"))?;
    let challenge = response
        .headers()
        .get(reqwest::header::WWW_AUTHENTICATE)
        .and_then(|h| h.to_str().ok())
        .unwrap_or("")
        .to_owned();
    let mut candidates = Vec::new();
    if let Some(url) = challenge_field(&challenge, "resource_metadata") {
        candidates.push(url);
    }
    let origin = base.origin().ascii_serialization();
    candidates.push(format!(
        "{origin}/.well-known/oauth-protected-resource{}",
        base.path()
    ));
    candidates.push(format!("{origin}/.well-known/oauth-protected-resource"));
    candidates.dedup();
    let mut protected = None;
    for candidate in candidates {
        if let Some(value) = metadata(&candidate, &base).await? {
            protected = Some(value);
            break;
        }
    }
    let protected =
        protected.context("server does not publish OAuth protected resource metadata")?;
    let resource = field(&protected, "resource")?;
    let resource_url = validate_url(&resource, &base)?;
    let resource_path = resource_url.path().trim_end_matches('/');
    ensure!(
        resource_url.origin() == base.origin()
            && (base.path().trim_end_matches('/') == resource_path
                || base.path().starts_with(&format!("{resource_path}/"))),
        "OAuth resource does not match configured MCP endpoint"
    );
    let issuers = strings(&protected["authorization_servers"]);
    ensure!(
        issuers.len() == 1,
        "OAuth requires exactly one advertised issuer; ambiguous authority is refused"
    );
    let issuer = &issuers[0];
    let issuer_url = validate_url(issuer, &base)?;
    let origin = issuer_url.origin().ascii_serialization();
    let path = issuer_url.path().trim_end_matches('/');
    let candidates = [
        format!("{origin}/.well-known/oauth-authorization-server{path}"),
        format!("{origin}/.well-known/openid-configuration{path}"),
        format!("{issuer}/.well-known/openid-configuration"),
    ];
    let mut authorization = None;
    for url in candidates {
        if let Some(value) = metadata(&url, &base).await? {
            authorization = Some(value);
            break;
        }
    }
    let auth = authorization.context("issuer does not publish OAuth/OIDC metadata")?;
    ensure!(
        auth["issuer"].as_str() == Some(issuer),
        "OAuth issuer mismatch"
    );
    ensure!(
        strings(&auth["code_challenge_methods_supported"])
            .iter()
            .any(|v| v == "S256"),
        "OAuth server must advertise PKCE S256"
    );
    ensure!(
        strings(&auth["response_types_supported"])
            .iter()
            .any(|v| v == "code"),
        "OAuth authorization code flow unavailable"
    );
    let authorization_endpoint = field(&auth, "authorization_endpoint")?;
    let token_endpoint = field(&auth, "token_endpoint")?;
    let registration_endpoint = auth["registration_endpoint"].as_str().map(str::to_owned);
    for url in std::iter::once(&authorization_endpoint)
        .chain(std::iter::once(&token_endpoint))
        .chain(registration_endpoint.as_ref())
    {
        validate_url(url, &base)?;
    }
    let scopes = challenge_field(&challenge, "scope")
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_else(|| strings(&protected["scopes_supported"]));
    Ok(Discovery {
        resource,
        issuer: issuer.clone(),
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        scopes,
        require_issuer: auth["authorization_response_iss_parameter_supported"] == true,
        client_metadata_supported: auth["client_id_metadata_document_supported"] == true,
        token_auth_methods: strings(&auth["token_endpoint_auth_methods_supported"]),
    })
}

fn client_secret(o: &McpOAuth) -> Result<Option<String>> {
    o.client_secret_env
        .as_deref()
        .map(|key| {
            let value = std::env::var(key)
                .context("OAuth client secret environment reference is not set")?;
            ensure!(!value.is_empty(), "OAuth client secret is empty");
            register_secret(&value);
            Ok(value)
        })
        .transpose()
}
fn parse_token(value: Value, previous: Option<&Token>, requested: &[String]) -> Result<Token> {
    ensure!(
        value["error"].is_null(),
        "OAuth token request rejected; log in again"
    );
    ensure!(
        value["token_type"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("bearer")),
        "OAuth token type must be Bearer"
    );
    let access = value["access_token"]
        .as_str()
        .context("OAuth access token missing")?
        .to_owned();
    ensure!(
        !access.is_empty() && access.len() <= 16384 && !access.chars().any(char::is_control),
        "invalid OAuth access token"
    );
    let refresh = value["refresh_token"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| previous.and_then(|p| p.refresh.clone()));
    ensure!(
        refresh
            .as_ref()
            .is_none_or(|v| !v.is_empty() && v.len() <= 16384),
        "invalid OAuth refresh token"
    );
    let expires_at = if value["expires_in"].is_null() {
        None
    } else {
        let secs = value["expires_in"]
            .as_u64()
            .context("invalid OAuth expiry")?;
        ensure!(secs > 0 && secs <= 10 * 365 * 86400, "invalid OAuth expiry");
        Some(now_ms().saturating_add((secs * 1000) as i64))
    };
    let scopes: Vec<String> = value["scope"]
        .as_str()
        .map(|s| s.split_whitespace().map(str::to_owned).collect())
        .unwrap_or_else(|| requested.to_vec());
    ensure!(
        scopes.iter().all(|scope| requested.contains(scope)),
        "OAuth server returned unrequested scopes"
    );
    let token = Token {
        access,
        refresh,
        expires_at,
        scopes,
    };
    register(&token);
    Ok(token)
}
async fn token_request(
    base: &Url,
    discovery: &Discovery,
    client_id: &str,
    secret: Option<&str>,
    mut fields: Vec<(&str, String)>,
) -> Result<Value> {
    let url = validate_url(&discovery.token_endpoint, base)?;
    fields.push(("resource", discovery.resource.clone()));
    fields.push(("client_id", client_id.into()));
    let mut request = http(&url, base)
        .await?
        .post(url)
        .header("Accept", "application/json");
    if let Some(secret) = secret {
        if discovery
            .token_auth_methods
            .iter()
            .any(|v| v == "client_secret_post")
        {
            fields.push(("client_secret", secret.into()));
        } else {
            request = request.basic_auth(form_component(client_id), Some(form_component(secret)));
        }
    }
    let response = request
        .form(&fields)
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("OAuth token transport failed; no automatic retry"))?;
    ensure!(
        !response.status().is_redirection(),
        "OAuth token redirect refused"
    );
    let status = response.status();
    let value = body(response).await?;
    ensure!(
        status.is_success() || value["error"] == "invalid_grant",
        "OAuth token request rejected"
    );
    Ok(value)
}

pub struct PendingLogin {
    pub authorization_url: String,
    listener: tokio::net::TcpListener,
    state: String,
    verifier: String,
    redirect: String,
    discovery: Discovery,
    client_id: String,
    pub scopes: Vec<String>,
    server: McpServer,
    name: String,
    id: String,
    _lock: std::fs::File,
}
pub async fn begin(name: &str, server: &McpServer) -> Result<PendingLogin> {
    let id = identity(name, server)?;
    let guard = lock(&id).await?;
    // Fail before browser authorization if the credential store is inaccessible.
    let _ = load(&id)?;
    let o = options(server)?;
    let base = Url::parse(endpoint(server)?)?;
    ensure!(
        (o.client_id.is_none() && o.client_secret_env.is_none()) || o.issuer.is_some(),
        "preregistered OAuth clients require an operator-pinned issuer"
    );
    let discovery = discover(server).await?;
    if let Some(issuer) = &o.issuer {
        ensure!(
            *issuer == discovery.issuer,
            "OAuth issuer differs from operator pin"
        );
    }
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", o.redirect_port))
        .await
        .context("OAuth callback port unavailable")?;
    let redirect = format!(
        "http://127.0.0.1:{}/callback",
        listener.local_addr()?.port()
    );
    // Only scopes explicitly selected by the operator may be requested.
    let scopes = o.scopes.clone();
    ensure!(
        scopes.len() <= 64
            && scopes.iter().all(|s| !s.is_empty()
                && s.len() <= 256
                && s.bytes()
                    .all(|c| (0x21..=0x7e).contains(&c) && c != b'"' && c != b'\\')),
        "OAuth scope list exceeds bounds or contains invalid scope tokens"
    );
    let client_id = if let Some(id) = &o.client_id {
        id.clone()
    } else if let Some(url) = &o.client_metadata_url {
        ensure!(
            discovery.client_metadata_supported,
            "issuer does not support client metadata documents"
        );
        let parsed = validate_url(url, &base)?;
        ensure!(
            parsed.scheme() == "https" && parsed.path() != "/",
            "client metadata must be an HTTPS document URL"
        );
        url.clone()
    } else {
        let url = discovery
            .registration_endpoint
            .as_deref()
            .context("issuer requires a registered OAuth client ID")?;
        let url = validate_url(url, &base)?;
        let response=http(&url,&base).await?.post(url).json(&json!({"client_name":"LayerAgent","redirect_uris":[redirect],"grant_types":["authorization_code","refresh_token"],"response_types":["code"],"token_endpoint_auth_method":"none","application_type":"native","scope":scopes.join(" ")}))
          .send().await.map_err(|_|anyhow::anyhow!("OAuth client registration failed"))?;
        ensure!(
            response.status().is_success(),
            "OAuth issuer rejected client registration"
        );
        let value = body(response).await?;
        ensure!(
            value["token_endpoint_auth_method"]
                .as_str()
                .unwrap_or("none")
                == "none",
            "dynamic client must support public-client authentication"
        );
        ensure!(
            strings(&value["redirect_uris"]).contains(&redirect),
            "registered callback does not match loopback listener"
        );
        field(&value, "client_id")?
    };
    let state = format!("{}{}", new_id(), new_id());
    let verifier = format!("{}{}", new_id(), new_id());
    register_secret(&verifier);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = Url::parse(&discovery.authorization_endpoint)?;
    url.query_pairs_mut().extend_pairs([
        ("response_type", "code"),
        ("client_id", &client_id),
        ("redirect_uri", &redirect),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("resource", &discovery.resource),
        ("scope", &scopes.join(" ")),
    ]);
    Ok(PendingLogin {
        authorization_url: url.to_string(),
        listener,
        state,
        verifier,
        redirect,
        discovery,
        client_id,
        scopes,
        server: server.clone(),
        name: name.to_string(),
        id,
        _lock: guard,
    })
}
fn callback(target: &str, expected_state: &str, discovery: &Discovery) -> Result<Option<String>> {
    ensure!(
        target.starts_with("/callback?") && !target.contains(['\r', '\n']),
        "invalid OAuth callback path"
    );
    let url = Url::parse(&format!("http://127.0.0.1{target}"))?;
    let mut params = BTreeMap::new();
    for (key, value) in url.query_pairs() {
        ensure!(
            params
                .insert(key.into_owned(), value.into_owned())
                .is_none(),
            "duplicate OAuth callback parameter"
        );
    }
    ensure!(
        params.get("state").map(String::as_str) == Some(expected_state),
        "OAuth callback state mismatch"
    );
    let issuer = params.get("iss");
    ensure!(
        !discovery.require_issuer || issuer.is_some(),
        "OAuth callback missing issuer"
    );
    ensure!(
        issuer.is_none_or(|v| v == &discovery.issuer),
        "OAuth callback issuer mismatch"
    );
    if params.contains_key("error") {
        return Ok(None);
    }
    let code = params
        .remove("code")
        .context("OAuth callback missing code")?;
    ensure!(
        !code.is_empty() && code.len() <= 16384,
        "invalid OAuth authorization code"
    );
    register_secret(&code);
    Ok(Some(code))
}
impl PendingLogin {
    pub async fn finish(self) -> Result<()> {
        tokio::time::timeout(Duration::from_secs(300), self.wait())
            .await
            .context("OAuth login expired; start again")?
    }
    async fn wait(self) -> Result<()> {
        let (mut socket, outcome) =
            next_callback(&self.listener, &self.state, &self.discovery).await?;
        let code = match outcome {
            None => {
                let _ = socket
                    .write_all(b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 0\r\n\r\n")
                    .await;
                bail!("OAuth authorization denied");
            }
            Some(code) => code,
        };
        let o = options(&self.server)?;
        let base = Url::parse(endpoint(&self.server)?)?;
        let secret = client_secret(o)?;
        let result = async {
            let value = token_request(
                &base,
                &self.discovery,
                &self.client_id,
                secret.as_deref(),
                vec![
                    ("grant_type", "authorization_code".into()),
                    ("code", code),
                    ("redirect_uri", self.redirect),
                    ("code_verifier", self.verifier),
                ],
            )
            .await?;
            let token = parse_token(value, None, &self.scopes)?;
            save(
                &self.id,
                &Record {
                    discovery: self.discovery,
                    client_id: self.client_id,
                    token,
                },
            )?;
            // The new identity is stored; the one it replaces would otherwise be
            // orphaned in the OS store, since its options are no longer known.
            retire_replaced(&index_dir()?, &self.name, &self.id, clear)
        }
        .await;
        let message = if result.is_ok() {
            "LayerAgent connected. You can close this tab."
        } else {
            "LayerAgent could not finish login. Return to the terminal."
        };
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain; charset=utf-8\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{message}",
            message.len()
        );
        let _ = socket.write_all(response.as_bytes()).await;
        result
    }
}
const CALLBACK_CONNECTIONS: usize = 32;
/// Accepts callback connections concurrently: each is read under its own deadline
/// in its own task, so idle or slow local clients cannot hold up the redirect.
/// At the cap the oldest pending reader is evicted, so a newly arriving browser
/// request is always read rather than queued behind idle connections.
async fn next_callback(
    listener: &tokio::net::TcpListener,
    state: &str,
    discovery: &Discovery,
) -> Result<(tokio::net::TcpStream, Option<String>)> {
    let port = listener.local_addr()?.port();
    let (tx, mut rx) = tokio::sync::mpsc::channel(CALLBACK_CONNECTIONS);
    // Dropping the set when a callback arrives aborts the remaining readers.
    let mut readers = tokio::task::JoinSet::new();
    let mut order = std::collections::VecDeque::<tokio::task::AbortHandle>::new();
    loop {
        tokio::select! {
            Some(outcome) = rx.recv() => return Ok(outcome),
            accepted = listener.accept() => {
                let (socket, peer) = accepted?;
                if !peer.ip().is_loopback() {
                    continue;
                }
                while readers.try_join_next().is_some() {}
                order.retain(|reader| !reader.is_finished());
                if order.len() >= CALLBACK_CONNECTIONS
                    && let Some(oldest) = order.pop_front()
                {
                    oldest.abort();
                }
                let (tx, state, discovery) = (tx.clone(), state.to_string(), discovery.clone());
                order.push_back(readers.spawn(async move {
                    if let Some(outcome) = read_callback(socket, port, &state, &discovery).await {
                        let _ = tx.send(outcome).await;
                    }
                }));
            }
        }
    }
}
/// One callback request: `None` when it is malformed or too slow.
async fn read_callback(
    mut socket: tokio::net::TcpStream,
    port: u16,
    state: &str,
    discovery: &Discovery,
) -> Option<(tokio::net::TcpStream, Option<String>)> {
    let mut bytes = Vec::new();
    let read = tokio::time::timeout(Duration::from_secs(3), async {
        let mut chunk = [0; 1024];
        while !bytes.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = socket.read(&mut chunk).await?;
            ensure!(
                n > 0 && bytes.len() + n <= 32768,
                "invalid callback request size"
            );
            bytes.extend_from_slice(&chunk[..n]);
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    if !matches!(read, Ok(Ok(()))) {
        return None;
    }
    let text = String::from_utf8_lossy(&bytes);
    let first = text.lines().next().unwrap_or_default();
    let mut parts = first.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let host = format!("127.0.0.1:{port}");
    let hosts: Vec<_> = text
        .lines()
        .filter_map(|l| l.split_once(':'))
        .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.trim())
        .collect();
    let result = if method == "GET" && hosts == [host.as_str()] {
        callback(target, state, discovery)
    } else {
        Err(anyhow::anyhow!("invalid callback request"))
    };
    match result {
        Ok(outcome) => Some((socket, outcome)),
        Err(_) => {
            let _ = socket
                .write_all(
                    b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                )
                .await;
            None
        }
    }
}
pub async fn credential(name: &str, server: &McpServer) -> Result<String> {
    let id = identity(name, server)?;
    let _guard = lock(&id).await?;
    let mut record = load(&id)?.context("MCP OAuth login required")?;
    let o = options(server)?;
    ensure!(
        (o.client_id.is_none() && o.client_secret_env.is_none())
            || o.issuer.as_ref() == Some(&record.discovery.issuer),
        "OAuth issuer pin missing or changed; authorize again"
    );
    if record
        .token
        .expires_at
        .is_some_and(|t| t <= now_ms() + 60_000)
    {
        let refresh = record
            .token
            .refresh
            .clone()
            .context("MCP OAuth expired; log in again")?;
        let secret = client_secret(options(server)?)?;
        let base = Url::parse(endpoint(server)?)?;
        let value = token_request(
            &base,
            &record.discovery,
            &record.client_id,
            secret.as_deref(),
            vec![
                ("grant_type", "refresh_token".into()),
                ("refresh_token", refresh),
                ("scope", record.token.scopes.join(" ")),
            ],
        )
        .await?;
        if value["error"] == "invalid_grant" {
            clear(&id)?;
            bail!("MCP OAuth refresh rejected; log in again");
        }
        record.token = parse_token(value, Some(&record.token), &record.token.scopes)?;
        save(&id, &record)?;
    }
    Ok(record.token.access)
}
pub async fn logout(name: &str, server: &McpServer) -> Result<()> {
    let id = identity(name, server)?;
    let _guard = lock(&id).await?;
    clear(&id)?;
    // A login made under earlier options is logged out too.
    let dir = index_dir()?;
    if let Some(previous) = indexed(&dir, name)? {
        clear(&previous)?;
        let _ = std::fs::remove_file(index_file(&dir, name)?);
    }
    Ok(())
}
pub async fn status(name: &str, server: &McpServer) -> Result<Value> {
    let id = identity(name, server)?;
    let _guard = lock(&id).await?;
    Ok(match load(&id)? {
        Some(r) => {
            json!({"authorized":true,"issuer":r.discovery.issuer,"expires_at":r.token.expires_at,"scopes":r.token.scopes})
        }
        None => json!({"authorized":false}),
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    fn discovery() -> Discovery {
        Discovery {
            resource: "https://mcp.example.test/mcp".into(),
            issuer: "https://auth.example.test/issuer".into(),
            authorization_endpoint: "https://auth.example.test/authorize".into(),
            token_endpoint: "https://auth.example.test/token".into(),
            registration_endpoint: None,
            scopes: vec!["read".into()],
            require_issuer: true,
            client_metadata_supported: false,
            token_auth_methods: vec![],
        }
    }
    #[tokio::test]
    async fn discovery_validates_authority_and_supports_oidc_fallback() -> Result<()> {
        use axum::{
            Json,
            extract::{OriginalUri, State},
            http::StatusCode,
            response::IntoResponse,
        };
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        };
        async fn serve(
            State((base, mode)): State<(String, Arc<AtomicUsize>)>,
            OriginalUri(uri): OriginalUri,
        ) -> axum::response::Response {
            let n = mode.load(Ordering::SeqCst);
            if uri.path() == "/mcp" {
                return (
                    StatusCode::UNAUTHORIZED,
                    [(
                        "www-authenticate",
                        format!("Bearer resource_metadata=\"{base}/protected\", scope=\"read\""),
                    )],
                    Json(json!({})),
                )
                    .into_response();
            }
            if uri.path() == "/protected" {
                return Json(json!({"resource":if n==3 {format!("{base}/other")} else {format!("{base}/mcp")},"authorization_servers":[format!("{base}/issuer")],"scopes_supported":["write"]})).into_response();
            }
            let oauth = uri.path() == "/.well-known/oauth-authorization-server/issuer" && n != 4;
            let oidc = uri.path() == "/issuer/.well-known/openid-configuration" && n == 4;
            if oauth || oidc {
                return Json(json!({"issuer":format!("{base}/{}",if n==1 {"wrong"} else {"issuer"}),"authorization_endpoint":format!("{base}/authorize"),"token_endpoint":format!("{base}/token"),"response_types_supported":["code"],"code_challenge_methods_supported":[if n==2 {"plain"} else {"S256"}]})).into_response();
            }
            StatusCode::NOT_FOUND.into_response()
        }
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let base = format!("http://{}", listener.local_addr()?);
        let mode = Arc::new(AtomicUsize::new(0));
        let app = axum::Router::new()
            .fallback(serve)
            .with_state((base.clone(), mode.clone()));
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let project = tempfile::tempdir()?;
        let server: McpServer = serde_json::from_value(
            json!({"url":format!("{base}/mcp"),"adapter":"trusted-http","external":{"scope":{"tenant":"default","principal":"owner"},"workspace":project.path(),"trust_remote_account":true}}),
        )?;
        assert_eq!(discover(&server).await?.scopes, vec!["read"]);
        for n in 1..=3 {
            mode.store(n, Ordering::SeqCst);
            assert!(discover(&server).await.is_err());
        }
        mode.store(4, Ordering::SeqCst);
        assert_eq!(discover(&server).await?.issuer, format!("{base}/issuer"));
        task.abort();
        Ok(())
    }
    #[test]
    fn challenge_attributes_and_basic_auth_use_protocol_encoding() {
        let header = r#"Bearer error_description="resource_metadata=\"https://wrong.example/metadata\", ignored", resource_metadata="https://right.example/metadata", scope="read write""#;
        assert_eq!(
            challenge_field(header, "resource_metadata").as_deref(),
            Some("https://right.example/metadata")
        );
        assert_eq!(
            challenge_field(header, "scope").as_deref(),
            Some("read write")
        );
        assert!(challenge_field(r#"Bearer scope="one", scope="two""#, "scope").is_none());
        assert_eq!(form_component("client:id+ secret"), "client%3Aid%2B+secret");
    }
    #[test]
    fn callbacks_bind_state_issuer_and_single_parameters() {
        let d = discovery();
        let good =
            "/callback?state=nonce&code=one-time&iss=https%3A%2F%2Fauth.example.test%2Fissuer";
        assert_eq!(
            callback(good, "nonce", &d).unwrap().as_deref(),
            Some("one-time")
        );
        for value in [
            good.replace("nonce", "wrong"),
            good.replace("auth.example.test", "evil.example.test"),
            format!("{good}&state=nonce"),
            "/callback?state=nonce&code=x".into(),
            "/different?state=nonce&code=x".into(),
            "/callback?state=nonce&error=access_denied&iss=https://evil.example.test".into(),
        ] {
            assert!(callback(&value, "nonce", &d).is_err());
        }
        let denied = good.replace("code=one-time", "error=access_denied");
        assert!(callback(&denied, "nonce", &d).unwrap().is_none());
        let mut legacy = d;
        legacy.require_issuer = false;
        assert!(callback("/callback?state=nonce&code=x", "nonce", &legacy).is_ok());
        assert!(
            callback(
                "/callback?state=nonce&code=x&iss=https://evil.example.test",
                "nonce",
                &legacy
            )
            .is_err()
        );
    }
    #[test]
    fn refresh_preserves_rotated_tokens_and_rejects_scope_escalation() {
        let scopes = vec!["read".into()];
        let old=parse_token(json!({"access_token":"fixture-access","refresh_token":"fixture-refresh","token_type":"Bearer","expires_in":1}),None,&scopes).unwrap();
        let new = parse_token(
            json!({"access_token":"fixture-new","token_type":"bearer","expires_in":3600}),
            Some(&old),
            &scopes,
        )
        .unwrap();
        assert_eq!(new.refresh.as_deref(), Some("fixture-refresh"));
        for value in [
            json!({"access_token":"x","token_type":"MAC"}),
            json!({"access_token":"x","token_type":"Bearer","expires_in":-1}),
            json!({"access_token":"x","token_type":"Bearer","scope":"write"}),
            json!({"error":"invalid_grant","error_description":"never expose this"}),
        ] {
            assert!(parse_token(value, None, &scopes).is_err());
        }
    }
    #[test]
    fn endpoints_and_private_networks_are_rejected() {
        let base = Url::parse("https://mcp.example.test/mcp").unwrap();
        for url in [
            "http://auth.example.test/token",
            "https://user:pass@auth.example.test/token",
            "https://auth.example.test/token?secret=value",
            "https://auth.example.test/token#frag",
        ] {
            assert!(validate_url(url, &base).is_err());
        }
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.169.254",
            "100.100.100.200",
            "192.168.1.1",
            "::1",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
        ] {
            assert!(!public_ip(ip.parse().unwrap()), "{ip}");
        }
        assert!(public_ip("1.1.1.1".parse().unwrap()));
        let local = Url::parse("http://127.0.0.1:8912/mcp").unwrap();
        assert!(validate_url("http://127.0.0.1:8912/token", &local).is_ok());
        assert!(validate_url("http://127.0.0.1:8913/token", &local).is_err());
    }
    #[test]
    fn credential_identity_changes_with_endpoint_scope_and_client() -> Result<()> {
        let root = tempfile::tempdir()?;
        let mut server: McpServer = serde_json::from_value(
            json!({"url":"https://mcp.example.test/mcp","adapter":"trusted-http","external":{"scope":{"tenant":"default","principal":"owner"},"workspace":root.path(),"trust_remote_account":true,"oauth":{"client_id":"first"}}}),
        )?;
        let original = identity("test", &server)?;
        server
            .external
            .as_mut()
            .unwrap()
            .oauth
            .as_mut()
            .unwrap()
            .client_id = Some("other".into());
        assert_ne!(original, identity("test", &server)?);
        server.external.as_mut().unwrap().scope.principal = "another".into();
        assert_ne!(original, identity("test", &server)?);
        Ok(())
    }
    #[test]
    fn replaced_login_identity_is_removed_from_the_credential_store() -> Result<()> {
        // A recording double stands in for the OS credential store.
        let dir = tempfile::tempdir()?;
        let (first, second) = ("a".repeat(64), "b".repeat(64));
        let removed = std::cell::RefCell::new(Vec::<String>::new());
        let record = |id: &str| {
            removed.borrow_mut().push(id.to_string());
            Ok(())
        };
        retire_replaced(dir.path(), "github", &first, record)?;
        assert!(removed.borrow().is_empty(), "nothing replaced yet");
        retire_replaced(dir.path(), "github", &first, record)?;
        assert!(removed.borrow().is_empty(), "same identity is kept");
        retire_replaced(dir.path(), "github", &second, record)?;
        assert_eq!(*removed.borrow(), vec![first.clone()]);
        retire_replaced(dir.path(), "other", &first, record)?;
        assert_eq!(removed.borrow().len(), 1, "names are indexed separately");
        assert!(retire_replaced(dir.path(), "github", &first, |_| bail!("store locked")).is_err());
        assert_eq!(indexed(dir.path(), "github")?, Some(second));
        // A tampered index is never handed to the credential store.
        std::fs::write(index_file(dir.path(), "github")?, "../../other-service")?;
        assert_eq!(indexed(dir.path(), "github")?, None);
        Ok(())
    }
    #[tokio::test]
    async fn idle_local_connections_do_not_delay_the_oauth_callback() -> Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let discovery = discovery();
        let mut idle = Vec::new();
        for _ in 0..40 {
            idle.push(tokio::net::TcpStream::connect(address).await?);
        }
        let started = std::time::Instant::now();
        let waiter = tokio::spawn(async move {
            next_callback(&listener, "expected-state", &discovery)
                .await
                .map(|(_, code)| code)
        });
        let mut browser = tokio::net::TcpStream::connect(address).await?;
        browser
            .write_all(
                format!(
                    "GET /callback?state=expected-state&code=fixture-code&iss=https%3A%2F%2Fauth.example.test%2Fissuer HTTP/1.1\r\nHost: {address}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await?;
        let code = tokio::time::timeout(Duration::from_secs(10), waiter).await???;
        assert_eq!(code.as_deref(), Some("fixture-code"));
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "callback waited {:?}",
            started.elapsed()
        );
        Ok(())
    }
}
