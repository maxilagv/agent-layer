//! Confined local code intelligence; no network or host-side project execution.
use super::*;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

pub async fn execute(tools: &Tools, call: &ToolCall, ctx: &ToolContext<'_>) -> Result<Value> {
    if matches!(call.name.as_str(), "code_references" | "code_diagnostics") {
        return lsp(call, ctx).await;
    }
    let workspace = ctx
        .workspace
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("index root unavailable or unauthorized"))?;
    let mut index_root = workspace.clone();
    if let Some(requested) = call.arguments["root"].as_str() {
        let requested = Path::new(requested);
        let resolved = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            workspace.join(requested)
        }
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("index root unavailable or unauthorized"))?;
        ensure!(
            resolved.is_dir()
                && !resolved
                    .components()
                    .any(|c| layeragent_config::is_secret_path_component(
                        &c.as_os_str().to_string_lossy()
                    )),
            "index root unavailable or unauthorized"
        );
        ensure!(
            resolved.starts_with(&workspace)
                || ctx
                    .config
                    .policy
                    .read_roots
                    .iter()
                    .filter_map(|p| p.canonicalize().ok())
                    .any(|p| resolved.starts_with(p)),
            "index root unavailable or unauthorized"
        );
        index_root = resolved;
    }
    let root = format!("{}::{}", workspace.display(), index_root.display());
    let mut args = call.arguments.clone();
    args["previous"] = ctx.store.code_index(&ctx.scope.principal, &root).await?;
    let mut policy = ctx.config.policy.clone();
    policy.network = false;
    policy.write = false;
    policy.write_roots.clear();
    policy.max_output_bytes = 16 * 1024 * 1024;
    policy.timeout_secs = policy.timeout_secs.min(30);
    let output = tools
        .sandbox
        .execute(
            ExecRequest {
                argv: vec![
                    std::env::current_exe()?.to_string_lossy().into_owned(),
                    "__code_index".into(),
                ],
                workspace: index_root.clone(),
                policy,
                stdin: Some(args.to_string()),
            },
            ctx.cancel.child_token(),
            None,
        )
        .await?;
    ensure!(
        output.code == Some(0) && !output.truncated,
        "confined code index failed or exceeded output limit"
    );
    let result: Value = serde_json::from_str(&output.stdout)?;
    if serde_json::to_vec(&result["index"])?.len() <= 8 * 1024 * 1024 {
        ctx.store
            .save_code_index(&ctx.scope.principal, &root, &result["index"])
            .await?;
    }
    let mut value = result["result"].clone();
    value["root"] = json!(index_root);
    layeragent_protocol::redact::redact_value(&mut value);
    Ok(value)
}
async fn send<W: tokio::io::AsyncWrite + Unpin>(writer: &mut W, value: Value) -> Result<()> {
    let body = serde_json::to_vec(&value)?;
    writer
        .write_all(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes())
        .await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}
