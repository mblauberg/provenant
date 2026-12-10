//! A per-session hint that a human answer may be waiting, so a tool hook with
//! nothing waiting never opens configuration or SQLite. The outbox stays the
//! truth: a missing or stale hint costs one scan or one late delivery, never an
//! answer, because the answer is also Fabric mail and repeats until acknowledged.
//!
//! Each `mark` writes a fresh token to `pending/<session>`. A scan reads the token
//! before it starts and, only if it succeeded and found nothing, records that token
//! in `settled/<session>`. The session reads clear while the two agree, so an answer
//! queued during the scan (a new token) or a scan that failed leaves it pending.
use provenant_core::StateRoot;
use std::{fs, path::PathBuf};

const DIRECTORY: &str = "hooks/answers";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hint {
    /// This session has never been settled: scan, as before hints existed.
    Unknown,
    /// A scan found nothing and no answer has been queued since.
    Clear,
    /// An answer was queued or offered since the last empty scan.
    Pending,
}

/// A host session ID is lowercase and path-safe; refuse anything else.
fn file(root: &StateRoot, kind: &str, session: &str) -> Option<PathBuf> {
    let safe = !session.is_empty()
        && session.len() <= 128
        && !session.contains("..")
        && session.bytes().all(|b| {
            b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-')
        });
    safe.then(|| root.as_path().join(DIRECTORY).join(kind).join(session))
}

fn read_token(root: &StateRoot, kind: &str, session: &str) -> Option<String> {
    fs::read_to_string(file(root, kind, session)?).ok()
}

fn write_token(root: &StateRoot, kind: &str, session: &str, token: &str) {
    if let Some(path) = file(root, kind, session) {
        let _ = path.parent().map(fs::create_dir_all);
        let _ = fs::write(path, token);
    }
}

/// The session's current pending token, empty when it has none. Take it before a scan.
pub fn token(root: &StateRoot, session: &str) -> String {
    read_token(root, "pending", session).unwrap_or_default()
}

pub fn read(root: &StateRoot, session: &str) -> Hint {
    let pending = token(root, session);
    match read_token(root, "settled", session) {
        Some(settled) if settled == pending => Hint::Clear,
        _ if pending.is_empty() => Hint::Unknown,
        _ => Hint::Pending,
    }
}

/// Record that `session` may have an answer waiting. A failure only loses the
/// fast path for one hook, so it is ignored.
pub fn mark(root: &StateRoot, session: &str) {
    use provenant_core::Clock as _;
    static MARKS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    // Unique across processes by pid and within one by the counter; the time only
    // keeps a reused pid from repeating an old token.
    let micros = provenant_os::clock::SystemClock::new()
        .wall_now()
        .map_or(0, |now| now.as_micros());
    let mark = MARKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    write_token(
        root,
        "pending",
        session,
        &format!("{micros}-{}-{mark}", std::process::id()),
    );
}

/// Record that a scan which began at `token` succeeded and found nothing, so later
/// hooks may skip it until the next `mark`.
pub fn settle(root: &StateRoot, session: &str, token: &str) {
    write_token(root, "settled", session, token);
}
