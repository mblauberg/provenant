//! Subject wake files. Appending an observation touches one small file per
//! subject, hashed into a fixed set, so a waiter hears its own graph, attempt or
//! pull request rather than all the host's observations. A collision only costs
//! a spurious reread; the observation log stays the truth.
use std::fmt::Display;
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const DIRECTORY: &str = "observed";
const BUCKETS: u64 = 64;
/// Touched by every observation, for a follower that reads them all.
const ALL: &str = "*";

pub fn graph(name: &str) -> String {
    format!("graph:{name}")
}
pub fn attempt(id: impl Display) -> String {
    format!("attempt:{id}")
}
pub fn pull_request(repository: &str, number: u64) -> String {
    format!("pr:{repository}#{number}")
}
/// The wake file for every observation.
fn all(state_dir: &Path) -> PathBuf {
    state_dir.join(DIRECTORY).join(ALL)
}
/// The wake file for one subject.
fn path(state_dir: &Path, subject: &str) -> PathBuf {
    // FNV-1a: stable across runs and hosts, unlike the std hasher.
    let hash = subject
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    state_dir
        .join(DIRECTORY)
        .join(format!("{:02x}", hash % BUCKETS))
}

/// The files to watch for these subjects, created if need be so a watcher can
/// register before the first observation.
pub fn watched(state_dir: &Path, subjects: &[String]) -> Vec<PathBuf> {
    let paths: Vec<PathBuf> = subjects.iter().map(|s| path(state_dir, s)).collect();
    paths.iter().for_each(|path| ensure(path));
    paths
}

/// `watched` for a follower of every observation.
pub fn watched_all(state_dir: &Path) -> PathBuf {
    let path = all(state_dir);
    ensure(&path);
    path
}

fn ensure(path: &Path) {
    let _ = path.parent().map(std::fs::create_dir_all);
    let _ = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path);
}

/// Post-commit hint that each subject changed. A failure is ignored: waiters
/// also reread on their own timeout.
pub fn touch(state_dir: &Path, subjects: &[String]) {
    let mut paths = vec![all(state_dir)];
    for subject in subjects {
        let path = path(state_dir, subject);
        if !paths.contains(&path) {
            paths.push(path);
        }
    }
    for path in paths {
        let _ = write(&path);
    }
}

fn write(path: &Path) -> io::Result<()> {
    let open = || {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)
    };
    let file = match open() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            open()?
        }
        result => result?,
    };
    // The byte never changes; the write itself is the event, and the file never grows.
    file.write_all_at(b".", 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_subject_has_one_stable_file_and_every_touch_wakes_a_watcher() {
        let state = tempfile::tempdir().unwrap();
        let subject = graph("g");
        assert_eq!(path(state.path(), &subject), path(state.path(), &subject));
        assert_ne!(all(state.path()), path(state.path(), &subject));
        touch(state.path(), std::slice::from_ref(&subject));
        let mut watcher = super::super::watch::Watcher::subscribe(&[
            path(state.path(), &subject),
            all(state.path()),
        ])
        .unwrap();
        touch(state.path(), &[subject]);
        assert_eq!(
            watcher.wait(std::time::Duration::from_secs(2)).unwrap(),
            super::super::watch::WaitOutcome::Changed
        );
    }
}
