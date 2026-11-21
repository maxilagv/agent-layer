#![forbid(unsafe_code)]
mod auth;
pub mod mcp_oauth;
use anyhow::{Context, Result, bail, ensure};
use async_trait::async_trait;
pub use auth::{credential as resolve_credential, forget_api_key, login, logout, store_api_key};
use futures_util::StreamExt;
use layeragent_config::{Config, Model, Provider, Wire};
use layeragent_protocol::{Completion, Message, ToolCall, ToolDefinition, Usage, new_id};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug)]
pub struct Delta {
    pub attempt: String,
    pub model: String,
    pub kind: String,
    pub text: String,
}
#[async_trait]
pub trait ProviderAdmission: Send + Sync {
    async fn reserve(
        &self,
        model: &str,
        input_tokens: u64,
        output_tokens: u64,
        estimated_cost: f64,
    ) -> Result<String>;
    async fn settle(
        &self,
        reservation: &str,
        usage: Option<&Usage>,
        cost: f64,
        uncertain: bool,
    ) -> Result<()>;
}

#[async_trait]
pub trait LanguageModel: Send + Sync {
    async fn infer(
        &self,
        config: &Config,
        selected: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        cancel: CancellationToken,
        stream: mpsc::Sender<Delta>,
    ) -> Result<Completion>;

    #[allow(clippy::too_many_arguments)]
    async fn infer_admitted(
        &self,
        config: &Config,
        selected: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        cancel: CancellationToken,
        stream: mpsc::Sender<Delta>,
        _admission: Option<&dyn ProviderAdmission>,
    ) -> Result<Completion> {
        self.infer(config, selected, messages, tools, cancel, stream)
            .await
    }
}
pub struct Router {
    client: reqwest::Client,
    health: Mutex<BTreeMap<String, Instant>>,
}
impl Router {
    pub fn new() -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .no_proxy()
                .connect_timeout(Duration::from_secs(15))
                .timeout(Duration::from_secs(300))
                .pool_idle_timeout(Duration::from_secs(90))
                .redirect(reqwest::redirect::Policy::none())
                .build()?,
            health: Mutex::new(BTreeMap::new()),
        })
    }
}
impl Router {
    #[allow(clippy::too_many_arguments)]
    async fn infer_inner(
        &self,
        config: &Config,
        selected: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        cancel: CancellationToken,
        stream: mpsc::Sender<Delta>,
        admission: Option<&dyn ProviderAdmission>,
    ) -> Result<Completion> {
        let mut errors = vec![];
        for alias in std::iter::once(selected).chain(config.fallbacks.iter().map(String::as_str)) {
            ensure!(!cancel.is_cancelled(), "inference cancelled");
            if let Err(error) = config.require_model_egress(alias) {
                errors.push(format!("{alias}: {error}"));
                continue;
            }
            let m = config
                .models
                .get(alias)
                .context("selected model is not configured")?;
            let compiled = match compile_window(messages, tools, m.context_window * 4 / 5) {
                Ok(value) => value,
                Err(error) => {
                    errors.push(format!("{alias}: {error}"));
                    continue;
                }
            };
            let messages = compiled.as_slice();
            let estimated = estimate_tokens(messages, tools);
            if let Some(cap) = config.max_cost_usd {
                if m.input_per_million.is_none() {
                    errors.push(format!("{alias}: input price required for monetary budget"));
                    continue;
                }
                if m.output_per_million.is_none() {
                    errors.push(format!(
                        "{alias}: output price required for monetary budget"
                    ));
                    continue;
                }
                let reserve = m.reserve_cost(
                    estimated,
                    config.max_output_tokens.min(m.context_window / 5),
                );
                if reserve > cap {
                    errors.push(format!(
                        "{alias}: monetary budget cannot reserve this request"
                    ));
                    continue;
                }
            }
            let p = config
                .providers
                .get(&m.provider)
                .context("provider is missing")?;
            if self
                .health
                .lock()
                .map_err(|_| anyhow::anyhow!("health lock poisoned"))?
                .get(&m.provider)
                .is_some_and(|t| t.elapsed() < Duration::from_secs(60))
            {
                errors.push(format!("{}: circuit open", m.provider));
                continue;
            }
            let attempt = new_id();
            let _ = stream
                .send(Delta {
                    attempt: attempt.clone(),
                    model: alias.into(),
                    kind: "attempt_started".into(),
                    text: String::new(),
                })
                .await;
            let native_effort = config
                .effort_models
                .get(alias)
                .filter(|levels| levels.contains(&config.default_effort))
                .map(|_| config.default_effort);
            let result = tokio::select! {_=cancel.cancelled()=>bail!("inference cancelled"),r=self.request_admitted(p,m,alias,messages,tools,config.max_output_tokens,native_effort,(&attempt,alias),&stream,admission)=>r};
            let result = if result
                .as_ref()
                .err()
                .is_some_and(|e| e.downcast_ref::<ContextOverflow>().is_some())
            {
                let smaller = compile_window(messages, tools, estimated * 3 / 4)?;
                ensure!(
                    smaller.len() < messages.len(),
                    "context overflow cannot be recovered without removing pinned context"
                );
                let _ = stream.send(Delta { attempt: attempt.clone(), model: alias.into(), kind: "context_recompiled".into(), text: "Provider rejected context; retrying once with fewer complete history blocks".into() }).await;
                tokio::select! { _=cancel.cancelled()=>bail!("inference cancelled"), r=self.request_admitted(p,m,alias,&smaller,tools,config.max_output_tokens,native_effort,(&attempt,alias),&stream,admission)=>r }
            } else {
                result
            };
            match result {
                Ok(mut completion) => {
                    if !m.tools && m.emulate_tools && !tools.is_empty() {
                        let mut value = serde_json::from_str::<Value>(&completion.text);
                        if value.is_err() {
                            let mut repair = messages.to_vec();
                            repair.push(Message::text("assistant", &completion.text));
                            repair.push(Message::text("user","Return only the valid JSON action envelope specified in the system instructions. Do not execute anything or repeat earlier actions."));
                            let repaired = self
                                .request_admitted(
                                    p,
                                    m,
                                    alias,
                                    &repair,
                                    tools,
                                    config.max_output_tokens,
                                    native_effort,
                                    (&attempt, alias),
                                    &stream,
                                    admission,
                                )
                                .await?;
                            completion.usage.add(&repaired.usage);
                            completion.text = repaired.text;
                            value = serde_json::from_str(&completion.text);
                        }
                        let v = value.context("model returned an invalid action envelope")?;
                        ensure!(v.is_object(), "action envelope must be an object");
                        for k in v.as_object().into_iter().flat_map(|o| o.keys()) {
                            ensure!(
                                ["text", "calls"].contains(&k.as_str()),
                                "unknown action envelope field"
                            );
                        }
                        completion.text = v
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .into();
                        if let Some(calls) = v.get("calls") {
                            let calls = calls.as_array().context("calls must be an array")?;
                            ensure!(calls.len() <= 16, "too many tool calls");
                            for c in calls {
                                let name = c["name"].as_str().context("tool name required")?;
                                ensure!(
                                    tools.iter().any(|t| t.name == name),
                                    "unknown requested tool"
                                );
                                completion.calls.push(ToolCall {
                                    provider_data: serde_json::Value::Null,
                                    id: new_id(),
                                    name: name.into(),
                                    arguments: c
                                        .get("arguments")
                                        .cloned()
                                        .context("tool arguments required")?,
                                });
                            }
                        }
                    }
                    if !completion.provider_data.is_null() {
                        completion.provider_data["provider"] = json!(m.provider);
                        completion.provider_data["model"] = json!(m.id);
                    }
                    for call in &mut completion.calls {
                        if !call.provider_data.is_null() {
                            call.provider_data["provider"] = json!(m.provider);
                            call.provider_data["model"] = json!(m.id);
                        }
                    }
                    if completion.usage.input_tokens == 0 {
                        completion.usage.input_tokens = estimated;
                    }
                    if completion.usage.output_tokens == 0 {
                        completion.usage.output_tokens = (completion.text.len() as u64 / 3).max(1);
                    }
                    if !m.tools && m.emulate_tools && !completion.text.is_empty() {
                        let _ = stream
                            .send(Delta {
                                attempt: attempt.clone(),
                                model: alias.into(),
                                kind: "text_delta".into(),
                                text: completion.text.clone(),
                            })
                            .await;
                    }
                    completion.model = alias.into();
                    return Ok(completion);
                }
                Err(e) => {
                    let transient = e
                        .downcast_ref::<ProviderFailure>()
                        .is_some_and(|e| e.transient);
                    if !transient {
                        return Err(e);
                    }
                    self.health
                        .lock()
                        .map_err(|_| anyhow::anyhow!("health lock poisoned"))?
                        .insert(m.provider.clone(), Instant::now());
                    let _ = stream
                        .send(Delta {
                            attempt,
                            model: alias.into(),
                            kind: "attempt_discarded".into(),
                            text: "Transient provider failure; trying an authorized fallback"
                                .into(),
                        })
                        .await;
                    errors.push(format!("{alias}: {e}"));
                }
            }
        }
        bail!("no authorized provider available: {}", errors.join("; "))
    }
}
/// Preserve all system/work-state/checkpoint and user messages plus the newest
/// assistant block. Only complete older assistant/tool batches may be omitted.
fn compile_window(
    messages: &[Message],
    tools: &[ToolDefinition],
    budget: u64,
) -> Result<Vec<Message>> {
    let mut result = messages.to_vec();
    while estimate_tokens(&result, tools) > budget {
        let last = result
            .iter()
            .rposition(|m| m.role == "assistant")
            .unwrap_or(0);
        let mut removable = None;
        for start in 0..last {
            if result[start].role != "assistant" {
                continue;
            }
            let mut end = start + 1;
            while end < result.len() && result[end].role == "tool" {
                end += 1;
            }
            let expected = &result[start].tool_calls;
            if end - start - 1 == expected.len()
                && expected.iter().all(|c| {
                    result[start + 1..end]
                        .iter()
                        .any(|r| r.tool_call_id.as_deref() == Some(c.id.as_str()))
                })
            {
                removable = Some(start..end);
                break;
            }
        }
        let Some(range) = removable else {
            bail!("pinned context does not fit the selected model");
        };
        result.drain(range);
    }
    Ok(result)
}
#[derive(Debug)]
struct ContextOverflow;
impl std::fmt::Display for ContextOverflow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("provider rejected context size")
    }
}
impl std::error::Error for ContextOverflow {}

