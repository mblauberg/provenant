//! Context for sealed artifacts read while projecting attempt inventory.

use crate::{RECORD_LIMIT, Result, artifacts, db};
use provenant_os::fs::Directory;
use serde::de::DeserializeOwned;

pub(super) fn read(
    attempt: &Directory,
    name: &str,
    record_type: &str,
    durable: bool,
) -> Result<Option<Vec<u8>>> {
    let path = attempt
        .current_path()
        .unwrap_or_else(|_| attempt.anchored_path())
        .join(name);
    let result = if durable {
        artifacts::read_sealed(attempt, name, RECORD_LIMIT)
    } else {
        artifacts::read_sealed_observed(attempt, name, RECORD_LIMIT)
    };
    result.map_err(|error| error.with_record_context(path, record_type))
}

pub(super) fn decode<T: DeserializeOwned>(
    attempt: &Directory,
    name: &str,
    record_type: &str,
    bytes: &[u8],
) -> Result<T> {
    let path = attempt
        .current_path()
        .unwrap_or_else(|_| attempt.anchored_path())
        .join(name);
    db::decode(bytes).map_err(|error| error.with_record_context(path, record_type))
}
