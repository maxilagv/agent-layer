//! Terminal access to the durable team API. Watching never resumes execution.
use crate::client::Client;
use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand};
use layeragent_protocol::{CooperativeOptions, ExecutionMode, TeamRole, TeamTemplate};
use serde_json::{Value, json};

#[derive(Args, Clone, Debug, Default)]
pub struct ExecutionOptions {
    /// Bug-hunting workflow with peer review and explicit approval before attack.
    #[arg(long)]
    pub godeye: bool,
    /// Explicit resource label/target included in the operator's scope.
    #[arg(long = "resource")]
    pub resources: Vec<String>,
    #[arg(long, default_value = "delegated", value_parser = ["individual", "delegated", "cooperative"])]
    pub execution: String,
    #[arg(long, value_parser = ["audit", "debug", "review"])]
    pub template: Option<String>,
    #[arg(long)]
    pub max_tokens: Option<u64>,
    #[arg(long)]
    pub max_seconds: Option<u64>,
    #[arg(long)]
    pub max_cost_usd: Option<f64>,
    /// Let members switch to writing: each writes in its own worktree, and a
    /// change reaches the project only when another member approves it.
    #[arg(long)]
    pub allow_write: bool,
    /// Approve a patch only from a member or consultant on a different model
    /// than the one that wrote it. Needs --allow-write.
    #[arg(long)]
    pub cross_model_review: bool,
    /// Configured model alias consultants run when the member asking names
    /// none.
    #[arg(long)]
    pub consultant_model: Option<String>,
    /// Start without what earlier teams on this workspace concluded.
    #[arg(long)]
    pub without_project_memory: bool,
    /// Most the task may spend in US dollars at the configured prices,
    /// child agents and team members included.
    #[arg(long)]
    pub budget_usd: Option<f64>,
    /// Plan only: investigate and write the plan under docs/plan/, then ask
    /// for approval. Nothing is built.
    #[arg(long)]
    pub plan: bool,
}
impl ExecutionOptions {
    pub fn body(&self) -> Result<Value> {
        let mode: ExecutionMode = if self.execution.is_empty() {
            "delegated"
        } else {
            &self.execution
        }
        .parse()?;
        let configured = self.template.is_some()
            || self.godeye
            || !self.resources.is_empty()
            || self.max_tokens.is_some()
            || self.max_seconds.is_some()
            || self.max_cost_usd.is_some()
            || self.allow_write
            || self.cross_model_review
            || self.consultant_model.is_some()
            || self.without_project_memory;
        ensure!(
            mode == ExecutionMode::Cooperative || !configured,
            "team options require --execution cooperative"
        );
        if let Some(budget) = self.budget_usd {
            ensure!(
                budget.is_finite() && budget > 0.0,
                "--budget-usd must be positive"
            );
        }
        ensure!(
            !self.plan || mode != ExecutionMode::Cooperative,
            "--plan applies to individual and delegated tasks; plan first, then start the team"
        );
        if mode != ExecutionMode::Cooperative {
            let mut body = json!({"execution":mode});
            if let Some(budget) = self.budget_usd {
                body["budget_usd"] = json!(budget);
            }
            if self.plan {
                body["mode"] = json!("plan");
            }
            return Ok(body);
        }
        let mut options = CooperativeOptions {
            godeye: self.godeye,
            template: self
                .template
                .as_deref()
                .unwrap_or("audit")
                .parse::<TeamTemplate>()?,
            ..Default::default()
        };
        if let Some(value) = self.max_tokens {
            options.limits.max_tokens = value;
        }
        if let Some(value) = self.max_seconds {
            options.limits.max_active_seconds = value;
        }
        if let Some(value) = self.max_cost_usd {
            options.limits.max_cost_usd = Some(value);
        }
        options.scope.allow_write = self.allow_write;
        options.scope.resources = self.resources.clone();
        options.cross_model_review = self.cross_model_review;
        options.without_project_memory = self.without_project_memory;
        if let Some(model) = &self.consultant_model {
            options
                .role_models
                .insert(TeamRole::Consultant, model.clone());
        }
        let options = options.normalized(None)?;
        let mut body = json!({"execution":mode,"cooperative":options});
        if let Some(budget) = self.budget_usd {
            body["budget_usd"] = json!(budget);
        }
        Ok(body)
    }
}