#[derive(Debug)]
struct ProviderFailure {
    message: String,
    transient: bool,
}
impl std::fmt::Display for ProviderFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}
impl std::error::Error for ProviderFailure {}

#[async_trait]
impl LanguageModel for Router {
    async fn infer(
        &self,
        config: &Config,
        selected: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        cancel: CancellationToken,
        stream: mpsc::Sender<Delta>,
    ) -> Result<Completion> {
        self.infer_inner(config, selected, messages, tools, cancel, stream, None)
            .await
    }

    async fn infer_admitted(
        &self,
        config: &Config,
        selected: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        cancel: CancellationToken,
        stream: mpsc::Sender<Delta>,
        admission: Option<&dyn ProviderAdmission>,
    ) -> Result<Completion> {
        self.infer_inner(config, selected, messages, tools, cancel, stream, admission)
            .await
    }
}

impl Router {
    #[allow(clippy::too_many_arguments)]
    async fn request_admitted(
        &self,
        p: &Provider,
        m: &Model,
        alias: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        max: u64,
        native_effort: Option<layeragent_protocol::EffortLevel>,
        attempt: (&str, &str),
        stream: &mpsc::Sender<Delta>,
        admission: Option<&dyn ProviderAdmission>,
    ) -> Result<Completion> {
        let Some(admission) = admission else {
            return self
                .request(p, m, messages, tools, max, native_effort, attempt, stream)
                .await;
        };
        // No adapter exposes an exact count, so reserve conservative bounds: the
        // requested output ceiling and serialized bytes (byte-level tokenizers emit at
        // most one token per byte), capped by the declared model window.
        let output = max;
        let input = (serde_json::to_vec(&(messages, tools))?.len() as u64).min(m.context_window);
        let reserve_cost = m.reserve_cost(input, output);
        let reservation = admission
            .reserve(alias, input, output, reserve_cost)
            .await?;
        let result = self
            .request(p, m, messages, tools, max, native_effort, attempt, stream)
            .await;
        match &result {
            Ok(completion) => {
                let cost = m.cost(&completion.usage);
                admission
                    .settle(&reservation, Some(&completion.usage), cost, false)
                    .await?;
            }
            Err(_) => admission.settle(&reservation, None, 0.0, true).await?,
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn request(
        &self,
        p: &Provider,
        m: &Model,
        messages: &[Message],
        tools: &[ToolDefinition],
        max: u64,
        native_effort: Option<layeragent_protocol::EffortLevel>,
        attempt: (&str, &str),
        stream: &mpsc::Sender<Delta>,
    ) -> Result<Completion> {
        let credential = auth::credential(&self.client, &m.provider, p).await?;
        let messages = messages
            .iter()
            .map(layeragent_protocol::redact::sanitize_message)
            .collect::<Result<Vec<_>>>()?;
        let tools = layeragent_protocol::redact::sanitize_tools(tools)?;
        let (url, mut body) = format_request(p, m, &messages, &tools, max)?;
        if let Some(effort) = native_effort {
            if p.wire == Wire::Anthropic && m.id == "claude-sonnet-5-5" {
                body["thinking"] = json!({"type":"adaptive"});
                body["output_config"]["effort"] = json!(effort.as_str());
            } else {
                apply_native_effort(p, &mut body, effort)?;
            }
        }
        let mut request = self.client.post(url).json(&body);
        if let Some(key) = credential {
            request = match p.wire {
                Wire::Anthropic => request.header("x-api-key", key),
                Wire::Gemini if p.oauth.is_none() || p.key_env.is_some() => {
                    request.header("x-goog-api-key", key)
                }
                _ => request.bearer_auth(key),
            };
        }
        if p.wire == Wire::Anthropic {
            request = request.header("anthropic-version", "2023-06-01");
        }
        for (key, value) in &p.headers {
            request = request.header(key, value);
        }
        let network_started = std::time::Instant::now();
        let response = request.send().await.map_err(|_| ProviderFailure {
            message: "provider connection failed".into(),
            transient: true,
        })?;
        let _ = stream
            .send(Delta {
                attempt: attempt.0.into(),
                model: attempt.1.into(),
                kind: "network_ms".into(),
                text: network_started.elapsed().as_millis().to_string(),
            })
            .await;
        let status = response.status();
        if !status.is_success() {
            if matches!(status.as_u16(), 400 | 413 | 422) {
                let mut chunks = response.bytes_stream();
                let mut body = Vec::new();
                while let Some(chunk) = chunks.next().await {
                    let Ok(chunk) = chunk else {
                        break;
                    };
                    if body.len() + chunk.len() > 65536 {
                        break;
                    }
                    body.extend_from_slice(&chunk);
                }
                if let Ok(value) = serde_json::from_slice::<Value>(&body) {
                    let code = value["error"]["code"]
                        .as_str()
                        .or_else(|| value["error"]["type"].as_str())
                        .unwrap_or("");
                    let message = value["error"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .to_lowercase();
                    if matches!(code, "context_length_exceeded" | "context_window_exceeded")
                        || message.contains("prompt is too long")
                        || message.contains("maximum context length")
                        || message.contains("input token count exceeds")
                    {
                        return Err(ContextOverflow.into());
                    }
                }
            }
            return Err(ProviderFailure {
                message: format!("provider HTTP {}", status.as_u16()),
                transient: status.as_u16() == 429 || status.is_server_error(),
            }
            .into());
        }
        let is_json = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|s| s.starts_with("application/json"));
        let mut chunks = response.bytes_stream();
        let mut decoder = FrameDecoder::default();
        let mut accumulator = Accumulator::default();
        let mut total = 0;
        while let Some(chunk) = chunks.next().await {
            let chunk = chunk.map_err(|_| ProviderFailure {
                message: "provider stream interrupted".into(),
                transient: true,
            })?;
            total += chunk.len();
            ensure!(total <= 16 * 1024 * 1024, "provider response exceeds limit");
            if is_json {
                decoder.buffer.extend_from_slice(&chunk);
                continue;
            }
            let frames = decoder.push(&chunk, p.wire == Wire::Ollama)?;
            for frame in frames {
                if frame == "[DONE]" {
                    accumulator.done = true;
                    continue;
                }
                let event: Value =
                    serde_json::from_str(&frame).context("invalid provider stream event")?;
                let text = accumulator.push(&p.wire, &event)?;
                if !text.is_empty() && (m.tools || !m.emulate_tools || tools.is_empty()) {
                    let _ = stream
                        .send(Delta {
                            attempt: attempt.0.into(),
                            model: attempt.1.into(),
                            kind: "text_delta".into(),
                            text,
                        })
                        .await;
                }
            }
        }
        if !decoder.buffer.is_empty() {
            let tail = String::from_utf8(std::mem::take(&mut decoder.buffer))?;
            let tail = tail.trim();
            if !tail.is_empty() {
                let event: Value =
                    serde_json::from_str(tail.strip_prefix("data:").unwrap_or(tail).trim())
                        .context("truncated provider response")?;
                let text = if is_json {
                    accumulator.document(&p.wire, &event)?
                } else {
                    accumulator.push(&p.wire, &event)?
                };
                if !text.is_empty() && (m.tools || !m.emulate_tools || tools.is_empty()) {
                    let _ = stream
                        .send(Delta {
                            attempt: attempt.0.into(),
                            model: attempt.1.into(),
                            kind: "text_delta".into(),
                            text,
                        })
                        .await;
                }
            }
        }
        if !accumulator.done {
            return Err(ProviderFailure {
                message: "provider stream ended without a completion marker".into(),
                transient: true,
            }
            .into());
        }
        accumulator.finish()
    }
}
/// Argument key marking a tool call whose arguments were not valid JSON. The
/// completion stays usable (and replayable as an object); the runtime answers
/// that call with a tool error instead of failing the turn.
pub const INVALID_ARGUMENTS_KEY: &str = "__layeragent_invalid_json_arguments";

fn tool_arguments(raw: &str) -> Value {
    serde_json::from_str(if raw.is_empty() { "{}" } else { raw }).unwrap_or_else(
        |_| json!({INVALID_ARGUMENTS_KEY: raw.chars().take(256).collect::<String>()}),
    )
}

pub fn estimate_tokens(messages: &[Message], tools: &[ToolDefinition]) -> u64 {
    ((serde_json::to_vec(messages).map_or(0, |s| s.len())
        + serde_json::to_vec(tools).map_or(0, |s| s.len())) as u64)
        .div_ceil(3)
        + 32
}

pub fn format_request(
    p: &Provider,
    m: &Model,
    messages: &[Message],
    tools: &[ToolDefinition],
    max: u64,
) -> Result<(String, Value)> {
    let mut messages = messages.to_vec();
    if !m.tools && m.emulate_tools && !tools.is_empty() {
        messages.insert(0,Message::text("system",format!("Return exactly one JSON object with fields text (string) and calls (array of objects with name and arguments). To answer, use calls: []. Use only these tools: {}. Never emit shell commands outside this envelope.",serde_json::to_string(tools)?)));
    }
    if !m.tools {
        for message in &mut messages {
            if message.role == "tool" {
                message.role = "user".into();
                message.content = format!(
                    "Result of tool call {}: {}",
                    message.tool_call_id.as_deref().unwrap_or("unknown"),
                    message.content
                );
                message.tool_call_id = None;
            }
            if !message.tool_calls.is_empty() {
                message.content.push_str(&format!(
                    "\nPrior tool calls: {}",
                    serde_json::to_string(&message.tool_calls)?
                ));
                message.tool_calls.clear();
            }
            message.provider_data = Value::Null;
        }
    }
    let tools = if m.tools { tools } else { &[] };
    let base = p.base_url.trim_end_matches('/');
    let max = max.min(m.context_window / 5).max(1);
    let funcs=tools.iter().map(|t|json!({"type":"function","function":{"name":t.name,"description":t.description,"parameters":t.parameters}})).collect::<Vec<_>>();
    let result: Result<(String, Value)> = match p.wire {
        Wire::OpenaiChat => {
            let ms = messages.iter().map(|message| {
                let mut value = json!({"role":message.role,"content":message.content});
                if let Some(id) = &message.tool_call_id { value["tool_call_id"] = json!(id); }
                if !message.tool_calls.is_empty() {
                    value["tool_calls"] = json!(message.tool_calls.iter().map(|call| json!({"id":call.id,"type":"function","function":{"name":call.name,"arguments":call.arguments.to_string()}})).collect::<Vec<_>>());
                }
                if message.role == "assistant" && message.provider_data["wire"] == "openai_chat" && message.provider_data["provider"] == m.provider && message.provider_data["model"] == m.id {
                    value["reasoning_content"] = message.provider_data["reasoning_content"].clone();
                }
                value
            }).collect::<Vec<_>>();
            // Without include_usage a streamed chat response reports no
            // usage at all, so neither its tokens nor its cached tokens.
            let mut body = json!({"model":m.id,"messages":ms,"stream":true,"stream_options":{"include_usage":true},"max_completion_tokens":max});
            if !funcs.is_empty() {
                body["tools"] = json!(funcs);
            }
            Ok((format!("{base}/chat/completions"), body))
        }
        Wire::OpenaiResponses => {
            let mut input = vec![];
            for msg in &messages {
                if msg.provider_data["wire"] == "openai_responses"
                    && msg.provider_data["provider"] == m.provider
                    && msg.provider_data["model"] == m.id
                    && let Some(items) = msg.provider_data["items"].as_array()
                {
                    input.extend(items.clone());
                    continue;
                }
                if msg.role == "tool" {
                    input.push(json!({"type":"function_call_output","call_id":msg.tool_call_id,"output":msg.content}));
                } else {
                    if !msg.content.is_empty() {
                        input.push(json!({"role":msg.role,"content":msg.content}));
                    }
                    for c in &msg.tool_calls {
                        input.push(json!({"type":"function_call","call_id":c.id,"name":c.name,"arguments":c.arguments.to_string()}));
                    }
                }
            }
            Ok((
                format!("{base}/responses"),
                json!({"model":m.id,"input":input,"stream":true,"store":false,"include":["reasoning.encrypted_content"],"max_output_tokens":max,"tools":tools.iter().map(|t|json!({"type":"function","name":t.name,"description":t.description,"parameters":t.parameters})).collect::<Vec<_>>()}),
            ))
        }
        Wire::Anthropic => {
            let system = messages
                .iter()
                .filter(|m| m.role == "system")
                .map(|m| m.content.as_str())
                .collect::<Vec<_>>()
                .join("\n");
            let mut ms: Vec<Value> = vec![];
            for msg in messages.iter().filter(|m| m.role != "system") {
                let (role, mut content) = if msg.role == "tool" {
                    (
                        "user",
                        vec![
                            json!({"type":"tool_result","tool_use_id":msg.tool_call_id,"content":msg.content}),
                        ],
                    )
                } else {
                    let native = msg.role == "assistant"
                        && msg.provider_data["wire"] == "anthropic"
                        && msg.provider_data["provider"] == m.provider
                        && msg.provider_data["model"] == m.id;
                    let mut blocks = if native {
                        msg.provider_data["items"]
                            .as_array()
                            .cloned()
                            .context("invalid native Anthropic blocks")?
                    } else {
                        vec![]
                    };
                    if !native && !msg.content.is_empty() {
                        blocks.push(json!({"type":"text","text":msg.content}));
                    }
                    for c in msg.tool_calls.iter().filter(|_| !native) {
                        blocks.push(
                            json!({"type":"tool_use","id":c.id,"name":c.name,"input":c.arguments}),
                        );
                    }
                    (msg.role.as_str(), blocks)
                };
                if let Some(last) = ms.last_mut().filter(|v| v["role"] == role) {
                    last["content"]
                        .as_array_mut()
                        .context("invalid content")?
                        .append(&mut content);
                } else {
                    ms.push(json!({"role":role,"content":content}));
                }
            }
            let mut tools: Vec<Value> = tools.iter().map(|t|json!({"name":t.name,"description":t.description,"input_schema":t.parameters})).collect();
            let mut system = json!(system);
            if m.prompt_cache {
                anthropic_cache_marks(&mut system, &mut tools, &mut ms);
            }
            Ok((
                format!("{base}/messages"),
                json!({"model":m.id,"system":system,"messages":ms,"max_tokens":max,"stream":true,"tools":tools}),
            ))
        }
        Wire::Gemini => {
            let mut contents = vec![];
            let mut names = BTreeMap::new();
            for msg in &messages {
                if msg.role == "system" {
                    continue;
                }
                let mut parts = vec![];
                if msg.role == "tool" {
                    parts.push(json!({"functionResponse":{"name":names.get(msg.tool_call_id.as_deref().unwrap_or("")).cloned().unwrap_or_default(),"response":{"result":msg.content}}}));
                } else {
                    if !msg.content.is_empty() {
                        parts.push(json!({"text":msg.content}));
                    }
                    for c in &msg.tool_calls {
                        names.insert(c.id.clone(), c.name.clone());
                        parts.push(
                            if c.provider_data["wire"] == "gemini"
                                && c.provider_data["provider"] == m.provider
                                && c.provider_data["model"] == m.id
                            {
                                c.provider_data["part"].clone()
                            } else {
                                json!({"functionCall":{"name":c.name,"args":c.arguments}})
                            },
                        );
                    }
                }
                contents.push(
                    json!({"role":if msg.role=="assistant"{"model"}else{"user"},"parts":parts}),
                );
            }
            let mut body = json!({"contents":contents,"systemInstruction":{"parts":[{"text":messages.iter().filter(|m|m.role=="system").map(|m|m.content.as_str()).collect::<Vec<_>>().join("\n")}]},"generationConfig":{"maxOutputTokens":max}});
            if !tools.is_empty() {
                body["tools"] = json!([{"functionDeclarations":tools.iter().map(|t|json!({"name":t.name,"description":t.description,"parameters":t.parameters})).collect::<Vec<_>>()}]);
            }
            ensure!(
                m.id.bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-._".contains(&c)),
                "invalid Gemini model id"
            );
            Ok((
                format!("{base}/models/{}:streamGenerateContent?alt=sse", m.id),
                body,
            ))
        }
        Wire::Ollama => {
            let ms = messages
                .iter()
                .map(|msg| {
                    let mut v = json!({"role":msg.role,"content":msg.content});
                    if !msg.tool_calls.is_empty() {
                        v["tool_calls"] = json!(
                            msg.tool_calls
                                .iter()
                                .map(
                                    |c| json!({"function":{"name":c.name,"arguments":c.arguments}})
                                )
                                .collect::<Vec<_>>()
                        );
                    }
                    v
                })
                .collect::<Vec<_>>();
            Ok((
                format!("{base}/api/chat"),
                json!({"model":m.id,"messages":ms,"stream":true,"tools":funcs,"options":{"num_predict":max}}),
            ))
        }
    };
    let (url, mut body) = result?;
    for (key, value) in &m.parameters {
        body[key] = value.clone();
    }
    match p.wire {
        Wire::OpenaiChat => {
            let field = if m.parameters.contains_key("max_completion_tokens")
                || (!m.parameters.contains_key("max_tokens")
                    && p.base_url.starts_with("https://api.openai.com/"))
            {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            body.as_object_mut()
                .context("invalid request object")?
                .remove(if field == "max_tokens" {
                    "max_completion_tokens"
                } else {
                    "max_tokens"
                });
            body[field] = json!(
                m.parameters
                    .get(field)
                    .and_then(Value::as_u64)
                    .unwrap_or(max)
                    .min(max)
            );
        }
        Wire::OpenaiResponses => {
            body["max_output_tokens"] =
                json!(body["max_output_tokens"].as_u64().unwrap_or(max).min(max))
        }
        Wire::Anthropic => {
            body["max_tokens"] = json!(body["max_tokens"].as_u64().unwrap_or(max).min(max))
        }
        Wire::Gemini => {
            if !body["generationConfig"].is_object() {
                body["generationConfig"] = json!({});
            }
            body["generationConfig"]["maxOutputTokens"] = json!(
                body["generationConfig"]["maxOutputTokens"]
                    .as_u64()
                    .unwrap_or(max)
                    .min(max)
            );
        }
        Wire::Ollama => {
            if !body["options"].is_object() {
                body["options"] = json!({});
            }
            body["options"]["num_predict"] = json!(
                body["options"]["num_predict"]
                    .as_u64()
                    .unwrap_or(max)
                    .min(max)
            );
        }
    }
    Ok((url, body))
}

/// Anthropic caches a request prefix up to each marked block. The tools, the
/// instructions and the conversation so far are marked, so the next round of
/// the same turn reads them from the cache instead of paying for them again.
/// At most three of Anthropic's four marks are used.
fn anthropic_cache_marks(system: &mut Value, tools: &mut [Value], messages: &mut [Value]) {
    let mark = json!({"type":"ephemeral"});
    if let Some(tool) = tools.last_mut() {
        tool["cache_control"] = mark.clone();
    }
    if system.as_str().is_some_and(|text| !text.is_empty()) {
        *system = json!([{"type":"text","text":system,"cache_control":mark}]);
    }
    // Thinking blocks cannot carry a mark; the last markable block does.
    if let Some(block) = messages
        .last_mut()
        .and_then(|message| message["content"].as_array_mut())
        .and_then(|blocks| {
            blocks.iter_mut().rev().find(|block| {
                matches!(
                    block["type"].as_str(),
                    Some("text" | "tool_result" | "tool_use" | "image")
                )
            })
        })
    {
        block["cache_control"] = mark;
    }
}

fn apply_native_effort(
    p: &Provider,
    body: &mut Value,
    effort: layeragent_protocol::EffortLevel,
) -> Result<()> {
    use layeragent_protocol::EffortLevel;
    ensure!(
        effort != EffortLevel::Auto,
        "auto effort is resolved before provider mapping"
    );
    match p.wire {
        Wire::OpenaiChat => {
            ensure!(
                !body
                    .get("reasoning_effort")
                    .is_some_and(|value| value.as_str() != Some(effort.as_str())),
                "model parameters conflict with resolved effort"
            );
            body["reasoning_effort"] = json!(effort.as_str());
        }
        Wire::OpenaiResponses => {
            ensure!(
                body.get("reasoning_effort").is_none(),
                "Responses uses reasoning.effort"
            );
            ensure!(
                !body["reasoning"]
                    .get("effort")
                    .is_some_and(|value| value.as_str() != Some(effort.as_str())),
                "model parameters conflict with resolved effort"
            );
            body["reasoning"]["effort"] = json!(effort.as_str());
        }
        Wire::Anthropic => {
            let budget = match effort {
                EffortLevel::Low => 2048,
                EffortLevel::Medium | EffortLevel::Auto => 4096,
                EffortLevel::High => 8192,
                EffortLevel::Xhigh => 16384,
            };
            ensure!(
                body.get("thinking").is_none(),
                "model parameters conflict with resolved effort"
            );
            let ceiling = body["max_tokens"].as_u64().context("missing max_tokens")?;
            ensure!(ceiling > 1024, "output budget cannot fit native thinking");
            body["thinking"] =
                json!({"type":"enabled","budget_tokens":(budget as u64).min(ceiling - 1)});
        }
        Wire::Gemini => {
            let budget = match effort {
                EffortLevel::Low => 1024,
                EffortLevel::Medium | EffortLevel::Auto => 4096,
                EffortLevel::High => 8192,
                EffortLevel::Xhigh => 16384,
            };
            ensure!(
                body["generationConfig"].get("thinkingConfig").is_none(),
                "model parameters conflict with resolved effort"
            );
            body["generationConfig"]["thinkingConfig"] = json!({"thinkingBudget":budget});
        }
        Wire::Ollama => {
            ensure!(
                body.get("think").is_none(),
                "model parameters conflict with resolved effort"
            );
            body["think"] = json!(effort != EffortLevel::Low);
        }
    }
    Ok(())
}

#[derive(Default)]
pub struct FrameDecoder {
    buffer: Vec<u8>,
    scanned: usize,
}
impl FrameDecoder {
    pub fn push(&mut self, bytes: &[u8], ndjson: bool) -> Result<Vec<String>> {
        self.buffer.extend_from_slice(bytes);
        ensure!(
            self.buffer.len() <= 2 * 1024 * 1024,
            "provider frame too large"
        );
        let mut frames = vec![];
        let mut consumed = 0;
        loop {
            let end = (consumed.max(self.scanned)..self.buffer.len()).find_map(|i| {
                let suffix = &self.buffer[i..];
                if ndjson && suffix[0] == b'\n' {
                    Some((i, 1))
                } else if !ndjson && suffix.starts_with(b"\n\n") {
                    Some((i, 2))
                } else if !ndjson && suffix.starts_with(b"\r\n\r\n") {
                    Some((i, 4))
                } else {
                    None
                }
            });
            let Some((at, len)) = end else { break };
            let frame = std::str::from_utf8(&self.buffer[consumed..at + len])?;
            consumed = at + len;
            let data = if ndjson {
                frame.trim().to_string()
            } else {
                frame
                    .lines()
                    .filter_map(|l| {
                        l.strip_prefix("data:")
                            .map(|s| s.strip_prefix(' ').unwrap_or(s))
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            };
            if !data.is_empty() {
                frames.push(data);
            }
        }
        self.buffer.drain(..consumed);
        self.scanned = self.buffer.len().saturating_sub(3);
        Ok(frames)
    }
}
#[derive(Default)]
struct PartialCall {
    id: String,
    name: String,
    args: String,
}
#[derive(Default)]
struct Accumulator {
    text: String,
    calls: BTreeMap<usize, PartialCall>,
    ready: Vec<ToolCall>,
    usage: Usage,
    done: bool,
    native: Vec<Value>,
    blocks: BTreeMap<usize, Value>,
    reasoning: String,
}
impl Accumulator {
    /// Anthropic counts uncached input apart from cache writes and reads;
    /// `input_tokens` here is all three.
    fn anthropic_input(&mut self, usage: &Value) {
        let fresh = usage["input_tokens"].as_u64().unwrap_or(0);
        let written = usage["cache_creation_input_tokens"].as_u64().unwrap_or(0);
        let read = usage["cache_read_input_tokens"].as_u64().unwrap_or(0);
        self.usage.input_tokens = fresh.saturating_add(written).saturating_add(read);
        self.usage.cache_write_tokens = written;
        self.usage.cache_read_tokens = read;
    }

    fn document(&mut self, wire: &Wire, v: &Value) -> Result<String> {
        ensure!(v.get("error").is_none(), "provider returned an error");
        match wire {
            Wire::OpenaiResponses => {
                ensure!(
                    v["status"] == "completed",
                    "provider did not complete the response"
                );
                let mut text = String::new();
                for item in v["output"].as_array().into_iter().flatten() {
                    self.push(
                        wire,
                        &json!({"type":"response.output_item.done","item":item}),
                    )?;
                    for block in item["content"].as_array().into_iter().flatten() {
                        if block["type"] == "output_text" {
                            text.push_str(block["text"].as_str().unwrap_or_default());
                        }
                    }
                }
                self.text.push_str(&text);
                self.push(
                    wire,
                    &json!({"type":"response.completed","response":{"usage":v["usage"]}}),
                )?;
                Ok(text)
            }
            Wire::Anthropic => {
                self.push(
                    wire,
                    &json!({"type":"message_start","message":{"usage":v["usage"]}}),
                )?;
                let mut text = String::new();
                for (index, block) in v["content"].as_array().into_iter().flatten().enumerate() {
                    self.push(
                        wire,
                        &json!({"type":"content_block_start","index":index,"content_block":block}),
                    )?;
                    if block["type"] == "text" {
                        text.push_str(block["text"].as_str().unwrap_or_default());
                    }
                    if block["type"] == "tool_use" {
                        self.calls
                            .get_mut(&index)
                            .context("tool start missing")?
                            .args = block["input"].to_string();
                    }
                }
                self.text.push_str(&text);
                self.push(wire,&json!({"type":"message_delta","delta":{"stop_reason":v["stop_reason"]},"usage":v["usage"]}))?;
                self.done = true;
                Ok(text)
            }
            _ => self.push(wire, v),
        }
    }
    fn push(&mut self, wire: &Wire, v: &Value) -> Result<String> {
        if v.get("error").is_some() || v["type"] == "error" {
            bail!("provider returned a stream error");
        }
        let mut text = String::new();
        match wire {
            Wire::OpenaiChat => {
                for choice in v["choices"].as_array().into_iter().flatten() {
                    let delta = choice
                        .get("delta")
                        .or_else(|| choice.get("message"))
                        .unwrap_or(&Value::Null);
                    if let Some(t) = delta["content"].as_str() {
                        text.push_str(t);
                    }
                    if let Some(t) = delta["reasoning_content"].as_str() {
                        self.reasoning.push_str(t);
                    }
                    for (position, call) in delta["tool_calls"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .enumerate()
                    {
                        let index = call["index"].as_u64().unwrap_or(position as u64) as usize;
                        let c = self.calls.entry(index).or_default();
                        if let Some(id) = call["id"].as_str() {
                            c.id = id.into();
                        }
                        if let Some(name) = call["function"]["name"].as_str() {
                            c.name.push_str(name);
                        }
                        if let Some(args) = call["function"]["arguments"].as_str() {
                            c.args.push_str(args);
                        }
                    }
                    if !choice["finish_reason"].is_null() {
                        ensure!(
                            !["length", "content_filter"]
                                .contains(&choice["finish_reason"].as_str().unwrap_or("")),
                            "provider did not complete this generation"
                        );
                        self.done = true;
                    }
                }
                self.usage.input_tokens = v["usage"]["prompt_tokens"]
                    .as_u64()
                    .unwrap_or(self.usage.input_tokens);
                self.usage.output_tokens = v["usage"]["completion_tokens"]
                    .as_u64()
                    .unwrap_or(self.usage.output_tokens);
                // OpenAI reports cached prompt tokens in the details; DeepSeek
                // as its cache hits. Both are part of prompt_tokens.
                if let Some(cached) = v["usage"]["prompt_tokens_details"]["cached_tokens"]
                    .as_u64()
                    .or_else(|| v["usage"]["prompt_cache_hit_tokens"].as_u64())
                {
                    self.usage.cache_read_tokens = cached;
                }
            }
            Wire::OpenaiResponses => match v["type"].as_str().unwrap_or("") {
                "response.output_text.delta" => text.push_str(v["delta"].as_str().unwrap_or("")),
                "response.output_item.done" => {
                    let item = &v["item"];
                    self.native.push(item.clone());
                    if item["type"] == "function_call" {
                        self.ready.push(ToolCall {
                            provider_data: serde_json::Value::Null,
                            id: item["call_id"].as_str().context("missing call id")?.into(),
                            name: item["name"].as_str().context("missing name")?.into(),
                            arguments: tool_arguments(
                                item["arguments"].as_str().context("missing arguments")?,
                            ),
                        });
                    }
                }
                "response.completed" => {
                    self.done = true;
                    self.usage.input_tokens =
                        v["response"]["usage"]["input_tokens"].as_u64().unwrap_or(0);
                    self.usage.output_tokens = v["response"]["usage"]["output_tokens"]
                        .as_u64()
                        .unwrap_or(0);
                    self.usage.cache_read_tokens =
                        v["response"]["usage"]["input_tokens_details"]["cached_tokens"]
                            .as_u64()
                            .unwrap_or(0);
                }
                "response.failed" | "response.incomplete" => {
                    bail!("provider did not complete the response")
                }
                _ => {}
            },
            Wire::Anthropic => {
                let index = v["index"].as_u64().unwrap_or(0) as usize;
                match v["type"].as_str().unwrap_or("") {
                    "message_start" => self.anthropic_input(&v["message"]["usage"]),
                    "content_block_start" => {
                        let block = &v["content_block"];
                        ensure!(block.is_object(), "invalid provider content block");
                        self.blocks.insert(index, block.clone());
                        if block["type"] == "tool_use" {
                            self.calls.insert(
                                index,
                                PartialCall {
                                    id: block["id"].as_str().context("missing id")?.into(),
                                    name: block["name"].as_str().context("missing name")?.into(),
                                    args: String::new(),
                                },
                            );
                        }
                    }
                    "content_block_delta" => {
                        if let Some(block) = self.blocks.get_mut(&index) {
                            for field in ["text", "thinking", "signature"] {
                                if let Some(delta) = v["delta"][field].as_str() {
                                    if block[field].is_null() {
                                        block[field] = Value::String(String::new());
                                    }
                                    if let Value::String(prior) = &mut block[field] {
                                        ensure!(
                                            prior.len() + delta.len() <= 2 * 1024 * 1024,
                                            "provider content block exceeds limit"
                                        );
                                        prior.push_str(delta);
                                    }
                                }
                            }
                        }
                        if let Some(t) = v["delta"]["text"].as_str() {
                            text.push_str(t);
                        }
                        if let Some(t) = v["delta"]["partial_json"].as_str() {
                            self.calls
                                .get_mut(&index)
                                .context("tool delta without start")?
                                .args
                                .push_str(t);
                        }
                    }
                    "message_delta" => {
                        ensure!(
                            v["delta"]["stop_reason"] != "max_tokens",
                            "provider output limit reached"
                        );
                        self.usage.output_tokens =
                            v["usage"]["output_tokens"].as_u64().unwrap_or(0);
                        // Newer responses repeat the input counts here.
                        if v["usage"]["input_tokens"].is_u64() {
                            self.anthropic_input(&v["usage"]);
                        }
                    }
                    "message_stop" => self.done = true,
                    _ => {}
                }
            }
            Wire::Gemini => {
                ensure!(
                    v["promptFeedback"].get("blockReason").is_none(),
                    "provider declined this request"
                );
                for candidate in v["candidates"].as_array().into_iter().flatten() {
                    for part in candidate["content"]["parts"]
                        .as_array()
                        .into_iter()
                        .flatten()
                    {
                        if part["thought"] != true
                            && let Some(t) = part["text"].as_str()
                        {
                            text.push_str(t);
                        }
                        if let Some(call) = part.get("functionCall") {
                            self.ready.push(ToolCall {
                                provider_data: json!({"wire":"gemini","part":part}),
                                id: new_id(),
                                name: call["name"].as_str().context("missing tool name")?.into(),
                                arguments: call["args"].clone(),
                            });
                        }
                    }
                    if candidate.get("finishReason").is_some() {
                        ensure!(
                            candidate["finishReason"] == "STOP",
                            "provider stopped without completing the generation"
                        );
                        self.done = true;
                    }
                }
                self.usage.input_tokens = v["usageMetadata"]["promptTokenCount"]
                    .as_u64()
                    .unwrap_or(self.usage.input_tokens);
                self.usage.output_tokens = v["usageMetadata"]["candidatesTokenCount"]
                    .as_u64()
                    .unwrap_or(self.usage.output_tokens);
                self.usage.cache_read_tokens = v["usageMetadata"]["cachedContentTokenCount"]
                    .as_u64()
                    .unwrap_or(self.usage.cache_read_tokens);
            }
            Wire::Ollama => {
                if let Some(t) = v["message"]["content"].as_str() {
                    text.push_str(t);
                }
                for call in v["message"]["tool_calls"].as_array().into_iter().flatten() {
                    self.ready.push(ToolCall {
                        provider_data: serde_json::Value::Null,
                        id: new_id(),
                        name: call["function"]["name"]
                            .as_str()
                            .context("missing tool name")?
                            .into(),
                        arguments: call["function"]["arguments"].clone(),
                    });
                }
                if v["done"] == true {
                    ensure!(
                        v["done_reason"] != "length",
                        "provider output limit reached"
                    );
                    self.done = true;
                    self.usage.input_tokens = v["prompt_eval_count"].as_u64().unwrap_or(0);
                    self.usage.output_tokens = v["eval_count"].as_u64().unwrap_or(0);
                }
            }
        }
        self.text.push_str(&text);
        Ok(text)
    }
    fn finish(mut self) -> Result<Completion> {
        for (index, call) in self.calls {
            let arguments = tool_arguments(&call.args);
            if let Some(block) = self.blocks.get_mut(&index) {
                block["input"] = arguments.clone();
            }
            self.ready.push(ToolCall {
                provider_data: serde_json::Value::Null,
                id: if call.id.is_empty() {
                    new_id()
                } else {
                    call.id
                },
                name: call.name,
                arguments,
            });
        }
        ensure!(self.ready.len() <= 16, "too many tool calls");
        Ok(Completion {
            text: self.text,
            calls: self.ready,
            usage: self.usage,
            model: String::new(),
            provider_data: if !self.native.is_empty() {
                json!({"wire":"openai_responses","items":self.native})
            } else if !self.blocks.is_empty() {
                json!({"wire":"anthropic","items":self.blocks.into_values().collect::<Vec<_>>()})
            } else if !self.reasoning.is_empty() {
                json!({"wire":"openai_chat","reasoning_content":self.reasoning})
            } else {
                Value::Null
            },
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn malformed_anthropic_blocks_are_errors_and_empty_frames_are_linear() -> anyhow::Result<()> {
        for block in [
            serde_json::json!("x"),
            serde_json::json!([]),
            serde_json::json!(1),
        ] {
            let mut accumulator = super::Accumulator::default();
            assert!(accumulator.push(&layeragent_config::Wire::Anthropic, &serde_json::json!({"type":"content_block_start","index":0,"content_block":block})).is_err());
        }
        let mut decoder = super::FrameDecoder::default();
        let started = std::time::Instant::now();
        assert!(decoder.push(&vec![b'\n'; 1024 * 1024], false)?.is_empty());
        assert!(started.elapsed() < std::time::Duration::from_secs(3));
        Ok(())
    }
    use super::*;
    #[test]
    fn recompilation_preserves_pinned_context_and_complete_tool_batches() -> Result<()> {
        let mut assistant = Message::text("assistant", "x".repeat(4000));
        assistant.tool_calls.push(ToolCall {
            id: "call".into(),
            name: "read_file".into(),
            arguments: json!({}),
            provider_data: Value::Null,
        });
        let mut tool = Message::text("tool", "y".repeat(4000));
        tool.tool_call_id = Some("call".into());
        let messages = vec![
            Message::text("system", "pinned requirement"),
            Message::text("user", "canonical request"),
            assistant,
            tool,
            Message::text("assistant", "latest evidence"),
        ];
        let reduced = compile_window(&messages, &[], 500)?;
        assert_eq!(reduced.len(), 3);
        assert_eq!(reduced[0].content, "pinned requirement");
        assert_eq!(reduced[1].content, "canonical request");
        assert_eq!(reduced[2].content, "latest evidence");
        assert!(compile_window(&messages, &[], 1).is_err());
        Ok(())
    }
    #[test]
    fn native_effort_uses_wire_fields_and_respects_output_ceiling() -> Result<()> {
        use layeragent_protocol::EffortLevel;
        let mut provider = Provider {
            wire: Wire::OpenaiResponses,
            base_url: "https://fixture.invalid".into(),
            key_env: None,
            oauth: None,
            headers: Default::default(),
        };
        let mut responses = json!({"reasoning":{"summary":"auto"}});
        apply_native_effort(&provider, &mut responses, EffortLevel::High)?;
        assert_eq!(
            responses["reasoning"],
            json!({"effort":"high","summary":"auto"})
        );
        assert!(responses.get("reasoning_effort").is_none());
        assert!(apply_native_effort(&provider, &mut responses, EffortLevel::Low).is_err());
        provider.wire = Wire::OpenaiChat;
        let mut chat = json!({});
        apply_native_effort(&provider, &mut chat, EffortLevel::Low)?;
        assert_eq!(chat, json!({"reasoning_effort":"low"}));
        provider.wire = Wire::Anthropic;
        let mut anthropic = json!({"max_tokens":2048});
        apply_native_effort(&provider, &mut anthropic, EffortLevel::Xhigh)?;
        assert_eq!(anthropic["thinking"]["budget_tokens"], 2047);
        assert!(
            apply_native_effort(&provider, &mut json!({"max_tokens":1024}), EffortLevel::Low)
                .is_err()
        );
        provider.wire = Wire::Gemini;
        let mut gemini = json!({"generationConfig":{}});
        apply_native_effort(&provider, &mut gemini, EffortLevel::High)?;
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"]["thinkingBudget"],
            8192
        );
        provider.wire = Wire::Ollama;
        let mut ollama = json!({});
        apply_native_effort(&provider, &mut ollama, EffortLevel::Medium)?;
        assert_eq!(ollama["think"], true);
        Ok(())
    }

    #[test]
    fn fragmented_unicode_and_crlf() -> Result<()> {
        let frame = "data: {\"text\":\"acción 🦀\"}\r\n\r\n".as_bytes();
        for n in 1..frame.len() {
            let mut d = FrameDecoder::default();
            let mut frames = d.push(&frame[..n], false)?;
            frames.extend(d.push(&frame[n..], false)?);
            assert_eq!(frames, vec!["{\"text\":\"acción 🦀\"}"]);
        }
        Ok(())
    }
    #[test]
    fn fragmented_tool_arguments() -> Result<()> {
        let mut a = Accumulator::default();
        a.push(&Wire::OpenaiChat,&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"read_file","arguments":"{\"path\":"}}]}}]}))?;
        a.push(&Wire::OpenaiChat,&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"a\"}"}}]},"finish_reason":"tool_calls"}]}))?;
        assert_eq!(a.finish()?.calls[0].arguments, json!({"path":"a"}));
        Ok(())
    }

    #[test]
    fn invalid_tool_arguments_are_marked_not_fatal() -> Result<()> {
        let mut a = Accumulator::default();
        a.push(&Wire::OpenaiChat,&json!({"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"read_file","arguments":"{\"path\": nope"}}]},"finish_reason":"tool_calls"}]}))?;
        let completion = a.finish()?;
        assert_eq!(
            completion.calls[0].arguments,
            json!({INVALID_ARGUMENTS_KEY: "{\"path\": nope"})
        );
        Ok(())
    }
    #[test]
    fn incomplete_and_declined_generations_are_not_successful() {
        for (wire, value) in [
            (
                Wire::OpenaiChat,
                json!({"choices":[{"finish_reason":"length"}]}),
            ),
            (
                Wire::OpenaiChat,
                json!({"choices":[{"finish_reason":"content_filter"}]}),
            ),
            (Wire::OpenaiResponses, json!({"type":"response.incomplete"})),
            (
                Wire::Anthropic,
                json!({"type":"message_delta","delta":{"stop_reason":"max_tokens"}}),
            ),
            (
                Wire::Gemini,
                json!({"promptFeedback":{"blockReason":"SAFETY"}}),
            ),
            (
                Wire::Gemini,
                json!({"candidates":[{"finishReason":"MAX_TOKENS"}]}),
            ),
            (Wire::Ollama, json!({"done":true,"done_reason":"length"})),
        ] {
            assert!(Accumulator::default().push(&wire, &value).is_err());
        }
    }
    #[test]
    fn non_streaming_documents_support_multiple_calls_and_native_reasoning() -> Result<()> {
        let mut chat = Accumulator::default();
        chat.document(&Wire::OpenaiChat,&json!({"choices":[{"message":{"content":"","reasoning_content":"private reasoning","tool_calls":[{"id":"a","function":{"name":"first","arguments":"{}"}},{"id":"b","function":{"name":"second","arguments":"{\"x\":1}"}}]},"finish_reason":"tool_calls"}]}))?;
        let completion = chat.finish()?;
        assert_eq!(completion.calls.len(), 2);
        assert_eq!(completion.calls[1].name, "second");
        assert_eq!(
            completion.provider_data["reasoning_content"],
            "private reasoning"
        );
        let mut anthropic = Accumulator::default();
        anthropic.document(&Wire::Anthropic,&json!({"type":"message","stop_reason":"tool_use","content":[{"type":"thinking","thinking":"analysis","signature":"signed"},{"type":"tool_use","id":"a","name":"first","input":{"x":1}}],"usage":{"input_tokens":10,"output_tokens":5}}))?;
        let completion = anthropic.finish()?;
        assert_eq!(completion.calls[0].arguments, json!({"x":1}));
        assert_eq!(completion.provider_data["items"][0]["signature"], "signed");
        assert_eq!(completion.usage.output_tokens, 5);
        let mut responses = Accumulator::default();
        responses.document(&Wire::OpenaiResponses,&json!({"status":"completed","output":[{"type":"reasoning","encrypted_content":"encrypted"},{"type":"message","role":"assistant","content":[{"type":"output_text","text":"finished"}]}],"usage":{"input_tokens":10,"output_tokens":3}}))?;
        assert_eq!(responses.finish()?.text, "finished");
        Ok(())
    }
    fn cached_model(prompt_cache: bool) -> Model {
        Model {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 200_000,
            tools: true,
            emulate_tools: false,
            input_per_million: None,
            output_per_million: None,
            parameters: Default::default(),
            notes: None,
            team_access: Default::default(),
            cache_read_per_million: None,
            cache_write_per_million: None,
            prompt_cache,
        }
    }

    #[test]
    fn anthropic_requests_mark_their_stable_prefix_only_when_caching() -> Result<()> {
        let provider = Provider {
            wire: Wire::Anthropic,
            base_url: "https://api.example.test".into(),
            key_env: None,
            oauth: None,
            headers: Default::default(),
        };
        let tool = |name: &str| ToolDefinition {
            name: name.into(),
            description: "a tool".into(),
            parameters: json!({"type":"object"}),
        };
        let mut call = Message::text("assistant", "reading");
        call.tool_calls = vec![ToolCall {
            provider_data: Value::Null,
            id: "c1".into(),
            name: "read_file".into(),
            arguments: json!({"path":"a"}),
        }];
        let messages = vec![
            Message::text("system", "You are an agent."),
            Message::text("user", "Fix the parser"),
            call.clone(),
            Message::tool(&call.tool_calls[0], &json!({"content":"fn main() {}"})),
        ];
        let tools = [tool("read_file"), tool("write_file")];
        let (_, plain) = format_request(&provider, &cached_model(false), &messages, &tools, 100)?;
        assert_eq!(plain["system"], "You are an agent.");
        assert!(!plain.to_string().contains("cache_control"));

        let (_, body) = format_request(&provider, &cached_model(true), &messages, &tools, 100)?;
        let mark = json!({"type":"ephemeral"});
        assert_eq!(body["system"][0]["text"], "You are an agent.");
        assert_eq!(body["system"][0]["cache_control"], mark);
        assert!(body["tools"][0].get("cache_control").is_none());
        assert_eq!(body["tools"][1]["cache_control"], mark, "the last tool");
        let last = body["messages"]
            .as_array()
            .context("messages")?
            .last()
            .context("last")?;
        let blocks = last["content"].as_array().context("blocks")?;
        assert_eq!(blocks.last().context("block")?["type"], "tool_result");
        assert_eq!(blocks.last().context("block")?["cache_control"], mark);
        assert_eq!(
            body.to_string().matches("cache_control").count(),
            3,
            "within Anthropic's limit of four marks"
        );
        Ok(())
    }

    #[test]
    fn cached_input_tokens_are_counted_for_every_provider() -> Result<()> {
        let mut chat = Accumulator::default();
        chat.push(&Wire::OpenaiChat, &json!({"choices":[],"usage":{"prompt_tokens":1200,"completion_tokens":40,"prompt_tokens_details":{"cached_tokens":1000}}}))?;
        assert_eq!(
            (chat.usage.input_tokens, chat.usage.cache_read_tokens),
            (1200, 1000)
        );
        let mut deepseek = Accumulator::default();
        deepseek.push(&Wire::OpenaiChat, &json!({"choices":[],"usage":{"prompt_tokens":900,"completion_tokens":10,"prompt_cache_hit_tokens":640,"prompt_cache_miss_tokens":260}}))?;
        assert_eq!(
            (
                deepseek.usage.input_tokens,
                deepseek.usage.cache_read_tokens
            ),
            (900, 640)
        );
        let mut responses = Accumulator::default();
        responses.push(&Wire::OpenaiResponses, &json!({"type":"response.completed","response":{"usage":{"input_tokens":500,"output_tokens":7,"input_tokens_details":{"cached_tokens":384}}}}))?;
        assert_eq!(responses.usage.cache_read_tokens, 384);
        let mut anthropic = Accumulator::default();
        anthropic.push(&Wire::Anthropic, &json!({"type":"message_start","message":{"usage":{"input_tokens":12,"cache_creation_input_tokens":300,"cache_read_input_tokens":4000,"output_tokens":1}}}))?;
        anthropic.push(&Wire::Anthropic, &json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":55}}))?;
        assert_eq!(
            anthropic.usage,
            Usage {
                input_tokens: 4312,
                output_tokens: 55,
                cache_read_tokens: 4000,
                cache_write_tokens: 300,
            },
            "Anthropic's input is fresh, written and read tokens together"
        );
        let mut document = Accumulator::default();
        document.document(&Wire::Anthropic, &json!({"type":"message","stop_reason":"end_turn","content":[{"type":"text","text":"ok"}],"usage":{"input_tokens":5,"cache_read_input_tokens":95,"output_tokens":2}}))?;
        assert_eq!(
            (
                document.usage.input_tokens,
                document.usage.cache_read_tokens
            ),
            (100, 95)
        );
        let mut gemini = Accumulator::default();
        gemini.push(&Wire::Gemini, &json!({"candidates":[],"usageMetadata":{"promptTokenCount":2000,"candidatesTokenCount":30,"cachedContentTokenCount":1500}}))?;
        assert_eq!(
            (gemini.usage.input_tokens, gemini.usage.cache_read_tokens),
            (2000, 1500)
        );
        Ok(())
    }

    #[test]
    fn streamed_chat_requests_ask_for_usage() -> Result<()> {
        let provider = Provider {
            wire: Wire::OpenaiChat,
            base_url: "https://api.deepseek.com".into(),
            key_env: None,
            oauth: None,
            headers: Default::default(),
        };
        let (_, body) = format_request(
            &provider,
            &cached_model(false),
            &[Message::text("user", "hi")],
            &[],
            100,
        )?;
        assert_eq!(body["stream_options"]["include_usage"], true);
        Ok(())
    }

    #[test]
    fn anthropic_stream_keeps_signed_thinking_with_the_matching_provider() -> Result<()> {
        let mut a = Accumulator::default();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"analysis"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"signed"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"a","name":"first","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"x\":1}"}}),
            json!({"type":"message_stop"}),
        ] {
            a.push(&Wire::Anthropic, &event)?;
        }
        let mut completion = a.finish()?;
        completion.provider_data["provider"] = json!("fixture");
        completion.provider_data["model"] = json!("model");
        let mut message = Message::text("assistant", "");
        message.tool_calls = completion.calls;
        message.provider_data = completion.provider_data;
        let provider = Provider {
            wire: Wire::Anthropic,
            base_url: "https://api.example.test".into(),
            key_env: None,
            oauth: None,
            headers: Default::default(),
        };
        let mut model = Model {
            provider: "fixture".into(),
            id: "model".into(),
            context_window: 8192,
            tools: true,
            emulate_tools: false,
            input_per_million: None,
            output_per_million: None,
            parameters: Default::default(),
            notes: None,
            team_access: Default::default(),
            cache_read_per_million: None,
            cache_write_per_million: None,
            prompt_cache: false,
        };
        let (_, body) =
            format_request(&provider, &model, std::slice::from_ref(&message), &[], 100)?;
        assert_eq!(body["messages"][0]["content"][0]["signature"], "signed");
        assert_eq!(body["messages"][0]["content"][1]["input"], json!({"x":1}));
        model.provider = "other".into();
        let (_, body) = format_request(&provider, &model, &[message], &[], 100)?;
        assert_eq!(body["messages"][0]["content"][0]["type"], "tool_use");
        Ok(())
    }
}
