//! A per-session hint that a human answer may be waiting, so a tool hook with
//! nothing waiting never opens configuration or SQLite. The outbox stays the
//! truth: a missing or stale hint costs one scan or one late delivery, never an
//! answer, because the answer is also Fabric mail and repeats until acknowledged.
use provenant_core::StateRoot;
use std::{fs, path::PathBuf};

const DIRECTORY: &str = "hooks/answers";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    /// No hint has ever been recorded here: scan, as before hints existed.
    Unknown,
    /// A scan found nothing and no answer has been queued since.
    Clear,
    /// An answer was queued or offered and not yet seen acknowledged.
    Pending,
}

fn directory(root: &StateRoot) -> PathBuf {
    root.as_path().join(DIRECTORY)
}

/// A host session ID is lowercase and path-safe; refuse anything else.
fn file(root: &StateRoot, session: &str) -> Option<PathBuf> {
    let safe = !session.is_empty()
        && session.len() <= 128
        && !session.contains("..")
        && session.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    safe.then(|| directory(root).join(session))
}

pub fn read(root: &StateRoot, session: &str) -> Hint {
    let Some(path) = file(root, session) else {
        return Hint::Unknown;
    };
    if fs::symlink_metadata(&path).is_ok() {
        Hint::Pending
    } else if directory(root).is_dir() {
        Hint::Clear
    } else {
        Hint::Unknown
    }
}

/// Record that `session` may have an answer waiting. A failure only loses the
/// fast path for one hook, so it is ignored.
pub fn mark(root: &StateRoot, session: &str) {
    let Some(path) = file(root, session) else {
        return;
    };
    let _ = fs::create_dir_all(directory(root));
    let _ = fs::File::create(path);
}

/// Forget the hint before a scan, so an answer queued during the scan re-marks it.
pub fn clear(root: &StateRoot, session: &str) {
    if let Some(path) = file(root, session) {
        let _ = fs::remove_file(path);
    }
}

/// Record that a scan found nothing, so later hooks may skip it.
pub fn settle(root: &StateRoot) {
    let _ = fs::create_dir_all(directory(root));
}
