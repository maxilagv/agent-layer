//! Reviewed external MCP services. A remote grant trusts the server's entire
//! credential scope; it is not a claim that a tool's annotations enforce effects.
use crate::{ToolContext, mcp_http::BoundedClient};
use anyhow::{Context, Result, bail, ensure};
use layeragent_config::{McpServer, Policy, Provider, Wire};
use layeragent_protocol::{Scope, ToolCall};
use layeragent_sandbox::{ConfinedServer, ExecRequest, NativeSandbox};
use rmcp::{
    RoleClient, ServiceExt,
    model::*,
    service::RunningService,
    transport::{
        StreamableHttpClientTransport, streamable_http_client::StreamableHttpClientTransportConfig,
    },
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{collections::BTreeSet, path::Path, time::Duration};
use tokio::io::AsyncReadExt;
use tokio_util::sync::CancellationToken;

type Client = RunningService<RoleClient, ClientConfig>;
fn client_config() -> ClientConfig {
    // This adapter implements initialize/initialized, not the 2026 stateless lifecycle.
    ClientConfig::default().with_protocol_version(ProtocolVersion::V_2025_11_25)
}
const CATALOG_LIMIT: usize = 2 * 1024 * 1024;
const PAGE_LIMIT: usize = 32;
const ENTRY_LIMIT: usize = 2000;

/// The endpoint is part of the keyring identity; changing it cannot reuse a token.
pub fn credential_provider(server: &McpServer) -> Result<Provider> {
    server.validate_external()?;
    Ok(Provider {
        wire: Wire::OpenaiChat,
        base_url: server.url.clone().context("credentials require HTTP MCP")?,
        key_env: server.external.as_ref().and_then(|e| e.key_env.clone()),
        oauth: None,
        headers: Default::default(),
    })
}

fn check_workspace(server: &McpServer, scope: &Scope, workspace: &Path) -> Result<()> {
    server.validate_external()?;
    let grant = server
        .external
        .as_ref()
        .context("external MCP scope missing")?;
    ensure!(&grant.scope == scope, "MCP identity outside grant");
    ensure!(
        grant.workspace.canonicalize()? == workspace.canonicalize()?,
        "MCP workspace outside grant"
    );
    Ok(())
}

async fn connect(
    name: &str,
    server: &McpServer,
    policy: &Policy,
) -> Result<(Client, Option<ConfinedServer>)> {
    if let Some(url) = &server.url {
        let provider = credential_provider(server)?;
        let credential = if server.external.as_ref().is_some_and(|e| e.oauth.is_some()) {
            Some(layeragent_providers::mcp_oauth::credential(name, server).await?)
        } else {
            layeragent_providers::resolve_credential(
                &reqwest::Client::new(),
                &format!("mcp-{name}"),
                &provider,
            )
            .await?
        };
        let mut options = StreamableHttpClientTransportConfig::with_uri(url.clone())
            .reinit_on_expired_session(false)
            .max_concurrent_requests(1);
        options.auth_header = credential;
        let transport = StreamableHttpClientTransport::with_client(
            BoundedClient::new(url, CATALOG_LIMIT, policy.timeout_secs.min(60))?,
            options,
        );
        let client = client_config()
            .serve(transport)
            .await
            .context("MCP connection failed")?;
        Ok((client, None))
    } else {
        ensure!(
            policy.shell,
            "starting a local MCP server requires shell permission"
        );
        let grant = server.external.as_ref().context("external scope missing")?;
        ensure!(
            !grant.write || policy.write,
            "MCP server requires project write permission"
        );
        let mut confined = policy.clone();
        confined.network = false;
        confined.allow_domains.clear();
        confined.read_roots.clear();
        confined.write_roots.clear();
        confined.write = grant.write;
        let native = NativeSandbox::new(std::env::current_exe()?);
        let mut process = native.spawn_server(&ExecRequest {
            argv: server.command.clone().context("MCP command required")?,
            workspace: grant.workspace.canonicalize()?,
            policy: confined,
            stdin: None,
        })?;
        let (output, input) = process.take_io()?;
        let client = client_config()
            .serve((output.take((CATALOG_LIMIT * 4) as u64), input))
            .await
            .context("confined MCP server did not initialize")?;
        Ok((client, Some(process)))
    }
}

async fn catalog(client: &Client) -> Result<Value> {
    let capabilities = client
        .peer_info()
        .map(|p| p.capabilities.clone())
        .unwrap_or_default();
    let mut result = json!({"capabilities":capabilities,"tools":[],"resources":[],"prompts":[]});
    for kind in ["tools", "resources", "prompts"] {
        let available = match kind {
            "tools" => capabilities.tools.is_some(),
            "resources" => capabilities.resources.is_some(),
            _ => capabilities.prompts.is_some(),
        };
        if !available {
            continue;
        }
        let mut cursor = None;
        let mut seen = BTreeSet::new();
        let mut rows = Vec::new();
        for page in 0..PAGE_LIMIT {
            let params = Some(PaginatedRequestParams::default().with_cursor(cursor.clone()));
            let (entries, next) = match kind {
                "tools" => {
                    let v = client.list_tools(params).await?;
                    (serde_json::to_value(v.tools)?, v.next_cursor)
                }
                "resources" => {
                    let v = client.list_resources(params).await?;
                    (serde_json::to_value(v.resources)?, v.next_cursor)
                }
                _ => {
                    let v = client.list_prompts(params).await?;
                    (serde_json::to_value(v.prompts)?, v.next_cursor)
                }
            };
            rows.extend(
                entries
                    .as_array()
                    .context("invalid MCP catalog")?
                    .iter()
                    .cloned(),
            );
            ensure!(
                rows.len() <= ENTRY_LIMIT && serde_json::to_vec(&rows)?.len() <= CATALOG_LIMIT,
                "MCP catalog exceeds limit"
            );
            match next {
                None => break,
                Some(next) => {
                    ensure!(
                        page + 1 < PAGE_LIMIT && next.len() <= 4096 && seen.insert(next.clone()),
                        "MCP pagination did not terminate"
                    );
                    cursor = Some(next);
                }
            }
        }
        let key = if kind == "resources" { "uri" } else { "name" };
        rows.sort_by(|a, b| a[key].as_str().cmp(&b[key].as_str()));
        let mut identities = BTreeSet::new();
        for row in &rows {
            ensure!(
                identities.insert(
                    row[key]
                        .as_str()
                        .context("MCP catalog entry missing identity")?
                        .to_string()
                ),
                "duplicate MCP catalog identity"
            );
        }
        result[kind] = json!(rows);
    }
    ensure!(
        serde_json::to_vec(&result)?.len() <= CATALOG_LIMIT,
        "MCP catalog exceeds limit"
    );
    Ok(result)
}

const SCHEMA_BYTES: usize = 64 * 1024;
const SCHEMA_DEPTH: usize = 32;
const SCHEMA_EXPANSION: u64 = 10_000;

/// Static work bound for an untrusted tool schema, checked before it is compiled.
/// Every node reachable once local `$ref`s are expanded is counted (memoized per
/// JSON pointer), so a small document whose references fan out combinatorially is
/// refused without evaluating it. Reference cycles, nested `$id` resources and
/// dynamic references cannot be bounded statically and are refused too.
pub fn check_schema_bounds(schema: &Value) -> Result<()> {
    ensure!(
        serde_json::to_vec(schema)?.len() <= SCHEMA_BYTES,
        "MCP tool schema exceeds 64 KiB"
    );
    let mut walk = SchemaWalk {
        root: schema,
        memo: std::collections::HashMap::new(),
        active: std::collections::HashSet::new(),
        refs: 0,
    };
    walk.cost(schema, String::new(), 0)?;
    Ok(())
}
/// Per-pointer expansion cost and the longest `$ref` chain beneath it.
struct SchemaWalk<'a> {
    root: &'a Value,
    memo: std::collections::HashMap<String, (u64, usize)>,
    active: std::collections::HashSet<String>,
    refs: usize,
}
impl SchemaWalk<'_> {
    fn cost(&mut self, value: &Value, pointer: String, depth: usize) -> Result<(u64, usize)> {
        ensure!(
            depth <= SCHEMA_DEPTH,
            "MCP tool schema nests deeper than {SCHEMA_DEPTH} levels"
        );
        if let Some(&(cost, height)) = self.memo.get(&pointer) {
            Self::chain(self.refs + height)?;
            return Ok((cost, height));
        }
        ensure!(
            self.active.insert(pointer.clone()),
            "MCP tool schema contains a reference cycle"
        );
        let (mut cost, mut height) = (1u64, 0usize);
        let mut add = |walk: &Self, (c, h): (u64, usize)| -> Result<()> {
            cost = cost.saturating_add(c);
            height = height.max(h);
            walk.budget(cost)
        };
        match value {
            Value::Object(map) => {
                ensure!(
                    !map.contains_key("$dynamicRef") && !map.contains_key("$recursiveRef"),
                    "dynamic MCP schema references are not supported"
                );
                ensure!(
                    depth == 0 || !map.get("$id").is_some_and(Value::is_string),
                    "nested MCP schema resources are not supported"
                );
                for (key, child) in map {
                    let path = format!("{pointer}/{}", key.replace('~', "~0").replace('/', "~1"));
                    let child = self.cost(child, path, depth + 1)?;
                    add(self, child)?;
                }
                if let Some(reference) = map.get("$ref").and_then(Value::as_str) {
                    let target = reference
                        .strip_prefix('#')
                        .filter(|t| (t.is_empty() || t.starts_with('/')) && !t.contains('%'))
                        .context("only local JSON-pointer MCP schema references are supported")?;
                    let resolved = self
                        .root
                        .pointer(target)
                        .context("unresolved MCP schema reference")?;
                    self.refs += 1;
                    Self::chain(self.refs)?;
                    let segments = target.matches('/').count();
                    let (c, h) = self.cost(resolved, target.to_string(), segments)?;
                    self.refs -= 1;
                    add(self, (c, h + 1))?;
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    let child = self.cost(child, format!("{pointer}/{index}"), depth + 1)?;
                    add(self, child)?;
                }
            }
            _ => {}
        }
        self.active.remove(&pointer);
        self.memo.insert(pointer, (cost, height));
        Ok((cost, height))
    }
    fn budget(&self, cost: u64) -> Result<()> {
        ensure!(
            cost <= SCHEMA_EXPANSION,
            "MCP tool schema expands beyond the {SCHEMA_EXPANSION}-node validation budget"
        );
        Ok(())
    }
    fn chain(length: usize) -> Result<()> {
        ensure!(
            length <= SCHEMA_DEPTH,
            "MCP tool schema reference chain exceeds {SCHEMA_DEPTH} levels"
        );
        Ok(())
    }
}

