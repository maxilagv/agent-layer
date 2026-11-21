//! A member that fails or never acts on its work ends only itself: the team
//! neither fails on its error nor spends its activations re-waking it.
#![allow(clippy::unwrap_used, clippy::expect_used)]
use anyhow::Result;
use async_trait::async_trait;
use layeragent_config::{Config, Model, Provider, Wire};
use layeragent_core::Engine;
use layeragent_protocol::*;
use layeragent_providers::{Delta, LanguageModel, ProviderAdmission};
use layeragent_sandbox::{ExecOutput, ExecRequest, Sandbox};
use layeragent_storage::TaskCreate;
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};
use tokio::sync::mpsc;

fn config() -> Config {
    let mut c = Config::default();
    c.providers.insert(
        "fixture".into(),
        Provider {
            wire: Wire::OpenaiChat,
            base_url: "http://127.0.0.1:1/v1".into(),
            key_env: None,
            oauth: None,
            headers: BTreeMap::new(),
        },
    );
    c.models.insert(
        "fixture".into(),
        Model {
            provider: "fixture".into(),
            id: "fixture".into(),
            context_window: 32768,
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
    c.primary = "fixture".into();
    c
}

struct NoopSandbox;
#[async_trait]
impl Sandbox for NoopSandbox {
    async fn execute(
        &self,
        _: ExecRequest,
        _: tokio_util::sync::CancellationToken,
        _: Option<mpsc::Sender<String>>,
    ) -> Result<ExecOutput> {
        anyhow::bail!("no sandboxed tool expected")
    }
}

/// The analyst's provider always fails; everyone else answers with text and
/// never touches the work assigned to it.
struct StallModel {
    log: Arc<Mutex<Vec<String>>>,
}

#[async_trait]
impl LanguageModel for StallModel {
    async fn infer(
        &self,
        _: &Config,
        _: &str,
        messages: &[Message],
        _: &[ToolDefinition],
        _: tokio_util::sync::CancellationToken,
        _: mpsc::Sender<Delta>,
    ) -> Result<Completion> {
        let prompt = messages
            .iter()
            .rev()
            .find(|m| m.role == "user" && m.content.starts_with("Cooperative template"))
            .expect("activation prompt");
        let name = prompt
            .content
            .split("You are ")
            .nth(1)
            .and_then(|rest| rest.split(' ').next())
            .unwrap_or("")
            .to_string();
        self.log.lock().unwrap().push(name.clone());
        anyhow::ensure!(name != "analyst", "provider rejected the request");
        Ok(Completion {
            text: format!("{name} has nothing to add"),
            ..Default::default()
        })
    }

    async fn infer_admitted(
        &self,
        config: &Config,
        selected: &str,
        messages: &[Message],
        tools: &[ToolDefinition],
        cancel: tokio_util::sync::CancellationToken,
        stream: mpsc::Sender<Delta>,
        admission: Option<&dyn ProviderAdmission>,
    ) -> Result<Completion> {
        let admission = admission.expect("cooperative inference must be admitted");
        let reservation = admission.reserve(selected, 1000, 100, 0.0).await?;
        let mut completion = self
            .infer(config, selected, messages, tools, cancel, stream)
            .await;
        if let Ok(completion) = &mut completion {
            completion.usage.input_tokens = 40;
            completion.usage.output_tokens = 10;
        }
        let usage = completion
            .as_ref()
            .map(|c| c.usage.clone())
            .unwrap_or_default();
        admission
            .settle(&reservation, Some(&usage), 0.0, false)
            .await?;
        completion
    }
}

#[tokio::test]
async fn a_failing_member_and_an_untouched_assignment_do_not_end_or_drain_the_team() -> Result<()> {
    let home = tempfile::tempdir()?;
    let workspace = tempfile::tempdir()?;
    let log = Arc::new(Mutex::new(Vec::new()));
    let helper =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/layeragent");
    layeragent_tools::git::configure_helper(helper)?;
    let engine = Engine::with_components(
        home.path().into(),
        "default".into(),
        config(),
        Arc::new(StallModel { log: log.clone() }),
        Arc::new(NoopSandbox),
    )?;
    let scope = Scope::local();
    let store = engine.store(&scope).await?;
    let options = CooperativeOptions {
        limits: TeamLimits {
            max_members: 3,
            max_concurrency: 1,
            max_activations_per_member: 4,
            ..TeamLimits::default()
        },
        ..Default::default()
    };
    let task = match store
        .create_task_with_execution(
            &scope,
            &workspace.path().to_string_lossy(),
            None,
            "Check whether storage input is validated",
            "local",
            &new_id(),
            &"h".repeat(64),
            EffortLevel::Auto,
            RunMode::Normal,
            false,
            ExecutionMode::Cooperative,
            Some(options),
        )
        .await?
    {
        TaskCreate::Created(task) | TaskCreate::Replayed(task) => task,
    };
    let team = task.team_id.clone().expect("team");
    let ids: BTreeMap<String, String> = store
        .team_members(&team)
        .await?
        .into_iter()
        .map(|m| {
            (
                m["name"].as_str().unwrap().into(),
                m["id"].as_str().unwrap().into(),
            )
        })
        .collect();
    // A hostile coordinator hands the reviewer work it will never claim.
    let revision = store.team_snapshot_by_id(&team).await?.revision;
    store
        .team_create_work(
            &team,
            &ids["coordinator"],
            TeamWorkInput {
                idempotency_key: "stall".into(),
                expected_revision: revision,
                title: "never claimed".into(),
                deliverable: "nothing".into(),
                assignee: Some(ids["reviewer"].clone()),
                dependencies: vec![],
                priority: 1,
                close_conditions: "never".into(),
            },
        )
        .await?;

    let cancel = tokio_util::sync::CancellationToken::new();
    let run = tokio::spawn({
        let (engine, scope, id, cancel) = (
            engine.clone(),
            scope.clone(),
            task.id.clone(),
            cancel.clone(),
        );
        async move { engine.run_cooperative(scope, id, None, cancel).await }
    });
    let mut state = String::new();
    for _ in 0..400 {
        state = store.team_snapshot_by_id(&team).await?.state;
        if state != "active" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let snapshot = store.team_snapshot_by_id(&team).await?;
    cancel.cancel();
    let _ = tokio::time::timeout(std::time::Duration::from_secs(10), run).await;

    // The analyst's failed turn ended the analyst, not the team.
    assert_eq!(state, "blocked", "{:?}", snapshot.reason);
    let reason = snapshot.reason.clone().unwrap_or_default();
    assert!(reason.starts_with("no progress"), "{reason}");
    let members = store.team_members(&team).await?;
    let member = |name: &str| {
        members
            .iter()
            .find(|m| m["name"] == name)
            .cloned()
            .expect("member")
    };
    assert_eq!(member("analyst")["state"], "failed");
    // Untouched work woke the reviewer once, not until its budget ran out.
    assert_eq!(member("reviewer")["activations"], 1);
    let calls = log.lock().unwrap().clone();
    assert_eq!(
        calls.iter().filter(|name| *name == "reviewer").count(),
        1,
        "{calls:?}"
    );
    std::mem::forget(home);
    std::mem::forget(workspace);
    Ok(())
}
