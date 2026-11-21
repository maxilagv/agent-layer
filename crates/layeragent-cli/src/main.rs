#![forbid(unsafe_code)]
mod backup;
mod client;
mod code;
mod godeye;
mod launch;
mod mcp_client;
mod remote;
mod setup;
mod team;
mod tui;
use anyhow::{Context, Result, ensure};
use clap::{CommandFactory, Parser, Subcommand};
use layeragent_config::{Config, Model, Provider, Wire, default_home, private_dir};
use serde_json::json;
use std::{collections::BTreeMap, path::PathBuf};

#[derive(Parser)]
#[command(
    name = "layeragent",
    version,
    about = "Personalizable, model-independent engineering runtime"
)]
struct Args {
    #[arg(long, global = true, env = "LAYERAGENT_HOME")]
    home: Option<PathBuf>,
    #[arg(long, global = true, default_value = "default")]
    profile: String,
    #[command(subcommand)]
    command: Option<Command>,
}
#[derive(Subcommand)]
enum Command {
    /// Prepare or inspect isolated language tooling.
    Code {
        #[command(subcommand)]
        command: code::Command,
    },
    /// Manage project permissions and the encrypted self-hosted remote bridge.
    Remote {
        #[command(subcommand)]
        command: remote::RemoteCommand,
    },
    /// Create, verify or restore an encrypted private backup.
    Backup {
        #[command(subcommand)]
        command: backup::BackupCommand,
    },
    /// Initialize private configuration; model IDs are chosen by the operator.
    Init {
        #[arg(long)]
        model: Option<String>,
        #[arg(long, default_value = "ollama")]
        protocol: String,
        #[arg(long, default_value = "http://127.0.0.1:11434")]
        base_url: String,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long, default_value_t = 32768)]
        context_window: u64,
    },
    /// Execute a prompt through the shared local runtime.
    Run {
        prompt: String,
        #[arg(short, long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        execution: team::ExecutionOptions,
    },
    /// Inspect and direct a durable cooperative team.
    Team {
        #[command(subcommand)]
        command: team::TeamCommand,
    },
    /// Bug-hunting audit, peer review and operator-approved attack.
    Godeye {
        #[command(subcommand)]
        command: godeye::Command,
    },
    /// Resume a stored session.
    Resume {
        session: String,
        prompt: String,
        #[arg(long)]
        json: bool,
    },
    /// Interactive terminal client.
    /// Tell the agent who you are: how technical, your language, a default
    /// budget and where you publish. Without options it shows the profile.
    Profile {
        #[arg(long, value_parser = ["none", "some", "expert"])]
        technical: Option<String>,
        #[arg(long)]
        language: Option<String>,
        #[arg(long)]
        budget_usd: Option<f64>,
        #[arg(long)]
        publish: Option<String>,
        #[arg(long)]
        notes: Option<String>,
        /// Remove the profile before applying the options.
        #[arg(long)]
        clear: bool,
    },
    /// What a task spent, per model and agent depth, with hints to spend less.
    Cost {
        task: String,
        #[arg(long)]
        json: bool,
    },
    Tui {
        #[arg(short, long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        session: Option<String>,
    },
    /// Run the daemon and authenticated HTTP API.
    Serve {
        #[arg(long)]
        ipc_only: bool,
    },
    /// Serve the shared web interface on the loopback interface.
    Web {
        /// Loopback address to bind. Non-loopback addresses are refused.
        #[arg(long, default_value = "127.0.0.1:9474")]
        bind: String,
        /// Directory with the built frontend. Defaults to the local build.
        #[arg(long)]
        assets: Option<PathBuf>,
    },
    /// Guided, resumable first-run setup.
    Setup {
        /// `run` continues the wizard, `status` prints the saved progress.
        #[arg(default_value = "run")]
        action: String,
        #[arg(long)]
        provider: Option<String>,
        #[arg(long)]
        model: Option<String>,
        /// Provider protocol, for example `openai_chat` or `anthropic`.
        #[arg(long)]
        protocol: Option<String>,
        #[arg(long)]
        base_url: Option<String>,
        /// Environment variable that already holds the credential.
        #[arg(long)]
        key_env: Option<String>,
        /// Read the credential from standard input into the system credential store.
        #[arg(long)]
        key_stdin: bool,
        /// Workspace used by the isolation test.
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Stop the local runtime and cancel its active work.
    Stop,
    /// Verify host confinement capabilities without changing host security settings.
    Doctor {
        #[arg(long)]
        json: bool,
    },
    /// The agent's own browser: show what will be used, install it, or try it on a URL.
    Browser {
        #[arg(value_parser=["status","install","open"])]
        #[arg(default_value = "status")]
        action: String,
        /// URL for `open`.
        url: Option<String>,
        /// Reserved visible-mode request; currently rejected by the hardened backend.
        #[arg(long)]
        visible: bool,
    },
    /// Inspect, validate, or reload layered configuration.
    Config {
        #[arg(default_value = "show")]
        action: String,
    },
    Models,
    /// Expose the shared runtime through MCP over stdio.
    Mcp {
        #[command(subcommand)]
        command: Option<mcp_client::Command>,
    },
    Sessions,
    /// Offline artifact retention; dry run unless --apply is supplied.
    Artifacts {
        #[arg(value_parser=["prune"])]
        action: String,
        #[arg(long, default_value_t = 30)]
        older_than_days: u32,
        #[arg(long, default_value = "default")]
        tenant: String,
        /// Delete listed old bytes; historical references will become unavailable.
        #[arg(long)]
        apply: bool,
    },
    Auth {
        #[arg(value_parser=["login","logout"])]
        action: String,
        provider: String,
    },
    /// Skills: list, verify, versions, rollback; and for skills from
    /// catalogs or without fixtures: import (a directory or an https Git
    /// repository), quarantine, review, accept, reject.
    Skills {
        #[arg(value_parser=["list","verify","versions","rollback","import","quarantine","review","accept","reject"])]
        #[arg(default_value = "list")]
        action: String,
        /// The skill's name, or what to import.
        name: Option<String>,
        #[arg(long)]
        hash: Option<String>,
    },
    Memory {
        query: String,
        #[arg(short, long, default_value = ".")]
        workspace: PathBuf,
    },
    Rea {
        #[arg(value_parser=["inspect","ledger","verify","seal"])]
        action: String,
        path: Option<PathBuf>,
        #[arg(long)]
        key_env: Option<String>,
        #[arg(long)]
        seal_file: Option<PathBuf>,
        #[arg(long)]
        trusted_signer: Option<String>,
    },
    Completions {
        shell: clap_complete::Shell,
    },
}
/// Writing to a closed stdout (`layeragent ... | head`) ends output, not the
/// process with a panic; exit like the default SIGPIPE disposition would.
fn exit_quietly_on_broken_pipe() {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = info
            .payload()
            .downcast_ref::<String>()
            .map(String::as_str)
            .or_else(|| info.payload().downcast_ref::<&str>().copied())
            .unwrap_or_default();
        if broken_pipe(payload) {
            std::process::exit(141);
        }
        default(info);
    }));
}
fn broken_pipe(message: &str) -> bool {
    message.contains("Broken pipe (os error 32)")
        || message.contains("kind: BrokenPipe")
        || (message.starts_with("failed printing to stdout")
            && (message.contains("os error 232") || message.contains("os error 109")))
}
/// Hidden helper arguments are produced by LayerAgent itself and must be UTF-8;
/// anything else is refused with an error rather than a panic.
fn helper_args() -> Result<Vec<String>> {
    std::env::args_os()
        .enumerate()
        .map(|(index, arg)| {
            arg.into_string()
                .map_err(|_| anyhow::anyhow!("argument {index} is not valid UTF-8"))
        })
        .collect()
}
fn main() {
    exit_quietly_on_broken_pipe();
    if let Err(error) = dispatch() {
        eprintln!(
            "LayerAgent: {}",
            layeragent_protocol::redact::redact_text(&format!("{error:#}"))
        );
        std::process::exit(1);
    }
}
fn dispatch() -> Result<()> {
    // Only LayerAgent's own helper entry points are read as strings here; user
    // arguments go to clap, which reports invalid UTF-8 as a usage error.
    let first = std::env::args_os().nth(1);
    let helper = first
        .as_deref()
        .and_then(std::ffi::OsStr::to_str)
        .is_some_and(|s| s.starts_with("__"));
    let raw = if helper { helper_args()? } else { Vec::new() };
    if raw.get(1).is_some_and(|s| s == "__embed_worker") {
        return layeragent_storage::embedding_worker_main(
            raw.get(2).context("embedding model required")?,
            PathBuf::from(raw.get(3).context("embedding cache required")?),
        );
    }
    if raw.get(1).is_some_and(|s| s == "__code_index") {
        return layeragent_code::helper();
    }
    if raw.get(1).is_some_and(|s| s == "__rea_inspect") {
        println!(
            "{}",
            layeragent_rea::inspect_file(std::path::Path::new(
                raw.get(2).context("inspection path required")?
            ))?
        );
        return Ok(());
    }
    if raw.get(1).is_some_and(|s| s == "__sandbox_inner") {
        ensure!(
            raw.len() >= 5 && raw[3] == "--",
            "invalid sandbox helper invocation"
        );
        let spec: layeragent_sandbox::InnerSpec = serde_json::from_str(&raw[2])?;
        return layeragent_sandbox::inner(&spec, &raw[4..]);
    }
    if raw.get(1).is_some_and(|s| s == "__browser_inner") {
        ensure!(
            raw.len() >= 5 && raw[3] == "--",
            "invalid browser helper invocation"
        );
        let spec: layeragent_sandbox::BrowserInnerSpec = serde_json::from_str(&raw[2])?;
        return layeragent_sandbox::browser_inner(&spec, &raw[4..]);
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let result = runtime.block_on(entry());
    // Dropping the runtime would wait forever for a blocking task that never returns.
    runtime.shutdown_timeout(std::time::Duration::from_secs(5));
    result
}
async fn entry() -> Result<()> {
    let args = Args::parse();
    let home = args.home.unwrap_or_else(default_home);
    let profile = args.profile;
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "warn".into()),
        )
        .with_writer(std::io::stderr)
        .init();
    let command = args.command.unwrap_or(Command::Tui {
        workspace: PathBuf::from("."),
        session: None,
    });
    let _home_lease = if matches!(
        &command,
        Command::Init { .. } | Command::Skills { .. } | Command::Rea { .. }
    ) {
        Some(layeragent_storage::backup::runtime_lease(&home)?)
    } else {
        None
    };
    match command {
        Command::Code { command } => code::run(&home, &profile, command).await?,
        Command::Remote { command } => remote::dispatch(command).await?,
        Command::Backup { command } => backup::dispatch(&home, command)?,
        Command::Artifacts {
            action: _,
            older_than_days,
            tenant,
            apply,
        } => {
            let _lease = layeragent_storage::backup::maintenance_lease(&home)?;
            let store =
                layeragent_storage::Storage::open(&home.join("data").join(&profile), &tenant)?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &store.prune_artifacts(older_than_days, apply).await?
                )?
            );
        }
        Command::Init {
            model,
            protocol,
            base_url,
            key_env,
            context_window,
        } => {
            private_dir(&home)?;
            let path = home.join("config.toml");
            ensure!(
                !path.exists(),
                "configuration already exists: {}",
                path.display()
            );
            let mut c = Config::default();
            if let Some(id) = model {
                let wire: Wire = serde_json::from_value(json!(protocol))?;
                c.providers.insert(
                    "primary".into(),
                    Provider {
                        wire,
                        base_url,
                        key_env,
                        oauth: None,
                        headers: BTreeMap::new(),
                    },
                );
                c.models.insert(
                    "primary".into(),
                    Model {
                        provider: "primary".into(),
                        id,
                        context_window,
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
                    },
                );
                c.primary = "primary".into();
            }
            c.validate()?;
            layeragent_config::write_private_config(&path, &toml_string(&c)?)?;
            println!(
                "Created {}\nRun layeragent doctor before executing tools.",
                path.display()
            );
        }
        Command::Browser {
            action,
            url,
            visible,
        } => {
            let config = Config::load(&home, &profile)?;
            match action.as_str() {
                "install" => {
                    let path = layeragent_browser::install::ensure_browser(
                        &home,
                        config.browser.executable.as_deref(),
                        true,
                    )
                    .await?;
                    println!("Browser ready: {}", path.display());
                }
                "open" => {
                    let url = url.context("usage: layeragent browser open <url> [--visible]")?;
                    let manager = layeragent_browser::BrowserManager::default();
                    let session = manager
                        .open("cli", &home, &config.browser, visible.then_some(true))
                        .await?;
                    let view = session.page.navigate(&url).await?;
                    println!("{}", serde_json::to_string_pretty(&view)?);
                    if visible {
                        println!("Window is open; press Enter to close it.");
                        let _ = tokio::io::AsyncBufReadExt::read_line(
                            &mut tokio::io::BufReader::new(tokio::io::stdin()),
                            &mut String::new(),
                        )
                        .await;
                    }
                    manager.close_owner("cli");
                }
                _ => println!(
                    "{}",
                    serde_json::to_string_pretty(&layeragent_browser::status(
                        &home,
                        &config.browser
                    ))?
                ),
            }
        }
        Command::Doctor { json } => {
            // Validate the selected profile before deciding which host capabilities
            // it actually requires; invalid configuration must never be bypassed.
            let config = Config::load(&home, &profile)?;
            let checks = doctor_report(
                layeragent_sandbox::doctor(&config.policy.limits).await,
                config.policy.limits.cgroup,
            );
            let ok = doctor_passed(&checks);
            if json {
                println!("{}", serde_json::to_string_pretty(&checks)?);
            } else {
                for c in checks {
                    println!("{} {}: {}", doctor_label(&c), c.check.name, c.check.detail);
                }
            }
            ensure!(
                ok,
                "host verification failed; confined execution is unavailable"
            );
        }
        Command::Config { action } => {
            let config = Config::load(&home, &profile)?;
            match action.as_str() {
                "schema" => println!("{}", serde_json::to_string_pretty(&Config::schema())?),
                "validate" => println!("Configuration valid ({})", config.revision()),
                "reload" => {
                    let client = client::Client::connect(&home, &profile).await?;
                    println!("{}", client.post("/v1/config/reload", json!({})).await?);
                }
                "show" | "explain" => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &json!({"precedence":["defaults",home.join("config.toml"),home.join("profiles").join(format!("{profile}.toml"))],"revision":config.revision(),"effective":config})
                    )?
                ),
                _ => anyhow::bail!("unknown config action"),
            }
        }
        Command::Stop => {
            let client = client::Client::connect(&home, &profile).await?;
            client.post("/v1/shutdown", json!({})).await?;
            println!("Runtime stopping");
        }
        Command::Serve { ipc_only } => serve(home, profile, ipc_only).await?,
        Command::Web { bind, assets } => web(home, profile, bind, assets).await?,
        Command::Setup {
            action,
            provider,
            model,
            protocol,
            base_url,
            key_env,
            key_stdin,
            workspace,
        } => {
            let options = setup::SetupOptions {
                provider,
                model,
                protocol,
                base_url,
                key_env,
                key_stdin,
                workspace,
            };
            match action.as_str() {
                "run" => {
                    let state = setup::run(&home, &profile, &options).await?;
                    let blocked = state.blocked_capabilities();
                    if !blocked.is_empty() {
                        println!("Blocked capabilities: {}", blocked.join(", "));
                    }
                }
                "status" => {
                    let state = setup::SetupState::load(&home)?;
                    setup::print_state(&state);
                    if let Some(next) = setup::next_step(&state) {
                        println!("next step: {next}");
                    }
                    let blocked = state.blocked_capabilities();
                    if !blocked.is_empty() {
                        println!("Blocked capabilities: {}", blocked.join(", "));
                    }
                }
                other => anyhow::bail!("unknown setup action {other}"),
            }
        }
        Command::Run {
            prompt,
            workspace,
            session,
            model,
            json,
            execution,
        } => {
            let options = execution.body()?;
            let client = client::Client::connect(&home, &profile).await?;
            let session = client.session(session, workspace).await?;
            client
                .print_turn_options(&session, &prompt, model, json, options)
                .await?;
        }
        Command::Team { command } => {
            let client = client::Client::connect(&home, &profile).await?;
            team::dispatch(&client, command).await?;
        }
        Command::Godeye { command } => godeye::dispatch(&home, &profile, command).await?,
        Command::Resume {
            session,
            prompt,
            json,
        } => {
            let client = client::Client::connect(&home, &profile).await?;
            client.print_turn(&session, &prompt, None, json).await?;
        }
        Command::Profile {
            technical,
            language,
            budget_usd,
            publish,
            notes,
            clear,
        } => {
            let profile = setup::set_operator(
                &home,
                setup::OperatorUpdate {
                    technical: technical.as_deref().map(str::parse).transpose()?,
                    language,
                    default_budget_usd: budget_usd,
                    publish,
                    notes,
                    clear,
                },
            )?;
            println!(
                "Nivel técnico: {}\nIdioma: {}\nPresupuesto por defecto: {}\nPublicación: {}\nNotas: {}",
                profile
                    .technical
                    .map_or("sin configurar", |level| level.as_str()),
                profile.language.as_deref().unwrap_or("sin configurar"),
                profile
                    .default_budget_usd
                    .map_or("sin configurar".to_string(), |budget| format!(
                        "US${budget:.2}"
                    )),
                profile.publish.as_deref().unwrap_or("sin configurar"),
                profile.notes.as_deref().unwrap_or("sin notas"),
            );
        }
        Command::Cost { task, json } => {
            team::identifier(&task)?;
            let client = client::Client::connect(&home, &profile).await?;
            let report = client.get(&format!("/v1/tasks/{task}/usage")).await?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", team::cost_summary(&report));
            }
        }
        Command::Tui { workspace, session } => {
            launch::run(&home, &profile, workspace, session).await?;
        }
        Command::Mcp {
            command: Some(command),
        } => mcp_client::run(&home, &profile, command).await?,
        Command::Mcp { command: None } => {
            use rmcp::ServiceExt;
            let client = client::Client::connect(&home, &profile).await?;
            let service = layeragent_gateway::mcp::McpService {
                backend: std::sync::Arc::new(client),
            }
            .serve(rmcp::transport::stdio())
            .await?;
            service.waiting().await?;
        }
        Command::Models => {
            let client = client::Client::connect(&home, &profile).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&client.get("/v1/models").await?)?
            );
        }
        Command::Sessions => {
            let client = client::Client::connect(&home, &profile).await?;
            println!(
                "{}",
                serde_json::to_string_pretty(&client.get("/v1/sessions").await?)?
            );
        }
        Command::Auth { action, provider } => {
            let c = Config::load(&home, &profile)?;
            let p = c.providers.get(&provider).context("provider not found")?;
            if action == "login" {
                layeragent_providers::login(&provider, p).await?;
            } else {
                layeragent_providers::logout(&provider, p)?;
            }
        }
        Command::Memory { query, workspace } => {
            let client = client::Client::connect(&home, &profile).await?;
            println!("{}",serde_json::to_string_pretty(&client.post("/v1/memory/search",json!({"workspace":workspace.canonicalize()?.to_string_lossy(),"query":query})).await?)?);
        }
        Command::Skills { action, name, hash } => {
            let c = Config::load(&home, &profile)?;
            let state = home
                .join("data")
                .join(&profile)
                .join("tenants/default/principals/owner");
            match action.as_str() {
                "list" => println!(
                    "{}",
                    serde_json::to_string_pretty(&layeragent_skills::discover(&state, &c)?)?
                ),
                "verify" => {
                    let name = name.context("skill name required")?;
                    let sandbox = layeragent_sandbox::NativeSandbox::new(std::env::current_exe()?);
                    println!(
                        "{}",
                        layeragent_skills::verify_and_promote(
                            &state,
                            &name,
                            &sandbox,
                            tokio_util::sync::CancellationToken::new()
                        )
                        .await?
                    );
                }
                "versions" => {
                    let name = name.context("skill name required")?;
                    layeragent_protocol::validate_name(&name)?;
                    let directory = state.join("skill-versions");
                    let mut versions = Vec::new();
                    if directory.is_dir() {
                        for entry in std::fs::read_dir(directory)? {
                            let entry = entry?;
                            if entry.file_type()?.is_dir()
                                && let Some(hash) = entry
                                    .file_name()
                                    .to_string_lossy()
                                    .strip_prefix(&format!("{name}-"))
                            {
                                versions.push(hash.to_string());
                            }
                        }
                    }
                    versions.sort();
                    println!("{}", json!({"skill":name,"archived_versions":versions}));
                }
                "rollback" => {
                    layeragent_skills::rollback(
                        &state,
                        &name.context("skill name required")?,
                        &hash.context("--hash required")?,
                    )?;
                    println!("Skill version restored");
                }
                "import" => {
                    let source = name.context("a directory or an https Git URL to import")?;
                    let imported = if source.starts_with("https://") {
                        skills_from_git(
                            &state,
                            &source,
                            hash.as_deref()
                                .context("--hash with the reviewed full Git commit is required")?,
                        )?
                    } else {
                        let path = PathBuf::from(&source).canonicalize()?;
                        layeragent_skills::import(&state, &path, &path.to_string_lossy())?
                    };
                    for skill in &imported {
                        match skill["status"].as_str() {
                            Some("quarantined") => println!(
                                "En cuarentena: {} · {}{}",
                                skill["name"].as_str().unwrap_or("?"),
                                skill["description"].as_str().unwrap_or(""),
                                skill["scripts"]
                                    .as_array()
                                    .filter(|s| !s.is_empty())
                                    .map(|s| format!(
                                        " · incluye scripts: {}",
                                        s.iter()
                                            .filter_map(|v| v.as_str())
                                            .collect::<Vec<_>>()
                                            .join(", ")
                                    ))
                                    .unwrap_or_default()
                            ),
                            _ => println!(
                                "Rechazada: {} · {}",
                                skill["path"],
                                skill["reason"].as_str().unwrap_or("")
                            ),
                        }
                    }
                    println!(
                        "Leelas con `layeragent skills review NOMBRE` y activalas con `layeragent skills accept NOMBRE`."
                    );
                }
                "quarantine" => println!(
                    "{}",
                    serde_json::to_string_pretty(&layeragent_skills::quarantined(&state)?)?
                ),
                "review" => {
                    let review =
                        layeragent_skills::review(&state, &name.context("skill name required")?)?;
                    println!(
                        "{}",
                        team::terminal_text(&serde_json::to_string_pretty(&review)?)
                    );
                    println!(
                        "{} · {}\nOrigen: {}\nArchivos: {}\nScripts: {}\nEnlaces: {}\n\n{}",
                        review["name"].as_str().unwrap_or("?"),
                        review["description"].as_str().unwrap_or(""),
                        review["source"].as_str().unwrap_or("desconocido"),
                        review["files"],
                        review["scripts"],
                        review["links"],
                        team::terminal_text(review["skill_md"].as_str().unwrap_or("")),
                    );
                }
                "accept" => println!(
                    "{}",
                    layeragent_skills::accept(
                        &state,
                        &name.context("skill name required")?,
                        &hash.context("--hash from skills review is required")?
                    )?
                ),
                "reject" => {
                    layeragent_skills::reject(&state, &name.context("skill name required")?)?;
                    println!("Skill descartada");
                }
                _ => anyhow::bail!("unknown skills action"),
            }
        }
        Command::Rea {
            action,
            path,
            key_env,
            seal_file,
            trusted_signer,
        } => {
            let state = home.join("data").join(&profile);
            let store = layeragent_storage::Storage::open(&state, "default")?;
            match action.as_str() {
                "inspect" => println!(
                    "{}",
                    serde_json::to_string_pretty(
                        &layeragent_rea::inspect(&store, &path.context("artifact path required")?)
                            .await?
                    )?
                ),
                "ledger" => println!("{}", serde_json::to_string_pretty(&store.ledger().await?)?),
                "verify" => {
                    let seal: serde_json::Value = serde_json::from_slice(&std::fs::read(
                        seal_file.context("--seal-file required")?,
                    )?)?;
                    layeragent_rea::verify_seal_trusted(
                        &seal,
                        &store.ledger().await?,
                        &trusted_signer.context("--trusted-signer required")?,
                    )?;
                    println!("Ledger matches trusted seal");
                }
                "seal" => {
                    let key = std::env::var(key_env.context("--key-env required")?)
                        .context("signing key environment variable missing")?;
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&layeragent_rea::seal(
                            &store.ledger().await?,
                            &key
                        )?)?
                    );
                }
                _ => unreachable!(),
            }
        }
        Command::Completions { shell } => {
            let mut script = Vec::new();
            clap_complete::generate(shell, &mut Args::command(), "layeragent", &mut script);
            use std::io::Write;
            match std::io::stdout().lock().write_all(&script) {
                Err(error) if error.kind() == std::io::ErrorKind::BrokenPipe => {}
                other => other?,
            }
        }
    }
    Ok(())
}
#[derive(serde::Serialize)]
struct DoctorCheck {
    #[serde(flatten)]
    check: layeragent_sandbox::Diagnostic,
    required: bool,
}

