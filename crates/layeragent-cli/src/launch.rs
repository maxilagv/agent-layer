//! Interactive launch without requiring a manually started daemon.
use anyhow::{Context, Result, ensure};
use layeragent_config::{Config, Model, Provider, Wire};
use std::{
    collections::BTreeMap,
    io::{IsTerminal, Write},
    path::{Path, PathBuf},
};

fn prompt(label: &str) -> Result<String> {
    print!("{label}: ");
    std::io::stdout().flush()?;
    let mut value = String::new();
    ensure!(
        std::io::stdin().read_line(&mut value)? > 0,
        "entrada cerrada"
    );
    Ok(value.trim().to_string())
}

fn secret() -> Result<String> {
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = crossterm::terminal::disable_raw_mode();
        }
    }
    print!("Clave API (entrada oculta; Esc cancela): ");
    std::io::stdout().flush()?;
    crossterm::terminal::enable_raw_mode()?;
    let guard = Restore;
    let mut value = String::new();
    loop {
        if let crossterm::event::Event::Key(key) = crossterm::event::read()? {
            if key.kind == crossterm::event::KeyEventKind::Release {
                continue;
            }
            match key.code {
                crossterm::event::KeyCode::Enter => break,
                crossterm::event::KeyCode::Esc => anyhow::bail!("configuración cancelada"),
                crossterm::event::KeyCode::Char('c')
                    if key
                        .modifiers
                        .contains(crossterm::event::KeyModifiers::CONTROL) =>
                {
                    anyhow::bail!("configuración cancelada")
                }
                crossterm::event::KeyCode::Char(c) => value.push(c),
                crossterm::event::KeyCode::Backspace => {
                    value.pop();
                }
                _ => {}
            }
        }
    }
    drop(guard);
    println!();
    ensure!(!value.is_empty(), "la clave está vacía");
    Ok(value)
}

pub async fn run(
    home: &Path,
    profile: &str,
    mut workspace: PathBuf,
    session: Option<String>,
) -> Result<()> {
    ensure!(
        std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
        "La interfaz necesita una terminal. Usá layeragent run <mensaje> para ejecución no interactiva."
    );
    loop {
        if let Ok(path) = workspace.canonicalize() {
            let runtime = if home.is_absolute() {
                home.to_path_buf()
            } else {
                std::env::current_dir()?.join(home)
            };
            if path.is_dir() && path.parent().is_some() && !runtime.starts_with(&path) {
                workspace = path;
                break;
            }
        }
        workspace = PathBuf::from(prompt(
            "Carpeta del proyecto (fuera del directorio privado de LayerAgent)",
        )?);
    }
    let mut config = Config::load(home, profile)?;
    if !config.models.contains_key(&config.primary) {
        ensure!(
            profile == "default" && !home.join("config.toml").exists(),
            "Configuración incompleta: completá layeragent setup para el perfil existente."
        );
        println!("¡Hola! Soy LayerAgent. Elegí una conexión para tu modelo.");
        println!(
            "1. OpenAI Responses  2. OpenAI compatible  3. Anthropic  4. Gemini  5. Ollama/local"
        );
        let (name, wire, endpoint) = loop {
            match prompt("Proveedor [5]")?.as_str() {
                "1" => break ("openai", Wire::OpenaiResponses, "https://api.openai.com/v1"),
                "2" => break ("compatible", Wire::OpenaiChat, "http://127.0.0.1:1234/v1"),
                "3" => break ("anthropic", Wire::Anthropic, "https://api.anthropic.com/v1"),
                "4" => {
                    break (
                        "gemini",
                        Wire::Gemini,
                        "https://generativelanguage.googleapis.com/v1beta",
                    );
                }
                "" | "5" => break ("local", Wire::Ollama, "http://127.0.0.1:11434"),
                _ => println!("Elegí una opción entre 1 y 5."),
            }
        };
        let entered = prompt(&format!("URL del servicio [{endpoint}]"))?;
        let base_url = if entered.is_empty() {
            endpoint.into()
        } else {
            entered
        };
        let id = prompt("Identificador del modelo (según tu proveedor)")?;
        ensure!(!id.is_empty(), "el modelo no puede estar vacío");
        let context = prompt("Ventana de contexto en tokens (según el modelo)")?;
        let context_window: u64 = context
            .parse()
            .context("indicá una ventana de contexto válida")?;
        ensure!(context_window > 0, "la ventana debe ser positiva");
        let supports_tools =
            prompt("¿El modelo admite herramientas nativas? [s/N]")?.eq_ignore_ascii_case("s");
        let key_env = prompt("Variable de entorno con la clave (vacío: elegir otra opción)")?;
        ensure!(
            key_env.is_empty()
                || (key_env
                    .as_bytes()
                    .first()
                    .is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_')
                    && key_env
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || c == b'_')),
            "ingresá el nombre de una variable de entorno, no la clave"
        );
        let provider = Provider {
            wire,
            base_url,
            key_env: (!key_env.is_empty()).then_some(key_env),
            oauth: None,
            headers: BTreeMap::new(),
        };
        config.primary = name.into();
        config.providers.insert(name.into(), provider.clone());
        let model: Model = serde_json::from_value(serde_json::json!({
            "provider":name,"id":id,"context_window":context_window,"tools":supports_tools
        }))?;
        config.models.insert(name.into(), model);
        config.validate()?;
        if provider.key_env.is_none()
            && prompt("¿Guardar una clave en el almacén seguro? [s/N]")?.eq_ignore_ascii_case("s")
        {
            let key = secret()?;
            layeragent_protocol::redact::register_secret(&key);
            tokio::task::spawn_blocking(move || {
                layeragent_providers::store_api_key(name, &provider, &key)
            })
            .await??;
        }
        config.browser.enabled = false;
        config.browser.auto_install = false;
        config.validate()?;
        layeragent_config::private_dir(home)?;
        let temporary = home.join(format!(".config-{}.tmp", layeragent_protocol::new_id()));
        std::fs::write(&temporary, toml::to_string_pretty(&config)?)?;
        std::fs::rename(temporary, home.join("config.toml"))?;
        println!("Configuración guardada. La conexión se comprobará al enviar tu primera tarea.");
    }
    let client = crate::client::Client::connect(home, profile).await?;
    let selected = if let Some(id) = session {
        Some(id)
    } else {
        let rows = client.get("/v1/sessions").await?;
        let rows: Vec<_> = rows
            .as_array()
            .context("invalid sessions response")?
            .iter()
            .filter(|row| row["workspace"].as_str() == workspace.to_str())
            .collect();
        if rows.is_empty() {
            let id = client.session(None, workspace.clone()).await?;
            return crate::tui::run(client, id, workspace).await;
        }
        println!("\nSesiones de {}\n  0. Nueva sesión", workspace.display());
        for (index, row) in rows.iter().enumerate() {
            println!(
                "  {}. {} · {}",
                index + 1,
                row["id"].as_str().unwrap_or("?"),
                row["created_at"]
            );
        }
        loop {
            let choice = prompt("Elegí una sesión [0]")?;
            if choice.is_empty() || choice == "0" {
                break None;
            }
            if let Ok(index) = choice.parse::<usize>()
                && let Some(row) = index.checked_sub(1).and_then(|i| rows.get(i))
            {
                break Some(
                    row["id"]
                        .as_str()
                        .context("session id missing")?
                        .to_string(),
                );
            }
            println!("Selección inválida.");
        }
    };
    let id = client.session(selected, workspace.clone()).await?;
    crate::tui::run(client, id, workspace).await
}
