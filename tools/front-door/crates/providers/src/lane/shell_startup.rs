//! The shell-startup shim that keeps a prefix-free adapter's shells on the
//! lane Git wrapper (#4170).
use super::*;

impl crate::LaunchSpec {
    /// Keep the lane bin directory first on PATH in every zsh and bash the
    /// provider starts (#4170). An adapter without a per-command shell prefix
    /// runs commands through the user's shell, whose startup files may reorder
    /// PATH and so run an unwrapped `git` that bypasses the private Git view.
    /// `ZDOTDIR` points at a scratch directory whose startup files run the
    /// user's own files (from the user's `ZDOTDIR`, or `HOME`) and then put the
    /// lane bin directory back in front; `BASH_ENV` does the same for bash after
    /// running any `BASH_ENV` the lane already had. Nothing else the user's
    /// files set is changed.
    pub(super) fn configure_shell_startup(&mut self, scratch: &Path) {
        let bin = scratch.join("bin");
        let zdotdir = scratch.join(SHELL_STARTUP_ZDOTDIR);
        let bash_env = scratch.join(SHELL_STARTUP_BASH_ENV);
        let value = |name: &str| {
            self.env
                .iter()
                .rev()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
                .filter(|value| !value.is_empty())
        };
        // A re-run over the same scratch directory never chains to itself.
        let user_zdotdir = value("ZDOTDIR").filter(|value| Path::new(value) != zdotdir);
        let user_bash_env = value("BASH_ENV").filter(|value| Path::new(value) != bash_env);
        let files = match shell_startup_files(
            &bin,
            &zdotdir,
            user_zdotdir.as_deref(),
            user_bash_env.as_deref(),
        ) {
            Ok(files) => files,
            Err(_) => {
                use provenant_records::warning::{LANE_SHELL_STARTUP_OMITTED, Warning, warn};
                // Spec: docs/specs/cli.md#warnings-are-typed-values
                warn(Warning::new(
                    LANE_SHELL_STARTUP_OMITTED,
                    "the lane shell startup files cannot quote a path; shells keep the PATH order their own startup files give",
                    provenant_records::warning::detected_source(LANE_SHELL_STARTUP_OMITTED),
                ));
                return;
            }
        };
        for directory in [bin, zdotdir.clone()] {
            let step = SetupStep::CreateDir(directory);
            if !self.setup.contains(&step) {
                self.setup.push(step);
            }
        }
        for (name, bytes) in files.zsh {
            self.setup.push(SetupStep::WriteFile {
                path: zdotdir.join(name),
                bytes,
            });
        }
        self.setup.push(SetupStep::WriteFile {
            path: bash_env.clone(),
            bytes: files.bash,
        });
        self.env
            .retain(|(key, _)| key != "ZDOTDIR" && key != "BASH_ENV" && key != BASH_GIT_FUNCTION);
        self.env.push(("ZDOTDIR".into(), zdotdir.into_os_string()));
        self.env
            .push(("BASH_ENV".into(), bash_env.into_os_string()));
        self.env
            .push((BASH_GIT_FUNCTION.into(), files.git_function.into()));
    }
}

/// The scratch directory a lane's `ZDOTDIR` names, and its `BASH_ENV` file.
const SHELL_STARTUP_ZDOTDIR: &str = "shell-startup/zsh";
const SHELL_STARTUP_BASH_ENV: &str = "shell-startup/bash-env";
/// Every file zsh reads from `ZDOTDIR`, in startup order.
const ZSH_STARTUP_FILES: [&str; 5] = [".zshenv", ".zprofile", ".zshrc", ".zlogin", ".zlogout"];

/// The environment entry bash imports as an exported function named `git`.
/// Interactive and login bash ignore `BASH_ENV` and read the user's
/// `.bashrc` or profile, which may reorder PATH; a function outranks every
/// PATH entry in each startup mode, so it keeps the lane wrapper selected.
const BASH_GIT_FUNCTION: &str = "BASH_FUNC_git%%";

struct ShellStartupFiles {
    zsh: Vec<(&'static str, Vec<u8>)>,
    bash: Vec<u8>,
    git_function: String,
}

/// Startup files that run the user's own startup files unchanged, then put
/// `bin` back at the front of PATH. Each zsh file sources the user's file of
/// the same name from the user's `ZDOTDIR` (falling back to `HOME`, as zsh
/// does), tracking a `ZDOTDIR` the user's `.zshenv` itself changes, and
/// restores `ZDOTDIR` to the scratch directory so zsh reads the next file
/// there. The tracking variable is named per scratch directory so a lane
/// started from another lane chains to its parent's files without recursion.
fn shell_startup_files(
    bin: &Path,
    zdotdir: &Path,
    user_zdotdir: Option<&std::ffi::OsStr>,
    user_bash_env: Option<&std::ffi::OsStr>,
) -> Result<ShellStartupFiles, provenant_os::shell::ShellError> {
    let unquoted_bin = bin;
    let bin = quote_os(bin.as_os_str())?;
    let own = quote_os(zdotdir.as_os_str())?;
    let user = match user_zdotdir {
        Some(value) => quote_os(value)?,
        None => "\"$HOME\"".to_owned(),
    };
    let tracked = format!(
        "_provenant_user_zdotdir_{:016x}",
        fnv1a(zdotdir.as_os_str())
    );
    let lane_first = format!(
        "case \"$PATH\" in\n  {bin}|{bin}:*) ;;\n  *) PATH={bin}${{PATH:+:$PATH}} ;;\nesac\nexport PATH\n"
    );
    let zsh = ZSH_STARTUP_FILES
        .into_iter()
        .map(|name| {
            let start = if name == ".zshenv" {
                format!("{tracked}={user}\n")
            } else {
                format!("{tracked}=${{{tracked}:-{user}}}\n")
            };
            let script = format!(
                concat!(
                    "# Provenant lane shell startup: run the user's own {name}, then keep\n",
                    "# the lane bin directory first on PATH.\n",
                    "{start}",
                    "ZDOTDIR=${tracked}\n",
                    "if [[ -r \"$ZDOTDIR/{name}\" ]]; then\n",
                    "  source \"$ZDOTDIR/{name}\"\n",
                    "fi\n",
                    "{tracked}=$ZDOTDIR\n",
                    "ZDOTDIR={own}\n",
                    "{lane_first}",
                ),
                name = name,
                start = start,
                tracked = tracked,
                own = own,
                lane_first = lane_first,
            );
            (name, script.into_bytes())
        })
        .collect();
    let mut bash = String::from(
        "# Provenant lane shell startup: run the lane's own BASH_ENV, then keep\n# the lane bin directory first on PATH.\n",
    );
    if let Some(value) = user_bash_env {
        let value = quote_os(value)?;
        bash.push_str(&format!("if [ -r {value} ]; then\n  . {value}\nfi\n"));
    }
    bash.push_str(&lane_first);
    let git = quote_os(Path::new(&unquoted_bin).join("git").as_os_str())?;
    Ok(ShellStartupFiles {
        zsh,
        bash: bash.into_bytes(),
        git_function: format!("() {{ {git} \"$@\"\n}}"),
    })
}

/// A stable 64-bit FNV-1a digest, only to name a shell variable.
fn fnv1a(value: &std::ffi::OsStr) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    value
        .as_bytes()
        .iter()
        .fold(0xcbf2_9ce4_8422_2325, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        })
}

#[cfg(test)]
#[path = "shell_startup_tests.rs"]
mod tests;