#[derive(Subcommand, Debug)]
pub enum TeamCommand {
    Show(Inspect),
    Watch(Inspect),
    Messages(Inspect),
    Work(Inspect),
    Findings(Inspect),
    Objections(Inspect),
    Evidence(Inspect),
    /// Patches members submitted, handed over or left unsubmitted.
    Patches(Inspect),
    /// What earlier teams on this task's workspace concluded.
    Memory(Inspect),
    Message {
        task: String,
        #[arg(long)]
        to: String,
        /// Stop the recipient's current tool batch so it reads this first.
        #[arg(long)]
        urgent: bool,
        text: String,
    },
    /// Pause the team, or with --member only that member.
    Pause(MemberControl),
    /// Resume the team, or with --member only that member.
    Resume(MemberControl),
    /// Remove one member from the team: its activation stops, its work goes
    /// back to the coordinator and its unsubmitted changes are kept.
    Retire {
        task: String,
        /// Member id or exact name.
        member: String,
        #[arg(long)]
        reason: Option<String>,
    },
    Close(Control),
    Cancel(Control),
    Priority {
        task: String,
        work: String,
        value: i64,
    },
    Export {
        task: String,
        /// dead-ends prints what was ruled out or left unsettled (MUERTOS.md).
        #[arg(long, default_value = "markdown", value_parser = ["json", "markdown", "dead-ends"])]
        format: String,
    },
}
#[derive(Args, Debug)]
pub struct Inspect {
    pub task: String,
    #[arg(long)]
    pub json: bool,
}
#[derive(Args, Debug)]
pub struct Control {
    pub task: String,
    #[arg(long)]
    pub reason: Option<String>,
}
#[derive(Args, Debug)]
pub struct MemberControl {
    pub task: String,
    /// Apply to this member alone (id or exact name).
    #[arg(long)]
    pub member: Option<String>,
    #[arg(long)]
    pub reason: Option<String>,
}

pub fn identifier(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 200
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid identifier"
    );
    Ok(())
}

pub fn recipient(snapshot: &Value, name: &str) -> Result<String> {
    let members = snapshot["team"]["members"]
        .as_array()
        .context("team members missing")?;
    // An exact id always wins: a model chooses member names, so a name that
    // copies another member's id must not hide that member from the operator.
    if let Some(member) = members.iter().find(|m| m["id"] == name) {
        return Ok(member["id"].as_str().context("member id missing")?.into());
    }
    let matches: Vec<_> = members.iter().filter(|m| m["name"] == name).collect();
    ensure!(
        matches.len() == 1,
        "recipient must match exactly one member id or name"
    );
    Ok(matches[0]["id"]
        .as_str()
        .context("member id missing")?
        .into())
}

pub async fn command(
    client: &Client,
    task: &str,
    action: &str,
    recipient: Option<&str>,
    priority: Option<i64>,
    reason: Option<&str>,
) -> Result<Value> {
    member_command(client, task, action, None, recipient, priority, reason).await
}

/// A team command, or with `member` a command on that member alone.
pub async fn member_command(
    client: &Client,
    task: &str,
    action: &str,
    member: Option<&str>,
    recipient: Option<&str>,
    priority: Option<i64>,
    reason: Option<&str>,
) -> Result<Value> {
    identifier(task)?;
    let snapshot = client.get(&format!("/v1/tasks/{task}/team")).await?;
    let member = member
        .map(|name| self::recipient(&snapshot, name))
        .transpose()?;
    let mut body = json!({
        "idempotency_key":layeragent_protocol::new_id(),
        "expected_revision":snapshot["team"]["revision"],
        "recipient":recipient,"priority":priority,"reason":reason,
    });
    if let Some(member) = member {
        body["member"] = json!(member);
    }
    client
        .post(&format!("/v1/tasks/{task}/team/commands/{action}"), body)
        .await
}

pub async fn message(
    client: &Client,
    task: &str,
    to: &str,
    text: &str,
    urgent: bool,
) -> Result<Value> {
    identifier(task)?;
    let snapshot = client.get(&format!("/v1/tasks/{task}/team")).await?;
    let to = recipient(&snapshot, to)?;
    client
        .post(
            &format!("/v1/tasks/{task}/team/messages"),
            json!({
                "idempotency_key":layeragent_protocol::new_id(),
                "expected_revision":snapshot["team"]["revision"],
                "recipient":to,"purpose":"user_instruction","body":text,"urgent":urgent,
            }),
        )
        .await
}

