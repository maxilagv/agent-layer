use super::*;
use rusqlite::OptionalExtension;
impl Storage {
    pub async fn code_index(&self, principal: &str, workspace: &str) -> Result<Value> {
        let (principal, workspace) = (principal.to_owned(), workspace.to_owned());
        self.read(move |db| {
            let body: Option<String> = db
                .query_row(
                    "SELECT body FROM code_indexes WHERE principal=?1 AND workspace=?2",
                    params![principal, workspace],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(body
                .and_then(|s| serde_json::from_str(&s).ok())
                .unwrap_or(Value::Null))
        })
        .await
    }
    pub async fn save_code_index(
        &self,
        principal: &str,
        workspace: &str,
        index: &Value,
    ) -> Result<()> {
        let (principal, workspace) = (principal.to_owned(), workspace.to_owned());
        let mut index = index.clone();
        layeragent_protocol::redact::redact_value(&mut index);
        let body = serde_json::to_string(&index)?;
        ensure!(body.len() <= 8 * 1024 * 1024, "index cache too large");
        self.write(move |db| {db.execute("INSERT INTO code_indexes(principal,workspace,body) VALUES(?1,?2,?3) ON CONFLICT(principal,workspace) DO UPDATE SET body=excluded.body",params![principal,workspace,body])?;Ok(())}).await
    }
}
