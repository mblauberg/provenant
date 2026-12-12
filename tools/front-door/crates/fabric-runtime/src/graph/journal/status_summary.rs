//! A bounded projection published in the checkpoint itself, before its detail.
use super::*;

#[derive(Debug, Serialize, Deserialize)]
pub struct StatusSummary {
    pub state: String,
    pub settled: bool,
    pub possible_live: bool,
    pub nodes: usize,
}

pub(super) fn recover_minima(
    execution: &GraphExecution,
    checkpoint: &mut GraphCheckpoint,
) -> Result<(), JournalError> {
    if checkpoint.nodes.iter().any(|node| {
        node.state == NodeState::Succeeded
            && node.min_successful.is_none()
            && node.children.iter().any(|child| {
                checkpoint
                    .nodes
                    .iter()
                    .any(|member| &member.id == child && member.state == NodeState::Failed)
            })
    }) {
        super::super::recover_status_minima(&execution.document, checkpoint)
            .map_err(|_| JournalError::BadEnvelope)?;
    }
    Ok(())
}

impl StatusSummary {
    pub(super) fn from_checkpoint(checkpoint: &GraphCheckpoint) -> Self {
        let status = super::super::checkpoint_status(checkpoint);
        let state = match status {
            GraphStatus::Complete => match checkpoint.outcome() {
                GraphOutcome::Succeeded => "succeeded",
                GraphOutcome::Partial => "partial",
                GraphOutcome::Failed => "failed",
            },
            GraphStatus::Pending => "pending",
            GraphStatus::Paused => "paused",
            GraphStatus::Cancelled => "cancelled",
        };
        Self {
            state: state.to_owned(),
            settled: matches!(status, GraphStatus::Complete | GraphStatus::Cancelled),
            possible_live: checkpoint.nodes.iter().any(|node| {
                node.recorded_attempts().any(|attempt| {
                    attempt.attempt_ref.is_some() && attempt.state != AttemptState::Terminal
                })
            }),
            nodes: checkpoint.nodes.len(),
        }
    }
}

impl FileJournal {
    /// Decode the overview's inline facts without opening or hashing text blobs.
    /// This is not a validated detail read; omitted text is never used as evidence.
    pub fn read_overview_checkpoint(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<GraphCheckpoint>, JournalError> {
        if !valid_identifier(graph_id) {
            return Err(JournalError::InvalidGraphId);
        }
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let Some(bytes) = read_checkpoint_bytes(&directory, graph_id)? else {
            return Ok(None);
        };
        let mut value: serde_json::Value =
            serde_json::from_slice(&bytes).map_err(|_| JournalError::BadEnvelope)?;
        if let Some(references) = value
            .as_object_mut()
            .and_then(|object| object.remove("stored_text"))
        {
            for path in references
                .as_object()
                .ok_or(JournalError::BadEnvelope)?
                .keys()
            {
                let text = value.pointer_mut(path).ok_or(JournalError::BadEnvelope)?;
                if !text.is_null() {
                    return Err(JournalError::BadEnvelope);
                }
                *text = serde_json::Value::String(String::new());
            }
        }
        let mut stored: StoredCheckpoint =
            serde_json::from_value(value).map_err(|_| JournalError::BadEnvelope)?;
        if stored.checkpoint.graph_id != graph_id {
            return Err(JournalError::GraphMismatch);
        }
        hydrate_checkpoint(
            &mut stored.checkpoint,
            &stored.execution.document,
            stored.execution.bases,
        );
        Ok(Some(stored.checkpoint))
    }

    /// Read only the published projection; legacy checkpoints have no projection.
    pub fn read_status_summary(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<Option<StatusSummary>, JournalError> {
        if !valid_identifier(graph_id) {
            return Err(JournalError::InvalidGraphId);
        }
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let file = match directory.open_read(OsStr::new(&format!("graph-{graph_id}.json"))) {
            Ok(file) => file,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let mut prefix = Vec::new();
        file.take(4096).read_to_end(&mut prefix)?;
        let Some(bytes) = prefix.strip_prefix(b"{\"!status\":") else {
            return if prefix.starts_with(b"{") {
                Ok(None)
            } else {
                Err(JournalError::BadEnvelope)
            };
        };
        let mut stream = serde_json::Deserializer::from_slice(bytes).into_iter::<StatusSummary>();
        stream
            .next()
            .and_then(Result::ok)
            .map(Some)
            .ok_or(JournalError::BadEnvelope)
    }
}
