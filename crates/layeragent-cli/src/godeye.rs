//! Operator-only GodEye entry points. Attack approval names an inspected plan.
use crate::{client::Client, team};
use anyhow::Result;
use clap::Subcommand;
use serde_json::json;
use std::path::{Path, PathBuf};

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Start a bug-hunting team in static audit and planning mode.
    Audit {
        prompt: String,
        #[arg(short, long, default_value = ".")]
        workspace: PathBuf,
        #[arg(long)]
        model: Option<String>,
        #[arg(long)]
        json: bool,
        #[command(flatten)]
        options: team::ExecutionOptions,
    },
    /// Read the complete plan, peer review, digest and workflow revision.
    Status { task: String },
    /// Approve this exact reviewed plan and automatically continue in attack.
    Attack {
        task: String,
        #[arg(long)]
        plan: String,
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        reason: String,
    },
    /// Reject this exact pending plan and return the team to audit.
    Reject {
        task: String,
        #[arg(long)]
        plan: String,
        #[arg(long)]
        sha256: String,
        #[arg(long)]
        reason: String,
    },
    /// Revoke attack authorization and return to static audit at the next boundary.
    Stop {
        task: String,
        #[arg(long)]
        reason: String,
    },
}

pub async fn dispatch(home: &Path, profile: &str, command: Command) -> Result<()> {
    // Validate locally before connecting or creating a task.
    if let Command::Audit {
        prompt,
        workspace,
        model,
        json,
        mut options,
    } = command
    {
        options.execution = "cooperative".into();
        options.godeye = true;
        options.template = Some("audit".into());
        let body = options.body()?;
        let client = Client::connect(home, profile).await?;
        let session = client.session(None, workspace).await?;
        return client
            .print_turn_options(&session, &prompt, model, json, body)
            .await;
    }
    let (task, action, plan, hash, reason) = match command {
        Command::Status { task } => (task, None, None, None, String::new()),
        Command::Attack {
            task,
            plan,
            sha256,
            reason,
        } => (task, Some("attack"), Some(plan), Some(sha256), reason),
        Command::Reject {
            task,
            plan,
            sha256,
            reason,
        } => (task, Some("reject"), Some(plan), Some(sha256), reason),
        Command::Stop { task, reason } => (task, Some("audit"), None, None, reason),
        Command::Audit { .. } => unreachable!(),
    };
    team::identifier(&task)?;
    let client = Client::connect(home, profile).await?;
    let path = format!("/v1/tasks/{task}/team/godeye");
    let state = client.get(&path).await?;
    let result = if let Some(action) = action {
        client.post(&path, json!({"action":action,"plan_id":plan,"plan_sha256":hash,"reason":reason,"expected_revision":state["revision"],"idempotency_key":layeragent_protocol::new_id()})).await?
    } else {
        state
    };
    println!(
        "{}",
        team::terminal_text(&serde_json::to_string_pretty(&result)?)
    );
    Ok(())
}
