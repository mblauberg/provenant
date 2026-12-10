//! A per-session hint that a human answer may be waiting, so a tool hook with
//! nothing waiting never opens configuration or SQLite. The outbox stays the
//! truth: a missing or stale hint costs one scan or one late delivery, never an
//! answer, because the answer is also Fabric mail and repeats until acknowledged.
//!
//! Each `mark` writes a fresh token to `pending/<session>`. A scan reads the token
//! before it starts and, only if it succeeded and found nothing, records that token
//! and the time in `settled/<session>`. The session reads clear while the two agree
//! and the record is under a minute old, so an answer queued during the scan (a new
//! token) or a scan that failed leaves it pending. The age bounds every cause of a
//! stale clear at once: a mark that never landed after a crash or power loss, a torn
//! or empty file, a clock set back. The next hook after it expires scans again.
use provenant_core::StateRoot;
use std::{fs, path::PathBuf};

const DIRECTORY: &str = "hooks/answers";

/// How long a settled hint is trusted before a hook scans again.
pub const CLEAR_MICROS: i64 = 60_000_000;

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

fn wall_micros() -> Option<i64> {
    use provenant_core::Clock as _;
    provenant_os::clock::SystemClock::new()
        .wall_now()
        .ok()
        .map(|now| now.as_micros())
}

/// The token and time of a settled record; `None` for an empty, torn or foreign file.
fn parse_settled(text: &str) -> Option<(&str, i64)> {
    let (token, at) = text.rsplit_once('\n')?;
    Some((token, at.parse().ok()?))
}

pub fn read(root: &StateRoot, session: &str) -> Hint {
    read_at(root, session, wall_micros())
}

/// `read` at a given wall time in microseconds; `None` when the clock is unreadable.
pub fn read_at(root: &StateRoot, session: &str, now: Option<i64>) -> Hint {
    let pending = token(root, session);
    let settled = read_token(root, "settled", session);
    match settled.as_deref().and_then(parse_settled) {
        Some((token, at)) if token == pending => {
            // Clear only inside the window; a record dated ahead of now is a clock set back.
            let age = now.map(|now| now.saturating_sub(at));
            if age.is_some_and(|age| (0..CLEAR_MICROS).contains(&age)) {
                Hint::Clear
            } else {
                Hint::Unknown
            }
        }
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
    if let Some(now) = wall_micros() {
        write_token(root, "settled", session, &format!("{token}\n{now}"));
    }
}