fn doctor_report(
    checks: Vec<layeragent_sandbox::Diagnostic>,
    require_cgroup: bool,
) -> Vec<DoctorCheck> {
    checks
        .into_iter()
        .map(|check| {
            let required = match check.name.as_str() {
                "node" => false,
                "cgroup_v2" => require_cgroup,
                _ => true,
            };
            DoctorCheck { check, required }
        })
        .collect()
}

fn doctor_passed(checks: &[DoctorCheck]) -> bool {
    checks.iter().all(|c| !c.required || c.check.available)
}

fn doctor_label(check: &DoctorCheck) -> &'static str {
    if check.check.available {
        "OK"
    } else if check.required {
        "FAIL"
    } else {
        "WARN"
    }
}

fn toml_string(c: &Config) -> Result<String> {
    Ok(toml::to_string_pretty(c)?)
}
/// Serves the shared web interface on loopback.
///
/// The daemon keeps working when this process stops; only the browser
/// surface is bound here.
async fn web(home: PathBuf, profile: String, bind: String, assets: Option<PathBuf>) -> Result<()> {
    let address: std::net::SocketAddr = bind.parse().context("invalid bind address")?;
    ensure!(
        address.ip().is_loopback(),
        "the web interface only binds to loopback addresses"
    );
    // The daemon is started on demand and keeps running afterwards.
    let client = client::Client::connect(&home, &profile).await?;
    drop(client);
    let assets = assets.unwrap_or_else(|| default_web_assets(&home));
    ensure!(
        assets.join("index.html").is_file(),
        "web assets are not installed; provide an explicit trusted --assets directory"
    );
    let config = layeragent_web::WebConfig::new(address, home, profile, assets);
    let (app, code) = layeragent_web::build(&config)?;
    println!("LayerAgent web interface: http://{address}");
    println!("Access code (single use): {code}");
    println!("The code is shown once. It cannot be recovered later.");
    let shutdown = tokio_util::sync::CancellationToken::new();
    let token = shutdown.clone();
    tokio::spawn(async move {
        let _ = tokio::signal::ctrl_c().await;
        token.cancel();
    });
    layeragent_web::serve_app(app, address, shutdown).await?;
    Ok(())
}

