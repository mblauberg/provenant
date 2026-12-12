//! Durable hand-off from graph checkpoint saves to the host observation stream.
use super::*;
use std::collections::{BTreeSet, HashMap};

const OBSERVATION_PENDING: &str = "observation-pending";
const OBSERVATION_CURSORS: &str = "observation-cursors";

impl FileJournal {
    /// Index changed graphs without visiting settled checkpoints. The journal
    /// lock fences publication while a graph's committed event chain is read.
    pub fn index_pending_observations(
        root: &StateRoot,
        project: ProjectId,
    ) -> Result<usize, Box<dyn Error>> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let markers = match directory.open_verified_directory(OsStr::new(OBSERVATION_PENDING)) {
            Ok(markers) => markers,
            Err(error) if error.is_not_found() => return Ok(0),
            Err(error) => return Err(error.into()),
        };
        let graph_ids = pending_graph_ids(&markers)?;
        let mut indexed = 0;
        let mut failures = Vec::new();
        for graph_id in graph_ids {
            let journal = match try_lock_journal(root, project, &graph_id) {
                Ok(journal) => journal,
                Err(error) if error.is_lock_timeout() => continue,
                Err(error) => {
                    failures.push(format!("{graph_id}: {error}"));
                    continue;
                }
            };
            let stored = match load_checkpoint_for_tick(root, project, &graph_id) {
                Ok(Some(stored)) => stored,
                Ok(None) => {
                    if !entry_exists(&journal.directory, &checkpoint_file_name(&graph_id))? {
                        remove_marker(&markers, &graph_id)?;
                    }
                    continue;
                }
                Err(error) => {
                    failures.push(format!("{graph_id}: {error}"));
                    continue;
                }
            };
            match index_pending_for_journal(root, project, &journal, &markers, &stored) {
                Ok(count) => indexed += count,
                Err(error) => failures.push(format!("{graph_id}: {error}")),
            }
        }
        if failures.is_empty() {
            Ok(indexed)
        } else {
            Err(failures.join("; ").into())
        }
    }
}

pub(super) fn mark_pending(directory: &Directory, graph_id: &str) -> Result<(), JournalError> {
    let markers = open_or_create(directory, OsStr::new(OBSERVATION_PENDING))?;
    markers
        .atomic_write(
            &pending_marker_name(graph_id),
            ".observation-pending.",
            b"1",
            PublishMode::Replace,
        )?
        .require_durable()
        .map_err(JournalError::DurabilityUnconfirmed)
}

pub(super) fn index_pending_for_open_journal(
    root: &StateRoot,
    project: ProjectId,
    journal: &FileJournal,
    stored: &StoredCheckpoint,
) -> Result<usize, Box<dyn Error>> {
    let markers = match journal
        .directory
        .open_verified_directory(OsStr::new(OBSERVATION_PENDING))
    {
        Ok(markers) => markers,
        Err(error) if error.is_not_found() => return Ok(0),
        Err(error) => return Err(error.into()),
    };
    index_pending_for_journal(root, project, journal, &markers, stored)
}

