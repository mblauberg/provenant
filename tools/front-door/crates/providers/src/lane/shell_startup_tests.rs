use super::*;

// Spec: docs/specs/supervisor.md#shared-git-metadata-is-read-only
#[test]
#[allow(clippy::disallowed_methods)]
fn user_shell_startup_cannot_put_host_git_before_the_lane_view()
-> Result<(), Box<dyn std::error::Error>> {
    use crate::{Access, Adapter, Prompt, opencode::OpenCode};
    use std::{fs, os::unix::fs::PermissionsExt};
    let temp = tempfile::tempdir()?;
    let root = temp.path().canonicalize()?;
    let git = provenant_os::git::git_executable().ok_or("git unavailable")?;
    let run_git = |args: &[&str]| -> Result<(), Box<dyn std::error::Error>> {
        let status = provenant_os::fixture::git_command_at(&git)
            .env_clear()
            .envs(provenant_os::fixture::fixture_git_settings())
            .env("PATH", "/usr/bin:/bin")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .args(args)
            .status()?;
        if !status.success() {
            return Err(format!("git {args:?}").into());
        }
        Ok(())
    };
    let host = root.join("host");
    let private = root.join("private.git");
    run_git(&["init", "-q", host.to_str().ok_or("host")?])?;
    run_git(&["init", "-q", "--bare", private.to_str().ok_or("private")?])?;
    let private = private.canonicalize()?;
    // The host's own Git, which a user's startup file puts first on PATH.
    let host_bin = root.join("host-bin");
    fs::create_dir(&host_bin)?;
    std::os::unix::fs::symlink(&git, host_bin.join("git"))?;
    let home = root.join("home");
    let zdotdir = root.join("zdotdir");
    fs::create_dir(&home)?;
    fs::create_dir(&zdotdir)?;
    let reorder = format!(
        "export USER_STARTUP=\"$USER_STARTUP:{{}}\"\nexport PATH={}:\"$PATH\"\n",
        host_bin.display()
    );
    for (directory, name) in [
        (&zdotdir, ".zshenv"),
        (&zdotdir, ".zprofile"),
        (&zdotdir, ".zshrc"),
        (&home, ".zshenv"),
        (&home, ".bashrc"),
        (&home, ".bash_profile"),
    ] {
        fs::write(directory.join(name), reorder.replace("{}", name))?;
    }
    let user_bash_env = root.join("bash-env");
    fs::write(&user_bash_env, reorder.replace("{}", "bash"))?;

    let scratch = root.join("scratch");
    let plan = crate::tests::fixture_access_plan(Access::WorktreeWrite, Some("login"), false);
    let route = crate::tests::route("opencode", "fixture-model");
    let prompt = Prompt::new("fixture".into());
    let adapter = provenant_records::AdapterSpec::get("opencode").ok_or("opencode")?;
    assert!(
        adapter.launch.shell_prefix.is_none(),
        "the fixture needs a prefix-free adapter"
    );
    let launch = |user_zdotdir: Option<&Path>| -> Result<Vec<(OsString, OsString)>, Box<dyn std::error::Error>> {
        let mut spec = OpenCode.prepare(crate::tests::fixture_input(
            &route, &plan, &prompt, &root, None,
        ))?;
        spec.setup.clear();
        spec.env.retain(|(key, _)| key != "ZDOTDIR" && key != "BASH_ENV");
        if let Some(user) = user_zdotdir {
            spec.env.push(("ZDOTDIR".into(), user.into()));
        }
        spec.env.push(("BASH_ENV".into(), user_bash_env.clone().into()));
        spec.configure_shell(&scratch, adapter);
        if scratch.exists() {
            fs::remove_dir_all(&scratch)?;
        }
        for step in &spec.setup {
            match step {
                SetupStep::CreateDir(path) => fs::create_dir_all(path)?,
                SetupStep::WriteFile { path, bytes } => fs::write(path, bytes)?,
                _ => {}
            }
        }
        // The lane's private Git view, as the bound wrapper selects it.
        fs::create_dir_all(scratch.join("bin"))?;
        let lane_git = scratch.join("bin/git");
        fs::write(
            &lane_git,
            format!(
                "#!/bin/sh\nGIT_DIR={} exec {} \"$@\"\n",
                provenant_os::shell::quote(private.to_str().ok_or("private")?),
                provenant_os::shell::quote(git.to_str().ok_or("git")?),
            ),
        )?;
        fs::set_permissions(&lane_git, fs::Permissions::from_mode(0o755))?;
        let path = std::env::join_paths(
            std::iter::once(scratch.join("bin")).chain(std::env::split_paths("/usr/bin:/bin")),
        )?;
        let mut env = vec![("PATH".into(), path), ("HOME".into(), home.clone().into())];
        env.extend(
            spec.env
                .iter()
                .filter(|(key, _)| {
                    key == "ZDOTDIR" || key == "BASH_ENV" || key == BASH_GIT_FUNCTION
                })
                .cloned(),
        );
        Ok(env)
    };
    let probe = "printf '%s|%s\\n' \"$(git rev-parse --git-common-dir)\" \"$USER_STARTUP\"";
    let shells: Vec<(&str, Vec<&str>)> = vec![
        ("/bin/zsh", vec!["-c", probe]),
        ("/bin/zsh", vec!["-lc", probe]),
        ("/bin/zsh", vec!["-ic", probe]),
        ("/bin/bash", vec!["-c", probe]),
        ("/bin/bash", vec!["-lc", probe]),
        ("/bin/bash", vec!["-ic", probe]),
        ("/bin/bash", vec!["-lic", probe]),
    ];
    let mut ran = 0;
    for (user_zdotdir, zsh_files) in [(Some(zdotdir.as_path()), ":.zshenv"), (None, ":.zshenv")] {
        let env = launch(user_zdotdir)?;
        for (shell, args) in &shells {
            if !Path::new(shell).exists() {
                continue;
            }
            ran += 1;
            let output = std::process::Command::new(shell)
                .env_clear()
                .envs(env.iter().map(|(key, value)| (key, value)))
                .current_dir(&host)
                .args(args)
                .output()?;
            assert!(output.status.success(), "{shell} {args:?}: {output:?}");
            let stdout = String::from_utf8(output.stdout)?;
            let (common, startup) = stdout.trim_end().split_once('|').ok_or("probe")?;
            assert_eq!(
                Path::new(common),
                private,
                "{shell} {args:?} with ZDOTDIR {user_zdotdir:?} ran the host's Git"
            );
            // The user's own startup files still ran.
            let expected = match (shell.ends_with("bash"), args[0]) {
                (true, "-ic") => ":.bashrc",
                (true, "-lic") => ":.bash_profile",
                (true, "-lc") => ":.bash_profile:bash",
                (true, _) => ":bash",
                (false, _) => zsh_files,
            };
            assert!(
                startup.starts_with(expected),
                "{shell} {args:?} skipped the user's startup: {startup}"
            );
        }
    }
    assert!(ran > 0, "no zsh or bash to exercise");
    Ok(())
}