/// Locates the built frontend.
fn default_web_assets(home: &std::path::Path) -> PathBuf {
    home.join("web")
}

async fn serve(home: PathBuf, profile: String, ipc_only: bool) -> Result<()> {
    use fs2::FileExt;
    private_dir(&home)?;
    let runtime = home.join("runtime");
    private_dir(&runtime)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(runtime.join(format!("{profile}.lock")))?;
    lock.try_lock_exclusive()
        .context("a runtime already owns this profile")?;
    let engine = layeragent_core::Engine::new(home.clone(), profile.clone())?;
    engine.store(&layeragent_protocol::Scope::local()).await?;
    let config = engine.config().await;
    layeragent_gateway::start_channel_workers(engine.clone());
    #[cfg(unix)]
    {
        let path = runtime.join(format!("{profile}.sock"));
        if path.exists() {
            std::fs::remove_file(&path)?;
        }
        // sun_path holds 108 bytes on Linux and 104 on macOS/BSD, NUL included.
        let limit = if cfg!(target_os = "linux") { 107 } else { 103 };
        anyhow::ensure!(
            path.as_os_str().len() <= limit,
            "runtime socket path {} exceeds the {limit}-byte platform limit; use a shorter LayerAgent home",
            path.display()
        );
        let listener = tokio::net::UnixListener::bind(&path)
            .with_context(|| format!("binding runtime socket {}", path.display()))?;
        let router =
            layeragent_gateway::router(layeragent_gateway::ApiState::new(engine.clone(), true));
        let token = engine.shutdown.clone();
        tokio::spawn(async move {
            if let Err(e) = axum::serve(listener, router)
                .with_graceful_shutdown(token.cancelled_owned())
                .await
            {
                tracing::error!(error=%e,"IPC server failed");
            }
        });
    }
    #[cfg(not(unix))]
    if ipc_only {
        // Loopback TCP stands in for a UNIX socket; a per-run secret authenticates callers.
        let token = format!(
            "{}{}",
            layeragent_protocol::new_id(),
            layeragent_protocol::new_id()
        );
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();
        std::fs::write(
            client::endpoint_path(&home, &profile),
            serde_json::to_vec(&client::Endpoint {
                port,
                token: token.clone(),
            })?,
        )?;
        let router = layeragent_gateway::router(
            layeragent_gateway::ApiState::new(engine.clone(), true).with_ipc_token(token),
        );
        let shutdown = engine.shutdown.clone();
        tokio::spawn(async move {
            if let Err(e) = layeragent_gateway::serve_bounded(
                listener,
                router,
                shutdown,
                layeragent_gateway::ConnectionLimits::default(),
            )
            .await
            {
                tracing::error!(error=%e,"IPC server failed");
            }
        });
    }
    force_exit_after_shutdown_grace(engine.shutdown.clone());
    let reload_engine = engine.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(std::time::Duration::from_secs(2));
        loop {
            tokio::select! { _=reload_engine.shutdown.cancelled()=>break, _=tick.tick()=>{} }
            if let Err(e) = reload_engine.reload().await {
                tracing::warn!(error=%e,"configuration reload rejected");
            }
        }
    });
    if ipc_only {
        tokio::select! {_=tokio::signal::ctrl_c()=>{},_=engine.shutdown.cancelled()=>{}}
        engine.shutdown_gracefully().await?;
    } else {
        ensure!(
            std::env::var(&config.gateway.token_env).is_ok(),
            "set {} to enable authenticated HTTP",
            config.gateway.token_env
        );
        let listener = tokio::net::TcpListener::bind(&config.gateway.bind).await?;
        let shutdown_engine = engine.clone();
        tokio::spawn(async move {
            tokio::select! {_=tokio::signal::ctrl_c()=>{},_=shutdown_engine.shutdown.cancelled()=>{}}
            shutdown_engine.stop();
        });
        let router =
            layeragent_gateway::router(layeragent_gateway::ApiState::new(engine.clone(), false));
        eprintln!("LayerAgent API listening on {}", config.gateway.bind);
        // Unauthenticated peers get a bounded share of descriptors; the owner-only
        // UNIX socket keeps the rest (see deploy/layeragent.service LimitNOFILE).
        layeragent_gateway::serve_bounded(
            listener,
            router,
            engine.shutdown.clone(),
            layeragent_gateway::ConnectionLimits::default(),
        )
        .await?;
        engine.shutdown_gracefully().await?;
    }
    let _ = std::fs::remove_file(runtime.join(format!("{profile}.sock")));
    let _ = std::fs::remove_file(client::endpoint_path(&home, &profile));
    drop(lock);
    Ok(())
}

