//! Run-store queries used to prove graph checkpoint references.

use super::validate_attempt;
use crate::{AttemptRecord, AttemptState, Request, Result, RunError, RunStore};
use provenant_core::AttemptId;
use rusqlite::params;

impl RunStore {
    /// Check that unresolved attempts' indexed work keys still agree with
    /// their records across the database. A corrupt project or graph index
    /// cannot hide a record that names this project from its candidate lookup.
    pub fn validate_unresolved_graph_references(&self, call: &Request<'_>) -> Result<()> {
        call.check()?;
        let project = self.context.project_id;
        let mut statement = self.db.prepare(
            "SELECT id,record,number,revision,project,graph,node,attempt,terminal FROM attempts \
             WHERE refused=0 ORDER BY project,sequence",
        )?;
        let mut rows = statement.query([])?;
        while let Some(row) = rows.next()? {
            call.check()?;
            let raw = row.get::<_, String>(0)?;
            let bytes = row.get::<_, Vec<u8>>(1)?;
            let number = row.get::<_, i64>(2)?;
            let revision = row.get::<_, i64>(3)?;
            let indexed_project = row.get::<_, String>(4)?;
            let indexed_graph = row.get::<_, String>(5)?;
            let node = row.get::<_, String>(6)?;
            let attempt = row.get::<_, i64>(7)?;
            let indexed_terminal = row.get::<_, bool>(8)?;

            // A damaged terminal record could have custody_pending set, so it
            // cannot be treated as settled merely because its index says so.
            let id =
                AttemptId::parse(&raw).map_err(|_| RunError::Validation("attempt index ID"))?;
            let record: AttemptRecord = crate::db::decode_attempt(&bytes)?;
            let record_terminal = matches!(&record.state, AttemptState::Terminal { .. });
            let unresolved =
                !indexed_terminal || !record_terminal || record.custody_pending == Some(true);
            if !unresolved {
                continue;
            }
            if indexed_project != project.to_string() && record.project_id != project {
                continue;
            }

            let attempt =
                u32::try_from(attempt).map_err(|_| RunError::Validation("attempt index number"))?;
            let indexed_project = provenant_core::ProjectId::parse(&indexed_project)
                .map_err(|_| RunError::Validation("attempt index project"))?;
            let key =
                provenant_records::WorkKey::new(indexed_project, indexed_graph, node, attempt)
                    .map_err(|_| RunError::Validation("attempt work key"))?;
            if record.attempt_id != id
                || record.project_id != indexed_project
                || u64::try_from(number).ok() != Some(record.attempt_number)
                || u64::try_from(revision).ok() != Some(record.revision)
                || indexed_terminal != record_terminal
                || record.key != key
            {
                return Err(RunError::Validation("attempt index identity"));
            }
            validate_attempt(&record)?;
        }
        Ok(())
    }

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