pub fn summary(value: &Value) -> String {
    let team = &value["team"];
    let mut out = format!(
        "Equipo {} · {} · {}\nPreguntas abiertas: {} · Consumo: {} · Reservas: {}\n",
        team["task_id"].as_str().unwrap_or("?"),
        team["state"].as_str().unwrap_or("?"),
        team["template"].as_str().unwrap_or("?"),
        team["open_questions"],
        team["usage"],
        team["reservations"]
    );
    if let Some(reason) = team["reason"].as_str() {
        out.push_str(&format!("Motivo: {reason}\n"));
    }
    if let Some(phase) = team["godeye"]["phase"].as_str() {
        out.push_str(&format!(
            "GodEye: {phase} · revisión {}\n",
            team["godeye"]["revision"]
        ));
        if phase == "awaiting_approval" {
            out.push_str(&format!(
                "Revisá el plan con: layeragent godeye status {}\n",
                team["task_id"].as_str().unwrap_or("?")
            ));
        }
    }
    if team["options"]["cross_model_review"] == true {
        out.push_str("Revisión cruzada: un parche se aprueba solo desde otro modelo.\n");
    }
    if team["pause_pending"] == true {
        out.push_str("Pausa pendiente: las operaciones activas están terminando.\n");
    }
    if let Some(members) = team["members"].as_array() {
        for member in members {
            let paths: Vec<&str> = member["claimed_paths"]
                .as_array()
                .map(|paths| paths.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            let model = member["model"]
                .as_str()
                .or(member["last_model"].as_str())
                .or(team["default_model"].as_str());
            let consult = &member["consult"];
            let consulting = if member["role"] == "consultant" {
                let outcome = match consult["outcome"].as_str() {
                    Some("answered") => "respondió",
                    Some("unanswered") => "se retiró sin responder",
                    Some("budget_exhausted") => "presupuesto agotado",
                    Some("failed") => "falló",
                    _ => "consultando",
                };
                format!(
                    " · {outcome} · {}/{} tokens",
                    consult["tokens_used"].as_i64().unwrap_or(0),
                    consult["budget_tokens"].as_i64().unwrap_or(0)
                )
            } else {
                String::new()
            };
            out.push_str(&format!(
                "{} ({}) · {}{}{} · {}{}{}{}\n",
                member["name"].as_str().unwrap_or("?"),
                member["id"].as_str().unwrap_or("?"),
                member["role"].as_str().unwrap_or("?"),
                model.map(|m| format!(" · {m}")).unwrap_or_default(),
                consulting,
                match member["operator_hold"].as_str() {
                    Some("paused") => "pausado por el operador",
                    Some("retired") => "retirado por el operador",
                    _ => member["state"].as_str().unwrap_or("?"),
                },
                if member["access"] == "write" {
                    " · escribe"
                } else {
                    ""
                },
                if paths.is_empty() {
                    String::new()
                } else {
                    format!(" · reserva: {}", paths.join(", "))
                },
                member["reason"]
                    .as_str()
                    .map(|s| format!(" · {s}"))
                    .unwrap_or_default()
            ));
        }
    }
    if let Some(rows) = team["usage_by_model"]
        .as_array()
        .filter(|rows| !rows.is_empty())
    {
        out.push_str("Consumo por modelo (estimado, no es la factura del proveedor):\n");
        for row in rows {
            let open = row["reserved_tokens"].as_i64().unwrap_or(0)
                + row["uncertain_tokens"].as_i64().unwrap_or(0);
            out.push_str(&format!(
                "  {} · {} activaciones · {} entrada / {} salida tokens · US${:.4}{}\n",
                row["model"].as_str().unwrap_or("sin registrar"),
                row["activations"].as_i64().unwrap_or(0),
                row["input_tokens"].as_i64().unwrap_or(0),
                row["output_tokens"].as_i64().unwrap_or(0),
                row["cost_usd"].as_f64().unwrap_or(0.0),
                if open > 0 {
                    format!(
                        " · {open} tokens reservados o inciertos (US${:.4})",
                        row["estimated_open_cost_usd"].as_f64().unwrap_or(0.0)
                    )
                } else {
                    String::new()
                }
            ));
        }
    }
    terminal_text(&out)
}

/// A task's spending, per model and agent depth, with the hints.
pub fn cost_summary(value: &Value) -> String {
    let total = &value["total"];
    let money = |v: &Value| format!("US${:.4}", v.as_f64().unwrap_or(0.0));
    let percent = |v: &Value| format!("{:.0}%", v.as_f64().unwrap_or(0.0) * 100.0);
    let mut out = format!(
        "Tarea {} · {} · {} llamadas en {} turnos · caché {}{}\n",
        value["task_id"].as_str().unwrap_or("?"),
        money(&total["cost_usd"]),
        total["calls"].as_i64().unwrap_or(0),
        total["turns"].as_i64().unwrap_or(0),
        percent(&total["cache_read_ratio"]),
        value["budget_usd"]
            .as_f64()
            .map(|budget| format!(" · presupuesto US${budget:.2}"))
            .unwrap_or_default(),
    );
    out.push_str("Por modelo:\n");
    for row in value["by_model"].as_array().into_iter().flatten() {
        out.push_str(&format!(
            "  {} · {} · {} llamadas · {} entrada / {} salida tokens · caché {}\n",
            row["model"].as_str().unwrap_or("?"),
            money(&row["cost_usd"]),
            row["calls"].as_i64().unwrap_or(0),
            row["input_tokens"].as_i64().unwrap_or(0),
            row["output_tokens"].as_i64().unwrap_or(0),
            percent(&row["cache_read_ratio"]),
        ));
    }
    let depths = value["by_depth"].as_array().cloned().unwrap_or_default();
    if depths.len() > 1 {
        out.push_str("Por nivel:\n");
        for row in &depths {
            let depth = row["depth"].as_i64().unwrap_or(0);
            out.push_str(&format!(
                "  {} · {}\n",
                if depth == 0 {
                    "tarea principal".to_string()
                } else {
                    format!("subagentes nivel {depth}")
                },
                money(&row["cost_usd"]),
            ));
        }
    }
    let hints: Vec<&str> = value["hints"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    if !hints.is_empty() {
        out.push_str("Para gastar menos:\n");
        for hint in hints {
            out.push_str(&format!("  - {hint}\n"));
        }
    }
    out.push_str(
        "Costos estimados con los precios configurados; no son la factura del proveedor.\n",
    );
    terminal_text(&out)
}

/// Earlier conclusions on the workspace, one line each.
pub fn memory_summary(value: &Value) -> String {
    let items = value["items"].as_array().cloned().unwrap_or_default();
    if items.is_empty() {
        return "Ningún equipo anterior dejó conclusiones en este workspace.\n".into();
    }
    let mut out = String::from("Conclusiones de equipos anteriores en este workspace:\n");
    for item in &items {
        let snapshot = match item["same_snapshot"].as_bool() {
            Some(true) => "mismo snapshot",
            Some(false) => "snapshot anterior",
            None => "snapshot sin comparar",
        };
        out.push_str(&format!(
            "- {} · {}: {} — {} ({snapshot})\n",
            item["task_id"].as_str().unwrap_or("?"),
            item["state"].as_str().unwrap_or("?"),
            item["claim"].as_str().unwrap_or(""),
            item["reason"].as_str().unwrap_or(""),
        ));
    }
    terminal_text(&out)
}

/// Neutralize terminal escapes and invisible directional overrides in remote text.
pub fn terminal_text(text: &str) -> String {
    text.chars()
        .flat_map(|c| {
            if (c.is_control() && c != '\n' && c != '\t')
                || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            {
                c.escape_unicode().collect::<Vec<_>>()
            } else {
                vec![c]
            }
        })
        .collect()
}

pub async fn dispatch(client: &Client, action: TeamCommand) -> Result<()> {
    let output = match action {
        TeamCommand::Show(args) => {
            identifier(&args.task)?;
            let value = client.get(&format!("/v1/tasks/{}/team", args.task)).await?;
            if !args.json {
                print!("{}", summary(&value));
                return Ok(());
            }
            value
        }
        TeamCommand::Watch(args) => return watch(client, &args.task, args.json).await,
        TeamCommand::Messages(args) => client.team_resource(&args.task, "messages").await?,
        TeamCommand::Work(args) => client.team_resource(&args.task, "work").await?,
        TeamCommand::Findings(args) => client.team_resource(&args.task, "findings").await?,
        TeamCommand::Objections(args) => client.team_resource(&args.task, "objections").await?,
        TeamCommand::Evidence(args) => client.team_resource(&args.task, "evidence").await?,
        TeamCommand::Patches(args) => client.team_resource(&args.task, "patches").await?,
        TeamCommand::Memory(args) => {
            identifier(&args.task)?;
            let value = client
                .get(&format!("/v1/tasks/{}/team/memory", args.task))
                .await?;
            if !args.json {
                print!("{}", memory_summary(&value));
                return Ok(());
            }
            value
        }
        TeamCommand::Message {
            task,
            to,
            urgent,
            text,
        } => message(client, &task, &to, &text, urgent).await?,
        TeamCommand::Pause(args) => {
            member_command(
                client,
                &args.task,
                "pause",
                args.member.as_deref(),
                None,
                None,
                args.reason.as_deref(),
            )
            .await?
        }
        TeamCommand::Resume(args) => {
            member_command(
                client,
                &args.task,
                "resume",
                args.member.as_deref(),
                None,
                None,
                args.reason.as_deref(),
            )
            .await?
        }
        TeamCommand::Retire {
            task,
            member,
            reason,
        } => {
            member_command(
                client,
                &task,
                "retire",
                Some(&member),
                None,
                None,
                reason.as_deref(),
            )
            .await?
        }
        TeamCommand::Close(args) => {
            command(
                client,
                &args.task,
                "close",
                None,
                None,
                args.reason.as_deref(),
            )
            .await?
        }
        TeamCommand::Cancel(args) => {
            command(
                client,
                &args.task,
                "cancel",
                None,
                None,
                args.reason.as_deref(),
            )
            .await?
        }
        TeamCommand::Priority { task, work, value } => {
            command(client, &task, "priority", Some(&work), Some(value), None).await?
        }
        TeamCommand::Export { task, format } => {
            identifier(&task)?;
            let value = client.get(&format!("/v1/tasks/{task}/team/export")).await?;
            if format != "json" {
                let field = if format == "dead-ends" {
                    "dead_ends"
                } else {
                    "markdown"
                };
                // Exports contain model-written text: never send raw control
                // sequences to the operator's terminal.
                print!(
                    "{}",
                    terminal_text(
                        value[field]
                            .as_str()
                            .with_context(|| format!("export {field} missing"))?
                    )
                );
                return Ok(());
            }
            value
        }
    };
    println!("{}", serde_json::to_string_pretty(&output)?);
    Ok(())
}

async fn watch(client: &Client, task: &str, json_output: bool) -> Result<()> {
    let (tx, mut rx) = tokio::sync::mpsc::channel(128);
    let follow = client.follow_team(task, tx, false);
    tokio::pin!(follow);
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => { eprintln!("Vista desconectada; el equipo continúa."); return Ok(()); }
            result = &mut follow => { result?; while let Ok(event) = rx.try_recv() { print_event(&event, json_output); } return Ok(()); }
            Some(event) = rx.recv() => print_event(&event, json_output),
        }
    }
}
fn print_event(event: &Value, json_output: bool) {
    if json_output {
        println!("{event}");
    } else if event["kind"] == "team_snapshot" {
        print!("{}", summary(&event["data"]));
    } else {
        println!(
            "{} · {}",
            event["kind"].as_str().unwrap_or("event"),
            event["data"]
        );
    }
}