/// Seconds a stopping daemon gets before the process exits regardless. Work that
/// never yields (a stuck blocking thread, a CPU-bound task on a worker) cannot
/// otherwise be interrupted, and the runtime would wait for it forever.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(30);
fn force_exit_after_shutdown_grace(shutdown: tokio_util::sync::CancellationToken) {
    tokio::spawn(async move {
        shutdown.cancelled().await;
        // A plain thread keeps counting even if every async worker is blocked.
        std::thread::spawn(|| {
            std::thread::sleep(SHUTDOWN_GRACE);
            eprintln!(
                "LayerAgent: shutdown exceeded {}s; exiting with work still running (it will be reconciled on restart)",
                SHUTDOWN_GRACE.as_secs()
            );
            std::process::exit(1);
        });
    });
}

/// Clones a public catalog without history and imports its skills.
fn skills_from_git(
    state: &std::path::Path,
    url: &str,
    commit: &str,
) -> Result<Vec<serde_json::Value>> {
    ensure!(
        url.starts_with("https://") && !url.contains(char::is_whitespace) && !url.contains('@'),
        "only https Git URLs without credentials can be imported"
    );
    ensure!(
        [40, 64].contains(&commit.len()) && commit.bytes().all(|b| b.is_ascii_hexdigit()),
        "full catalog commit hash required"
    );
    let scratch = state.join(".skill-import");
    private_dir(&scratch)?;
    let checkout = scratch.join(layeragent_protocol::new_id());
    let imported = (|| {
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "clone",
                "--no-checkout",
                "--quiet",
                "--",
                url,
            ])
            .arg(&checkout)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .status()
            .context("git is required to import from a repository")?;
        ensure!(status.success(), "git clone failed for {url}");
        let status = std::process::Command::new("git")
            .args([
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.attributesFile=/dev/null",
                "checkout",
                "--detach",
                commit,
            ])
            .current_dir(&checkout)
            .env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("HOME", "/nonexistent")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_ATTR_NOSYSTEM", "1")
            .status()?;
        ensure!(status.success(), "reviewed catalog commit is unavailable");
        layeragent_skills::import(state, &checkout, &format!("{url}@{commit}"))
    })();
    let _ = std::fs::remove_dir_all(&checkout);
    imported
}