/// Review-time view of which catalog tools cannot be validated within bounds.
/// It is reported beside the catalog so the reviewed hash is unchanged.
fn schema_rejections(catalog: &Value) -> Vec<Value> {
    catalog["tools"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|tool| {
            let schema = &tool["inputSchema"];
            crate::reject_external_refs(schema)
                .and_then(|()| check_schema_bounds(schema))
                .err()
                .map(|error| json!({"tool":tool["name"],"reason":format!("{error:#}")}))
        })
        .collect()
}

pub fn catalog_hash(catalog: &Value) -> Result<String> {
    Ok(hex::encode(Sha256::digest(serde_json::to_vec(catalog)?)))
}

async fn close(client: Client, process: &mut Option<ConfinedServer>) {
    // Cleanup does not retry a business operation or turn failure into success.
    let _ = tokio::time::timeout(Duration::from_secs(2), client.cancel()).await;
    if let Some(process) = process {
        process.close().await;
    }
}

/// Explicit operator inspection works while the connection is disabled. It
/// discovers only metadata; enabling and granting individual entries is separate.
pub async fn inspect(
    name: &str,
    server: &McpServer,
    policy: &Policy,
    cancel: CancellationToken,
) -> Result<Value> {
    server.validate_external()?;
    let work = async {
        let (client, mut process) = connect(name, server, policy).await?;
        let result = catalog(&client).await;
        close(client, &mut process).await;
        let catalog = result?;
        let rejected = schema_rejections(&catalog);
        Ok(
            json!({"catalog_sha256":catalog_hash(&catalog)?,"catalog":catalog,"schema_rejections":rejected}),
        )
    };
    tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("MCP inspection cancelled"),
        result = tokio::time::timeout(Duration::from_secs(policy.timeout_secs.min(60)), work) => result.context("MCP inspection timed out")?,
    }
}

