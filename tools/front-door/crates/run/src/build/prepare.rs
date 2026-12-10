//! Shared execution and digest rules for declared build preparation commands.

use super::process::Command;
use provenant_core::{CancelToken, Clock, WaitBudget};
use provenant_os::fs::{Directory, LockMode, PublishMode};
use sha2::{Digest, Sha256};
use std::{
    ffi::{OsStr, OsString},
    path::Path,
};

const DIGEST_FILE: &str = "provenant-build-prepare-digest";
const LOCK_FILE: &str = "provenant-build-prepare.lock";
/// A digest is 64 hex bytes; anything past this is not a receipt.
const RECEIPT_LIMIT: u64 = 128;

/// The one reader of the receipt. The private Git directory is writable by the
/// lane, so the read is bounded, follows no link and opens only a regular file
/// (never waiting on a FIFO). `None` is a missing receipt; any other refusal is
/// an error the caller decides on.
fn read_receipt(private_git: &Directory) -> Result<Option<Vec<u8>>, provenant_os::fs::FsError> {
    match private_git.read_stable(OsStr::new(DIGEST_FILE), RECEIPT_LIMIT) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error) if error.is_not_found() => Ok(None),
        Err(error) => Err(error),
    }
}

/// Hash the command declaration using the same representation for slots and
/// lane worktrees.
pub fn digest(commands: &[Vec<String>]) -> String {
    let bytes = serde_json::to_vec(commands).unwrap_or_default();
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Run declared commands with a clean, explicit environment and repository
/// working directory. Output is bounded by the OS executor.
pub fn execute(
    commands: &[Vec<String>],
    cwd: &Path,
    env: &[(OsString, OsString)],
) -> Result<(), String> {
    for argv in commands {
        let Some(program) = argv.first() else {
            continue;
        };
        let output = Command::new(program)
            .args(&argv[1..])
            .current_dir(cwd)
            .env_clear()
            .envs(env.iter().cloned())
            .output()
            .map_err(|error| format!("{}: {error}", display_argv(argv)))?;
        if !output.status.success() {
            let detail = String::from_utf8_lossy(&output.stderr);
            let detail = detail.trim();
            return Err(if detail.is_empty() {
                format!("{} exited with {}", display_argv(argv), output.status)
            } else {
                format!(
                    "{} exited with {}: {detail}",
                    display_argv(argv),
                    output.status
                )
            });
        }
    }
    Ok(())
}

/// Prepare a lane worktree only when its declared command digest changes.
/// The private Git directory keeps the receipt out of the checked-out branch.
pub fn run_if_changed(
    private_git: &Directory,
    commands: &[Vec<String>],
    cwd: &Path,
    env: &[(OsString, OsString)],
    budget: WaitBudget,
    cancel: &CancelToken,
    clock: &dyn Clock,
) -> Result<bool, String> {
    if commands.is_empty() {
        return Ok(false);
    }
    let digest = digest(commands);
    let _lock = private_git
        .lock(
            OsStr::new(LOCK_FILE),
            LockMode::Exclusive,
            budget,
            cancel,
            clock,
        )
        .map_err(|error| format!("cannot acquire preparation lock: {error}"))?;
    match read_receipt(private_git) {
        Ok(Some(current)) if current == digest.as_bytes() => return Ok(false),
        Ok(_) => {}
        Err(error) => return Err(format!("cannot read preparation receipt: {error}")),
    }

    execute(commands, cwd, env)?;
    private_git
        .atomic_write(
            OsStr::new(DIGEST_FILE),
            ".build-prepare-",
            digest.as_bytes(),
            PublishMode::Replace,
        )
        .and_then(|publication| publication.require_durable())
        .map_err(|error| format!("cannot record preparation digest: {error}"))?;
    Ok(true)
}

/// Whether `commands` already ran for the worktree whose private Git
/// directory is `private_git`: the receipt [`run_if_changed`] leaves holds this
/// declaration's digest. An empty declaration never ran, and a stale, missing or
/// unreadable receipt (a link, a FIFO, an oversized or non-regular file, all of
/// which a lane can leave there) means the current declaration did not.
pub fn has_run(private_git: &Path, commands: &[Vec<String>]) -> bool {
    !commands.is_empty()
        && Directory::open_anchor(private_git)
            .ok()
            .and_then(|directory| read_receipt(&directory).ok().flatten())
            .is_some_and(|current| current == digest(commands).as_bytes())
}

/// The host-side environment needed by project preparation commands. Secrets
/// and lane-specific Git variables are excluded by constructing it explicitly.
pub fn lane_environment(home: &Path) -> Vec<(OsString, OsString)> {
    let mut env = Vec::new();
    if let Some(path) = std::env::var_os("PATH") {
        env.push((OsString::from("PATH"), path));
    }
    env.push((OsString::from("HOME"), home.as_os_str().to_owned()));
    env.push((
        OsString::from("CARGO_HOME"),
        std::env::var_os("CARGO_HOME").unwrap_or_else(|| home.join(".cargo").into_os_string()),
    ));
    for name in ["RUSTUP_HOME", "TMPDIR"] {
        if let Some(value) = std::env::var_os(name) {
            env.push((OsString::from(name), value));
        }
    }
    env
}

fn display_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|part| format!("{:?}", part))
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_core::DurationMicros;
    use std::fs;
    use tempfile::tempdir;

    #[test]
    fn lane_worktree_preparation_runs_once_per_declaration_digest() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("git")).unwrap();
        let private_git = Directory::open_anchor(&root.path().join("git")).unwrap();
        let counter = root.path().join("runs");
        let command = |value: &str| {
            vec![vec![
                "/bin/sh".into(),
                "-c".into(),
                format!("printf '%s\\n' '{value}' >> '{}'", counter.display()),
            ]]
        };
        let cancel = CancelToken::new();
        let clock = provenant_os::clock::SystemClock::new();
        let budget = WaitBudget::up_to(clock.mono_now(), DurationMicros::from_micros(2_000_000));

        assert!(
            run_if_changed(
                &private_git,
                &command("first"),
                root.path(),
                &[],
                budget,
                &cancel,
                &clock,
            )
            .unwrap()
        );
        assert!(
            !run_if_changed(
                &private_git,
                &command("first"),
                root.path(),
                &[],
                budget,
                &cancel,
                &clock,
            )
            .unwrap()
        );
        assert!(
            run_if_changed(
                &private_git,
                &command("second"),
                root.path(),
                &[],
                budget,
                &cancel,
                &clock,
            )
            .unwrap()
        );
        assert_eq!(fs::read_to_string(counter).unwrap(), "first\nsecond\n");
    }

    /// A lane can write the private Git directory, so a receipt it plants is
    /// refused rather than followed or read whole: a link, an oversized file
    /// and a FIFO each mean "not prepared", and none blocks the host.
    #[test]
    #[allow(clippy::disallowed_methods)]
    fn a_planted_receipt_is_never_followed_or_read_whole() {
        let commands = vec![vec!["true".to_string()]];
        let root = tempdir().unwrap();
        let git = root.path().join("git");
        let receipt = git.join(DIGEST_FILE);
        let reset = || {
            let _ = fs::remove_dir_all(&git);
            fs::create_dir(&git).unwrap();
        };

        reset();
        assert!(!has_run(&git, &commands), "no receipt");
        fs::write(&receipt, digest(&commands)).unwrap();
        assert!(has_run(&git, &commands), "a regular receipt counts");
        assert!(!has_run(&git, &[]), "an empty declaration never ran");
        assert!(
            !has_run(&git, &[vec!["false".to_string()]]),
            "a stale receipt does not"
        );

        // A link to the right digest is followed by nothing.
        reset();
        let target = root.path().join("elsewhere");
        fs::write(&target, digest(&commands)).unwrap();
        std::os::unix::fs::symlink(&target, &receipt).unwrap();
        assert!(!has_run(&git, &commands), "a symlink receipt");
        fs::remove_file(&receipt).unwrap();
        std::os::unix::fs::symlink("/dev/zero", &receipt).unwrap();
        assert!(!has_run(&git, &commands), "a link to /dev/zero");

        // An oversized file that begins with the right digest is refused.
        reset();
        let mut oversized = digest(&commands).into_bytes();
        oversized.resize(usize::try_from(RECEIPT_LIMIT).unwrap() + 1, b' ');
        fs::write(&receipt, oversized).unwrap();
        assert!(!has_run(&git, &commands), "an oversized receipt");

        // A FIFO has no writer; opening it must not wait for one.
        reset();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&receipt)
                .status()
                .unwrap()
                .success()
        );
        assert!(!has_run(&git, &commands), "a FIFO receipt");

        // The lane-facing refusal is the same one the writer applies: a
        // planted receipt stops the next preparation instead of blocking it.
        let private_git = Directory::open_anchor(&git).unwrap();
        let cancel = CancelToken::new();
        let clock = provenant_os::clock::SystemClock::new();
        let budget = WaitBudget::up_to(clock.mono_now(), DurationMicros::from_micros(2_000_000));
        assert!(
            run_if_changed(
                &private_git,
                &commands,
                root.path(),
                &[],
                budget,
                &cancel,
                &clock
            )
            .is_err()
        );
    }

    #[test]
    fn failed_prepare_does_not_record_the_digest() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("git")).unwrap();
        let private_git = Directory::open_anchor(&root.path().join("git")).unwrap();
        let commands = vec![vec!["/bin/false".into()]];
        let cancel = CancelToken::new();
        let clock = provenant_os::clock::SystemClock::new();
        let budget = WaitBudget::up_to(clock.mono_now(), DurationMicros::from_micros(2_000_000));
        assert!(
            run_if_changed(
                &private_git,
                &commands,
                root.path(),
                &[],
                budget,
                &cancel,
                &clock,
            )
            .is_err()
        );
        assert!(
            private_git
                .read_stable(OsStr::new(DIGEST_FILE), 128)
                .unwrap_err()
                .is_not_found()
        );
    }

    #[test]
    fn undeclared_prepare_has_no_receipt_or_execution() {
        let root = tempdir().unwrap();
        fs::create_dir(root.path().join("git")).unwrap();
        let private_git = Directory::open_anchor(&root.path().join("git")).unwrap();
        let cancel = CancelToken::new();
        let clock = provenant_os::clock::SystemClock::new();
        let budget = WaitBudget::up_to(clock.mono_now(), DurationMicros::from_micros(2_000_000));
        assert!(matches!(
            run_if_changed(&private_git, &[], root.path(), &[], budget, &cancel, &clock,),
            Ok(false)
        ));
        assert!(
            private_git
                .read_stable(OsStr::new(DIGEST_FILE), 128)
                .unwrap_err()
                .is_not_found()
        );
    }
}
