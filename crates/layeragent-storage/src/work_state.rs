//! Durable, source-linked model notes. These are never execution authority.
use super::*;
use rusqlite::OptionalExtension;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItem {
    pub kind: WorkKind,
    pub text: String,
    pub source_sequences: Vec<i64>,
}
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkKind {
    Objective,
    Requirement,
    Decision,
    OpenQuestion,
    Progress,
    NextStep,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkState {
    pub revision: i64,
    pub items: Vec<WorkItem>,
}
impl Storage {
    pub async fn work_state(&self, session: &str, principal: &str) -> Result<WorkState> {
        self.session(session, principal).await?;
        let session = session.to_owned();
        self.read(move |db| {
            let body: Option<String> = db.query_row(
                "SELECT body FROM work_state_revisions WHERE session_id=?1 ORDER BY revision DESC LIMIT 1",
                [session], |row| row.get(0),
            ).optional()?;
            Ok(match body { Some(body) => serde_json::from_str(&body)?, None => WorkState::default() })
        }).await
    }

    /// Replace the notes with compare-and-swap. Source links prove provenance,
    /// not truth: all entries remain explicitly unverified interpretations.
    pub async fn update_work_state(
        &self,
        session: &str,
        principal: &str,
        state: WorkState,
    ) -> Result<WorkState> {
        ensure!(
            state.revision >= 0 && state.revision < i64::MAX,
            "invalid work state revision"
        );
        ensure!(state.items.len() <= 64, "too many work state items");
        let session = session.to_owned();
        let principal = principal.to_owned();
        self.write(move |db| {
            let tx = db.transaction()?;
            let accessible: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM sessions WHERE id=?1 AND principal=?2)",params![session,principal],|r|r.get(0))?;
            ensure!(accessible, "session not found or inaccessible");
            let revision: i64 = tx.query_row("SELECT COALESCE(MAX(revision),0) FROM work_state_revisions WHERE session_id=?1",[&session],|r|r.get(0))?;
            ensure!(revision == state.revision, "work state revision conflict; reload before updating");
            let mut updated = state;
            for item in &mut updated.items {
                ensure!(!item.text.trim().is_empty() && item.text.len() <= 4096, "invalid work item text");
                ensure!(!item.source_sequences.is_empty() && item.source_sequences.len() <= 16, "work item requires bounded source references");
                for sequence in &item.source_sequences {
                    let exists: bool = tx.query_row("SELECT EXISTS(SELECT 1 FROM messages WHERE session_id=?1 AND seq=?2)",params![session,sequence],|r|r.get(0))?;
                    ensure!(exists, "work item source is outside session history");
                }
                item.text = layeragent_protocol::redact::redact_text(&item.text);
            }
            updated.revision += 1;
            let body = serde_json::to_string(&updated)?;
            ensure!(body.len() <= 32768, "work state exceeds context allocation");
            tx.execute("INSERT INTO work_state_revisions(session_id,revision,body,created_at) VALUES(?1,?2,?3,?4)",params![session,updated.revision,body,now_ms()])?;
            tx.commit()?;
            Ok(updated)
        }).await
    }
}

impl Storage {
    pub async fn last_context_compilation(&self, session: &str, principal: &str) -> Result<Value> {
        self.session(session, principal).await?;
        let session = session.to_owned();
        self.read(move |db| {
            let body: Option<String> = db.query_row("SELECT data FROM events WHERE session_id=?1 AND kind='context_compiled' ORDER BY seq DESC LIMIT 1", [session], |r| r.get(0)).optional()?;
            match body { Some(body) => Ok(serde_json::from_str(&body)?), None => Ok(Value::Null) }
        }).await
    }
    /// Runtime event evidence is separate from model-authored work notes.
    pub async fn work_observations(&self, session: &str, principal: &str) -> Result<Vec<Value>> {
        self.session(session, principal).await?;
        let session = session.to_owned();
        self.read(move |db| {
            let mut query=db.prepare("SELECT seq,kind,data FROM events WHERE session_id=?1 AND kind IN ('tool_completed','workspace_changes','turn_completed','context_compiled') ORDER BY seq DESC LIMIT 20")?;
            let rows=query.query_map([session],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?,r.get::<_,String>(2)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
            let mut bytes=0;let mut output=Vec::new();
            for (sequence,kind,data) in rows {
                if bytes+data.len()>65536 {continue;}bytes+=data.len();
                output.push(json!({"sequence":sequence,"kind":kind,"data":serde_json::from_str::<Value>(&data)?}));
            }Ok(output)
        }).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn state_is_scoped_versioned_and_survives_compaction_and_restart() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Storage::open(dir.path(), "test")?;
        let session = store.create_session("alice", dir.path()).await?;
        store
            .message(&session.id, &Message::text("user", "Preserve the old API"))
            .await?;
        let seq = store.history_since(&session.id, 0).await?[0].0;
        let state = WorkState {
            revision: 0,
            items: vec![WorkItem {
                kind: WorkKind::Requirement,
                text: "Preserve the old API".into(),
                source_sequences: vec![seq],
            }],
        };
        assert!(
            store
                .update_work_state(&session.id, "bob", state.clone())
                .await
                .is_err()
        );
        let mut invalid = state.clone();
        invalid.items[0].source_sequences = vec![i64::MAX];
        assert!(
            store
                .update_work_state(&session.id, "alice", invalid)
                .await
                .is_err()
        );
        store
            .update_work_state(&session.id, "alice", state.clone())
            .await?;
        assert!(
            store
                .update_work_state(&session.id, "alice", state)
                .await
                .is_err()
        );
        for n in 0..3 {
            store
                .message(
                    &session.id,
                    &Message::text("assistant", format!("step {n}")),
                )
                .await?;
            let boundary = store
                .history_since(&session.id, 0)
                .await?
                .last()
                .map(|r| r.0)
                .unwrap_or(seq);
            store
                .save_checkpoint(
                    &session.id,
                    boundary,
                    "older context",
                    "mechanical",
                    None,
                    &json!({}),
                )
                .await?;
        }
        drop(store);
        let reopened = Storage::open(dir.path(), "test")?;
        let state = reopened.work_state(&session.id, "alice").await?;
        assert_eq!(state.revision, 1);
        assert_eq!(state.items[0].text, "Preserve the old API");
        assert!(reopened.work_state(&session.id, "bob").await.is_err());
        Ok(())
    }
}