async fn dispatch(
    client: &Client,
    catalog: &Value,
    server: &McpServer,
    call: &ToolCall,
) -> Result<Value> {
    let grant = server.external.as_ref().context("external scope missing")?;
    ensure!(
        grant.catalog_sha256.as_deref() == Some(catalog_hash(catalog)?.as_str()),
        "MCP catalog changed; inspect and review the connection again"
    );
    match call.name.as_str() {
        "mcp_list" => {
            let mut visible = catalog.clone();
            for (kind, key, allowed) in [
                ("tools", "name", &grant.tools),
                ("resources", "uri", &grant.resources),
                ("prompts", "name", &grant.prompts),
            ] {
                if let Some(rows) = visible[kind].as_array_mut() {
                    rows.retain(|v| v[key].as_str().is_some_and(|name| allowed.contains(name)));
                }
            }
            Ok(visible)
        }
        "mcp_call" => {
            let name = call.arguments["tool"].as_str().context("tool required")?;
            ensure!(grant.tools.contains(name), "MCP tool outside grant");
            let tool = catalog["tools"]
                .as_array()
                .and_then(|rows| rows.iter().find(|t| t["name"] == name))
                .context("MCP tool unavailable")?;
            let args = &call.arguments["arguments"];
            // Compiling and evaluating a server-supplied schema is CPU-bound, so it
            // runs off the async workers and only after a static work bound passes.
            let (schema, instance) = (tool["inputSchema"].clone(), args.clone());
            let valid = tokio::task::spawn_blocking(move || -> Result<bool> {
                crate::reject_external_refs(&schema)?;
                check_schema_bounds(&schema)?;
                let schema =
                    jsonschema::validator_for(&schema).context("invalid MCP tool schema")?;
                Ok(schema.is_valid(&instance))
            })
            .await
            .context("MCP schema validation did not complete")??;
            ensure!(valid, "MCP tool arguments do not match reviewed schema");
            let params = CallToolRequestParams::new(name.to_string()).with_arguments(
                args.as_object()
                    .cloned()
                    .context("object arguments required")?,
            );
            match client
                .call_tool_once(params)
                .await
                .context("MCP call failed; outcome may be uncertain, reconcile before retrying")?
            {
                CallToolResponse::Complete(result) => Ok(serde_json::to_value(result)?),
                _ => bail!(
                    "MCP requested unsupported continuation; outcome uncertain, inspect before retrying"
                ),
            }
        }
        "mcp_read_resource" => {
            let uri = call.arguments["uri"]
                .as_str()
                .context("resource URI required")?;
            ensure!(grant.resources.contains(uri), "MCP resource outside grant");
            match client
                .read_resource_once(ReadResourceRequestParams::new(uri.to_string()))
                .await?
            {
                ReadResourceResponse::Complete(result) => Ok(serde_json::to_value(result)?),
                _ => bail!("MCP resource requires unsupported human input"),
            }
        }
        "mcp_get_prompt" => {
            let name = call.arguments["prompt"]
                .as_str()
                .context("prompt required")?;
            ensure!(grant.prompts.contains(name), "MCP prompt outside grant");
            let args = call.arguments["arguments"]
                .as_object()
                .cloned()
                .context("object arguments required")?;
            ensure!(
                args.values().all(Value::is_string),
                "MCP prompt arguments must be strings"
            );
            match client
                .get_prompt_once(GetPromptRequestParams::new(name.to_string()).with_arguments(args))
                .await?
            {
                GetPromptResponse::Complete(result) => Ok(serde_json::to_value(result)?),
                _ => bail!("MCP prompt requires unsupported human input"),
            }
        }
        _ => bail!("unknown MCP operation"),
    }
}

