//! Explicit bug-hunting workflow. Peer agreement never substitutes for operator approval.
use anyhow::{Result, ensure};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct GodeyePlan {
    pub pattern: String,
    pub hypothesis: String,
    pub resources: Vec<String>,
    pub steps: Vec<String>,
    pub success_criteria: String,
    pub stop_conditions: String,
    pub risks: String,
}
impl GodeyePlan {
    pub fn validate(&self, authorized: &[String]) -> Result<()> {
        for text in [
            &self.pattern,
            &self.hypothesis,
            &self.success_criteria,
            &self.stop_conditions,
            &self.risks,
        ] {
            ensure!(
                !text.trim().is_empty() && text.len() <= 4096,
                "plan fields require 1..4096 bytes"
            );
        }
        ensure!(
            !self.resources.is_empty() && self.resources.len() <= 64,
            "plan requires 1..64 authorized resources"
        );
        ensure!(
            self.resources.iter().all(|r| authorized.contains(r)),
            "plan resource is outside the operator's scope"
        );
        ensure!(
            !self.steps.is_empty() && self.steps.len() <= 32,
            "plan requires 1..32 steps"
        );
        ensure!(
            self.steps
                .iter()
                .all(|s| !s.trim().is_empty() && s.len() <= 4096),
            "plan steps require 1..4096 bytes"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GodeyeProposal {
    pub idempotency_key: String,
    pub expected_revision: i64,
    pub plan: GodeyePlan,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GodeyeReview {
    pub idempotency_key: String,
    pub expected_revision: i64,
    pub plan_id: String,
    pub plan_sha256: String,
    pub approve: bool,
    pub reason: String,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum GodeyeAction {
    Audit,
    Attack,
    Reject,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct GodeyeCommand {
    pub idempotency_key: String,
    /// Workflow revision, independent of concurrent messages on the team bus.
    pub expected_revision: i64,
    pub action: GodeyeAction,
    pub plan_id: Option<String>,
    pub plan_sha256: Option<String>,
    pub reason: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{CooperativeOptions, TeamTemplate};

    #[test]
    fn god_workflow_requires_explicit_credential_free_scope_and_a_review_team() {
        let mut opts = CooperativeOptions {
            godeye: true,
            ..Default::default()
        };
        assert!(opts.normalized(None).is_err());
        opts.scope.resources = vec!["local-fixture".into()];
        assert!(opts.normalized(None).is_ok());
        opts.template = TeamTemplate::Debug;
        assert!(opts.normalized(None).is_err());
        opts.template = TeamTemplate::Audit;
        opts.limits.max_members = 2;
        opts.limits.max_concurrency = 2;
        assert!(opts.normalized(None).is_err());
        opts.limits.max_members = 3;
        opts.scope.resources = vec!["https://user@fixture.example".into()];
        assert!(opts.normalized(None).is_err());
    }

    #[test]
    fn old_cooperative_requests_keep_their_serialized_shape() {
        let opts: CooperativeOptions = serde_json::from_str("{}").expect("legacy request");
        assert!(!opts.godeye);
        assert!(
            serde_json::to_value(opts)
                .expect("serialize")
                .get("godeye")
                .is_none()
        );
        assert!(serde_json::from_value::<GodeyeCommand>(serde_json::json!({"idempotency_key":"x","expected_revision":1,"action":"attack","plan_id":null,"plan_sha256":null,"reason":"r","sender":"user"})).is_err());
    }
}
