use crate::release_smoke::SystemSmoke;
use provenant_cli as cli;
use provenant_core::CancelToken;
use provenant_records::Outcome;
use std::{
    io,
    path::{Path, PathBuf},
};

/// Run source installs with the verified source binary so store preflight and
/// activation use the candidate's migration code, even when an older binary
/// started the command.
#[allow(
    clippy::disallowed_methods,
    reason = "Install must exec the verified candidate before touching destination state."
)]
pub(super) fn delegate_install_to_candidate(
    args: &cli::Install,
    globals: &cli::Globals,
) -> Option<u8> {
    // Fixture releases use a probe wrapper that forwards the command to this
    // real CLI. The wrapper sets this only after the parent smoke check; the
    // normal install preflight still verifies the source before publication.
    #[cfg(feature = "fixture")]
    if std::env::var_os("PROVENANT_FIXTURE_CANDIDATE_REENTRY").is_some() {
        return None;
    }

    let candidate = args.source.join("bin/provenant");
    let current = match std::env::current_exe() {
        Ok(current) => current,
        Err(error) => {
            return Some(candidate_handoff_error(globals, error.to_string()));
        }
    };
    let candidate = match candidate_handoff_target(&candidate, &current) {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return None,
        Err(error) => return Some(candidate_handoff_error(globals, error.to_string())),
    };
    // The release reader resolves its tree from this root; keep it canonical
    // even when the caller supplied a symlinked temp-directory path.
    let source = match std::fs::canonicalize(&args.source) {
        Ok(source) => source,
        Err(error) => return Some(candidate_handoff_error(globals, error.to_string())),
    };

    let cancel = CancelToken::new();
    let smoke = match SystemSmoke::new(None) {
        Ok(smoke) => smoke,
        Err(error) => return Some(candidate_handoff_error(globals, error.to_string())),
    };
    if let Err(error) = super::verify_release(&source, &smoke, &cancel) {
        return Some(super::install_error("install", &error, globals));
    }

    let mut command = std::process::Command::new(candidate);
    command.args(std::env::args_os().skip(1));
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        let error = command.exec();
        Some(candidate_handoff_error(globals, error.to_string()))
    }
    #[cfg(not(unix))]
    {
        match command.status() {
            Ok(status) => Some(
                status
                    .code()
                    .and_then(|code| u8::try_from(code).ok())
                    .unwrap_or(1),
            ),
            Err(error) => Some(candidate_handoff_error(globals, error.to_string())),
        }
    }
}

/// Return a regular source binary to execute when the running binary is not
/// already that candidate. Symlinks are intentionally left for release
/// validation to reject; a missing or non-file source likewise stays on the
/// normal install error path.
pub(super) fn candidate_handoff_target(
    candidate: &Path,
    current: &Path,
) -> io::Result<Option<PathBuf>> {
    match std::fs::symlink_metadata(candidate) {
        Ok(metadata) if metadata.file_type().is_file() => {}
        Ok(_) => return Ok(None),
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    let current = std::fs::canonicalize(current)?;
    let candidate = std::fs::canonicalize(candidate)?;
    Ok((candidate != current).then_some(candidate))
}

fn candidate_handoff_error(globals: &cli::Globals, message: String) -> u8 {
    super::super::fail(
        "install",
        Outcome::Error,
        "CANDIDATE_EXEC",
        &format!("could not start the verified release binary: {message}"),
        provenant_records::command_result::NextStep::condition(
            "run `provenant install` from the verified release directory",
        ),
        globals,
    )
}
