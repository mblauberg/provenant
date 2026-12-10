//! Which graphs a project's journal names, from directory entries alone.
use super::*;

impl FileJournal {
    /// Discover journals without creating directories. Each is read separately
    /// so a corrupt graph need not prevent another graph from advancing.
    pub fn graph_ids(root: &StateRoot, project: ProjectId) -> Result<Vec<String>, JournalError> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut ids = Vec::new();
        for entry in directory.entries()? {
            let name = entry?;
            if let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_prefix("graph-"))
                .and_then(|name| name.strip_suffix(".json"))
                && valid_identifier(id)
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort();
        Ok(ids)
    }

    /// The graphs whose checkpoint file changed at or after `micros`, so a repeated
    /// pass over history reads only what is new.
    pub fn graph_ids_modified_since(
        root: &StateRoot,
        project: ProjectId,
        micros: i64,
    ) -> Result<Vec<String>, JournalError> {
        let mut ids = Self::graph_ids(root, project)?;
        if ids.is_empty() {
            return Ok(ids);
        }
        let directory = graph_directory(root, project)?;
        let since = i128::from(micros) * 1_000;
        // An entry that cannot be inspected is kept for the reader to report.
        ids.retain(|id| {
            directory
                .metadata_at(OsStr::new(&format!("graph-{id}.json")), false)
                .map_or(true, |metadata| metadata.modified_ns >= since)
        });
        Ok(ids)
    }

    /// Names that have identified a graph generation, including collected
    /// checkpoints. Reservations are never released because retained attempt,
    /// chair and event stores continue to identify the graph by this name.
    pub fn reserved_graph_ids(
        root: &StateRoot,
        project: ProjectId,
    ) -> Result<Vec<String>, JournalError> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        // One pass: the directory also holds every graph's locks and text blobs,
        // so each extra listing costs far more than the names it returns.
        let mut ids = std::collections::BTreeSet::new();
        for entry in directory.entries()? {
            let name = entry?;
            if let Some(id) = name.to_str().and_then(named_graph)
                && valid_identifier(id)
                && !ids.contains(id)
            {
                ids.insert(id.to_owned());
            }
        }
        Ok(ids.into_iter().collect())
    }

    /// Whether `graph_id` has ever identified a graph generation: the answer
    /// `reserved_graph_ids` gives for one name, without listing the directory.
    pub fn graph_id_reserved(
        root: &StateRoot,
        project: ProjectId,
        graph_id: &str,
    ) -> Result<bool, JournalError> {
        match graph_directory(root, project) {
            Ok(directory) => id_reserved(&directory, graph_id),
            Err(error) if error.is_not_found() => Ok(false),
            Err(error) => Err(error.into()),
        }
    }

    /// The last `k` of the run `BASE-first`, `BASE-(first+1)`, ... whose names are
    /// reserved, or `None` when `BASE-first` is free. `BASE-(k+1)` is always free.
    /// The naming rule takes suffixes in order, so doubling and then bisecting
    /// finds the end of the run in logarithmically many probes. Names chosen by
    /// hand can look like a run past `PROBED_SUFFIX`; the names present then
    /// decide, so `k` passes that suffix only when as many graphs exist.
    pub fn last_graph_suffix(
        root: &StateRoot,
        project: ProjectId,
        base: &str,
        first: u64,
    ) -> Result<Option<u64>, JournalError> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let taken = |k: u64| id_reserved(&directory, &format!("{base}-{k}"));
        if !taken(first)? {
            return Ok(None);
        }
        let (mut last, mut step) = (first, 1_u64);
        let mut free = loop {
            let next = last + step;
            if next > PROBED_SUFFIX {
                let names = Self::reserved_graph_ids(root, project)?;
                let mut last = first;
                while names.binary_search(&format!("{base}-{}", last + 1)).is_ok() {
                    last += 1;
                }
                return Ok(Some(last));
            }
            if !taken(next)? {
                break next;
            }
            last = next;
            step *= 2;
        };
        while free - last > 1 {
            let middle = last + (free - last) / 2;
            if taken(middle)? {
                last = middle;
            } else {
                free = middle;
            }
        }
        Ok(Some(last))
    }

    /// Discover retained event logs, including graphs whose checkpoints were collected.
    pub fn event_graph_ids(
        root: &StateRoot,
        project: ProjectId,
    ) -> Result<Vec<String>, JournalError> {
        let directory = match graph_directory(root, project) {
            Ok(directory) => directory,
            Err(error) if error.is_not_found() => return Ok(Vec::new()),
            Err(error) => return Err(error.into()),
        };
        let mut ids = Vec::new();
        for entry in directory.entries()? {
            let name = entry?;
            if let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".events.jsonl"))
                && valid_identifier(id)
            {
                ids.push(id.to_owned());
            }
        }
        ids.sort();
        Ok(ids)
    }
}

/// The largest suffix found by probing alone.
const PROBED_SUFFIX: u64 = 1 << 16;

/// The graph a directory entry names: its checkpoint, event log or reservation.
fn named_graph(entry: &str) -> Option<&str> {
    entry.strip_suffix(".events.jsonl").or_else(|| {
        let name = entry.strip_prefix("graph-")?;
        name.strip_suffix(".json")
            .or_else(|| name.strip_suffix(".reserved"))
    })
}

/// One name's answer to [`named_graph`] over the whole directory.
fn id_reserved(directory: &Directory, graph_id: &str) -> Result<bool, JournalError> {
    if !valid_identifier(graph_id) {
        return Ok(false);
    }
    for entry in [
        format!("graph-{graph_id}.reserved"),
        format!("graph-{graph_id}.json"),
        format!("{graph_id}.events.jsonl"),
    ] {
        match directory.metadata_at(OsStr::new(&entry), false) {
            Ok(_) => return Ok(true),
            Err(error) if error.is_not_found() => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(false)
}