#[cfg(test)]
mod doctor_tests {
    use super::*;

    #[test]
    fn cooperative_cli_parses_modes_controls_and_export_without_changing_defaults() -> Result<()> {
        let args = Args::try_parse_from(["layeragent", "run", "inspect"])?;
        let Some(Command::Run { execution, .. }) = args.command else {
            anyhow::bail!("run expected");
        };
        assert_eq!(execution.body()?["execution"], "delegated");
        let args = Args::try_parse_from([
            "layeragent",
            "run",
            "inspect",
            "--execution",
            "cooperative",
            "--template",
            "audit",
            "--max-tokens",
            "1000",
            "--max-seconds",
            "45",
            "--max-cost-usd",
            "1",
        ])?;
        let Some(Command::Run { execution, .. }) = args.command else {
            anyhow::bail!("run expected");
        };
        assert_eq!(
            execution.body()?["cooperative"]["limits"]["max_tokens"],
            1000
        );
        for command in [
            vec!["team", "watch", "task-one", "--json"],
            vec!["team", "pause", "task-one", "--reason", "wait"],
            vec!["team", "pause", "task-one", "--member", "reviewer"],
            vec!["team", "resume", "task-one", "--member", "reviewer"],
            vec![
                "team",
                "retire",
                "task-one",
                "reviewer",
                "--reason",
                "off track",
            ],
            vec!["team", "message", "task-one", "--to", "reviewer", "check"],
            vec!["team", "export", "task-one", "--format", "json"],
            vec!["team", "export", "task-one", "--format", "dead-ends"],
            vec!["team", "memory", "task-one", "--json"],
            vec!["cost", "task-one", "--json"],
            vec!["profile", "--technical", "none", "--language", "es"],
            vec!["run", "plan the shop", "--plan"],
            vec!["skills", "import", "examples/skills"],
            vec!["skills", "quarantine"],
            vec!["skills", "review", "cinematic-web"],
            vec!["skills", "accept", "cinematic-web"],
            vec!["skills", "reject", "cinematic-web"],
            vec!["run", "build it", "--budget-usd", "3"],
        ] {
            assert!(Args::try_parse_from(std::iter::once("layeragent").chain(command)).is_ok());
        }
        Ok(())
    }

