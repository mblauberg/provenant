//! Run-store queries used to prove graph checkpoint references.

use super::validate_attempt;
use crate::{AttemptRecord, AttemptState, Request, Result, RunError, RunStore};
use provenant_core::AttemptId;
use rusqlite::params;

impl RunStore {
    /// Whether this project's graph is still named by an active or
    /// custody-pending attempt. Graph retention uses this before deleting
    /// checkpoint files, including unreadable ones.
    pub fn graph_has_live_or_unresolved_attempt(
        &self,
        graph: &str,
        call: &Request<'_>,
    ) -> Result<bool> {
        call.check()?;
        let project = self.context.project_id.to_string();
        let live: bool = self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM attempts WHERE project=?1 AND graph=?2 AND refused=0 AND terminal=0)",
            params![project, graph],
            |row| row.get(0),
        )?;
        if live {
            return Ok(true);
        }

        let mut statement = self.db.prepare(
            "SELECT id,record,number,revision,graph,node,attempt FROM attempts \
             WHERE project=?1 AND graph=?2 AND refused=0 AND terminal=1 ORDER BY sequence",
        )?;
        let rows = statement.query_map(params![project, graph], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Vec<u8>>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?,
                row.get::<_, String>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })?;
        for row in rows {
            let (raw, bytes, number, revision, indexed_graph, node, attempt) = row?;
            let id =
                AttemptId::parse(&raw).map_err(|_| RunError::Validation("attempt index ID"))?;
            let attempt =
                u32::try_from(attempt).map_err(|_| RunError::Validation("attempt index number"))?;
            let key = provenant_records::WorkKey::new(
                self.context.project_id,
                indexed_graph,
                node,
                attempt,
            )
            .map_err(|_| RunError::Validation("attempt work key"))?;
            let record: AttemptRecord = crate::db::decode_attempt(&bytes)?;
            if record.attempt_id != id
                || record.project_id != self.context.project_id
                || u64::try_from(number).ok() != Some(record.attempt_number)
                || u64::try_from(revision).ok() != Some(record.revision)
                || !matches!(record.state, AttemptState::Terminal { .. })
                || record.key != key
            {
                return Err(RunError::Validation("attempt index identity"));
            }
            validate_attempt(&record)?;
            if record.custody_pending == Some(true) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
