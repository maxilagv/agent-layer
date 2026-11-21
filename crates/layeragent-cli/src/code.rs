use super::*;
use layeragent_sandbox::Sandbox;
use std::io::Write;
#[derive(clap::Subcommand)]
pub enum Command {
    /// Download pinned tools into this profile's private directory, then configure them.
    Setup,
    Status,
    /// Run a read-only code query with the configured native confinement.
    Query {
        #[arg(value_parser=["search","inspect","references","diagnostics"])]
        operation: String,
        #[arg(default_value = ".")]
        workspace: PathBuf,
        #[arg(long, default_value = "{}")]
        arguments: String,
    },
    Index {
        #[arg(default_value = ".")]
        workspace: PathBuf,
        #[arg(long, default_value = "")]
        query: String,
    },
}
pub async fn run(home: &std::path::Path, profile: &str, command: Command) -> Result<()> {
    match command {
        Command::Query {
            operation,
            workspace,
            arguments,
        } => {
            let engine = layeragent_core::Engine::new(home.to_path_buf(), profile.into())?;
            let scope = layeragent_protocol::Scope::local();
            let store = engine.store(&scope).await?;
            let workspace = workspace.canonicalize()?;
            let session = store.create_session(&scope.principal, &workspace).await?;
            let config = engine.config().await;
            let call = layeragent_protocol::ToolCall {
                id: layeragent_protocol::new_id(),
                name: format!("code_{operation}"),
                provider_data: serde_json::Value::Null,
                arguments: serde_json::from_str(&arguments)?,
            };
            let ctx = layeragent_tools::ToolContext {
                git_review: None,
                write_scope: None,
                scope: &scope,
                session_id: &session.id,
                turn_id: "code-query",
                workspace: &workspace,
                store: &store,
                config: &config,
                cancel: tokio_util::sync::CancellationToken::new(),
                stream: None,
                agents: None,
                team: None,
                session: None,
            };
            let value = engine.tools.execute(&call, &ctx).await?;
            println!("{value}");
        }
        Command::Status => {
            let c = Config::load(home, profile)?;
            println!(
                "{}",
                json!({"languages":["typescript","python","rust","java","csharp"],"configured":c.code_servers.keys().collect::<Vec<_>>(),"qualification":"availability is not native verification"})
            );
        }
        Command::Setup => {
            let tools = home.join("code-tools");
            private_dir(&tools)?;
            let input=json!({"home":tools,"package":include_str!("../../../assets/code-tools/package.json"),"lock":include_str!("../../../assets/code-tools/package-lock.json")}).to_string();
            let mut child = std::process::Command::new("python3")
                .args([
                    "-I",
                    "-c",
                    include_str!("../../../scripts/setup_code_tools.py"),
                ])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()?;
            child
                .stdin
                .take()
                .context("setup stdin missing")?
                .write_all(input.as_bytes())?;
            let result = child.wait_with_output()?;
            ensure!(
                result.status.success(),
                "language tool setup failed; configuration unchanged"
            );
            let servers: BTreeMap<String, layeragent_config::CodeServer> =
                serde_json::from_slice(&result.stdout)?;
            // Preserve the operator's configuration and other profiles.
            let config_path = if profile == "default" {
                home.join("config.toml")
            } else {
                home.join("profiles").join(format!("{profile}.toml"))
            };
            let mut doc =
                std::fs::read_to_string(&config_path)?.parse::<toml_edit::DocumentMut>()?;
            let table = toml::to_string(&json!({"code_servers":servers}))?
                .parse::<toml_edit::DocumentMut>()?;
            doc["code_servers"] = table["code_servers"].clone();
            let mut temporary = tempfile::NamedTempFile::new_in(
                config_path.parent().context("config parent missing")?,
            )?;
            temporary.write_all(doc.to_string().as_bytes())?;
            temporary.as_file().sync_all()?;
            temporary.persist(config_path)?;
            println!(
                "{}",
                json!({"prepared":true,"languages":servers.keys().collect::<Vec<_>>(),"qualification":"run native LSP acceptance before claiming support"})
            );
        }
        Command::Index { workspace, query } => {
            let c = Config::load(home, profile)?;
            c.register_secrets();
            let mut policy = c.policy;
            policy.network = false;
            policy.write = false;
            policy.write_roots.clear();
            policy.max_output_bytes = 16 * 1024 * 1024;
            let native = layeragent_sandbox::NativeSandbox::new(std::env::current_exe()?);
            let result = native
                .execute(
                    layeragent_sandbox::ExecRequest {
                        argv: vec![
                            std::env::current_exe()?.to_string_lossy().into_owned(),
                            "__code_index".into(),
                        ],
                        workspace: workspace.canonicalize()?,
                        policy,
                        stdin: Some(json!({"query":query}).to_string()),
                    },
                    tokio_util::sync::CancellationToken::new(),
                    None,
                )
                .await?;
            ensure!(
                result.code == Some(0) && !result.truncated,
                "confined index failed"
            );
            let mut value: serde_json::Value = serde_json::from_str(&result.stdout)?;
            layeragent_protocol::redact::redact_value(&mut value);
            println!("{}", value["result"]);
        }
    }
    Ok(())
}