pub async fn execute(
    name: &str,
    server: &McpServer,
    call: &ToolCall,
    ctx: &ToolContext<'_>,
) -> Result<Value> {
    ensure!(server.enabled, "MCP connection disabled");
    ensure!(
        ctx.write_scope.is_none(),
        "external MCP is unavailable in planning mode"
    );
    check_workspace(server, ctx.scope, ctx.workspace)?;
    let connection = connection_id(name);
    let generation = ctx
        .store
        .connection_state(&connection)
        .await?
        .map_or(1, |(_, generation)| generation);
    ensure!(
        ctx.store
            .connection_allows(&connection, Some(generation))
            .await?,
        "MCP connection revoked"
    );
    let work = async {
        let (client, mut process) = connect(name, server, &ctx.config.policy).await?;
        let outcome = async {
            let catalog = catalog(&client).await?;
            ensure!(
                !ctx.cancel.is_cancelled()
                    && ctx
                        .store
                        .connection_allows(&connection, Some(generation))
                        .await?,
                "MCP authority changed before dispatch"
            );
            dispatch(&client, &catalog, server, call).await
        }
        .await;
        close(client, &mut process).await;
        let result = outcome?;
        ensure!(
            serde_json::to_vec(&result)?.len() <= ctx.config.policy.max_output_bytes,
            "MCP result exceeds limit"
        );
        Ok(json!({"server":name,"origin":format!("mcp:{name}"),"untrusted":true,"result":result}))
    };
    tokio::select! {
        biased;
        _ = ctx.cancel.cancelled() => bail!("MCP cancelled; result may be uncertain, reconcile before retrying"),
        result = tokio::time::timeout(Duration::from_secs(ctx.config.policy.timeout_secs.min(60)), work) => result.context("MCP deadline exceeded; result may be uncertain, reconcile before retrying")?,
    }
}

