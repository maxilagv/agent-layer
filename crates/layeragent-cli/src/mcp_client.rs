//! Operator-owned MCP configuration. Discovery never enables a connection.
use anyhow::{Context, Result, ensure};
use clap::Subcommand;
use layeragent_config::{Config, ExternalMcp, McpServer};
use layeragent_protocol::Scope;
use layeragent_tools::external_mcp;
use serde_json::json;
use std::{
    collections::BTreeSet,
    io::{IsTerminal, Read, Write},
    path::{Path, PathBuf},
};
use tokio_util::sync::CancellationToken;

#[derive(Subcommand)]
pub enum Command {
    /// Add a disabled connection, scoped to one project and identity.
    Add {
        name: String,
        #[arg(long)]
        workspace: PathBuf,
        #[arg(long, default_value = "default")]
        tenant: String,
        #[arg(long, default_value = "owner")]
        principal: String,
        #[arg(long, conflicts_with = "command", required_unless_present = "command")]
        url: Option<String>,
        /// Accept the remote service's entire credential authority, not read-only annotations.
        #[arg(long, requires = "url")]
        trust_remote_account: bool,
        #[arg(long, requires = "url")]
        key_env: Option<String>,
        /// Allow the confined local server to write inside this project.
        #[arg(long, conflicts_with = "url")]
        write: bool,
        /// Executable and arguments, following --. Local servers run offline and confined.
        #[arg(last=true, num_args=1.., conflicts_with="url")]
        command: Vec<String>,
    },
    /// Discover RFC 9728 and OAuth/OIDC metadata without credentials.
    OauthDiscover {
        name: String,
    },
    /// Authorize in a browser with PKCE and a loopback callback.
    OauthLogin {
        name: String,
        #[arg(long)]
        client_id: Option<String>,
        #[arg(long)]
        issuer: Option<String>,
        #[arg(long)]
        client_secret_env: Option<String>,
        #[arg(long)]
        client_metadata_url: Option<String>,
        #[arg(long)]
        scope: Vec<String>,
        #[arg(long)]
        redirect_port: Option<u16>,
        #[arg(long)]
        no_open: bool,
    },
    OauthStatus {
        name: String,
    },
    List,
    /// Connect and show the actual paginated tools/resources/prompts and review hash.
    Probe {
        name: String,
    },
    /// Check the observed catalog and enable only the named entries.
    Review {
        name: String,
        #[arg(long)]
        catalog_sha256: String,
        #[arg(long)]
        tool: Vec<String>,
        #[arg(long)]
        resource: Vec<String>,
        #[arg(long)]
        prompt: Vec<String>,
    },
    Disable {
        name: String,
    },
    Remove {
        name: String,
    },
    /// Store a bearer token in the OS credential store, read from a pipe (never argv).
    Login {
        name: String,
    },
    Logout {
        name: String,
    },
}