    fn checks(unavailable: &str) -> Vec<layeragent_sandbox::Diagnostic> {
        [
            "user_namespace",
            "pid_namespace",
            "net_namespace",
            "all_namespaces",
            "landlock",
            "python3",
            "node",
            "cgroup_v2",
        ]
        .into_iter()
        .map(|name| layeragent_sandbox::Diagnostic {
            name: name.into(),
            available: name != unavailable,
            detail: "test capability".into(),
        })
        .collect()
    }

    #[test]
    fn configured_cgroups_are_required_and_optional_components_only_warn() {
        for (missing, required_cgroup, passed, label) in [
            ("user_namespace", false, false, "FAIL"),
            ("net_namespace", true, false, "FAIL"),
            ("landlock", false, false, "FAIL"),
            ("python3", false, false, "FAIL"),
            ("cgroup_v2", false, true, "WARN"),
            ("cgroup_v2", true, false, "FAIL"),
            ("node", false, true, "WARN"),
            ("node", true, true, "WARN"),
        ] {
            let report = doctor_report(checks(missing), required_cgroup);
            assert_eq!(
                doctor_passed(&report),
                passed,
                "missing {missing}, requested cgroup {required_cgroup}"
            );
            let check = report
                .iter()
                .find(|c| c.check.name == missing)
                .expect("fixture contains capability");
            assert_eq!(doctor_label(check), label);
        }
    }

    #[test]
    fn json_report_preserves_the_diagnostic_array_and_exposes_requirements() -> Result<()> {
        let report = doctor_report(checks("cgroup_v2"), false);
        let json = serde_json::to_value(&report)?;
        let entries = json
            .as_array()
            .context("doctor JSON must remain an array")?;
        let cgroup = entries
            .iter()
            .find(|c| c["name"] == "cgroup_v2")
            .context("cgroup check missing")?;
        assert_eq!(cgroup["available"], false);
        assert_eq!(cgroup["required"], false);
        assert_eq!(cgroup["detail"], "test capability");
        let namespace = entries
            .iter()
            .find(|c| c["name"] == "net_namespace")
            .context("namespace check missing")?;
        assert_eq!(namespace["required"], true);
        Ok(())
    }
}