fn index_pending_for_journal(
    root: &StateRoot,
    project: ProjectId,
    journal: &FileJournal,
    markers: &Directory,
    stored: &StoredCheckpoint,
) -> Result<usize, Box<dyn Error>> {
    if !entry_exists(markers, &pending_marker_name(&journal.graph_id))? {
        return Ok(0);
    }
    let bytes = read_checkpoint_bytes(&journal.directory, &journal.graph_id)?
        .ok_or(JournalError::BadEnvelope)?;
    let publication_digest = CanonicalV1::file_digest(&bytes).to_string();
    let sources = checkpoint_sources(&journal.directory, &journal.graph_id)?;
    let mut by_digest: HashMap<&str, Vec<usize>> = HashMap::new();
    for (index, source) in sources.iter().enumerate() {
        if let Some(publication_digest) = source.publication_digest.as_deref() {
            by_digest.entry(publication_digest).or_default().push(index);
        }
    }
    let Some(mut index) = by_digest
        .get(publication_digest.as_str())
        .and_then(|indexes| indexes.last().copied())
    else {
        let checkpoint_digest =
            CanonicalV1::record_digest("fabric-graph-event", 1, &stored.checkpoint)?.to_string();
        let checkpoint_events = events::read_with_offsets(&journal.directory, &journal.graph_id)?;
        let current = checkpoint_events.iter().rev().find(|(_, event)| {
            event.kind == GraphEventKind::Checkpoint && event.digest == checkpoint_digest
        });
        let Some((offset, current)) = current else {
            let unpublished_candidate = sources.iter().enumerate().find(|(index, source)| {
                source.publication_digest.is_some()
                    && source.previous_publication_digest.as_deref()
                        == Some(publication_digest.as_str())
                    && source.previous_checkpoint_digest.as_deref()
                        == Some(checkpoint_digest.as_str())
                    && !sources[..*index].iter().any(|earlier| {
                        earlier.publication_digest.as_deref().is_some_and(|digest| {
                            Some(digest) != source.publication_digest.as_deref()
                        })
                    })
            });
            if let Some((_, candidate)) = unpublished_candidate {
                validate_publication_link(candidate)?;
                // A save can append its candidate event before publishing the
                // checkpoint. The old checkpoint was already mirrored
                // by its writer; this candidate has no committed observation.
                remove_marker(markers, &journal.graph_id)?;
                return Ok(0);
            }
            return Err(format!(
                "{} has no event for its current checkpoint",
                journal.graph_id
            )
            .into());
        };
        let current_offset = *offset;
        let later_new_event = sources.iter().any(|source| {
            source.offset > current_offset
                && source.publication_digest.is_some()
                && source.previous_publication_digest.as_deref()
                    == Some(publication_digest.as_str())
                && source.previous_checkpoint_digest.as_deref() == Some(checkpoint_digest.as_str())
        });
        let is_legacy = current.details.as_ref().is_none_or(|details| {
            details.get("publication_digest").is_none()
                && details.get("previous_publication_digest").is_none()
                && details.get("publication_link_digest").is_none()
        });
        if is_legacy && later_new_event {
            // A pre-commit save from this release can leave a candidate event
            // after an older committed checkpoint. That older revision was
            // already mirrored by its writer; discard the failed candidate.
            remove_marker(markers, &journal.graph_id)?;
            return Ok(0);
        }
        return Err(format!(
            "{} has no checkpoint event for its current bytes",
            journal.graph_id
        )
        .into());
    };
    let mut chain = Vec::new();
    loop {
        validate_publication_link(&sources[index])?;
        chain.push(index);
        let Some(previous) = sources[index].previous_publication_digest.as_deref() else {
            break;
        };
        let Some(previous_index) = by_digest.get(previous).and_then(|indexes| {
            let before = indexes.partition_point(|candidate| *candidate < index);
            before.checked_sub(1).map(|last| indexes[last])
        }) else {
            let previous_checkpoint_digest = sources[index]
                .previous_checkpoint_digest
                .as_deref()
                .ok_or_else(|| {
                format!("{} has an incomplete checkpoint link", journal.graph_id)
            })?;
            let previous_index = (0..index).rev().find(|candidate| {
                sources[*candidate].checkpoint_digest == previous_checkpoint_digest
            });
            let Some(previous_index) = previous_index else {
                let current_publication = sources[index].publication_digest.as_deref();
                let has_earlier_publication = sources[..index].iter().any(|source| {
                    source
                        .publication_digest
                        .as_deref()
                        .is_some_and(|digest| Some(digest) != current_publication)
                });
                if !has_earlier_publication {
                    // A missing predecessor is a legacy boundary only before
                    // the first distinct linked revision. Repeated events for
                    // the same publication are retries of one checkpoint.
                    break;
                }
                return Err(format!(
                    "{} is missing a predecessor checkpoint event in its linked history",
                    journal.graph_id
                )
                .into());
            };
            let previous_source = &sources[previous_index];
            let current_publication = sources[index].publication_digest.as_deref();
            let has_intervening_publication =
                sources[previous_index + 1..index].iter().any(|source| {
                    source
                        .publication_digest
                        .as_deref()
                        .is_some_and(|digest| Some(digest) != current_publication)
                });
            if previous_source.publication_digest.is_some() || has_intervening_publication {
                return Err(format!(
                    "{} has a broken committed checkpoint event chain",
                    journal.graph_id
                )
                .into());
            }
            // The predecessor is a pre-link checkpoint whose observation was
            // indexed when it was saved.
            break;
        };
        index = previous_index;
    }
    chain.reverse();

    let cursor_directory = match journal
        .directory
        .open_verified_directory(OsStr::new(OBSERVATION_CURSORS))
    {
        Ok(cursors) => Some(cursors),
        Err(error) if error.is_not_found() => None,
        Err(error) => return Err(error.into()),
    };
    let cursor_path = cursor_name(&journal.graph_id);
    let mut cursor: Option<u64> = cursor_directory
        .as_ref()
        .map(|cursors| read_cursor(cursors, &cursor_path))
        .transpose()?
        .flatten();
    if cursor.is_some_and(|offset| offset > sources.last().map_or(0, |source| source.offset)) {
        cursor = None;
    }
    let mut last_offset = cursor;
    let mut indexed = 0;
    for source_index in chain {
        let source = &sources[source_index];
        if cursor.is_some_and(|offset| source.offset <= offset) {
            continue;
        }
        let publication_digest = source
            .publication_digest
            .as_deref()
            .ok_or(JournalError::BadDigest)?;
        append_observation(
            root,
            project,
            &journal.graph_id,
            publication_digest,
            source.offset,
            &source.checkpoint_digest,
        )?;
        last_offset = Some(source.offset);
        indexed += 1;
    }
    if let Some(offset) = last_offset {
        let cursors = match cursor_directory {
            Some(cursors) => cursors,
            None => open_or_create(&journal.directory, OsStr::new(OBSERVATION_CURSORS))?,
        };
        write_cursor(&cursors, &cursor_path, offset)?;
    }
    remove_marker(markers, &journal.graph_id)?;
    Ok(indexed)
}