/// Edit only the selected profile's entry and retain other TOML, including comments.
fn save(
    home: &Path,
    profile: &str,
    original: &Config,
    name: &str,
    server: Option<&McpServer>,
) -> Result<()> {
    let directory = home.join("profiles");
    layeragent_config::private_dir(&directory)?;
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(directory.join(format!("{profile}.mcp.lock")))?;
    fs2::FileExt::try_lock_exclusive(&lock).context("another MCP edit is in progress")?;
    ensure!(
        Config::load(home, profile)?.revision() == original.revision(),
        "configuration changed during review; repeat the command"
    );
    let path = directory.join(format!("{profile}.toml"));
    let text = if path.exists() {
        std::fs::read_to_string(&path)?
    } else {
        String::new()
    };
    let mut document = text.parse::<toml_edit::DocumentMut>()?;
    if let Some(server) = server {
        let mut checked = original.clone();
        checked.mcp.insert(name.into(), server.clone());
        checked.validate()?;
        let entry = toml::to_string(server)?.parse::<toml_edit::DocumentMut>()?;
        if document.get("mcp").is_none() {
            document["mcp"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        document["mcp"][name] = toml_edit::Item::Table(entry.as_table().clone());
    } else {
        let base = home.join("config.toml");
        if base.exists() {
            let base: toml::Value = toml::from_str(&std::fs::read_to_string(base)?)?;
            ensure!(
                base.get("mcp").and_then(|m| m.get(name)).is_none(),
                "connection is inherited from base configuration; disable it or remove it in its source configuration"
            );
        }
        if let Some(table) = document
            .get_mut("mcp")
            .and_then(toml_edit::Item::as_table_mut)
        {
            table.remove(name);
        }
    }
    let mut temporary = tempfile::NamedTempFile::new_in(&directory)?;
    temporary.write_all(document.to_string().as_bytes())?;
    temporary.as_file().sync_all()?;
    ensure!(
        Config::load(home, profile)?.revision() == original.revision(),
        "configuration changed during edit"
    );
    temporary.persist(path)?;
    println!(
        "Saved MCP connection configuration for profile {profile}. The runtime watches configuration changes."
    );
    Ok(())
}

pub async fn run(home: &Path, profile: &str, command: Command) -> Result<()> {
    let config = Config::load(home, profile)?;
    config.register_secrets();
    match command {
        Command::Add {
            name,
            workspace,
            tenant,
            principal,
            url,
            trust_remote_account,
            key_env,
            write,
            command,
        } => {
            layeragent_protocol::validate_name(&name)?;
            ensure!(!config.mcp.contains_key(&name), "connection already exists");
            ensure!(
                !config
                    .mcp
                    .keys()
                    .any(|other| external_mcp::connection_id(other)
                        == external_mcp::connection_id(&name)),
                "connection identity collides with another name"
            );
            let workspace = workspace
                .canonicalize()
                .context("project workspace must exist")?;
            ensure!(workspace.is_dir(), "workspace must be a directory");
            let server = McpServer {
                adapter: Some(
                    if url.is_some() {
                        "trusted-http"
                    } else {
                        "confined-stdio"
                    }
                    .into(),
                ),
                command: if command.is_empty() {
                    None
                } else {
                    Some(command)
                },
                url,
                enabled: false,
                grant: None,
                external: Some(ExternalMcp {
                    scope: Scope { tenant, principal },
                    workspace,
                    catalog_sha256: None,
                    tools: BTreeSet::new(),
                    resources: BTreeSet::new(),
                    prompts: BTreeSet::new(),
                    trust_remote_account,
                    write,
                    key_env,
                    oauth: None,
                }),
            };
            save(home, profile, &config, &name, Some(&server))?;
        }
        Command::OauthDiscover { name } => {
            let server = config.mcp.get(&name).context("unknown MCP connection")?;
            println!(
                "{}",
                serde_json::to_string_pretty(
                    &layeragent_providers::mcp_oauth::discover(server).await?
                )?
            );
        }
        Command::OauthLogin {
            name,
            issuer,
            client_id,
            client_secret_env,
            client_metadata_url,
            scope,
            redirect_port,
            no_open,
        } => {
            let mut server = config
                .mcp
                .get(&name)
                .context("unknown MCP connection")?
                .clone();
            let grant = server
                .external
                .as_mut()
                .context("external HTTP connection required")?;
            ensure!(
                grant.key_env.is_none(),
                "remove key_env before switching to OAuth"
            );
            let o = grant.oauth.get_or_insert_with(Default::default);
            if issuer.is_some() {
                o.issuer = issuer;
            }
            if client_id.is_some() {
                o.client_id = client_id;
            }
            if client_secret_env.is_some() {
                o.client_secret_env = client_secret_env;
            }
            if client_metadata_url.is_some() {
                o.client_metadata_url = client_metadata_url;
            }
            if !scope.is_empty() {
                o.scopes = scope;
            }
            if let Some(port) = redirect_port {
                o.redirect_port = port;
            }
            grant.catalog_sha256 = None;
            server.enabled = false;
            save(home, profile, &config, &name, Some(&server))?;
            let pending = layeragent_providers::mcp_oauth::begin(&name, &server).await?;
            println!(
                "Requested OAuth scopes: {}\nOpen this authorization URL in your browser:\n{}",
                serde_json::to_string(&pending.scopes)?,
                pending.authorization_url
            );
            std::io::stdout().flush()?;
            #[cfg(target_os = "linux")]
            if !no_open {
                let _ = std::process::Command::new("xdg-open")
                    .arg(&pending.authorization_url)
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .spawn();
            }
            #[cfg(not(target_os = "linux"))]
            let _ = no_open;
            tokio::select! {
                result = pending.finish() => result?,
                _ = tokio::signal::ctrl_c() => anyhow::bail!("OAuth login cancelled"),
            }
            println!(
                "OAuth connected. Probe and review the authenticated catalog before enabling tools."
            );
        }
        Command::OauthStatus { name } => {
            let server = config.mcp.get(&name).context("unknown MCP connection")?;
            println!(
                "{}",
                layeragent_providers::mcp_oauth::status(&name, server).await?
            );
        }
        Command::List => {
            let rows: Vec<_> = config.mcp.iter().map(|(name,s)| json!({"name":name,"enabled":s.enabled,"adapter":s.adapter,"external":s.external})).collect();
            println!("{}", serde_json::to_string_pretty(&rows)?);
        }
        Command::Probe { name } => {
            let server = config.mcp.get(&name).context("unknown MCP connection")?;
            let result =
                external_mcp::inspect(&name, server, &config.policy, CancellationToken::new())
                    .await?;
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Command::Review {
            name,
            catalog_sha256,
            tool,
            resource,
            prompt,
        } => {
            let mut server = config
                .mcp
                .get(&name)
                .context("unknown MCP connection")?
                .clone();
            let result =
                external_mcp::inspect(&name, &server, &config.policy, CancellationToken::new())
                    .await?;
            ensure!(
                result["catalog_sha256"].as_str() == Some(&catalog_sha256),
                "catalog changed or hash does not match; probe and review again"
            );
            for (kind, key, names) in [
                ("tools", "name", &tool),
                ("resources", "uri", &resource),
                ("prompts", "name", &prompt),
            ] {
                for name in names {
                    ensure!(
                        result["catalog"][kind]
                            .as_array()
                            .is_some_and(|rows| rows.iter().any(|row| row[key] == *name)),
                        "entry is not in the reviewed catalog"
                    );
                }
            }
            for name in &tool {
                ensure!(
                    !result["schema_rejections"]
                        .as_array()
                        .is_some_and(|rows| rows.iter().any(|row| row["tool"] == *name)),
                    "tool {name} has an input schema that cannot be validated within bounds"
                );
            }
            let grant = server
                .external
                .as_mut()
                .context("not an external connection")?;
            grant.catalog_sha256 = Some(catalog_sha256);
            grant.tools = tool.into_iter().collect();
            grant.resources = resource.into_iter().collect();
            grant.prompts = prompt.into_iter().collect();
            server.enabled = true;
            save(home, profile, &config, &name, Some(&server))?;
        }
        Command::Disable { name } => {
            let mut server = config
                .mcp
                .get(&name)
                .context("unknown MCP connection")?
                .clone();
            server.enabled = false;
            save(home, profile, &config, &name, Some(&server))?;
        }
        Command::Remove { name } => {
            ensure!(config.mcp.contains_key(&name), "unknown MCP connection");
            save(home, profile, &config, &name, None)?;
        }
        Command::Login { name } => {
            let server = config.mcp.get(&name).context("unknown MCP connection")?;
            ensure!(
                server.external.as_ref().is_none_or(|e| e.oauth.is_none()),
                "connection uses OAuth; use oauth-login"
            );
            let provider = external_mcp::credential_provider(server)?;
            ensure!(
                provider.key_env.is_none(),
                "this connection uses key_env; update that credential source instead"
            );
            ensure!(
                !std::io::stdin().is_terminal(),
                "pipe the token from a secret manager into stdin; terminal token input is disabled"
            );
            let mut token = String::new();
            std::io::stdin().take(16_385).read_to_string(&mut token)?;
            ensure!(token.len() <= 16_384, "credential exceeds limit");
            layeragent_providers::store_api_key(
                &format!("mcp-{name}"),
                &provider,
                token.trim_end(),
            )?;
            println!("Bearer token stored in the OS credential store.");
        }
        Command::Logout { name } => {
            let server = config.mcp.get(&name).context("unknown MCP connection")?;
            if server.external.as_ref().is_some_and(|e| e.oauth.is_some()) {
                layeragent_providers::mcp_oauth::logout(&name, server).await?;
            } else {
                layeragent_providers::forget_api_key(
                    &format!("mcp-{name}"),
                    &external_mcp::credential_provider(server)?,
                )?;
            }
            let mut disabled = server.clone();
            disabled.enabled = false;
            if let Some(grant) = disabled.external.as_mut() {
                grant.catalog_sha256 = None;
            }
            save(home, profile, &config, &name, Some(&disabled))?;
            println!(
                "Local token removed and connection disabled. Provider consent and environment credentials are managed at their source."
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn profile_edits_preserve_base_comments_and_detect_stale_reviews() -> Result<()> {
        let root = tempfile::tempdir()?;
        let project = root.path().join("project");
        std::fs::create_dir(&project)?;
        let profiles = root.path().join("profiles");
        std::fs::create_dir(&profiles)?;
        let text = "# operator note\nmax_rounds = 25 # retained\n";
        std::fs::write(profiles.join("dev.toml"), text)?;
        let original = Config::load(root.path(), "dev")?;
        let server: McpServer = serde_json::from_value(
            json!({"url":"https://example.test/mcp","adapter":"trusted-http","external":{"scope":Scope::local(),"workspace":project,"trust_remote_account":true}}),
        )?;
        save(root.path(), "dev", &original, "test", Some(&server))?;
        let edited = std::fs::read_to_string(profiles.join("dev.toml"))?;
        assert!(edited.contains(text));
        assert_eq!(Config::load(root.path(), "dev")?.max_rounds, 25);
        assert!(Config::load(root.path(), "default")?.mcp.is_empty());
        assert!(save(root.path(), "dev", &original, "test", None).is_err());
        let current = Config::load(root.path(), "dev")?;
        save(root.path(), "dev", &current, "test", None)?;
        assert!(Config::load(root.path(), "dev")?.mcp.is_empty());
        Ok(())
    }
}