async fn read<R: tokio::io::AsyncRead + Unpin>(reader: &mut BufReader<R>) -> Result<Value> {
    let mut length = None;
    let mut header = 0;
    loop {
        let mut line = String::new();
        let n = reader.take(8193).read_line(&mut line).await?;
        ensure!(n > 0, "LSP closed stream");
        header += n;
        ensure!(header <= 8192, "LSP header limit");
        if line == "\r\n" {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.eq_ignore_ascii_case("Content-Length")
        {
            ensure!(length.is_none(), "duplicate LSP length");
            length = Some(value.trim().parse::<usize>()?);
        }
    }
    let length = length.context("missing LSP length")?;
    ensure!(length <= 2 * 1024 * 1024, "LSP message limit");
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await?;
    Ok(serde_json::from_slice(&body)?)
}
fn filter_locations(value: &mut Value, roots: &[std::path::PathBuf]) {
    match value {
        Value::Array(values) => {
            for v in values.iter_mut() {
                filter_locations(v, roots);
            }
            values.retain(|v| !v.is_null());
        }
        Value::Object(object) => {
            for key in ["uri", "targetUri"] {
                if let Some(uri) = object.get(key).and_then(Value::as_str) {
                    let permitted = reqwest::Url::parse(uri)
                        .ok()
                        .and_then(|u| u.to_file_path().ok())
                        .and_then(|p| p.canonicalize().ok())
                        .is_some_and(|p| {
                            roots.iter().any(|root| p.starts_with(root))
                                && !p.components().any(|c| {
                                    layeragent_config::is_secret_path_component(
                                        &c.as_os_str().to_string_lossy(),
                                    )
                                })
                        });
                    if !permitted {
                        *value = Value::Null;
                        return;
                    }
                }
            }
            for v in object.values_mut() {
                filter_locations(v, roots);
            }
        }
        _ => {}
    }
}
async fn lsp(call: &ToolCall, ctx: &ToolContext<'_>) -> Result<Value> {
    let relative = call.arguments["path"].as_str().context("path required")?;
    let path = resolve_path(ctx.workspace, relative, false)?;
    let extension = path.extension().and_then(|s| s.to_str()).unwrap_or("");
    let language = match extension {
        "ts" | "tsx" | "js" | "jsx" => "typescript",
        "py" | "pyi" => "python",
        "rs" => "rust",
        "java" => "java",
        "cs" => "csharp",
        _ => bail!("unsupported LSP language"),
    };
    let Some(server) = ctx.config.code_servers.get(language) else {
        return Ok(
            json!({"status":"unavailable","language":language,"reason":"configure code_servers after explicit code setup","partial":true}),
        );
    };
    ensure!(!server.command.is_empty(), "empty language-server command");
    let mut policy = ctx.config.policy.clone();
    policy.network = false;
    policy.write = false;
    policy.write_roots.clear();
    policy.read_roots.extend(server.read_roots.clone());
    let native = NativeSandbox::new(std::env::current_exe()?);
    // Read through the same sandbox boundary; do not open project files on the host.
    let file = native
        .execute(
            ExecRequest {
                argv: vec![
                    "python3".into(),
                    "-I".into(),
                    "-c".into(),
                    include_str!("files.py").into(),
                    "read_file".into(),
                ],
                workspace: ctx.workspace.into(),
                policy: policy.clone(),
                stdin: Some(json!({"path":relative,"limit":65536}).to_string()),
            },
            ctx.cancel.child_token(),
            None,
        )
        .await?;
    ensure!(
        file.code == Some(0) && !file.truncated,
        "cannot read LSP input"
    );
    let file: Value = serde_json::from_str(&file.stdout)?;
    let text = file["text"].as_str().context("missing file text")?;
    ensure!(
        file["characters"].as_u64().unwrap_or(0) <= 65536,
        "LSP file exceeds current limit"
    );
    let mut process = native.spawn_language_server(
        &ExecRequest {
            argv: server.command.clone(),
            workspace: ctx.workspace.into(),
            policy,
            stdin: None,
        },
        language == "csharp",
    )?;
    let stderr = process
        .take_stderr()
        .context("language server diagnostics missing")?;
    let diagnostic = tokio::spawn(async move {
        let mut stderr = stderr;
        let mut kept = Vec::new();
        let mut buffer = [0; 1024];
        while let Ok(n) = stderr.read(&mut buffer).await {
            if n == 0 {
                break;
            }
            let left = 8192usize.saturating_sub(kept.len());
            kept.extend_from_slice(&buffer[..n.min(left)]);
        }
        kept
    });
    let (stdout, mut stdin) = process.take_io()?;
    let mut reader = BufReader::new(stdout);
    let root = ctx
        .workspace
        .canonicalize()
        .map_err(|_| anyhow::anyhow!("index root unavailable or unauthorized"))?;
    let mut source_roots = vec![root.clone()];
    source_roots.extend(
        server
            .read_roots
            .iter()
            .filter_map(|p| p.canonicalize().ok()),
    );
    let uri = reqwest::Url::from_file_path(&path)
        .map_err(|_| anyhow::anyhow!("invalid file URI"))?
        .to_string();
    let root_uri = reqwest::Url::from_directory_path(&root)
        .map_err(|_| anyhow::anyhow!("invalid root URI"))?
        .to_string();
    let work = async {
        send(&mut stdin,json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"processId":null,"rootUri":root_uri,"workspaceFolders":[{"uri":root_uri,"name":"workspace"}],"capabilities":{"general":{"positionEncodings":["utf-16"]},"workspace":{"configuration":true},"textDocument":{"definition":{"linkSupport":true},"publishDiagnostics":{"versionSupport":true},"hover":{"contentFormat":["plaintext"]}}},"initializationOptions":server.initialization_options}})).await?;
        let mut initialized = false;
        let mut requested = false;
        let mut request = Value::Null;
        let mut retries = 0;
        let mut diagnostics = Value::Null;
        let mut seen = 0;
        let mut notes = Vec::<String>::new();
        loop {
            seen += 1;
            ensure!(seen <= 2048, "LSP message count limit");
            let message = read(&mut reader).await?;
            if message["method"] == "window/logMessage" || message["method"] == "window/showMessage"
            {
                if notes.len() >= 8 {
                    notes.remove(0);
                }
                notes.push(
                    message["params"]["message"]
                        .as_str()
                        .unwrap_or("")
                        .chars()
                        .take(1024)
                        .collect(),
                );
            }
            if message["id"] == 1 && !initialized {
                ensure!(message.get("error").is_none(), "LSP initialize failed");
                ensure!(
                    message["result"]["capabilities"]["positionEncoding"]
                        .as_str()
                        .is_none_or(|encoding| encoding == "utf-16"),
                    "LSP did not negotiate UTF-16 positions"
                );
                initialized = true;
                send(
                    &mut stdin,
                    json!({"jsonrpc":"2.0","method":"initialized","params":{}}),
                )
                .await?;
                send(&mut stdin,json!({"jsonrpc":"2.0","method":"textDocument/didOpen","params":{"textDocument":{"uri":uri,"languageId":language,"version":1,"text":text}}})).await?;
                if call.name != "code_diagnostics" {
                    let operation = call.arguments["operation"].as_str().unwrap_or("references");
                    let method = match operation {
                        "definition" => "textDocument/definition",
                        "hover" => "textDocument/hover",
                        _ => "textDocument/references",
                    };
                    request = json!({"jsonrpc":"2.0","id":2,"method":method,"params":{"textDocument":{"uri":uri},"position":{"line":call.arguments["line"].as_u64().unwrap_or(1).saturating_sub(1),"character":call.arguments["column"].as_u64().unwrap_or(1).saturating_sub(1)},"context":{"includeDeclaration":true}}});
                    send(&mut stdin, request.clone()).await?;
                    requested = true;
                }
            } else if message["id"] == 2 && requested {
                ensure!(
                    message.get("error").is_none(),
                    "LSP operation unavailable or failed"
                );
                let mut result = message["result"].clone();
                if (result.is_null() || result.as_array().is_some_and(Vec::is_empty))
                    && retries < 25
                {
                    retries += 1;
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                    send(&mut stdin, request.clone()).await?;
                    continue;
                }
                filter_locations(&mut result, &source_roots);
                return Ok::<Value, anyhow::Error>(
                    json!({"status":"ready","method":"lsp","result":result,"path":relative,"sha256":file["sha256"],"position_encoding":"utf-16","server_notes":notes,"partial":result.is_null() || result.as_array().is_some_and(Vec::is_empty)}),
                );
            } else if message["method"] == "textDocument/publishDiagnostics"
                && message["params"]["uri"] == uri
                && message["params"]["version"].as_u64().is_none_or(|v| v == 1)
            {
                diagnostics = message["params"]["diagnostics"].clone();
                if call.name == "code_diagnostics" {
                    filter_locations(&mut diagnostics, &source_roots);
                    return Ok(
                        json!({"status":"ready","method":"lsp","diagnostics":diagnostics,"sha256":file["sha256"],"document_version":message["params"]["version"],"partial":message["params"]["version"] != 1}),
                    );
                }
            } else if message["method"] == "workspace/workspaceFolders"
                && message.get("id").is_some()
            {
                send(&mut stdin,json!({"jsonrpc":"2.0","id":message["id"],"result":[{"uri":root_uri,"name":"workspace"}]})).await?;
            } else if message["method"] == "workspace/configuration" && message.get("id").is_some()
            {
                let values = message["params"]["items"]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .map(|item| {
                                let section = item["section"].as_str().unwrap_or("");
                                let key = section.strip_prefix("rust-analyzer.").unwrap_or(section);
                                if key.is_empty() || key == "rust-analyzer" {
                                    server.initialization_options.clone()
                                } else {
                                    server
                                        .initialization_options
                                        .pointer(&format!("/{}", key.replace('.', "/")))
                                        .cloned()
                                        .unwrap_or(Value::Null)
                                }
                            })
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                send(
                    &mut stdin,
                    json!({"jsonrpc":"2.0","id":message["id"],"result":values}),
                )
                .await?;
            } else if matches!(
                message["method"].as_str(),
                Some("client/registerCapability" | "window/workDoneProgress/create")
            ) && message.get("id").is_some()
            {
                send(
                    &mut stdin,
                    json!({"jsonrpc":"2.0","id":message["id"],"result":null}),
                )
                .await?;
            } else if message.get("id").is_some() && message.get("method").is_some() {
                // No server-initiated edits, commands, or implicit configuration authority.
                send(&mut stdin,json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"unsupported server request"}})).await?;
            }
            let _ = &diagnostics;
        }
    };
    let result = tokio::select! {_ = ctx.cancel.cancelled()=>Err(anyhow::anyhow!("LSP cancelled")),result=tokio::time::timeout(std::time::Duration::from_secs(ctx.config.policy.timeout_secs.min(60)),work)=>match result {Ok(result)=>result,Err(_)=>Ok(json!({"status":"timeout","partial":true,"sha256":file["sha256"]}))}};
    process.close().await;
    let detail = diagnostic.await.unwrap_or_default();
    let result = result.map_err(|error| {
        anyhow::anyhow!(
            "{error}: {}",
            layeragent_protocol::redact::redact_text(&String::from_utf8_lossy(&detail))
        )
    });
    result.map(|mut value| {
        if value["partial"] == true {
            value["server_stderr"] = Value::String(String::from_utf8_lossy(&detail).into_owned());
        }
        layeragent_protocol::redact::redact_value(&mut value);
        value
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn rejects_unbounded_and_ambiguous_lsp_frames() -> Result<()> {
        for frame in [
            "Content-Length: 2097153\r\n\r\n",
            "Content-Length: 1\r\nContent-Length: 1\r\n\r\nx",
            "X: 1\r\n\r\n",
        ] {
            let mut reader = BufReader::new(frame.as_bytes());
            assert!(read(&mut reader).await.is_err());
        }
        let mut reader = BufReader::new(b"Content-Length: 2\r\n\r\n{}".as_slice());
        assert_eq!(read(&mut reader).await?, json!({}));
        Ok(())
    }
    #[test]
    fn foreign_and_sensitive_locations_are_removed() -> Result<()> {
        let dir = tempfile::tempdir()?;
        std::fs::write(dir.path().join("ok.rs"), "fn main(){}")?;
        std::fs::write(dir.path().join(".env"), "private")?;
        let uri = |p: &Path| {
            reqwest::Url::from_file_path(p)
                .map(|v| v.to_string())
                .map_err(|_| anyhow::anyhow!("URI"))
        };
        let mut values = json!([{"uri":uri(&dir.path().join("ok.rs"))?},{"uri":"file:///etc/passwd"},{"uri":uri(&dir.path().join(".env"))?}]);
        filter_locations(&mut values, &[dir.path().to_path_buf()]);
        assert_eq!(values.as_array().map(Vec::len), Some(1));
        Ok(())
    }
}