pub(super) fn clear_cursor_for_open_journal(journal: &FileJournal) -> Result<(), JournalError> {
    let cursors = match journal
        .directory
        .open_verified_directory(OsStr::new(OBSERVATION_CURSORS))
    {
        Ok(cursors) => cursors,
        Err(error) if error.is_not_found() => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    match cursors.unlink(&cursor_name(&journal.graph_id)) {
        Ok(()) => cursors.sync().map_err(JournalError::DurabilityUnconfirmed),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error.into()),
    }
}

struct CheckpointSource {
    offset: u64,
    publication_digest: Option<String>,
    previous_publication_digest: Option<String>,
    previous_checkpoint_digest: Option<String>,
    publication_link_digest: Option<String>,
    checkpoint_digest: String,
}

fn checkpoint_sources(
    directory: &Directory,
    graph_id: &str,
) -> Result<Vec<CheckpointSource>, JournalError> {
    let mut sources = Vec::new();
    for (offset, event) in events::read_with_offsets(directory, graph_id)? {
        if event.kind != GraphEventKind::Checkpoint {
            continue;
        }
        let details = event.details.as_ref();
        let publication_digest = details
            .and_then(|details| details["publication_digest"].as_str())
            .map(str::to_owned);
        let previous_publication_digest = details
            .and_then(|details| details["previous_publication_digest"].as_str())
            .map(str::to_owned);
        let previous_checkpoint_digest = details
            .and_then(|details| details["previous_checkpoint_digest"].as_str())
            .map(str::to_owned);
        let publication_link_digest = details
            .and_then(|details| details["publication_link_digest"].as_str())
            .map(str::to_owned);
        sources.push(CheckpointSource {
            offset,
            publication_digest,
            previous_publication_digest,
            previous_checkpoint_digest,
            publication_link_digest,
            checkpoint_digest: event.digest,
        });
    }
    Ok(sources)
}

