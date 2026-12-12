//! Context for sealed artifacts read while projecting attempt inventory.

use crate::{RECORD_LIMIT, Result, RunError, artifacts, db};
use provenant_os::fs::Directory;
use serde::de::DeserializeOwned;

pub(super) fn read(
    attempt: &Directory,
    name: &str,
    record_type: &str,
    durable: bool,
) -> Result<Option<Vec<u8>>> {
    let result = if durable {
        artifacts::read_sealed(attempt, name, RECORD_LIMIT)
    } else {
        artifacts::read_sealed_observed(attempt, name, RECORD_LIMIT)
    };
    result.map_err(|error| error.with_record_context(path(attempt, name), record_type))
}

pub(super) fn decode<T: DeserializeOwned>(
    attempt: &Directory,
    name: &str,
    record_type: &str,
    bytes: &[u8],
) -> Result<T> {
    db::decode(bytes).map_err(|error| error.with_record_context(path(attempt, name), record_type))
}

fn path(attempt: &Directory, name: &str) -> std::path::PathBuf {
    attempt
        .current_path()
        .unwrap_or_else(|_| attempt.anchored_path())
        .join(name)
}

pub(super) fn conflict(attempt: &Directory, name: &str, record_type: &str) -> RunError {
    RunError::Conflict.with_record_context(path(attempt, name), record_type)
}
