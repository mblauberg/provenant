//! Observation wake files. Appending an observation touches `all`, which a follower
//! of every observation (`events --follow`) watches. One that concerns a lane attempt
//! or pull request, and an attempt's terminal commit, also touch `runs`, which run and
//! pull-request waiters watch, so the far more frequent graph checkpoints leave them
//! asleep. A spurious wake only costs a reread; the observation log stays the truth.
use std::fs::OpenOptions;
use std::io;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

const DIRECTORY: &str = "observed";

/// Touched by every observation.
pub fn all(state_dir: &Path) -> PathBuf {
    watched(state_dir, "all")
}

/// Touched by observations of attempts and pull requests.
pub fn runs(state_dir: &Path) -> PathBuf {
    watched(state_dir, "runs")
}

/// The file, created if need be so a watcher can register before the first touch.
fn watched(state_dir: &Path, name: &str) -> PathBuf {
    let path = state_dir.join(DIRECTORY).join(name);
    let _ = write(&path, false);
    path
}

/// Post-commit hint that an observation was appended. A failure is ignored: waiters
/// also reread on their own timeout.
pub fn touch(state_dir: &Path, concerns_a_run: bool) {
    let _ = write(&all(state_dir), true);
    if concerns_a_run {
        let _ = write(&runs(state_dir), true);
    }
}

fn write(path: &Path, mark: bool) -> io::Result<()> {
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
    if mark {
        file.write_all_at(b".", 0)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn woken(state: &Path, files: &[PathBuf], concerns_a_run: bool) -> bool {
        let mut watcher = super::super::watch::Watcher::subscribe(files).unwrap();
        touch(state, concerns_a_run);
        watcher.wait(Duration::from_millis(500)).unwrap()
            == super::super::watch::WaitOutcome::Changed
    }

    #[test]
    fn a_graph_observation_wakes_a_follower_and_a_run_one_wakes_run_waiters_too() {
        let state = tempfile::tempdir().unwrap();
        let (all, runs) = (all(state.path()), runs(state.path()));
        assert!(woken(state.path(), std::slice::from_ref(&all), false));
        assert!(!woken(state.path(), std::slice::from_ref(&runs), false));
        assert!(woken(state.path(), std::slice::from_ref(&runs), true));
    }
}