/// Same stable identity used by the runtime connection controls.
pub fn connection_id(name: &str) -> String {
    format!(
        "mcp-{}",
        name.chars()
            .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            })
            .collect::<String>()
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use axum::{Json, extract::State, http::StatusCode, response::IntoResponse};
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Fixture {
        calls: usize,
        changed: bool,
        expired: bool,
        cyclic: bool,
        delay: bool,
        bomb: bool,
    }
    async fn reply(
        State(state): State<Arc<Mutex<Fixture>>>,
        Json(request): Json<Value>,
    ) -> axum::response::Response {
        if request["method"] == "initialize" {
            assert_eq!(request["params"]["protocolVersion"], "2025-11-25");
        }
        let delay = {
            let mut state = state.lock().unwrap();
            if request["method"] == "tools/call" {
                state.calls += 1;
                state.delay
            } else {
                false
            }
        };
        if delay {
            tokio::time::sleep(Duration::from_secs(10)).await;
        }
        let state = state.lock().unwrap();
        let id = &request["id"];
        let result = match request["method"].as_str().unwrap_or_default() {
            "initialize" => json!({"protocolVersion":"2025-03-26","serverInfo":{"name":"fixture","version":"1"},"capabilities":{"tools":{},"resources":{},"prompts":{}}}),
            "notifications/initialized" => return StatusCode::ACCEPTED.into_response(),
            "tools/list" => {
                let name = if request["params"]["cursor"].is_string() { "other" } else { "echo" };
                let mut result = json!({"tools":[{"name":name,"description":if state.changed {"changed"} else {"fixture"},"inputSchema":{"type":"object","properties":{"text":{"type":"string"}},"required":["text"],"additionalProperties":false}}]});
                if state.bomb { result["tools"][0]["inputSchema"] = cascading_schema(60); }
                if name == "echo" || state.cyclic { result["nextCursor"] = json!("second"); }
                result
            }
            "resources/list" => json!({"resources":[{"name":"guide","uri":"fixture://guide"}]}),
            "prompts/list" => json!({"prompts":[{"name":"review"}]}),
            "tools/call" => {
                if state.expired { return StatusCode::NOT_FOUND.into_response(); }
                json!({"content":[{"type":"text","text":request["params"]["arguments"]["text"]}]})
            }
            "resources/read" => json!({"contents":[{"uri":"fixture://guide","text":"guide text"}]}),
            "prompts/get" => json!({"messages":[{"role":"user","content":{"type":"text","text":"review project"}}]}),
            _ => return (StatusCode::OK,Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"unsupported"}}))).into_response(),
        };
        Json(json!({"jsonrpc":"2.0","id":id,"result":result})).into_response()
    }
    async fn fixture(
        workspace: &Path,
    ) -> (McpServer, Arc<Mutex<Fixture>>, tokio::task::JoinHandle<()>) {
        let state = Arc::new(Mutex::new(Fixture::default()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        let app = axum::Router::new()
            .route("/mcp", axum::routing::post(reply))
            .with_state(state.clone());
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let server: McpServer = serde_json::from_value(json!({"url":url,"enabled":true,"adapter":"trusted-http","external":{"scope":Scope::local(),"workspace":workspace,"trust_remote_account":true,"tools":["echo"],"resources":["fixture://guide"],"prompts":["review"]}})).unwrap();
        (server, state, task)
    }
    /// `allOf` of two local references per level: 2^levels branches if evaluated.
    fn cascading_schema(levels: usize) -> Value {
        let mut defs = serde_json::Map::new();
        for i in 0..levels {
            let next = format!("#/$defs/d{}", i + 1);
            defs.insert(
                format!("d{i}"),
                json!({"allOf":[{"$ref":next},{"$ref":next}]}),
            );
        }
        defs.insert(format!("d{levels}"), json!({"type":"string"}));
        json!({"type":"object","properties":{"text":{"$ref":"#/$defs/d0"}},"$defs":defs})
    }
    #[test]
    fn schema_bounds_refuse_expansion_cycles_depth_and_size() {
        let started = std::time::Instant::now();
        let bomb = cascading_schema(60);
        assert!(serde_json::to_vec(&bomb).unwrap().len() < 8192);
        assert!(check_schema_bounds(&bomb).is_err());
        // Within the reference-chain limit, the expansion budget still refuses 2^20.
        let error = check_schema_bounds(&cascading_schema(20))
            .unwrap_err()
            .to_string();
        assert!(error.contains("validation budget"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(1));
        // A modest fan-out stays usable.
        assert!(check_schema_bounds(&cascading_schema(8)).is_ok());
        let pydantic = json!({"type":"object","properties":{"item":{"$ref":"#/$defs/Item"},"tags":{"type":"array","items":{"$ref":"#/$defs/Tag"}}},"$defs":{"Item":{"type":"object","properties":{"tag":{"$ref":"#/$defs/Tag"}}},"Tag":{"type":"string","enum":["a/b","c~d"]}}});
        assert!(check_schema_bounds(&pydantic).is_ok());
        for refused in [
            json!({"allOf":[{"$ref":"#"}]}),
            json!({"$defs":{"a":{"$ref":"#/$defs/b"},"b":{"anyOf":[{"$ref":"#/$defs/a"}]}},"$ref":"#/$defs/a"}),
            json!({"$ref":"#/$defs/missing"}),
            json!({"$ref":"#anchor"}),
            json!({"$defs":{"x":{"$id":"other.json","$ref":"#/y"}}}),
            json!({"$dynamicRef":"#meta"}),
        ] {
            assert!(check_schema_bounds(&refused).is_err(), "{refused}");
        }
        let mut deep = json!({"type":"string"});
        for _ in 0..40 {
            deep = json!({"not":deep});
        }
        assert!(check_schema_bounds(&deep).is_err());
        let mut chain = serde_json::Map::new();
        for i in 0..40 {
            chain.insert(
                format!("c{i}"),
                json!({"$ref":format!("#/$defs/c{}", i + 1)}),
            );
        }
        chain.insert("c40".into(), json!({}));
        assert!(check_schema_bounds(&json!({"$defs":chain,"$ref":"#/$defs/c0"})).is_err());
        let large = json!({"description":"x".repeat(70 * 1024)});
        assert!(check_schema_bounds(&large).is_err());
    }
    #[tokio::test]
    async fn cascading_reference_schema_is_reported_and_refused_without_evaluation() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut server, state, task) = fixture(root.path()).await;
        state.lock().unwrap().bomb = true;
        let policy = Policy::default();
        let report = inspect("fixture", &server, &policy, CancellationToken::new()).await?;
        assert_eq!(report["schema_rejections"][0]["tool"], "echo");
        server.external.as_mut().unwrap().catalog_sha256 =
            report["catalog_sha256"].as_str().map(str::to_owned);
        let (client, mut process) = connect("fixture", &server, &policy).await?;
        let catalog = catalog(&client).await?;
        let started = std::time::Instant::now();
        let echo = call("mcp_call", json!({"tool":"echo","arguments":{"text":"x"}}));
        let error = dispatch(&client, &catalog, &server, &echo)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("MCP tool schema"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(2));
        assert_eq!(state.lock().unwrap().calls, 0);
        close(client, &mut process).await;
        task.abort();
        Ok(())
    }
    fn call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: "test".into(),
            name: name.into(),
            arguments,
            provider_data: Value::Null,
        }
    }
    #[tokio::test]
    async fn http_catalog_grants_schema_and_expiry_never_replay() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut server, state, task) = fixture(root.path()).await;
        let policy = Policy::default();
        let report = inspect("fixture", &server, &policy, CancellationToken::new()).await?;
        assert_eq!(report["catalog"]["tools"].as_array().unwrap().len(), 2);
        server.external.as_mut().unwrap().catalog_sha256 =
            report["catalog_sha256"].as_str().map(str::to_owned);
        let (client, mut process) = connect("fixture", &server, &policy).await?;
        let catalog = catalog(&client).await?;
        let visible = dispatch(&client, &catalog, &server, &call("mcp_list", json!({}))).await?;
        assert_eq!(visible["tools"].as_array().unwrap().len(), 1);
        for args in [
            json!({"tool":"other","arguments":{"text":"x"}}),
            json!({"tool":"echo","arguments":{"text":4}}),
        ] {
            assert!(
                dispatch(&client, &catalog, &server, &call("mcp_call", args))
                    .await
                    .is_err()
            );
        }
        assert_eq!(state.lock().unwrap().calls, 0);
        let echo = call(
            "mcp_call",
            json!({"tool":"echo","arguments":{"text":"hello"}}),
        );
        assert_eq!(
            dispatch(&client, &catalog, &server, &echo).await?["content"][0]["text"],
            "hello"
        );
        assert!(
            dispatch(
                &client,
                &catalog,
                &server,
                &call("mcp_read_resource", json!({"uri":"fixture://guide"}))
            )
            .await
            .is_ok()
        );
        assert!(
            dispatch(
                &client,
                &catalog,
                &server,
                &call("mcp_read_resource", json!({"uri":"fixture://secret"}))
            )
            .await
            .is_err()
        );
        assert!(
            dispatch(
                &client,
                &catalog,
                &server,
                &call("mcp_get_prompt", json!({"prompt":"review","arguments":{}}))
            )
            .await
            .is_ok()
        );
        state.lock().unwrap().expired = true;
        assert!(dispatch(&client, &catalog, &server, &echo).await.is_err());
        assert_eq!(
            state.lock().unwrap().calls,
            2,
            "expired operation must not be replayed"
        );
        close(client, &mut process).await;
        task.abort();
        Ok(())
    }
    #[tokio::test]
    async fn cancellation_after_dispatch_does_not_replay() -> Result<()> {
        let root = tempfile::tempdir()?;
        let (mut server, state, task) = fixture(root.path()).await;
        let config = layeragent_config::Config::default();
        let report = inspect("fixture", &server, &config.policy, CancellationToken::new()).await?;
        server.external.as_mut().unwrap().catalog_sha256 =
            report["catalog_sha256"].as_str().map(str::to_owned);
        state.lock().unwrap().delay = true;
        let scope = Scope::local();
        let store = layeragent_storage::Storage::open(&root.path().join("state"), "default")?;
        let cancel = CancellationToken::new();
        let ctx = ToolContext {
            git_review: None,
            write_scope: None,
            scope: &scope,
            session_id: "s",
            turn_id: "t",
            workspace: root.path(),
            store: &store,
            config: &config,
            cancel: cancel.clone(),
            stream: None,
            agents: None,
            team: None,
            session: None,
        };
        let echo = call("mcp_call", json!({"tool":"echo","arguments":{"text":"x"}}));
        let operation = execute("fixture", &server, &echo, &ctx);
        let stop = async {
            for _ in 0..200 {
                if state.lock().unwrap().calls == 1 {
                    cancel.cancel();
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            panic!("call never reached server");
        };
        let (result, ()) = tokio::join!(operation, stop);
        assert!(result.unwrap_err().to_string().contains("uncertain"));
        assert_eq!(state.lock().unwrap().calls, 1);
        task.abort();
        Ok(())
    }

    #[tokio::test]
    async fn changed_catalog_pagination_scope_and_revocation_fail_closed() -> Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        std::fs::create_dir(&project)?;
        let (mut server, state, task) = fixture(&project).await;
        let config = layeragent_config::Config::default();
        let report = inspect("fixture", &server, &config.policy, CancellationToken::new()).await?;
        server.external.as_mut().unwrap().catalog_sha256 =
            report["catalog_sha256"].as_str().map(str::to_owned);
        let scope = Scope::local();
        let store = layeragent_storage::Storage::open(&root.path().join("state"), "default")?;
        let mut ctx = ToolContext {
            git_review: None,
            write_scope: None,
            scope: &scope,
            session_id: "session",
            turn_id: "turn",
            workspace: &project,
            store: &store,
            config: &config,
            cancel: CancellationToken::new(),
            stream: None,
            agents: None,
            team: None,
            session: None,
        };
        let echo = call(
            "mcp_call",
            json!({"tool":"echo","arguments":{"text":"hello"}}),
        );
        assert!(execute("fixture", &server, &echo, &ctx).await.is_ok());
        state.lock().unwrap().changed = true;
        assert!(
            execute("fixture", &server, &echo, &ctx)
                .await
                .unwrap_err()
                .to_string()
                .contains("catalog changed")
        );
        assert_eq!(state.lock().unwrap().calls, 1);
        state.lock().unwrap().changed = false;
        ctx.workspace = root.path();
        assert!(execute("fixture", &server, &echo, &ctx).await.is_err());
        ctx.workspace = &project;
        ctx.write_scope = Some("plans");
        assert!(execute("fixture", &server, &echo, &ctx).await.is_err());
        ctx.write_scope = None;
        store
            .revoke_connection("mcp-fixture", "mcp", "fixture")
            .await?;
        assert!(
            execute("fixture", &server, &echo, &ctx)
                .await
                .unwrap_err()
                .to_string()
                .contains("revoked")
        );
        state.lock().unwrap().cyclic = true;
        assert!(
            inspect("fixture", &server, &config.policy, CancellationToken::new())
                .await
                .unwrap_err()
                .to_string()
                .contains("pagination")
        );
        assert_eq!(state.lock().unwrap().calls, 1);
        task.abort();
        Ok(())
    }
}