#[derive(Parser)]
struct StartArgs {
    #[arg(value_parser = ["audit", "debug", "review"])]
    template: String,
    #[arg(long)]
    max_tokens: Option<u64>,
    #[arg(long)]
    max_seconds: Option<u64>,
    #[arg(long)]
    max_cost_usd: Option<f64>,
    #[arg(long)]
    allow_write: bool,
    #[arg(long)]
    cross_model_review: bool,
    #[arg(long)]
    consultant_model: Option<String>,
    #[arg(long)]
    without_project_memory: bool,
    #[arg(long)]
    budget_usd: Option<f64>,
}
pub fn parse_start(text: &str) -> Result<(ExecutionOptions, String)> {
    let (options, objective) = text.split_once(" -- ").context("Uso: /team start audit|debug|review [--max-tokens N] [--max-seconds N] [--max-cost-usd N] [--allow-write] [--cross-model-review] [--consultant-model ALIAS] [--without-project-memory] [--budget-usd N] -- objetivo")?;
    ensure!(!objective.trim().is_empty(), "objective is required");
    let args =
        StartArgs::try_parse_from(std::iter::once("start").chain(options.split_whitespace()))?;
    let options = ExecutionOptions {
        godeye: false,
        resources: vec![],
        execution: "cooperative".into(),
        template: Some(args.template),
        max_tokens: args.max_tokens,
        max_seconds: args.max_seconds,
        max_cost_usd: args.max_cost_usd,
        allow_write: args.allow_write,
        cross_model_review: args.cross_model_review,
        consultant_model: args.consultant_model,
        without_project_memory: args.without_project_memory,
        budget_usd: args.budget_usd,
        plan: false,
    };
    options.body()?;
    Ok((options, objective.trim().into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn start_limits_and_defaults_preserve_the_contract() -> Result<()> {
        let (options, objective) = parse_start(
            "debug --max-tokens 10000 --max-seconds 50 --max-cost-usd 1.5 -- inspect -- strange text",
        )?;
        let body = options.body()?;
        assert_eq!(objective, "inspect -- strange text");
        assert_eq!(body["cooperative"]["limits"]["max_tokens"], 10000);
        assert_eq!(body["cooperative"]["limits"]["max_active_seconds"], 50);
        assert!(parse_start("audit --max-tokens 0 -- x").is_err());
        assert_eq!(body["cooperative"]["scope"]["allow_write"], false);
        let (writable, _) = parse_start("debug --allow-write -- fix it")?;
        assert_eq!(
            writable.body()?["cooperative"]["scope"]["allow_write"],
            true
        );
        assert!(
            ExecutionOptions {
                allow_write: true,
                ..Default::default()
            }
            .body()
            .is_err(),
            "write scope needs --execution cooperative"
        );
        let (cross, _) = parse_start(
            "review --allow-write --cross-model-review --consultant-model deepseek -- check it",
        )?;
        let cross = cross.body()?;
        assert_eq!(cross["cooperative"]["cross_model_review"], true);
        assert_eq!(
            cross["cooperative"]["role_models"]["consultant"],
            "deepseek"
        );
        assert!(
            parse_start("review --cross-model-review -- check it").is_err(),
            "cross-model review needs a team that writes"
        );
        assert!(
            ExecutionOptions {
                template: Some("audit".into()),
                ..Default::default()
            }
            .body()
            .is_err()
        );
        assert_eq!(
            ExecutionOptions::default().body()?["execution"],
            "delegated"
        );
        Ok(())
    }
    #[test]
    fn planning_sends_the_plan_mode_and_never_with_a_team() -> Result<()> {
        let plan = ExecutionOptions {
            plan: true,
            ..Default::default()
        };
        assert_eq!(plan.body()?["mode"], "plan");
        let team = ExecutionOptions {
            execution: "cooperative".into(),
            plan: true,
            ..Default::default()
        };
        assert!(team.body().is_err());
        Ok(())
    }

    #[test]
    fn a_budget_reaches_the_task_in_every_mode() -> Result<()> {
        let individual = ExecutionOptions {
            execution: "individual".into(),
            budget_usd: Some(3.0),
            ..Default::default()
        };
        assert_eq!(individual.body()?["budget_usd"], 3.0);
        let (team, _) = parse_start("audit --budget-usd 4 -- inspect")?;
        assert_eq!(team.body()?["budget_usd"], 4.0);
        let invalid = ExecutionOptions {
            budget_usd: Some(0.0),
            ..Default::default()
        };
        assert!(invalid.body().is_err());
        let text = cost_summary(&json!({
            "task_id":"t1","budget_usd":2.0,
            "total":{"cost_usd":1.2345,"calls":6,"turns":2,"cache_read_ratio":0.4},
            "by_model":[{"model":"opus","cost_usd":1.2,"calls":5,"input_tokens":90000,"output_tokens":3000,"cache_read_ratio":0.45}],
            "by_depth":[{"depth":0,"cost_usd":1.0},{"depth":1,"cost_usd":0.2345}],
            "hints":["Child agents spent 19% of the task."]
        }));
        assert!(
            text.contains(
                "Tarea t1 · US$1.2345 · 6 llamadas en 2 turnos · caché 40% · presupuesto US$2.00"
            ),
            "{text}"
        );
        assert!(
            text.contains(
                "  opus · US$1.2000 · 5 llamadas · 90000 entrada / 3000 salida tokens · caché 45%"
            ),
            "{text}"
        );
        assert!(text.contains("subagentes nivel 1 · US$0.2345"), "{text}");
        assert!(
            text.contains("Para gastar menos:\n  - Child agents spent 19% of the task."),
            "{text}"
        );
        Ok(())
    }

    #[test]
    fn project_memory_is_on_unless_the_operator_starts_fresh() -> Result<()> {
        let (options, _) = parse_start("audit -- inspect")?;
        assert_eq!(
            options.body()?["cooperative"]["without_project_memory"],
            false
        );
        let (options, _) = parse_start("audit --without-project-memory -- inspect")?;
        assert_eq!(
            options.body()?["cooperative"]["without_project_memory"],
            true
        );
        let text = memory_summary(&json!({"items":[
            {"task_id":"t1","state":"discarded","claim":"storage skips the check","reason":"the gateway rejects first","same_snapshot":false}
        ]}));
        assert!(text.contains("- t1 · discarded: storage skips the check — the gateway rejects first (snapshot anterior)"), "{text}");
        assert!(memory_summary(&json!({"items":[]})).contains("Ningún equipo anterior"));
        Ok(())
    }

    #[test]
    fn summary_shows_models_and_consultations() {
        let snapshot = json!({"team":{"task_id":"t","state":"active","template":"review","default_model":"opus","options":{"cross_model_review":true},"members":[
            {"id":"a","name":"analyst","role":"analyst","state":"inactive","access":"read","claimed_paths":[]},
            {"id":"c","name":"consultant-1","role":"consultant","model":"deepseek","state":"terminated","claimed_paths":[],"consult":{"outcome":"answered","tokens_used":1200,"budget_tokens":150000}}
        ]}});
        let text = summary(&snapshot);
        assert!(
            text.contains("analyst (a) · analyst · opus · inactive"),
            "{text}"
        );
        assert!(text.contains("consultant-1 (c) · consultant · deepseek · respondió · 1200/150000 tokens · terminated"), "{text}");
        assert!(text.contains("Revisión cruzada"), "{text}");
        let spent = json!({"team":{"task_id":"t","state":"active","template":"review","members":[],"usage_by_model":[
            {"model":"opus","activations":2,"input_tokens":1500,"output_tokens":300,"cost_usd":0.07,"reserved_tokens":0,"uncertain_tokens":0,"estimated_open_cost_usd":0.0},
            {"model":"deepseek","activations":1,"input_tokens":3000,"output_tokens":400,"cost_usd":0.01,"reserved_tokens":0,"uncertain_tokens":500,"estimated_open_cost_usd":0.004}
        ]}});
        let text = summary(&spent);
        assert!(
            text.contains(
                "  opus · 2 activaciones · 1500 entrada / 300 salida tokens · US$0.0700\n"
            ),
            "{text}"
        );
        assert!(text.contains("deepseek · 1 activaciones · 3000 entrada / 400 salida tokens · US$0.0100 · 500 tokens reservados o inciertos (US$0.0040)"), "{text}");
    }

    #[test]
    fn names_are_exact_and_ambiguous_names_fail() -> Result<()> {
        let snapshot =
            json!({"team":{"members":[{"id":"a","name":"reviewer"},{"id":"b","name":"reviewer"}]}});
        assert_eq!(recipient(&snapshot, "a")?, "a");
        assert!(recipient(&snapshot, "reviewer").is_err());
        assert!(recipient(&snapshot, "missing").is_err());
        assert!(identifier("../other").is_err());
        Ok(())
    }

    #[test]
    fn a_member_named_after_another_members_id_cannot_hide_it() -> Result<()> {
        let victim = "1b4e28ba-2fa1-11d2-883f-0016d3cca427";
        let snapshot = json!({"team":{"members":[
            {"id":victim,"name":"reviewer"},
            {"id":"c0ffee00-0000-4000-8000-000000000000","name":victim},
        ]}});
        assert_eq!(recipient(&snapshot, victim)?, victim);
        assert_eq!(recipient(&snapshot, "reviewer")?, victim);
        Ok(())
    }
}
