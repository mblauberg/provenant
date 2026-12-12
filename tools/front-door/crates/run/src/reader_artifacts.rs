//! Context for sealed artifacts read while projecting attempt inventory.

use crate::{Result, db};
use provenant_os::fs::Directory;
use serde::de::DeserializeOwned;

pub(super) fn decode<T: DeserializeOwned>(
    attempt: &Directory,
    name: &str,
    record_type: &str,
    bytes: &[u8],
) -> Result<T> {
    let path = attempt.current_path()?.join(name);
    db::decode(bytes).map_err(|error| error.with_record_context(path, record_type))
}