fn validate_publication_link(source: &CheckpointSource) -> Result<(), JournalError> {
    let Some(publication_digest) = source.publication_digest.as_deref() else {
        if source.previous_publication_digest.is_some()
            || source.previous_checkpoint_digest.is_some()
            || source.publication_link_digest.is_some()
        {
            return Err(JournalError::BadDigest);
        }
        return Ok(());
    };
    let link_digest = source
        .publication_link_digest
        .as_deref()
        .ok_or(JournalError::BadDigest)?;
    let expected = CanonicalV1::record_digest(
        "fabric-graph-publication-link",
        1,
        &(
            source.checkpoint_digest.as_str(),
            publication_digest,
            source.previous_publication_digest.as_deref(),
            source.previous_checkpoint_digest.as_deref(),
        ),
    )?;
    if link_digest == expected.to_string() {
        Ok(())
    } else {
        Err(JournalError::BadDigest)
    }
}

fn append_observation(
    root: &StateRoot,
    project: ProjectId,
    graph_id: &str,
    publication_digest: &str,
    source_offset: u64,
    checkpoint_digest: &str,
) -> Result<(), Box<dyn Error>> {
    use provenant_records::lane_contract::{
        Coverage, ObservationCursor, ObservationEvent, ObservationKind, ObservationLineage,
    };
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = CancelToken::new();
    let request = provenant_fabric_store::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = provenant_fabric_store::Store::open(root, &request)?;
    store.append_observation(
        &ObservationEvent {
            header: provenant_records::RecordHeader::V1,
            id: format!("graph-checkpoint:{graph_id}:{source_offset}:{publication_digest}"),
            cursor: ObservationCursor { project, seq: 0 },
            lineage: ObservationLineage {
                attempt: None,
                parent_attempt: None,
                work: None,
                extra: Default::default(),
            },
            kind: ObservationKind::GraphCheckpoint,
            coverage: Coverage::Partial,
            detail: serde_json::json!({
                "graph": graph_id,
                "digest": checkpoint_digest,
                "publication_digest": publication_digest,
                "source": "graph_checkpoint",
                "source_offset": source_offset
            }),
            extra: Default::default(),
        },
        provenant_core::WallTime::from_micros(0)?,
        &request,
    )?;
    Ok(())
}

fn pending_graph_ids(markers: &Directory) -> Result<Vec<String>, JournalError> {
    let mut graph_ids = BTreeSet::new();
    for entry in markers.entries()? {
        let name = entry?;
        if let Some(graph_id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".pending"))
            .filter(|graph_id| valid_identifier(graph_id))
        {
            graph_ids.insert(graph_id.to_owned());
        }
    }
    Ok(graph_ids.into_iter().collect())
}

fn pending_marker_name(graph_id: &str) -> OsString {
    format!("{graph_id}.pending").into()
}

fn try_lock_journal(
    root: &StateRoot,
    project: ProjectId,
    graph_id: &str,
) -> Result<FileJournal, JournalError> {
    let directory = graph_directory(root, project)?;
    let lock = directory.try_lock(
        OsStr::new(&format!("graph-{graph_id}.lock")),
        LockMode::Exclusive,
    )?;
    Ok(FileJournal {
        extra: Default::default(),
        graph_id: graph_id.to_owned(),
        directory,
        execution: None,
        _lock: lock,
    })
}

fn cursor_name(graph_id: &str) -> OsString {
    format!("{graph_id}.cursor.json").into()
}

fn read_cursor(markers: &Directory, name: &OsStr) -> Result<Option<u64>, JournalError> {
    match markers.read_bounded(name, 64) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| {
            JournalError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, error))
        }),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write_cursor(markers: &Directory, name: &OsStr, offset: u64) -> Result<(), JournalError> {
    let bytes = CanonicalV1::bytes(&offset)?;
    markers
        .atomic_write(
            name,
            ".observation-cursor.",
            bytes.as_bytes(),
            PublishMode::Replace,
        )?
        .require_durable()
        .map_err(JournalError::DurabilityUnconfirmed)
}

fn remove_marker(markers: &Directory, graph_id: &str) -> Result<(), JournalError> {
    match markers.unlink(&pending_marker_name(graph_id)) {
        Ok(()) => markers.sync().map_err(JournalError::DurabilityUnconfirmed),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error.into()),
    }
}
