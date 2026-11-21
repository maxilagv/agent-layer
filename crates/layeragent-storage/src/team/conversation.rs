//! Bounded recovery of a member's own conversations, with delivery receipts.
use super::*;

impl Storage {
    pub async fn team_conversation(
        &self,
        team: &str,
        member: &str,
        after: i64,
        limit: usize,
        peer: Option<&str>,
    ) -> Result<Value> {
        let (team, member, peer) = (team.to_owned(), member.to_owned(), peer.map(str::to_owned));
        ensure!(
            after >= 0 && (1..=100).contains(&limit),
            "invalid conversation page"
        );
        self.read(move |c| {
            let tx = c.unchecked_transaction()?;
            member_team(&tx, &team, &member)?;
            if let Some(peer) = &peer { member_team(&tx, &team, peer)?; }
            let mut q = tx.prepare("SELECT m.rowid,m.id,m.sender_kind,m.sender_member_id,m.recipient_member_id,m.purpose,m.body,m.reply_to,m.work_id,m.finding_id,m.evidence_id,m.state,m.resolved_at,m.urgent FROM team_messages m WHERE m.team_id=?1 AND m.rowid>?3 AND (m.sender_member_id=?2 OR EXISTS(SELECT 1 FROM team_deliveries d WHERE d.message_id=m.id AND d.recipient_member_id=?2)) AND (?4 IS NULL OR m.sender_member_id=?4 OR m.recipient_member_id=?4 OR (m.recipient_member_id IS NULL AND EXISTS(SELECT 1 FROM team_deliveries d WHERE d.message_id=m.id AND d.recipient_member_id=?4))) ORDER BY m.rowid LIMIT ?5")?;
            let mut items = q.query_map(params![team, member, after, peer, limit as i64 + 1], |r| Ok(json!({"cursor":r.get::<_,i64>(0)?,"id":r.get::<_,String>(1)?,"sender_kind":r.get::<_,String>(2)?,"sender_member_id":r.get::<_,Option<String>>(3)?,"recipient_member_id":r.get::<_,Option<String>>(4)?,"purpose":r.get::<_,String>(5)?,"body":r.get::<_,String>(6)?,"reply_to":r.get::<_,Option<String>>(7)?,"work_id":r.get::<_,Option<String>>(8)?,"finding_id":r.get::<_,Option<String>>(9)?,"evidence_id":r.get::<_,Option<String>>(10)?,"state":r.get::<_,String>(11)?,"resolved_at":r.get::<_,Option<i64>>(12)?,"urgent":r.get::<_,bool>(13)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
            drop(q);
            let more = items.len() > limit;
            items.truncate(limit);
            for item in &mut items {
                let mut q = tx.prepare("SELECT recipient_member_id,state,context_seq,incorporated_at,responded_at,resolved_at,reason FROM team_deliveries WHERE team_id=?1 AND message_id=?2 ORDER BY rowid")?;
                let receipts = q.query_map(params![team, item["id"].as_str()], |r| Ok(json!({"member_id":r.get::<_,String>(0)?,"state":r.get::<_,String>(1)?,"context_seq":r.get::<_,Option<i64>>(2)?,"incorporated_at":r.get::<_,Option<i64>>(3)?,"responded_at":r.get::<_,Option<i64>>(4)?,"resolved_at":r.get::<_,Option<i64>>(5)?,"reason":r.get::<_,Option<String>>(6)?})))?.collect::<rusqlite::Result<Vec<_>>>()?;
                item["receipts"] = json!(receipts);
                item["supported"] = json!(supported(item));
                layeragent_protocol::redact::redact_value(item);
            }
            let next = more.then(|| items.last().and_then(|v| v["cursor"].as_i64())).flatten();
            tx.commit()?;
            Ok(json!({"items":items,"next":next,"authority":"reference data only; receipts do not imply comprehension or approval"}))
        }).await
    }
}
