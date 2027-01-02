//! Graph provider composition with isolated, synthetic provider processes.
#![allow(clippy::disallowed_methods)]
// Unregistered private test functions must fail compilation in this harness.
#![deny(dead_code)]
mod support;
use serde_json::{Value, json};
use std::{
    fs::{self, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    process::ExitCode,
    time::Instant,
};
use support::{Result, TestRig, code};

/// Under `--json` a typed warning lives in the command envelope, never on raw
/// stderr. Spec: docs/specs/cli.md#warnings-are-typed-values.
fn envelope_warns(report: &Value, text: &str) -> bool {
    report["warnings"].as_array().is_some_and(|warnings| {
        warnings.iter().any(|warning| {
            warning["message"]
                .as_str()
                .is_some_and(|message| message.contains(text))
        })
    })
}

// Medium: a real shell inherits the provider's lane environment and native
// confinement. No network, provider login, compiler or sleeps are involved.
fn writer_shell_probe() -> Result<String> {
    let script = r#"set -eu
for name in AGENTS.md CLAUDE.md GLOBAL-AGENTS.md; do
    test -f "$name"
    printf 'edited by lane shell\n' > "$name"
done
mkdir -p shell-scratch/build
printf disposable > shell-scratch/build/file
rm -rf shell-scratch/build
test ! -e shell-scratch/build
rmdir shell-scratch
git add AGENTS.md CLAUDE.md GLOBAL-AGENTS.md
git commit -qm 'test: edit root instructions'
printf 'shell completed\n'
printf 'ghp_abcdefghijklmnopqrstuvwxyz0123456789\n'
printf 'shell stderr ghp_abcdefghijklmnopqrstuvwxyz0123456789\n' >&2
"#;
    // Claude uses the generated shell prefix; Codex runs an ordinary shell.
    let output = if let Some(prefix) = std::env::var_os("CLAUDE_CODE_SHELL_PREFIX") {
        std::process::Command::new(prefix).arg(script).output()?
    } else {
        std::process::Command::new("/bin/sh")
            .args(["-c", script])
            .output()?
    };
    assert!(
        output.status.success(),
        "shell failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    io::stderr().write_all(&output.stderr)?;
    Ok(String::from_utf8(output.stdout)?)
}

fn await_fixture_marker(path: &Path) -> Result {
    let deadline = Instant::now() + std::time::Duration::from_secs(20);
    while !path.is_file() {
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for shared-worktree fixture marker {}",
                path.display()
            )
            .into());
        }
        std::thread::park_timeout(std::time::Duration::from_millis(10));
    }
    Ok(())
}

fn fixture_git(args: &[&str]) -> Result {
    let git = std::env::var_os("PROVENANT_GIT").ok_or("PROVENANT_GIT")?;
    let output = provenant_os::fixture::git_command_at(git)
        .args(args)
        .output()?;
    if !output.status.success() {
        return Err(format!(
            "fixture git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(())
}

/// Keep both provider processes live through each other's pathspec commits.
/// The second file is staged before the first pathspec commit, so a broad
/// commit would consume the other lane's staged work.
fn shared_worktree_writer_fixture(prompt: &str) -> Result<Option<String>> {
    let (name, own_file, other_name) = if prompt.contains("fixture shared worktree writer first") {
        ("first", "first-owned.txt", "second")
    } else if prompt.contains("fixture shared worktree writer second") {
        ("second", "second-owned.txt", "first")
    } else {
        return Ok(None);
    };
    let barrier = prompt
        .lines()
        .find_map(|line| line.strip_prefix("SHARED_WORKTREE_BARRIER: "))
        .map(PathBuf::from)
        .ok_or("shared-worktree barrier path")?;
    fs::create_dir_all(&barrier)?;
    fs::write(own_file, format!("{name} lane change\n"))?;
    fs::write(barrier.join(format!("{name}-ready")), b"ready")?;
    await_fixture_marker(&barrier.join(format!("{other_name}-ready")))?;

    if name == "first" {
        fixture_git(&["add", "--", own_file])?;
        fs::write(barrier.join("first-staged"), b"staged")?;
        await_fixture_marker(&barrier.join("second-staged"))?;
        fixture_git(&[
            "commit",
            "-m",
            "fixture first shared commit",
            "--",
            own_file,
        ])?;
        if prompt.contains("SHARED_WORKTREE_DIRTY_AFTER_COMMIT") {
            fixture_git(&["update-index", "--assume-unchanged", own_file])?;
            fs::write(own_file, "first lane late uncommitted edit\n")?;
        }
        fs::write(barrier.join("first-committed"), b"committed")?;
        await_fixture_marker(&barrier.join("second-committed"))?;
    } else {
        await_fixture_marker(&barrier.join("first-staged"))?;
        fixture_git(&["add", "--", own_file])?;
        fs::write(barrier.join("second-staged"), b"staged")?;
        await_fixture_marker(&barrier.join("first-committed"))?;
        fixture_git(&[
            "commit",
            "-m",
            "fixture second shared commit",
            "--",
            own_file,
        ])?;
        fs::write(barrier.join("second-committed"), b"committed")?;
    }
    Ok(Some(format!("{name} shared-worktree commit completed")))
}

fn distinct_branch_writer_fixture(prompt: &str) -> Result<Option<String>> {
    let Some(index) = prompt
        .lines()
        .find_map(|line| line.strip_prefix("DISTINCT_BRANCH_WRITER: "))
        .map(str::to_owned)
    else {
        return Ok(None);
    };
    let barrier = prompt
        .lines()
        .find_map(|line| line.strip_prefix("SHARED_WORKTREE_BARRIER: "))
        .map(PathBuf::from)
        .ok_or("distinct-branch barrier path")?;
    fs::create_dir_all(&barrier)?;
    fs::write(barrier.join(format!("{index}-ready")), b"ready")?;
    await_fixture_marker(&barrier.join("release"))?;
    Ok(Some(format!("distinct branch {index} stayed live")))
}

const HANDOFF_SECRET: &str = "sk-abcdefghijklmnopqrstuvwx";

#[cfg(target_os = "macos")]
fn agy_lease_fixture() -> Result {
    let args: Vec<_> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--version") {
        io::stdout().write_all(b"agy 1.0.0\n")?;
    } else if args.iter().any(|arg| arg == "/usage") {
        let log = args
            .windows(2)
            .find(|pair| pair[0] == "--log-file")
            .ok_or("log argument")?;
        fs::write(
            &log[1],
            "OAuth: authenticated successfully as fixture@example.test\n",
        )?;
        io::stdout().write_all(b"{\"status\":\"SUCCESS\"}\n")?;
    } else {
        use std::os::unix::fs::MetadataExt;
        let prompt = args
            .windows(2)
            .find(|pair| pair[0] == "--print")
            .ok_or("prompt argument")?;
        let marker = prompt[1]
            .split_once("report lease status ")
            .ok_or("identity marker")?
            .1;
        let values: Vec<u64> = marker
            .split_whitespace()
            .take(2)
            .filter_map(|s| s.parse().ok())
            .collect();
        let [_device, inode] = values.as_slice() else {
            return Err("lock identity missing".into());
        };
        let mut inspected = 0;
        for fd in 3..1024 {
            if let Ok(metadata) = fs::metadata(format!("/dev/fd/{fd}")) {
                inspected += 1;
                assert_ne!(metadata.ino(), *inode, "provider inherited update lock");
            }
        }
        assert!(inspected > 0, "provider descriptors could not be inspected");
        io::stdout().write_all(
            br#"{"event":"init","conversation_id":"fixture-session","init":{"model":"gemini-3.8-flash"}}"#,
        )?;
        io::stdout().write_all(b"\n")?;
        let frame = json!({"event":"result","result":{"conversation_id":"fixture-session","status":"SUCCESS","response":"## Findings\nlease-free provider started\n## Evidence\nNo descriptor matched the update lock.","error":null,"usage":{"input_tokens":0,"output_tokens":0}}});
        io::stdout().write_all(format!("{frame}\n").as_bytes())?;
    }
    Ok(())
}

fn handoff_recovery_provider(prompt: &str, args: &[String], auth: &Value, session: &str) -> Result {
    let account = auth["tokens"]["account_id"]
        .as_str()
        .ok_or("fixture account")?;
    writeln!(
        io::stdout(),
        "{}",
        json!({"type":"thread.started","thread_id":session})
    )?;
    if !prompt.contains("Previous attempt handoff") {
        let path = prompt
            .lines()
            .find_map(|line| {
                line.strip_prefix("Progress handoff JSON: ")?
                    .split_once(". Update this file throughout")
                    .map(|(path, _)| PathBuf::from(path))
            })
            .ok_or("supplied progress path")?;
        let progress = json!({
            "schema_version":2,"status":"stopped_early",
            "note":format!("Parser written.\n{HANDOFF_SECRET}\t{HANDOFF_SECRET}"),
            "remaining":[format!("Finish renderer.\n{HANDOFF_SECRET}"),format!("Check output.\t{HANDOFF_SECRET}")],
            "decisions":[format!("Keep parser API.\t{HANDOFF_SECRET}")],
            "verify":[format!("Parser fixture passed.\n{HANDOFF_SECRET}")],
            "future":{"nested":[format!("\n{HANDOFF_SECRET}"),{"token":format!("\t{HANDOFF_SECRET}")}]}
        });
        fs::write("partial-work.txt", "parser implementation survives")?;
        fs::write("first-account.txt", account)?;
        fs::write(
            "first-worktree.txt",
            std::env::current_dir()?.as_os_str().as_encoded_bytes(),
        )?;
        let staging = path.with_extension("next");
        fs::write(&staging, serde_json::to_vec(&progress)?)?;
        fs::rename(staging, path)?;
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"item.completed","item":{"type":"agent_message","text":"```handoff\n{\"schema_version\":2,"}})
        )?;
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"turn.failed","error":{"message":"usage limit reached","codex_error_info":"usage_limit_exceeded"}})
        )?;
    } else {
        assert!(!args.iter().any(|arg| arg == "resume"));
        assert_ne!(fs::read_to_string("first-account.txt")?, account);
        assert_eq!(
            fs::read("first-worktree.txt")?,
            std::env::current_dir()?.as_os_str().as_encoded_bytes()
        );
        assert_eq!(
            fs::read_to_string("partial-work.txt")?,
            "parser implementation survives"
        );
        assert!(!prompt.contains(HANDOFF_SECRET));
        for text in [
            "fixture handoff recovery",
            "Finish renderer.",
            "Keep parser API.",
            "Parser fixture passed.",
            "[REDACTED]",
        ] {
            assert!(
                prompt.contains(text),
                "missing continuation context: {text}"
            );
        }
        fs::write("successor-context.txt", prompt)?;
        fs::write("second-account.txt", account)?;
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"item.completed","item":{"type":"agent_message","text":"Recovered parser; renderer verified."}})
        )?;
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}})
        )?;
    }
    Ok(())
}

/// Fake answers close with a done handoff, as every lane brief asks (#2707).
const DONE_FENCE: &str = "\n```handoff\n{\"schema_version\":2,\"status\":\"done\",\"note\":\"finished\",\"remaining\":[],\"decisions\":[],\"verify\":[]}\n```";

/// An upstream answer without the fake's closing handoff.
fn without_done(text: &str) -> &str {
    text.strip_suffix(DONE_FENCE).unwrap_or(text)
}

/// Declare the answer's handoff through the lane's `provenant declare`, as
/// the brief asks: the journal is the only channel settlement reads, so the
/// fence stays in the answer only as the prose tests compare. A fence that is
/// not a schema v2 object with a status (a cut-off or empty block) declares
/// nothing, like a model that never declared.
fn declared(answer: String) -> Result<String> {
    let Some(payload) = answer
        .rsplit_once("```handoff\n")
        .and_then(|(_, rest)| rest.split_once("\n```"))
        .and_then(|(body, _)| serde_json::from_str::<Value>(body).ok())
        .filter(|payload| payload["status"].is_string())
    else {
        return Ok(answer);
    };
    let mut child = std::process::Command::new("provenant")
        .args(["declare", "--stdin"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()?;
    child
        .stdin
        .take()
        .ok_or("declare stdin")?
        .write_all(&serde_json::to_vec(&payload)?)?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(format!(
            "fixture declaration refused: {}",
            String::from_utf8_lossy(&output.stderr)
        )
        .into());
    }
    Ok(answer)
}

fn fixture() -> Result {
    let args: Vec<_> = std::env::args().collect();
    if args.get(1).is_some_and(|v| v == "login") && args.get(2).is_some_and(|v| v == "status") {
        writeln!(io::stdout(), "Logged in")?;
        return Ok(());
    }
    if args.get(1).is_some_and(|v| v == "--version") {
        let version = if std::path::Path::new(&args[0]).file_name()
            == Some(std::ffi::OsStr::new("opencode"))
        {
            "opencode v2.2.0"
        } else {
            "codex-cli 0.159.0"
        };
        writeln!(io::stdout(), "{version}")?;
        return Ok(());
    }
    if args.get(1).is_some_and(|v| v == "auth") {
        if let Some(dir) = std::env::var_os("CLAUDE_CONFIG_DIR").map(PathBuf::from) {
            let trigger = dir.join(".fixture-rotate-after-attempt");
            if trigger.is_file() {
                let spec: Value = serde_json::from_slice(&fs::read(&trigger)?)?;
                let attempts_dir =
                    PathBuf::from(spec["attempts_dir"].as_str().ok_or("attempts_dir")?);
                let exited = fs::read_dir(&attempts_dir).map_or(0, |entries| {
                    entries
                        .flatten()
                        .filter(|entry| entry.path().join("process-exit.json").is_file())
                        .count()
                });
                if exited > 0 {
                    let tokens = spec["after_tokens"].as_array();
                    let next_token = tokens
                        .and_then(|arr| arr.get(exited - 1))
                        .and_then(Value::as_str)
                        .or_else(|| spec["access_token"].as_str())
                        .ok_or("access_token")?;
                    let expiry = u64::try_from(
                        provenant_core::Clock::wall_now(&provenant_os::clock::SystemClock::new())?
                            .unix_millis(),
                    )?
                    .saturating_add(3_600_000);
                    let next = json!({
                        "claudeAiOauth": {
                            "accessToken": next_token,
                            "refreshToken": spec["refresh_token"].as_str().ok_or("refresh_token")?,
                            "expiresAt": expiry
                        }
                    });
                    let tmp = dir.join(".credentials.json.tmp");
                    fs::write(&tmp, serde_json::to_vec(&next)?)?;
                    fs::rename(&tmp, dir.join(".credentials.json"))?;
                    if tokens.is_none_or(|arr| exited >= arr.len()) {
                        let _ = fs::remove_file(&trigger);
                    }
                }
            }
        }
        writeln!(
            io::stdout(),
            "{}",
            json!({"loggedIn":true,"email":"fixture@example.test"})
        )?;
        return Ok(());
    }
    if args.get(1).is_some_and(|v| v == "run") {
        let mut prompt = String::new();
        io::stdin().read_to_string(&mut prompt)?;
        if prompt.contains("fixture owner lifetime probe") {
            // Keep the synthetic provider alive while its owner's lifetime is tested.
            #[allow(clippy::disallowed_methods)] // Bound fixture lifetime if cleanup fails.
            std::thread::park_timeout(std::time::Duration::from_secs(120));
        }
        if prompt.contains("stderr refusal then hang") {
            write!(
                io::stderr(),
                "\x1b[31mAI.Error.QuotaExceeded: Go usage limit exceeded retryAfterMs=60000"
            )?;
            io::stderr().flush()?;
            #[allow(clippy::disallowed_methods)] // Bound fixture lifetime if cleanup fails.
            std::thread::park_timeout(std::time::Duration::from_secs(120));
        }
        if prompt.contains("stderr quota mention") {
            writeln!(
                io::stderr(),
                "The documentation mentions quota and usage limit exceeded"
            )?;
            io::stderr().flush()?;
        }
        let after_done =
            prompt.contains("done then background wait") || prompt.contains("done then chatter");
        if after_done {
            // The lane declares done before its last frames, as a model does.
            declared(DONE_FENCE.to_owned())?;
        }
        let frames = if prompt.contains("free limit") {
            include_str!("fixtures/providers/opencode/v2.2.0-free-limit.jsonl")
        } else if prompt.contains("model unavailable") {
            include_str!("fixtures/providers/opencode/model-unavailable.jsonl")
        } else {
            include_str!("fixtures/providers/opencode/v2.2.0-success.jsonl")
        };
        // Restricted routes must supply the sections requested at launch.
        let frames = frames.replace(
            r#""text":"OK""#,
            r###""text":"## Findings\nOK\n## Evidence\nFixture checked.\n```handoff\n{\"schema_version\":2,\"status\":\"done\",\"note\":\"finished\",\"remaining\":[],\"decisions\":[],\"verify\":[]}\n```""###,
        );
        if !prompt.contains("free limit") && !prompt.contains("model unavailable") {
            write_opencode_session(&args)?;
        }
        io::stdout().write_all(frames.as_bytes())?;
        io::stdout().flush()?;
        if prompt.contains("free limit then hang") {
            // Keep the process and its pipes live until the guardian stops it.
            #[allow(clippy::disallowed_methods)] // Bound fixture lifetime if cleanup fails.
            std::thread::park_timeout(std::time::Duration::from_secs(120));
        }
        if prompt.contains("done then background wait") {
            // OpenCode's notice after its last step, then a block on a shell
            // job the model started in the background (#4174).
            writeln!(
                io::stdout(),
                "{}",
                json!({"type":"background_wait","timestamp":0,"sessionID":"ses_x"})
            )?;
            io::stdout().flush()?;
            #[allow(clippy::disallowed_methods)] // Bound fixture lifetime if cleanup fails.
            std::thread::park_timeout(std::time::Duration::from_secs(120));
        }
        if prompt.contains("done then chatter") {
            // Still producing output after done, past the 2s grace in total.
            for tick in 0..12 {
                writeln!(io::stderr(), "still finishing {tick}")?;
                io::stderr().flush()?;
                #[allow(clippy::disallowed_methods)] // Paces the fixture's output.
                std::thread::park_timeout(std::time::Duration::from_millis(500));
            }
        }
        return Ok(());
    }
    if args.iter().skip(1).any(|v| v == "-p") {
        let dir = PathBuf::from(std::env::var_os("CLAUDE_CONFIG_DIR").ok_or("CLAUDE_CONFIG_DIR")?);
        // Shell lanes get a private config directory; others use the account's.
        assert!(matches!(
            dir.file_name().and_then(|s| s.to_str()),
            Some(".claude-pro" | "claude-config")
        ));
        if args.iter().any(|v| v == "provenant-refresh-probe") {
            let expiry = u64::try_from(
                provenant_core::Clock::wall_now(&provenant_os::clock::SystemClock::new())?
                    .unix_millis(),
            )?
            .saturating_add(3_600_000);
            fs::write(
                dir.join(".credentials.json"),
                serde_json::to_vec(
                    &json!({"claudeAiOauth":{"accessToken":"credential-sentinel-2719-violet-fox","expiresAt":expiry}}),
                )?,
            )?;
            fs::write(dir.join("refreshed"), b"yes")?;
            return Ok(());
        }
        assert!(std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN").is_none());
        // Isolated lanes receive the host-read token through a secret pipe.
        // Host access removed that pipe: the CLI authenticates natively from
        // the selected account's own config directory, which Provenant does
        // not rewrite. Both cases must still carry the selected credential
        // source; only the delivery mechanism differs.
        if let Some(fd) = std::env::var_os("CLAUDE_CODE_OAUTH_TOKEN_FILE_DESCRIPTOR") {
            let fd: i32 = fd.to_str().ok_or("token descriptor")?.parse()?;
            let token = provenant_os::sys::fixture_read_secret_pipe(fd)?;
            assert!(
                !token
                    .windows(b"fixture-refresh-sentinel-4286".len())
                    .any(|w| w == b"fixture-refresh-sentinel-4286"),
                "refresh token must never enter the sandbox"
            );
            for (k, v) in std::env::vars_os() {
                assert!(
                    !v.to_string_lossy()
                        .contains("fixture-refresh-sentinel-4286"),
                    "refresh token leaked into env {k:?}"
                );
            }
            match token.as_slice() {
                b"fixture-revoked-token-4286" => {
                    for frame in [
                        json!({"type":"system","subtype":"init","session_id":"fixture-session"}),
                        json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"error":"authentication_failed","is_api_error_message":true,"message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Not logged in \u{b7} Please run /login"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}),
                        json!({"type":"result","session_id":"fixture-session","subtype":"success","is_error":true,"result":"Not logged in \u{b7} Please run /login","api_error_status":null,"duration_api_ms":0,"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}),
                    ] {
                        writeln!(io::stdout(), "{frame}")?;
                    }
                    io::stdout().flush()?;
                    return Err("fixture revoked token".into());
                }
                b"fixture-deadline-dirty-refusal-4286" => {
                    fs::write("dirty-deadline.txt", "dirty work before deadline\n")?;
                    for frame in [
                        json!({"type":"system","subtype":"init","session_id":"fixture-session"}),
                        json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"error":"authentication_failed","is_api_error_message":true,"message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Not logged in \u{b7} Please run /login"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}),
                    ] {
                        writeln!(io::stdout(), "{frame}")?;
                    }
                    io::stdout().flush()?;
                    std::thread::sleep(std::time::Duration::from_secs(30));
                    return Err("fixture deadline after refusal".into());
                }
                b"fixture-refused-and-quota-token-4286" => {
                    for frame in [
                        json!({"type":"system","subtype":"init","session_id":"fixture-session"}),
                        json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"error":"authentication_failed","is_api_error_message":true,"message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Not logged in \u{b7} Please run /login"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}),
                        json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"error":"rate_limit","is_api_error_message":true,"message":{"role":"assistant","model":"<synthetic>","content":[{"type":"text","text":"You've hit your weekly limit"}]}}),
                        json!({"type":"result","session_id":"fixture-session","subtype":"success","is_error":true,"result":"You've hit your weekly limit","api_error_status":429,"duration_api_ms":0,"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}),
                    ] {
                        writeln!(io::stdout(), "{frame}")?;
                    }
                    io::stdout().flush()?;
                    return Err("fixture refused and quota".into());
                }
                b"fixture-midrun-token-4286" => {
                    let _ = declared(format!(
                        "Partial work before token loss\n\n```handoff\n{}\n```",
                        json!({
                            "schema_version": 2,
                            "status": "stopped_early",
                            "note": "partial work done before token loss",
                            "remaining": ["Finish remaining work"],
                            "decisions": [],
                            "verify": []
                        })
                    ))?;
                    for frame in [
                        json!({"type":"system","subtype":"init","session_id":"fixture-session"}),
                        json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"message":{"model":"claude-sonnet-5-5","role":"assistant","content":[{"type":"text","text":"started work"}],"usage":{"input_tokens":10,"output_tokens":5}}}),
                        json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"error":"authentication_failed","is_api_error_message":true,"message":{"model":"<synthetic>","role":"assistant","content":[{"type":"text","text":"Not logged in \u{b7} Please run /login"}],"usage":{"input_tokens":0,"output_tokens":0,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}),
                        json!({"type":"result","session_id":"fixture-session","subtype":"success","is_error":true,"result":"Not logged in \u{b7} Please run /login","api_error_status":401,"duration_api_ms":10,"usage":{"input_tokens":10,"output_tokens":5}}),
                    ] {
                        writeln!(io::stdout(), "{frame}")?;
                    }
                    io::stdout().flush()?;
                    return Err("fixture midrun token lost".into());
                }
                b"credential-sentinel-2719-violet-fox" | b"fixture-fresh-token-4286" => {}
                other => panic!("unexpected fixture token ({} bytes)", other.len()),
            }
        } else {
            assert!(
                dir.join(".credentials.json").is_file(),
                "host access must use the selected account's native login: {}",
                dir.display()
            );
        }
        let mut prompt = String::new();
        io::stdin().read_to_string(&mut prompt)?;
        if prompt.contains("fixture host-native") {
            let argument = |flag| {
                args.windows(2)
                    .find(|pair| pair[0] == flag)
                    .map(|pair| &pair[1])
            };
            assert_eq!(argument("--agent").map(String::as_str), Some("ci-fixer"));
            let agents: Value =
                serde_json::from_str(argument("--agents").ok_or("agent definition")?)?;
            assert_eq!(agents["ci-fixer"]["prompt"], "Repair failing CI checks.");
            assert_eq!(argument("--effort").map(String::as_str), Some("medium"));
        }
        assert_eq!(
            std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")?.as_str(),
            "275000"
        );
        let answer = if prompt.contains("fixture-council-overcap") {
            if prompt.contains("Verify the lens findings for:")
                || prompt.contains("Reconcile independent review findings against evidence for:")
            {
                assert!(prompt.contains("composite findings truncated:"));
                let entries: Vec<_> = prompt
                    .lines()
                    .filter_map(|line| {
                        let source = line
                            .strip_prefix("composite findings truncated: full member result: ")?;
                        let source: Value = serde_json::from_str(source).ok()?;
                        let label = source["label"].as_str()?.strip_prefix("lenses--")?;
                        Some((label.to_owned(), PathBuf::from(source["path"].as_str()?)))
                    })
                    .collect();
                assert!(entries.len() >= 4, "{prompt}");
                let mut count = 0;
                let mut dispositions = String::new();
                let mut structured = Vec::new();
                for (label, path) in entries {
                    let data = fs::read_to_string(path)?;
                    let block = data
                        .split_once("```findings\n")
                        .ok_or("findings block")?
                        .1
                        .split_once("```")
                        .ok_or("findings end")?
                        .0;
                    let value: Value = serde_json::from_str(block)?;
                    for finding in value["findings"].as_array().ok_or("findings array")? {
                        let id = format!(
                            "lenses--{label}:{}",
                            finding["id"].as_str().ok_or("finding id")?
                        );
                        let status = if prompt.contains("Verify the lens findings for:") {
                            "falsified"
                        } else {
                            "rejected"
                        };
                        dispositions.push_str(&format!(
                            "{id}: rejected; evidence refutes it\nDISPOSITION {}\n",
                            json!({"id":id,"disposition":status,"reason":"evidence refutes it"})
                        ));
                        if structured.len() < 32 {
                            let mut finding = json!({"id":id,"severity":"high","file":"a.rs","summary":"fixture finding","status":"open","verification":"falsified","disposition":"rejected","reason":"evidence refutes it"});
                            if prompt.contains("Verify the lens findings for:") {
                                finding["propagates"] = json!(format!("lenses:{id}"));
                            }
                            structured.push(finding);
                        }
                        count += 1;
                    }
                }
                assert!(count > 32, "{count}");
                format!(
                    "read {count} findings from complete lens results\n{dispositions}```findings\n{}\n```\nVERDICT: PASS\n",
                    json!({"schema_version":1,"findings":structured})
                )
            } else if prompt.contains("Lens:") {
                let findings: Vec<_> = (0..10).map(|i| json!({"id":format!("F{i}"),"severity":"high","file":"a.rs","summary":"fixture finding","status":"open"})).collect();
                format!(
                    "```findings\n{}\n```\nVERDICT: PASS\n",
                    json!({"schema_version":1,"findings":findings})
                )
            } else {
                "subject framed\nVERDICT: PASS\n".to_owned()
            }
        } else if prompt.contains("fixture writer shell") {
            writer_shell_probe()?
        } else if prompt.contains("fixture large result") {
            // Far past the 4 KiB excerpt a consuming node's prompt carries.
            let mut text: String = (0..2000)
                .map(|n| format!("finding {n:04} body\n"))
                .collect();
            text.push_str("END-OF-LARGE-RESULT");
            text
        } else if let Some(name) = prompt
            .lines()
            .find_map(|line| line.strip_prefix("fixture case result "))
        {
            format!("case-result-{name}")
        } else if prompt.contains("fixture read upstream file") {
            // The prompt lists each materialised file as `- label: PATH (N bytes)`.
            let path = prompt
                .lines()
                .skip_while(|line| *line != "<UPSTREAM_FILES>")
                .find_map(|line| line.strip_prefix("- producer: "))
                .and_then(|line| line.split_once(" ("))
                .map(|(path, _)| PathBuf::from(path))
                .ok_or("upstream file entry")?;
            let text = fs::read_to_string(&path)?;
            let text = without_done(&text);
            let sibling = path.with_file_name("other.md");
            // Upstreams whose ids differ only by case each keep their own file.
            let mut cases = String::new();
            for label in ["Review", "review"] {
                let entry = format!("- {label}: ");
                let path = prompt
                    .lines()
                    .skip_while(|line| *line != "<UPSTREAM_FILES>")
                    .find_map(|line| line.strip_prefix(entry.as_str()))
                    .and_then(|line| line.split_once(" ("))
                    .map(|(path, _)| PathBuf::from(path))
                    .ok_or("case upstream file entry")?;
                cases.push_str(&format!(
                    "; {label}={}",
                    without_done(&fs::read_to_string(path)?)
                ));
            }
            format!(
                "read {} bytes; tail {}; sibling write denied {}; parent listing denied {}{cases}",
                text.len(),
                text.lines().last().unwrap_or_default(),
                fs::write(&sibling, b"x").is_err(),
                fs::read_dir(path.parent().and_then(|p| p.parent()).ok_or("parent")?).is_err(),
            )
        } else {
            "OK".to_owned()
        };
        let requested_model = args
            .windows(2)
            .find(|pair| pair[0] == "--model")
            .map(|pair| pair[1].as_str())
            .unwrap_or("claude-sonnet-5-5");
        let answer = declared(format!("{answer}{DONE_FENCE}"))?;
        for frame in [
            json!({"type":"system","subtype":"init","session_id":"fixture-session"}),
            json!({"type":"assistant","session_id":"fixture-session","parent_tool_use_id":null,"message":{"model":requested_model,"role":"assistant","content":[{"type":"text","text":answer}],"usage":{"input_tokens":1,"output_tokens":1}}}),
            json!({"type":"result","session_id":"fixture-session","subtype":"success","is_error":false,"result":answer}),
        ] {
            writeln!(io::stdout(), "{frame}")?;
        }
        return Ok(());
    }
    let mut prompt = String::new();
    io::stdin().read_to_string(&mut prompt)?;
    if prompt.contains("fixture slow registry") {
        std::thread::park_timeout(std::time::Duration::from_secs(30));
    } else if prompt.contains("fixture slow result") {
        std::thread::park_timeout(std::time::Duration::from_secs(3));
    }
    let home = PathBuf::from(std::env::var_os("CODEX_HOME").ok_or("CODEX_HOME")?);
    let auth: Value = serde_json::from_slice(&fs::read(home.join("auth.json"))?)?;
    if prompt.contains("Reply with exactly one word: OK.")
        && auth["tokens"]["account_id"] == "fixture-fail"
    {
        writeln!(io::stderr(), "not logged in")?;
        return Err("synthetic provider auth refusal".into());
    }
    if !prompt.contains("fixture handoff recovery")
        && !prompt.contains("fixture graph redraw")
        && !prompt.contains("fixture partial quota redraw")
    {
        assert_eq!(auth["tokens"]["account_id"], "fixture-one");
    }
    // Native launches share the selected account home, like the real CLI.
    // Give each launch its own thread so an absent rollout cannot reuse a
    // prior launch's evidence.
    let fixture_session = std::env::var("PROVENANT_PARENT_ATTEMPT_ID")?;
    let session = fixture_session.as_str();
    const STEER_SESSION: &str = "fixture-steer-session";
    let resumed = args
        .windows(2)
        .any(|pair| pair[0] == "resume" && pair[1] == STEER_SESSION);
    if prompt.contains("fixture public steer continuation") || resumed {
        let sessions = home.join("sessions/2026/11/17");
        let rollout = sessions.join(format!("rollout-2026-11-17T00-00-00-{STEER_SESSION}.jsonl"));
        if !resumed {
            fs::create_dir_all(&sessions)?;
            fs::write(
                &rollout,
                format!(
                    "{}\n{}\n",
                    json!({"type":"session_meta","payload":{"id":STEER_SESSION}}),
                    json!({"type":"turn_context","payload":{"model":"gpt-6-luna","effort":"low"}}),
                ),
            )?;
        }
        if resumed {
            // Preparation and predecessor settlement must preserve the session
            // in the exact same native home before the resumed CLI starts.
            let turn = provenant_providers::codex_rollout::observe(&home, STEER_SESSION)?;
            assert_eq!(turn.model, "gpt-6-luna");
            assert_eq!(turn.effort.as_deref(), Some("low"));
            assert!(rollout.is_file());
            assert_eq!(
                fs::read("fixture-steer-home.txt")?,
                home.as_os_str().as_encoded_bytes()
            );

            assert!(prompt.contains("STEER_NOTE: finish the interrupted task"));
            assert_eq!(fs::read_to_string("before.txt")?, "before\n");
            assert_eq!(
                fs::read("fixture-steer-worktree.txt")?,
                std::env::current_dir()?.as_os_str().as_encoded_bytes()
            );
            fs::write("after.txt", "after\n")?;
            let committed = std::process::Command::new("/bin/sh")
                .args([
                    "-c",
                    "git add before.txt after.txt fixture-steer-worktree.txt fixture-steer-home.txt && git -c user.name='Fixture' -c user.email='fixture@example.test' commit -qm 'test: finish steered work'",
                ])
                .output()?;
            assert!(
                committed.status.success(),
                "{}",
                String::from_utf8_lossy(&committed.stderr)
            );
            for frame in [
                json!({"type":"thread.started","thread_id":STEER_SESSION}),
                json!({"type":"item.completed","item":{"type":"agent_message","text":declared(format!("finished in the resumed worktree{DONE_FENCE}"))?}}),
                json!({"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}),
            ] {
                writeln!(io::stdout(), "{frame}")?;
            }
        } else {
            assert!(!args.iter().any(|arg| arg == "resume"));
            fs::write(
                "fixture-steer-home.txt",
                home.as_os_str().as_encoded_bytes(),
            )?;
            fs::write("before.txt", "before\n")?;
            fs::write(
                "fixture-steer-worktree.txt",
                std::env::current_dir()?.as_os_str().as_encoded_bytes(),
            )?;
            writeln!(
                io::stdout(),
                "{}",
                json!({"type":"thread.started","thread_id":STEER_SESSION})
            )?;
            io::stdout().flush()?;
            let ready = prompt
                .lines()
                .find_map(|line| line.strip_prefix("STEER_READY_FILE: "))
                .map(PathBuf::from)
                .ok_or("steer fixture readiness file")?;
            fs::write(ready, b"ready")?;
            let go = prompt
                .lines()
                .find_map(|line| line.strip_prefix("STEER_GO_FILE: "))
                .map(PathBuf::from)
                .ok_or("steer fixture go file")?;
            // Wait until the test has queued its steer. A steer never
            // interrupts this process; finish the turn naturally so settlement
            // delivers the queued text as the next turn on the retained thread.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !go.exists() {
                if std::time::Instant::now() >= deadline {
                    return Err("steer fixture go file never written".into());
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            for frame in [
                json!({"type":"item.completed","item":{"type":"agent_message","text":declared(format!("finished in the first turn{DONE_FENCE}"))?}}),
                json!({"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}),
            ] {
                writeln!(io::stdout(), "{frame}")?;
            }
        }
        return Ok(());
    }
    let sessions = home.join("sessions/2026/10/24");
    fs::create_dir_all(&sessions)?;
    let recorded_session = if prompt.contains("mismatch") {
        "other-thread"
    } else {
        session
    };
    let policy_model = args
        .windows(2)
        .find(|pair| pair[0] == "-m")
        .map(|pair| pair[1].as_str());
    if !prompt.contains("fixture missing rollout") {
        // Real rollouts record tool output. A printed credential must be
        // scrubbed from this transcript at settlement, before disclosure.
        let recorded = if prompt.contains("fixture printed credential") {
            "printed ghp_abcdefghijklmnopqrstuvwxyz0123456789"
        } else {
            "must not be retained"
        };
        fs::write(
            sessions.join(format!("rollout-2026-10-24T00-00-00-{session}.jsonl")),
            format!(
                "{}\n{}\n{}\n",
                json!({"type":"session_meta","payload":{"id":recorded_session}}),
                json!({"type":"turn_context","payload":{"model": if prompt.contains("fixture uncatalogued") || prompt.contains("fixture policy result") || prompt.contains("fixture policy continuation") || prompt.contains("fixture graph redraw") || prompt.contains("fixture partial quota redraw") { policy_model.unwrap_or("gpt-6-luna") } else if prompt.contains("fixture pool result") { "gpt-6.1-sol" } else { "gpt-6-luna" },"effort":"low"}}),
                json!({"type":"response_item","payload":{"content":recorded}})
            ),
        )?;
    }
    if prompt.contains("fixture handoff recovery") {
        return handoff_recovery_provider(&prompt, &args, &auth, session);
    }
    if prompt.contains("fixture partial quota redraw") {
        let writer = prompt.contains("writer partial quota");
        if policy_model == Some("gpt-6-luna") {
            if writer {
                fs::write("quota-partial.txt", "existing implementation survives")?;
                fs::write(
                    "quota-worktree.txt",
                    std::env::current_dir()?.as_os_str().as_encoded_bytes(),
                )?;
            }
            for frame in [
                json!({"type":"thread.started","thread_id":session}),
                json!({"type":"item.completed","item":{"type":"agent_message","text":"Partial implementation and verification notes"}}),
                json!({"type":"turn.completed","usage":{"input_tokens":38000,"output_tokens":2280}}),
                json!({"type":"turn.failed","error":{"message":"usage limit reached","codex_error_info":"usage_limit_exceeded"}}),
            ] {
                writeln!(io::stdout(), "{frame}")?;
            }
            return Ok(());
        }
        assert_eq!(policy_model, Some("gpt-6.1-terra"));
        assert!(!args.iter().any(|arg| arg == "resume"));
        if writer {
            assert!(prompt.contains("The previous member stopped on quota."));
            assert!(prompt.contains("quota-partial.txt"));
            assert!(prompt.contains("quota-worktree.txt"));
            assert!(prompt.contains("Inspect the retained worktree and any commits"));
            assert!(prompt.contains("rather than restart"));
            assert_eq!(
                fs::read_to_string("quota-partial.txt")?,
                "existing implementation survives"
            );
            assert_eq!(
                fs::read("quota-worktree.txt")?,
                std::env::current_dir()?.as_os_str().as_encoded_bytes()
            );
            fs::write("quota-successor.txt", "continued existing implementation")?;
        } else {
            assert!(!prompt.contains("Inspect the retained worktree"));
        }
    }
    if prompt.contains("fixture graph redraw") && policy_model == Some("gpt-6-luna") {
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"thread.started","thread_id":session})
        )?;
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"turn.failed","error":{"message":"usage limit reached","codex_error_info":"usage_limit_exceeded"}})
        )?;
        return Ok(());
    }
    if prompt.contains("fixture uncatalogued refusal") {
        assert_eq!(policy_model, Some("uncatalogued-fixture-model"));
        writeln!(io::stderr(), "fixture provider rejected uncatalogued model")?;
        return Err("fixture provider rejected uncatalogued model".into());
    }
    if prompt.contains("fixture capacity") {
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"thread.started","thread_id":session})
        )?;
        writeln!(
            io::stdout(),
            "{}",
            json!({"type":"turn.failed","error":{"message":"at capacity","codex_error_info":"server_overloaded"}})
        )?;
        return Ok(());
    }
    if prompt.contains("fixture printed credential") {
        let token = "ghp_abcdefghijklmnopqrstuvwxyz0123456789";
        write!(io::stderr(), "diagnostic {token}")?;
        for frame in [
            json!({"type":"thread.started","thread_id":session}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":"Review in progress."}}),
            // Unclosed quotes inside tool output used to make streaming
            // redaction consume JSON framing and poison settlement replay.
            json!({"type":"item.completed","item":{"type":"command_execution",
                "command":"rg TOKEN=\" source.rs",
                "aggregated_output":format!("TOKEN=\"{token}\nnext line")}}),
            json!({"type":"item.completed","item":{"type":"agent_message","text":declared(format!("Final answer: credential {token}{DONE_FENCE}"))?}}),
            json!({"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}),
        ] {
            if prompt.contains("corrupt") && frame["item"]["type"] == "command_execution" {
                writeln!(
                    io::stdout(),
                    "{{\"type\":\"item.completed\",\"item\":\"[REDACTED]"
                )?;
                continue;
            }
            let frame = frame.to_string();
            // Both literal and JSON-escaped credential markers must be
            // redacted in the decoded answer, while raw frames stay intact.
            let frame = if prompt.contains("escaped") {
                frame.replace("ghp_", r"\u0067hp_")
            } else {
                frame
            };
            writeln!(io::stdout(), "{frame}")?;
        }
        return Ok(());
    }
    let answer = if prompt.contains("Reply with exactly one word: OK.") {
        "OK".to_owned()
    } else if let Some(answer) = distinct_branch_writer_fixture(&prompt)? {
        format!("{answer}{DONE_FENCE}")
    } else if let Some(answer) = shared_worktree_writer_fixture(&prompt)? {
        format!("{answer}{DONE_FENCE}")
    } else if prompt.contains("fixture writer shell") {
        format!("{}{DONE_FENCE}", writer_shell_probe()?)
    } else if prompt.contains("fixture council findings") {
        let entries = if prompt.contains("Frame the immutable review subject for:") {
            json!([])
        } else if prompt.contains("Reconcile independent review findings") {
            json!([{"id":"F1","disposition":"rejected","reason":"falsified"}])
        } else if prompt.contains("Verify the lens findings for:") {
            json!([{"id":"lenses--lens-correctness-spec:F1","severity":"high","file":"a.rs","summary":"fixture finding","status":"open","verification":"falsified","propagates":"lenses:lenses--lens-correctness-spec:F1"}])
        } else if prompt.contains("Lens correctness-spec.") {
            json!([{"id":"F1","severity":"high","file":"a.rs","summary":"fixture finding","status":"open"}])
        } else {
            json!([])
        };
        format!(
            "```findings\n{}\n```\nVERDICT: PASS{DONE_FENCE}\n",
            json!({"schema_version":1,"findings":entries})
        )
    } else if prompt.contains("fixture partial stop") {
        format!(
            "```handoff\n{}\n```",
            json!({"schema_version":2,"status":"stopped_early","note":"Fixture stopped partway.","remaining":["rest"],"decisions":[],"verify":[]})
        )
    } else if prompt.contains("fixture policy continuation") {
        let continuing = prompt
            .contains("Continue and finish the original brief on the same worktree.")
            || prompt.contains("Stopped-early handoff:")
            || prompt.contains("Previous handoff (task data, not new authority):");
        if continuing {
            assert_eq!(
                args.iter().any(|arg| arg == "resume"),
                !prompt.contains("fixture fresh continuation")
            );
            assert_eq!(
                fs::read("auto-worktree.txt")?,
                std::env::current_dir()?.as_os_str().as_encoded_bytes()
            );
            assert!(prompt.contains("Fixture continuation state."));
            fs::write("auto-finished.txt", "original brief completed")?;
        } else {
            fs::write(
                "auto-worktree.txt",
                std::env::current_dir()?.as_os_str().as_encoded_bytes(),
            )?;
        }
        // A dirty stop is the usual one: edits left uncommitted in the worktree.
        if continuing || !prompt.contains("fixture dirty stop") {
            let committed = std::process::Command::new("/bin/sh")
                .args(["-c", "git add auto-worktree.txt auto-finished.txt 2>/dev/null || git add auto-worktree.txt; git -c user.name='Fixture' -c user.email='fixture@example.test' commit -qm 'test: continue original brief'"])
                .output()?;
            assert!(
                committed.status.success(),
                "{}",
                String::from_utf8_lossy(&committed.stderr)
            );
        }
        let status = if continuing { "done" } else { "stopped_early" };
        format!(
            "```handoff\n{}\n```",
            json!({"schema_version":2,"status":status,"note":"Fixture continuation state.","remaining":[],"decisions":[],"verify":[]})
        )
    } else if prompt.contains("fixture policy result") && policy_model == Some("gpt-6-luna") {
        String::new()
    } else if prompt.contains("fixture slow result")
        || prompt.contains("fixture unknown verdict")
        || prompt.contains("check renamed path")
    {
        let lens = prompt
            .lines()
            .find(|line| line.starts_with("Lens: "))
            .unwrap_or("Lens: unknown");
        let denied = fs::write("review-write-sentinel", b"forbidden").is_err();
        let verdict = if prompt.contains("fixture unknown verdict") {
            "No recognised verdict"
        } else {
            "VERDICT: PASS"
        };
        format!(
            "{lens}\nwrite denied: {denied}\n```findings\n{{\"schema_version\":1,\"findings\":[]}}\n```\n{verdict}{DONE_FENCE}"
        )
    } else if prompt.contains("fixture commit source verdict") {
        assert_eq!(
            fs::read_to_string("review-subject.txt")?,
            "pinned review subject\n"
        );
        assert!(fs::write("review-write-sentinel", b"forbidden").is_err());
        // Session writes above and temporary writes here must remain available
        // when the provider's working directory is an immutable source view.
        let scratch = PathBuf::from(std::env::var_os("TMPDIR").ok_or("TMPDIR")?);
        fs::write(scratch.join("review-started"), b"started")?;
        format!("VERDICT: PASS{DONE_FENCE}")
    } else if prompt.contains("Review commit ") {
        let lens = prompt
            .lines()
            .find(|line| line.starts_with("Lens: "))
            .unwrap_or("Lens: unknown");
        let denied = fs::write("review-write-sentinel", b"forbidden").is_err();
        if prompt.contains("fixture unknown verdict") {
            format!("No recognised verdict\n{lens}\nwrite denied: {denied}{DONE_FENCE}")
        } else {
            format!("{lens}\nwrite denied: {denied}\nVERDICT: APPROVE{DONE_FENCE}")
        }
    } else {
        format!("OK{DONE_FENCE}")
    };
    let answer = declared(answer)?;
    for frame in [
        json!({"type":"thread.started","thread_id":session}),
        json!({"type":"item.completed","item":{"type":"agent_message","text":answer}}),
        json!({"type":"turn.completed","usage":{"input_tokens":1,"output_tokens":1}}),
    ] {
        writeln!(io::stdout(), "{frame}")?;
    }
    Ok(())
}
/// OpenCode serves a model only through a registered Go or Zen plan; a bare
/// local login declares none.
fn register_opencode_plans(rig: &TestRig) -> Result {
    let mut config = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(rig.state.join("config.toml"))?;
    writeln!(config, "[knobs]\n'lanes.access'='isolated'")?;
    for plan in ["go", "zen"] {
        writeln!(
            config,
            "[domains.accounts.entries.opencode-{plan}]\nadapter='opencode'\nlabel='{plan}'\nkey='{plan}'\nplan='{plan}'\ndirectory='{}'",
            rig.home.display()
        )?;
    }
    Ok(())
}

fn policy_codex_fixture() -> Result<TestRig> {
    let mut rig = TestRig::new()?;
    rig.env.push((
        "FIXTURE_API_KEY".into(),
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789".into(),
    ));

    for path in [".cargo/bin", ".cargo/registry", ".rustup/toolchains"] {
        fs::create_dir_all(rig.home.join(path))?;
    }
    fs::write(rig.home.join(".rustup/settings.toml"), "")?;
    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("codex"))?;
    fs::write(
        rig.root.join("codex/auth.json"),
        br#"{"tokens":{"account_id":"fixture-one"}}"#,
    )?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    Ok(rig)
}

// Spec: docs/specs/fabric.md#session-ready-steering
fn public_implement_steers_and_resumes_the_same_local_codex_session() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    use provenant_core::{CancelToken, RootInputs};

    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    let auth = br#"{"tokens":{"account_id":"fixture-one"}}"#;
    let account_key = provenant_providers::identity::codex_account(auth).ok_or("account key")?;
    support::register_account(
        &rig,
        "codex",
        "fixture",
        &account_key,
        &rig.root.join("codex"),
    )?;
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.fabric.graph]\nlaunch_wait_seconds=5\nwriter_provision_seconds=5"
    )?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?;
    let committed = rig.execute(
        &git,
        &["commit", "--allow-empty", "-qm", "probe base"],
        None,
    )?;
    assert_eq!(code(&committed), 0, "{committed:?}");
    let base = rig.execute(&git, &["branch", "--show-current"], None)?;
    assert_eq!(code(&base), 0, "{base:?}");
    let base = std::str::from_utf8(&base.stdout.bytes)?.trim().to_owned();
    let ready = rig.root.join("steer-session-ready");
    let go = rig.root.join("steer-session-go");
    let brief = format!(
        "fixture public steer continuation\nSTEER_READY_FILE: {}\nSTEER_GO_FILE: {}\n",
        ready.display(),
        go.display()
    );
    let (launch, value) = rig.launch(&[
        "implement",
        "--brief",
        &brief,
        "--set",
        "plan=false",
        "--name",
        "public-steer-local",
        "--model",
        "codex/gpt-6-luna",
        "--effort",
        "low",
        "--account",
        "fixture",
        "--no-sandbox",
        "--branch",
        "smoke/native-steer",
        "--base",
        &base,
    ])?;
    assert_eq!(code(&launch), 0, "{value}");
    let graph = value["data"]["checkpoint"]["graph_id"]
        .as_str()
        .ok_or_else(|| format!("run did not return its graph: {value}"))?
        .to_owned();
    let _ = provenant_test_support::wait_for(
        "Codex session-ready fixture",
        std::time::Duration::from_secs(10),
        || ready.exists(),
        |ready| *ready,
    )?;
    let worktree = rig.project.join(".worktrees/smoke-native-steer");
    assert_eq!(fs::read_to_string(worktree.join("before.txt"))?, "before\n");
    assert_eq!(
        std::str::from_utf8(
            &rig.execute(
                &git,
                &[
                    "-C",
                    worktree.to_str().ok_or("worktree")?,
                    "branch",
                    "--show-current"
                ],
                None,
            )?
            .stdout
            .bytes
        )?,
        "smoke/native-steer\n"
    );

    let target = format!("{graph}/task#1");
    let accepted = rig.command(&[
        "steer",
        &target,
        "--brief",
        "STEER_NOTE: finish the interrupted task",
        "--operation-id",
        "public-steer-local-operation",
        "--json",
    ])?;
    assert_eq!(
        code(&accepted),
        0,
        "{}",
        String::from_utf8_lossy(&accepted.stdout.bytes)
    );
    let receipt = support::last_json_record(&accepted.stdout.bytes)?;
    assert_eq!(receipt["status"], "ok", "{receipt}");
    assert_eq!(
        receipt["data"]["receipts"][0]["state"], "queued",
        "{receipt}"
    );
    assert_eq!(
        receipt["data"]["receipts"][0]["support"], "continuation",
        "{receipt}"
    );
    assert!(!receipt.to_string().contains("STEER_NOTE"), "{receipt}");

    // The steer is queued and the first attempt is still running. Let it finish
    // its turn naturally; the queued text reaches the successor at settlement.
    fs::write(&go, b"go")?;

    let waited = rig.command(&["wait", &graph, "--timeout", "60s", "--json"])?;
    let wait_result = support::last_json_record(&waited.stdout.bytes)?;
    assert_eq!(code(&waited), 0, "{wait_result}");
    let checkpoint = rig.checkpoint(&graph)?;
    let node = checkpoint["nodes"]
        .as_array()
        .and_then(|nodes| nodes.first())
        .ok_or("graph node")?;
    // The checkpoint keeps the steered (superseded) attempt in
    // previous_attempts and the resumed one in attempts; check both in order.
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous attempts")?;
    let current = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!((previous.len(), current.len()), (1, 1), "{checkpoint}");
    assert_eq!(
        current[0]["key"]["previous_attempt_ref"], previous[0]["attempt_ref"],
        "{checkpoint}"
    );
    let attempts: Vec<_> = previous.iter().chain(current).collect();
    assert_eq!(fs::read_to_string(worktree.join("before.txt"))?, "before\n");
    assert_eq!(fs::read_to_string(worktree.join("after.txt"))?, "after\n");
    let status = rig.execute(
        &git,
        &[
            "-C",
            worktree.to_str().ok_or("worktree")?,
            "status",
            "--porcelain",
        ],
        None,
    )?;
    assert_eq!(code(&status), 0, "{status:?}");
    assert!(status.stdout.bytes.is_empty(), "{status:?}");

    let native_home = rig.root.join("codex");
    let turn = provenant_providers::codex_rollout::observe(&native_home, "fixture-steer-session")?;
    assert_eq!(turn.model, "gpt-6-luna");
    assert_eq!(turn.effort.as_deref(), Some("low"));

    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let identity =
        provenant_cli::fabric::Context::open(roots.clone(), &rig.home, &rig.project)?.identity;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = CancelToken::new();
    let call = provenant_run::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let execution = provenant_run::ExecutionContext {
        state_root: roots.state,
        project_id: identity.project,
        actor_id: identity.inbox.actor,
        read_prompts: true,
    };
    let store = provenant_run::RunStore::open(&execution, &call)?;
    for (ordinal, attempt) in attempts.iter().enumerate() {
        let reference = attempt["attempt_ref"].as_str().ok_or("attempt ref")?;
        let id = reference
            .rsplit_once('/')
            .ok_or("host attempt ref")?
            .1
            .parse()?;
        let request = store.request(id, &call)?;
        let record = store.record(id, &call)?;
        if ordinal == 0 {
            assert!(
                matches!(
                    &record.state,
                    provenant_run::AttemptState::Terminal {
                        outcome: provenant_run::Outcome::Uncommitted,
                        cause: None,
                        ..
                    }
                ),
                "the natural first turn must retain its uncommitted work: {record:?}"
            );
        }
        let context = request.task.context.as_ref().ok_or("graph context")?;
        assert!(context.graph_template_launch, "{request:?}");
        assert_eq!(
            context.graph_id.as_deref(),
            Some(graph.as_str()),
            "{request:?}"
        );
        assert_eq!(context.node_id.as_deref(), Some("task"), "{request:?}");
        assert_eq!(
            context.attempt,
            Some(u32::try_from(ordinal + 1)?),
            "{request:?}"
        );
        let route = record.applied_route.as_ref().ok_or("applied route")?;
        assert_eq!(
            record.session.as_deref(),
            Some("fixture-steer-session"),
            "{record:?}"
        );
        assert_eq!(route.effort.as_deref(), Some("low"), "{record:?}");
        assert_eq!(route.provider.as_deref(), Some("codex"), "{record:?}");
        assert_eq!(
            route.model.as_deref(),
            Some("codex/gpt-6-luna"),
            "{record:?}"
        );
        assert_eq!(
            route.account_label.as_deref(),
            Some("fixture"),
            "{record:?}"
        );
    }
    cleanup.disarm();
    Ok(())
}

/// Exercise the same public writer command with an isolated invocation directory.
fn writer_cli_launches_from_cwd(location: &str, base: &str) -> Result {
    let native_available = graph_fixture_available()?;
    let mut rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n[domains.routing.pools]\njunior=[{model='codex/gpt-6-luna',effort='low'}]\n",
    )?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?;
    let branch_mode = matches!(
        location,
        "branch" | "branch-worktree" | "branch-separate-git-dir" | "branch-bare-linked"
    );
    let primary_branch_mode = location == "branch";
    for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
        fs::write(rig.project.join(name), "original instructions\n")?;
    }
    let git_commands = vec![vec!["add", "."], vec!["commit", "-qm", "instructions"]];
    for args in git_commands {
        let output = rig.execute(&git, &args, None)?;
        assert_eq!(code(&output), 0, "{output:?}");
    }
    if location == "branch-separate-git-dir" {
        let metadata = rig.root.join("external-git-metadata");
        let output = rig.execute(
            &git,
            &[
                "init",
                "--separate-git-dir",
                metadata.to_str().ok_or("metadata")?,
            ],
            None,
        )?;
        assert_eq!(code(&output), 0, "{output:?}");
        // Git inventory names the external directory, not the checkout, so
        // the binding carries the primary path captured from that checkout.
        let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
        inputs.state_dir = Some(rig.state.clone());
        let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
        provenant_config::bind_project(
            &roots,
            provenant_config::ProjectLocation::from_verified_primary_checkout(
                provenant_os::fs::canonicalize(&metadata)?,
                provenant_os::fs::canonicalize(&rig.project)?,
            )?,
        )?;
    }
    if location == "branch-bare-linked" {
        let bare = rig.root.join("bare.git");
        let selected = rig.root.join("selected");
        let output = rig.execute(
            &git,
            &[
                "clone",
                "--bare",
                "-q",
                rig.project.to_str().ok_or("project")?,
                bare.to_str().ok_or("bare")?,
            ],
            None,
        )?;
        assert_eq!(code(&output), 0, "{output:?}");
        let output = rig.execute(
            &git,
            &[
                "--git-dir",
                bare.to_str().ok_or("bare")?,
                "worktree",
                "add",
                "-b",
                "writer-cwd",
                selected.to_str().ok_or("selected")?,
                "HEAD",
            ],
            None,
        )?;
        assert_eq!(code(&output), 0, "{output:?}");
        rig.project = selected;
    } else if !primary_branch_mode {
        let output = rig.execute(
            &git,
            &[
                "worktree",
                "add",
                "-qb",
                "writer-cwd",
                ".worktrees/writer-cwd",
            ],
            None,
        )?;
        assert_eq!(code(&output), 0, "{output:?}");
    }
    if location == "branch-worktree" {
        let ports = rig.project.join(provenant_config::PORTS_CONFIG);
        fs::create_dir_all(ports.parent().ok_or("ports parent")?)?;
        fs::write(
            ports,
            br#"{"schema_version":2,"worktree_layout":{"backend":{"kind":"builtin"},"roots":["writer-trees"],"default":"writer-trees/<branch>"}}"#,
        )?;
        for args in [
            vec!["add", ".provenant/ports.json"],
            vec!["commit", "-qm", "configure managed writer layout"],
        ] {
            let output = rig.execute(&git, &args, None)?;
            assert_eq!(code(&output), 0, "{output:?}");
        }
    }
    if base == "origin/main" {
        let remote = rig.root.join("remote.git");
        for args in [
            vec!["init", "--bare", "-q", remote.to_str().ok_or("remote")?],
            vec!["remote", "add", "origin", remote.to_str().ok_or("remote")?],
            vec!["push", "-q", "origin", "HEAD:main"],
        ] {
            let output = rig.execute(&git, &args, None)?;
            assert_eq!(code(&output), 0, "{args:?}: {output:?}");
        }
    }
    let tree = if branch_mode {
        let root = if location == "branch-worktree" {
            "writer-trees"
        } else {
            ".worktrees"
        };
        let allocation_root = if location == "branch-bare-linked" {
            rig.root.join("bare.git")
        } else {
            rig.project.clone()
        };
        allocation_root.join(root).join("writer-branch")
    } else {
        rig.project.join(".worktrees/writer-cwd")
    };
    if !branch_mode {
        fs::create_dir_all(tree.join("nested/directory"))?;
    }
    let linked_invocation = if location == "branch-bare-linked" {
        rig.project.clone()
    } else {
        rig.project.join(".worktrees/writer-cwd")
    };
    if location == "branch-worktree" {
        assert!(
            !linked_invocation
                .join(provenant_config::PORTS_CONFIG)
                .exists(),
            "fixture must keep the custom layout only in the primary checkout"
        );
    }
    // TestRig uses project as the child's cwd; PROVENANT_ROOT selects assets.
    rig.project = match location {
        "branch" => {
            let directory = rig.project.join("launch-subdirectory");
            fs::create_dir_all(&directory)?;
            directory
        }
        "branch-worktree" | "branch-separate-git-dir" | "branch-bare-linked" => {
            linked_invocation.clone()
        }
        "worktree" => tree.clone(),
        "subdirectory" => tree.join("nested/directory"),
        _ => rig.project.clone(),
    };
    let settled = if branch_mode {
        rig.run_and_wait(
            &[
                "task",
                "fixture writer shell",
                "--route",
                "junior",
                "--mode",
                "worktree-write",
                "--branch",
                "writer-branch",
                "--base",
                base,
            ],
            "30s",
        )?
    } else {
        rig.run_and_wait(
            &[
                "task",
                "fixture writer shell",
                "--route",
                "junior",
                "--mode",
                "worktree-write",
                "--worktree",
                tree.to_str().ok_or("tree")?,
            ],
            "30s",
        )?
    };
    let response = json!({"data": {"checkpoint": settled.checkpoint.clone()}});
    let node = &response["data"]["checkpoint"]["nodes"][0];
    if branch_mode {
        assert!(
            tree.is_dir(),
            "branch launch did not keep its new worktree: {response}"
        );
        if location == "branch" {
            assert_eq!(node["worktree"].as_str(), tree.to_str());
        }
        assert_eq!(node["writer_binding"]["worktree"].as_str(), tree.to_str());
        if base == "origin/main" {
            let checkpointed = node["new_worktree_base"].as_str().unwrap_or_default();
            assert_eq!(
                checkpointed.len(),
                40,
                "base was not checkpointed: {response}"
            );
        }
        if matches!(
            location,
            "branch-worktree" | "branch-separate-git-dir" | "branch-bare-linked"
        ) {
            assert!(
                !linked_invocation.join(".worktrees/writer-branch").exists(),
                "branch path was nested under the invoking linked checkout: {response}"
            );
        }
    }
    assert!(
        node["attempts"][0]["attempt_ref"].is_string(),
        "{location}: {response}; {}",
        String::from_utf8_lossy(&settled.launch.stderr.bytes)
    );
    // Admission is checked on every host. Native execution is also checked
    // when the sandbox probe succeeds (CI requires that probe on macOS).
    if !native_available {
        return Ok(());
    }
    assert_eq!(settled.exit(), 0, "{location}: {response}");
    assert_eq!(node["state"], "succeeded", "{location}: {response}");
    let stderr = String::from_utf8_lossy(&settled.launch.stderr.bytes);
    assert_eq!(
        stderr
            .lines()
            .filter(|line| line.starts_with("lane policy: "))
            .count(),
        1,
        "direct launch must report policy once: {stderr}"
    );
    for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
        assert_eq!(
            fs::read_to_string(tree.join(name))?,
            "edited by lane shell\n"
        );
    }
    cleanup.disarm();
    Ok(())
}

fn writer_cli_launches_from_worktree_root() -> Result {
    writer_cli_launches_from_cwd("worktree", "HEAD")
}

fn writer_cli_branch_binds_the_new_worktree() -> Result {
    writer_cli_launches_from_cwd("branch", "HEAD")
}

// Spec: docs/specs/run-launch.md#writer-binding
fn writer_cli_branch_with_remote_base_from_primary_checkout() -> Result {
    writer_cli_launches_from_cwd("branch", "origin/main")
}

// Spec: docs/specs/run-launch.md#writer-binding
fn writer_cli_branch_with_remote_base_from_linked_checkout() -> Result {
    writer_cli_launches_from_cwd("branch-worktree", "origin/main")
}

// Spec: docs/specs/supervisor.md#managed-writer-path-owner
fn writer_cli_branch_from_linked_checkout_uses_primary_layout() -> Result {
    writer_cli_launches_from_cwd("branch-worktree", "HEAD")
}

// Spec: docs/specs/run-git.md#project-layout-ownership
fn writer_cli_branch_from_separate_git_directory_uses_saved_primary() -> Result {
    writer_cli_launches_from_cwd("branch-separate-git-dir", "HEAD")
}

fn writer_cli_branch_from_bare_linked_checkout_uses_common_layout() -> Result {
    writer_cli_launches_from_cwd("branch-bare-linked", "HEAD")
}

fn writer_cli_launches_from_worktree_subdirectory() -> Result {
    writer_cli_launches_from_cwd("subdirectory", "HEAD")
}

fn writer_cli_launches_from_primary_checkout() -> Result {
    writer_cli_launches_from_cwd("primary", "HEAD")
}

fn remote_only_writer_cli_starts_at_remote_tip() -> Result {
    let rig = policy_codex_fixture()?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let remote = rig.root.join("remote.git");
    for args in [
        vec!["init", "--bare", remote.to_str().ok_or("remote")?],
        vec!["commit", "--allow-empty", "-qm", "base"],
        vec!["branch", "remote-only"],
        vec!["remote", "add", "origin", remote.to_str().ok_or("remote")?],
        vec!["push", "origin", "remote-only"],
    ] {
        let output = rig.execute(&git, &args, None)?;
        assert_eq!(code(&output), 0, "{args:?}: {output:?}");
    }
    let remote_tip = {
        let output = rig.execute(&git, &["rev-parse", "refs/heads/remote-only"], None)?;
        String::from_utf8(output.stdout.bytes)?.trim().to_owned()
    };
    for args in [
        vec!["branch", "-D", "remote-only"],
        vec!["update-ref", "-d", "refs/remotes/origin/remote-only"],
        vec![
            "config",
            "--replace-all",
            "remote.origin.fetch",
            "+refs/heads/elsewhere:refs/remotes/origin/elsewhere",
        ],
        vec!["commit", "--allow-empty", "-qm", "different local tip"],
    ] {
        let output = rig.execute(&git, &args, None)?;
        assert_eq!(code(&output), 0, "{args:?}: {output:?}");
    }
    let auth = br#"{"tokens":{"account_id":"fixture-one"}}"#;
    let key = provenant_providers::identity::codex_account(auth).ok_or("account key")?;
    support::register_account(&rig, "codex", "fixture", &key, &rig.root.join("codex"))
        .map_err(|e| format!("register account: {e}"))?;
    let args = [
        "task",
        "fixture uncatalogued refusal",
        "--model",
        "codex/uncatalogued-fixture-model",
        "--mode",
        "worktree-write",
        "--branch",
        "remote-only",
        "--base",
        "HEAD",
    ];
    let settled = rig
        .run_and_wait(&args, "30s")
        .map_err(|e| format!("run {args:?}: {e}"))?;
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&settled.launch.stdout.bytes),
        String::from_utf8_lossy(&settled.launch.stderr.bytes)
    );
    assert!(
        code(&settled.launch) != 0 || settled.exit() != 0,
        "the fixture provider should refuse the requested model"
    );
    let head = rig.execute(
        &git,
        &["-C", ".worktrees/remote-only", "rev-parse", "HEAD"],
        None,
    )?;
    assert_eq!(
        String::from_utf8(head.stdout.bytes)?.trim(),
        remote_tip,
        "writer must start at the remote branch tip"
    );
    let report = &settled.launch_value;
    assert_eq!(
        report["data"]["checkpoint"]["nodes"][0]["source_commit"],
        remote_tip
    );
    assert_eq!(
        report["data"]["checkpoint"]["nodes"][0]["new_worktree_base"], remote_tip,
        "recovery must retain the selected remote tip before provisioning"
    );
    // Spec: docs/specs/cli.md#warnings-are-typed-values -- under
    // --json warnings travel in the envelope, never on raw stderr, each with
    // its stable code and the source of the state that caused it.
    let warnings = settled.launch_value["warnings"]
        .as_array()
        .ok_or("launch envelope warnings")?;
    assert!(
        warnings.iter().all(|warning| warning["code"].is_string()),
        "every launch warning carries a code: {combined}"
    );
    assert!(
        warnings.iter().any(|warning| {
            warning["code"] == "BRANCH_BEHIND_BASE"
                && warning["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("ignoring --base"))
                && warning["source"]["layer"] == "detected"
                && warning["source"]["origin"].is_string()
        }),
        "no sourced BRANCH_BEHIND_BASE warning in the launch envelope: {combined}"
    );

    let args = vec![
        "run",
        "task",
        "remote writer",
        "--mode",
        "worktree-write",
        "--worktree",
        "unprovisioned",
        "--json",
    ];
    for _ in 0..2 {
        let output = rig
            .command(&args)
            .map_err(|e| format!("run {args:?}: {e}"))?;
        let combined = format!(
            "{} {}",
            String::from_utf8_lossy(&output.stdout.bytes),
            String::from_utf8_lossy(&output.stderr.bytes)
        );
        assert_ne!(code(&output), 0, "{args:?}: {combined}");
        assert!(!combined.contains("WRITER_UNKNOWN"), "{combined}");
        assert!(
            combined.contains("worktree")
                && (combined.contains("not found")
                    || combined.contains("missing")
                    || combined.contains("does not exist")),
            "{combined}"
        );
    }
    Ok(())
}

/// Medium: injected lifecycle ticks and real durable attempt settlement; no sleeps.
fn opencode_usage_limit_settlement_is_bounded() -> Result {
    use provenant_os::capture::{FrameDecoder, FrameEvent};
    use provenant_supervisor::machine::StopReason;

    // Prose about quota is not a provider refusal and must not stop a turn.
    let decoder = provenant_providers::opencode::OpenCode;
    assert_eq!(
        decoder.decode(br#"{"type":"text","sessionID":"ses_x","part":{"text":"free limit"}}"#)?,
        FrameEvent::Progress
    );
    for stdout in [
        include_bytes!("fixtures/providers/opencode/v2.2.0-free-limit.jsonl").as_slice(),
        include_bytes!("fixtures/providers/opencode/free-limit.jsonl").as_slice(),
        br#"{"type":"provider.quota","message":"Go usage limit exceeded"}"#.as_slice(),
    ] {
        assert!(matches!(
            decoder.decode(stdout)?,
            FrameEvent::Terminal | FrameEvent::ProtocolRejected
        ));
        let (_rig, terminal) = persisted_attempt_with(
            "opencode",
            "opencode/opencode/glm-5.3-flash-free",
            ("zen", "fixture-zen"),
            stdout,
            b"",
            143,
            PersistedAttemptOptions {
                stop_reason: Some(StopReason::PostTerminalCleanup),
                ..Default::default()
            },
        )?;
        assert!(
            matches!(
                terminal.state,
                provenant_run::AttemptState::Terminal {
                    outcome: provenant_run::Outcome::QuotaLimited,
                    ..
                }
            ),
            "{:?}",
            terminal.state
        );
    }
    Ok(())
}

/// Read provider session facts from its committed WAL through a graph node.
fn graph_opencode_observes_v2_wal_session() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    for custom_data_home in [false, true] {
        let mut rig = TestRig::new()?;
        let cleanup = rig.process_cleanup();
        // The lane's session store stays private whichever host data home is set.
        if custom_data_home {
            let path = rig.root.join("custom-data");
            rig.env
                .push(("XDG_DATA_HOME".into(), path.into_os_string()));
        }
        let bin = rig.root.join("provider/bin");
        fs::create_dir_all(&bin)?;
        rig.copy_executable(&std::env::current_exe()?, &bin.join("opencode"))?;
        register_opencode_plans(&rig)?;
        rig.env.retain(|(key, _)| key != "PATH");
        rig.env.push((
            "PATH".into(),
            format!("{}:/usr/bin:/bin", bin.display()).into(),
        ));
        let cases = [
            (
                "opencode-success",
                "reply OK",
                "succeeded",
                "opencode/opencode-go/glm-5.3-flash",
                "go",
            ),
            (
                "opencode-zen",
                "reply OK",
                "succeeded",
                "opencode/opencode/glm-5.3-flash-free",
                "zen",
            ),
            (
                "opencode-unavailable",
                "model unavailable",
                "model_unavailable",
                "opencode/opencode/uncatalogued-fixture-model",
                "zen",
            ),
            (
                "opencode-limit",
                "free limit",
                "quota_limited",
                "opencode/opencode-go/glm-5.3-flash",
                "go",
            ),
        ];
        // Finish both successful routes before cooling the Go pool. Each pair
        // uses independent accounts and shares one real graph submission/wait.
        for (index, batch) in cases.chunks(2).enumerate() {
            let document = rig.root.join(format!("opencode-batch-{index}.json"));
            let nodes: Vec<_> = batch
                .iter()
                .map(|(id, prompt, _, model, _)| {
                    json!({
                        "id":id, "prompt":prompt, "access":"read_only",
                        "route":{"adapter":"opencode", "model":model}
                    })
                })
                .collect();
            fs::write(
                &document,
                serde_json::to_vec(&json!({
                    "schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,
                    "graph_id":format!("opencode-batch-{index}"), "nodes":nodes
                }))?,
            )?;
            let settled =
                rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "5s")?;
            assert!(
                [0, 1, 5, 124].contains(&settled.exit()),
                "{:?}",
                settled.wait
            );
            assert!(
                settled.launch_value["error"].is_null(),
                "{}",
                settled.launch_value
            );
            if batch.iter().any(|case| case.2 == "model_unavailable") {
                assert!(
                    envelope_warns(&settled.launch_value, "not in the catalogue"),
                    "{}",
                    settled.launch_value
                );
            }
            for &(operation, _, expected, model, account) in batch {
                let node = settled.checkpoint["nodes"]
                    .as_array()
                    .ok_or("nodes")?
                    .iter()
                    .find(|node| node["id"] == operation)
                    .ok_or("provider node")?;
                let lane = provider_lane(&rig, node)?;
                assert_eq!(lane["state"], expected, "{lane}");
                assert_eq!(lane["account"], account, "{lane}");
                // Unlisted models must reach the provider exactly as requested.
                assert_eq!(lane["applied_route"]["model"], model, "{lane}");
                assert_eq!(lane["applied_route"]["account_label"], account, "{lane}");
                assert_eq!(lane["applied_route"]["account_key"], account, "{lane}");
                if expected == "succeeded" {
                    assert_eq!(lane["transcript"]["session"], "ses_x");
                    assert_eq!(lane["observed_route"]["model"], model);
                    assert_eq!(lane["observed_route"]["source"], "opencode_session");
                } else if expected == "quota_limited" {
                    assert!(
                        lane["reason"]
                            .as_str()
                            .is_some_and(|reason| reason.starts_with("provider quota exhausted; ")),
                        "{lane}"
                    );
                } else {
                    // The provider's own message is not projected; the typed
                    // outcome and its fixed sentence are.
                    assert_eq!(lane["state"], "model_unavailable", "{lane}");
                    assert_eq!(
                        lane["reason"],
                        "the model is unavailable; check the selected model or wait for capacity"
                    );
                    assert!(!lane["reason"].to_string().contains("misspelt"), "{lane}");
                }
            }
        }
        rig.assert_v1_root_untouched()?;
        cleanup.disarm();
    }
    Ok(())
}

/// Record the session in the lane's private store as OpenCode does. The process
/// exits without closing the connection, so the rows stay committed in the WAL
/// when the guardian's read-only connection opens.
fn write_opencode_session(args: &[String]) -> Result {
    let model = args
        .iter()
        .position(|arg| arg == "-m")
        .and_then(|position| args.get(position + 1))
        .ok_or("fixture model")?;
    let (provider, id) = model.split_once('/').ok_or("fixture model provider")?;
    let data =
        PathBuf::from(std::env::var_os("XDG_DATA_HOME").ok_or("XDG_DATA_HOME")?).join("opencode");
    fs::create_dir_all(&data)?;
    let db = rusqlite::Connection::open(data.join("opencode.db"))?;
    db.execute_batch(
        "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
        CREATE TABLE session_v2 (id TEXT PRIMARY KEY);
        INSERT INTO session_v2 VALUES ('ses_x');
        CREATE TABLE session_message (session_id TEXT, type TEXT, data TEXT);",
    )?;
    db.execute(
        "INSERT INTO session_message VALUES ('ses_x', 'assistant', ?1)",
        [serde_json::to_string(
            &json!({"model": {"providerID": provider, "id": id}, "finish": "stop"}),
        )?],
    )?;
    assert!(fs::metadata(data.join("opencode.db-wal"))?.len() > 0);
    std::mem::forget(db);
    Ok(())
}

fn claude_fixture() -> Result<TestRig> {
    let mut rig = TestRig::new()?;
    rig.env.push((
        "FIXTURE_API_KEY".into(),
        "ghp_abcdefghijklmnopqrstuvwxyz0123456789".into(),
    ));

    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("claude"))?;
    let account = rig.home.join(".claude-pro");
    fs::create_dir(&account)?;
    fs::write(
        account.join(".credentials.json"),
        br#"{"claudeAiOauth":{"accessToken":"fixture-expired-token","expiresAt":1}}"#,
    )?;
    rig.env.retain(|(k, _)| k != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    let registered = rig.command(&[
        "accounts",
        "register",
        "pro",
        "--adapter",
        "claude",
        "--directory",
        account.to_str().ok_or("account path")?,
        "--json",
    ])?;
    assert_eq!(
        code(&registered),
        0,
        "{}",
        String::from_utf8_lossy(&registered.stdout.bytes)
    );
    let listed = rig.command(&["accounts", "list", "--json"])?;
    let listed: Value = serde_json::from_slice(&listed.stdout.bytes)?;
    assert_eq!(
        listed["data"]["entries"]["claude-pro"]["label"],
        "pro",
        "{} config={}",
        listed,
        fs::read_to_string(rig.state.join("config.toml"))?
    );
    Ok(rig)
}

fn assert_no_secret_in_attempts(
    rig: &TestRig,
    expected_attempts: usize,
    secrets: &[&str],
) -> Result {
    assert!(expected_attempts > 0, "expected_attempts must be positive");
    let attempts_dir = rig.state.join("attempts");
    assert!(
        attempts_dir.is_dir(),
        "attempts dir missing: {}",
        attempts_dir.display()
    );
    let mut attempt_dirs = Vec::new();
    for entry in fs::read_dir(&attempts_dir)? {
        let dir = entry?.path();
        if dir.is_dir() {
            attempt_dirs.push(dir);
        }
    }
    assert!(
        attempt_dirs.len() >= expected_attempts,
        "expected at least {expected_attempts} attempt dirs, found {}",
        attempt_dirs.len()
    );
    let scan_bytes = |bytes: &[u8], label: &str| {
        for secret in secrets {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "secret leaked in {label}"
            );
        }
    };
    let required = [
        "launch.json",
        "process.json",
        "prompt.txt",
        "stdout.log",
        "stderr.log",
        "result.md",
        "settlement-evidence.json",
        "terminal-pending.json",
        "terminal-commit.json",
    ];
    for dir in attempt_dirs {
        for name in required {
            let path = dir.join(name);
            assert!(
                path.is_file(),
                "expected attempt record missing: {}",
                path.display()
            );
            let bytes = fs::read(&path)?;
            scan_bytes(&bytes, &path.display().to_string());
        }
        for entry in fs::read_dir(&dir)? {
            let path = entry?.path();
            if path.is_file() {
                let bytes = fs::read(&path)?;
                scan_bytes(&bytes, &path.display().to_string());
            }
        }
    }
    let db_path = rig.state.join("run.sqlite3");
    assert!(
        db_path.is_file(),
        "run database missing: {}",
        db_path.display()
    );
    let db = rusqlite::Connection::open(&db_path)?;
    let count: i64 = db.query_row("SELECT COUNT(*) FROM attempts", [], |row| row.get(0))?;
    assert!(
        count >= i64::try_from(expected_attempts)?,
        "expected at least {expected_attempts} attempt rows, found {count}"
    );
    for (table, column) in [
        ("attempts", "operation_record"),
        ("attempts", "record"),
        ("admission", "record"),
        ("settlement_receipts", "record"),
        ("events", "record"),
    ] {
        let sql = format!("SELECT {column} FROM {table} WHERE {column} IS NOT NULL");
        let mut stmt = db.prepare(&sql)?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let bytes: Vec<u8> = row.get(0)?;
            scan_bytes(&bytes, &format!("{table}.{column}"));
        }
    }
    Ok(())
}

fn claude_token_store_setup(rig: &TestRig, initial_token: &str, rotate_to: Option<&str>) -> Result {
    let expiry = u64::try_from(
        provenant_core::Clock::wall_now(&provenant_os::clock::SystemClock::new())?.unix_millis(),
    )?
    .saturating_add(3_600_000);
    let account = rig.home.join(".claude-pro");
    let creds = json!({
        "claudeAiOauth": {
            "accessToken": initial_token,
            "refreshToken": "fixture-refresh-sentinel-4286",
            "expiresAt": expiry
        }
    });
    fs::write(
        account.join(".credentials.json"),
        serde_json::to_vec(&creds)?,
    )?;
    if let Some(next_token) = rotate_to {
        fs::write(
            account.join(".fixture-rotate-after-attempt"),
            serde_json::to_vec(&json!({
                "attempts_dir": rig.state.join("attempts"),
                "access_token": next_token,
                "refresh_token": "fixture-refresh-sentinel-4286"
            }))?,
        )?;
    }
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[knobs]\n'lanes.access'='isolated'\n'lanes.sandbox'='on'\n"
    )?;
    Ok(())
}

fn attempt_lane_for_ref(rig: &TestRig, reference: &str) -> Result<Value> {
    let (_, attempt) = reference.split_once('/').ok_or("attempt reference")?;
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let identity =
        provenant_cli::fabric::Context::open(roots.clone(), &rig.home, &rig.project)?.identity;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = provenant_core::CancelToken::new();
    let call = provenant_run::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let context = provenant_run::ExecutionContext {
        state_root: roots.state,
        project_id: identity.project,
        actor_id: identity.inbox.actor,
        read_prompts: true,
    };
    let store = provenant_run::RunStore::open(&context, &call)?;
    let record = store.record(attempt.parse()?, &call)?;
    Ok(serde_json::to_value(provenant_cli::run::project_lane(
        &record,
        &[],
        rig.state.as_path(),
        None,
        false,
    ))?)
}

fn claude_pinned_reader_refused_at_start_succeeds_after_rereading_newer_token() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    claude_token_store_setup(
        &rig,
        "fixture-revoked-token-4286",
        Some("fixture-fresh-token-4286"),
    )?;
    let document = rig.root.join("refused-start-recovers.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "refused-start-recovers",
            "nodes": [{
                "id": "reader",
                "prompt": "reply OK",
                "access": "read_only",
                "route": {"adapter": "claude", "model": "claude-sonnet-5-5", "effort": "medium"},
                "attempt": {"account": "pro"}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "20s")?;
    assert_eq!(settled.exit(), 0, "{}", settled.checkpoint);
    let node = &settled.checkpoint["nodes"][0];
    assert_eq!(node["state"], "succeeded", "{node}");
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous_attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 1, "{node}");
    assert_eq!(attempts.len(), 1, "{node}");
    assert_eq!(previous[0]["stop"], "lane_token_refused", "{node}");
    let first = attempt_lane_for_ref(&rig, previous[0]["attempt_ref"].as_str().ok_or("ref 0")?)?;
    assert_eq!(first["cause"], "lane_token_refused", "{first}");
    let first_reason = first["reason"].as_str().unwrap_or("");
    assert!(first_reason.contains("refused at start"), "{first_reason}");
    assert!(!first_reason.contains("mid-run"), "{first_reason}");
    let second = attempt_lane_for_ref(&rig, attempts[0]["attempt_ref"].as_str().ok_or("ref 1")?)?;
    assert_eq!(second["state"], "succeeded", "{second}");
    assert_eq!(
        first["applied_route"]["model"], second["applied_route"]["model"],
        "{node}"
    );
    assert_eq!(
        first["applied_route"]["account_label"], second["applied_route"]["account_label"],
        "{node}"
    );
    assert_no_secret_in_attempts(
        &rig,
        2,
        &[
            "fixture-revoked-token-4286",
            "fixture-fresh-token-4286",
            "fixture-refresh-sentinel-4286",
        ],
    )?;
    cleanup.disarm();
    Ok(())
}

fn claude_pinned_reader_refused_at_start_without_newer_token_settles_once() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    claude_token_store_setup(&rig, "fixture-revoked-token-4286", None)?;
    let document = rig.root.join("refused-start-fails.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "refused-start-fails",
            "nodes": [{
                "id": "reader",
                "prompt": "reply OK",
                "access": "read_only",
                "route": {"adapter": "claude", "model": "claude-sonnet-5-5", "effort": "medium"},
                "attempt": {"account": "pro"}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "20s")?;
    assert_eq!(settled.exit(), 1, "{}", settled.checkpoint);
    let node = &settled.checkpoint["nodes"][0];
    assert_eq!(node["state"], "failed", "{node}");
    assert_eq!(node["advance_code"], "lane_token_refused", "{node}");
    let advance_note = node["advance_note"].as_str().unwrap_or("");
    assert!(advance_note.contains("refused at start"), "{advance_note}");
    assert!(!advance_note.contains("mid-run"), "{advance_note}");
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous_attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 1, "{node}");
    assert_eq!(attempts.len(), 1, "{node}");
    let first = attempt_lane_for_ref(&rig, previous[0]["attempt_ref"].as_str().ok_or("ref 0")?)?;
    let second = attempt_lane_for_ref(&rig, attempts[0]["attempt_ref"].as_str().ok_or("ref 1")?)?;
    assert_eq!(
        first["applied_route"]["model"], second["applied_route"]["model"],
        "{node}"
    );
    assert_eq!(
        first["applied_route"]["account_label"], second["applied_route"]["account_label"],
        "{node}"
    );
    for lane in [first, second] {
        assert_eq!(lane["cause"], "lane_token_refused", "{lane}");
        let reason = lane["reason"].as_str().unwrap_or("");
        assert!(reason.contains("refused at start"), "{reason}");
        assert!(!reason.contains("mid-run"), "{reason}");
    }
    assert_no_secret_in_attempts(
        &rig,
        2,
        &[
            "fixture-revoked-token-4286",
            "fixture-refresh-sentinel-4286",
        ],
    )?;
    cleanup.disarm();
    Ok(())
}

fn claude_writer_token_lost_after_work_keeps_handoff_path() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let committed = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&committed), 0, "{committed:?}");
    let added = rig.execute(
        &git,
        &[
            "worktree",
            "add",
            "-b",
            "lane/midrun-4286",
            ".worktrees/midrun-4286",
        ],
        None,
    )?;
    assert_eq!(code(&added), 0, "{added:?}");
    claude_token_store_setup(
        &rig,
        "fixture-midrun-token-4286",
        Some("fixture-fresh-token-4286"),
    )?;
    let document = rig.root.join("midrun-token-lost.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "midrun-token-lost",
            "nodes": [{
                "id": "writer",
                "prompt": "complete the task",
                "access": "worktree_write",
                "worktree": ".worktrees/midrun-4286",
                "route": {"adapter": "claude", "model": "claude-sonnet-5-5", "effort": "medium"},
                "attempt": {"account": "pro"}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "25s")?;
    assert_eq!(settled.exit(), 0, "{}", settled.checkpoint);
    let node = &settled.checkpoint["nodes"][0];
    assert_eq!(node["state"], "succeeded", "{node}");
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous_attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 1, "{node}");
    assert_eq!(attempts.len(), 1, "{node}");
    assert_eq!(previous[0]["stop"], "lane_token_lost", "{node}");
    let first = attempt_lane_for_ref(&rig, previous[0]["attempt_ref"].as_str().ok_or("ref 0")?)?;
    assert_eq!(first["cause"], "lane_token_lost", "{first}");
    let first_reason = first["reason"].as_str().unwrap_or("");
    assert!(
        first_reason.contains("revoked or expired mid-run"),
        "{first_reason}"
    );
    assert!(!first_reason.contains("refused at start"), "{first_reason}");
    let second = attempt_lane_for_ref(&rig, attempts[0]["attempt_ref"].as_str().ok_or("ref 1")?)?;
    assert_eq!(second["state"], "succeeded", "{second}");
    let second_prompt = fs::read_to_string(
        rig.state
            .join("attempts")
            .join(second["attempt_id"].as_str().ok_or("attempt id")?)
            .join("prompt.txt"),
    )?;
    assert!(
        second_prompt.contains("Finish remaining work"),
        "{second_prompt}"
    );
    assert_no_secret_in_attempts(
        &rig,
        2,
        &[
            "fixture-midrun-token-4286",
            "fixture-fresh-token-4286",
            "fixture-refresh-sentinel-4286",
        ],
    )?;
    cleanup.disarm();
    Ok(())
}

fn claude_unpinned_alias_single_member_pool_refused_at_start_retries_same_route() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    claude_token_store_setup(
        &rig,
        "fixture-revoked-token-4286",
        Some("fixture-fresh-token-4286"),
    )?;
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.routing.pools]\nsingle-claude = [{{ model = 'claude/claude-sonnet-5-5', effort = 'medium' }}]"
    )?;
    let document = rig.root.join("refused-start-alias.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "refused-start-alias",
            "nodes": [{
                "id": "reader",
                "prompt": "reply OK",
                "access": "read_only",
                "route": {"alias": "single-claude"}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "20s")?;
    assert_eq!(settled.exit(), 0, "{}", settled.checkpoint);
    let node = &settled.checkpoint["nodes"][0];
    assert_eq!(node["state"], "succeeded", "{node}");
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous_attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 1, "{node}");
    assert_eq!(attempts.len(), 1, "{node}");
    assert_eq!(previous[0]["stop"], "lane_token_refused", "{node}");
    let first = attempt_lane_for_ref(&rig, previous[0]["attempt_ref"].as_str().ok_or("ref 0")?)?;
    let second = attempt_lane_for_ref(&rig, attempts[0]["attempt_ref"].as_str().ok_or("ref 1")?)?;
    assert_eq!(first["cause"], "lane_token_refused", "{first}");
    assert_eq!(second["state"], "succeeded", "{second}");
    assert_eq!(attempts[0]["route"]["alias"], "single-claude", "{node}");
    assert!(attempts[0]["route"]["model"].is_null(), "{node}");
    assert!(attempts[0]["route"]["account"].is_null(), "{node}");
    assert_eq!(
        first["applied_route"]["model"], second["applied_route"]["model"],
        "{node}"
    );
    assert_eq!(
        first["applied_route"]["account_label"], second["applied_route"]["account_label"],
        "{node}"
    );
    assert_no_secret_in_attempts(
        &rig,
        2,
        &[
            "fixture-revoked-token-4286",
            "fixture-fresh-token-4286",
            "fixture-refresh-sentinel-4286",
        ],
    )?;
    cleanup.disarm();
    Ok(())
}

fn claude_writer_deadline_after_refusal_with_dirty_work_keeps_lane_token_lost() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let committed = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&committed), 0, "{committed:?}");
    let added = rig.execute(
        &git,
        &[
            "worktree",
            "add",
            "-b",
            "lane/deadline-dirty-4286",
            ".worktrees/deadline-dirty-4286",
        ],
        None,
    )?;
    assert_eq!(code(&added), 0, "{added:?}");
    claude_token_store_setup(&rig, "fixture-deadline-dirty-refusal-4286", None)?;
    let document = rig.root.join("deadline-dirty-refusal.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "deadline-dirty-refusal",
            "nodes": [{
                "id": "writer",
                "prompt": "complete the task",
                "access": "worktree_write",
                "worktree": ".worktrees/deadline-dirty-4286",
                "route": {"adapter": "claude", "model": "claude-sonnet-5-5", "effort": "medium"},
                "attempt": {"account": "pro", "provider_timeout": 2}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "25s")?;
    assert_eq!(settled.exit(), 1, "{}", settled.checkpoint);
    let node = &settled.checkpoint["nodes"][0];
    assert_eq!(node["state"], "failed", "{node}");
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous_attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 1, "{node}");
    assert_eq!(attempts.len(), 1, "{node}");
    assert_eq!(previous[0]["stop"], "lane_token_lost", "{node}");
    assert_eq!(attempts[0]["stop"], "lane_token_lost", "{node}");
    let first = attempt_lane_for_ref(&rig, previous[0]["attempt_ref"].as_str().ok_or("ref 0")?)?;
    let second = attempt_lane_for_ref(&rig, attempts[0]["attempt_ref"].as_str().ok_or("ref 1")?)?;
    for lane in [&first, &second] {
        assert_eq!(lane["state"], "timed_out", "{lane}");
        assert_eq!(lane["cause"], "lane_token_lost", "{lane}");
    }
    let second_prompt = fs::read_to_string(
        rig.state
            .join("attempts")
            .join(second["attempt_id"].as_str().ok_or("attempt id")?)
            .join("prompt.txt"),
    )?;
    assert!(
        second_prompt.contains("Continue the accepted brief in this worktree"),
        "{second_prompt}"
    );
    assert_eq!(
        fs::read_to_string(
            rig.project
                .join(".worktrees/deadline-dirty-4286/dirty-deadline.txt")
        )?,
        "dirty work before deadline\n"
    );
    assert_no_secret_in_attempts(
        &rig,
        2,
        &[
            "fixture-deadline-dirty-refusal-4286",
            "fixture-refresh-sentinel-4286",
        ],
    )?;
    cleanup.disarm();
    Ok(())
}

fn claude_alias_quota_and_refusal_after_retry_spent_excludes_model() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    claude_token_store_setup(&rig, "fixture-revoked-token-4286", None)?;
    fs::write(
        rig.home.join(".claude-pro/.fixture-rotate-after-attempt"),
        serde_json::to_vec(&json!({
            "attempts_dir": rig.state.join("attempts"),
            "after_tokens": [
                "fixture-refused-and-quota-token-4286",
                "fixture-fresh-token-4286"
            ],
            "refresh_token": "fixture-refresh-sentinel-4286"
        }))?,
    )?;
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.routing.pools]\ntwo-claude = [{{ model = 'claude/claude-sonnet-5-5', effort = 'medium' }}, {{ model = 'claude/claude-opus-5-5', effort = 'medium' }}]"
    )?;
    let document = rig.root.join("quota-refusal-alias.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "quota-refusal-alias",
            "nodes": [{
                "id": "reader",
                "prompt": "reply OK",
                "access": "read_only",
                "route": {"alias": "two-claude"}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "25s")?;
    assert_eq!(settled.exit(), 0, "{}", settled.checkpoint);
    let node = &settled.checkpoint["nodes"][0];
    assert_eq!(node["state"], "succeeded", "{node}");
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous_attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 2, "{node}");
    assert_eq!(attempts.len(), 1, "{node}");
    assert_eq!(previous[0]["stop"], "lane_token_refused", "{node}");
    let first = attempt_lane_for_ref(&rig, previous[0]["attempt_ref"].as_str().ok_or("ref 0")?)?;
    let second = attempt_lane_for_ref(&rig, previous[1]["attempt_ref"].as_str().ok_or("ref 1")?)?;
    let third = attempt_lane_for_ref(&rig, attempts[0]["attempt_ref"].as_str().ok_or("ref 2")?)?;
    assert_eq!(first["cause"], "lane_token_refused", "{first}");
    assert_eq!(second["state"], "quota_limited", "{second}");
    assert_eq!(second["cause"], "lane_token_lost", "{second}");
    assert_ne!(previous[1]["stop"], "lane_token_refused", "{node}");
    assert_eq!(third["state"], "succeeded", "{third}");
    assert_ne!(
        second["applied_route"]["model"], third["applied_route"]["model"],
        "{node}"
    );
    assert_no_secret_in_attempts(
        &rig,
        3,
        &[
            "fixture-revoked-token-4286",
            "fixture-refused-and-quota-token-4286",
            "fixture-fresh-token-4286",
            "fixture-refresh-sentinel-4286",
        ],
    )?;
    cleanup.disarm();
    Ok(())
}

fn host_native_preparation_uses_the_provider_contract() -> Result {
    use provenant_core::{AttemptId, Digest, OperationId};
    let rig = claude_fixture()?;
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.fabric.host_native.ci-fixer]\nkind = 'claude-agent'\nmodel = 'claude/claude-sonnet-5-5'\neffort = 'medium'\ndescription = 'Repair CI'\nprompt = 'Repair failing CI checks.'"
    )?;
    fs::write(
        rig.home.join(".claude-pro/.credentials.json"),
        serde_json::to_vec(
            &json!({"claudeAiOauth":{"accessToken":"credential-sentinel-2719-violet-fox","expiresAt":provenant_core::Clock::wall_now(&provenant_os::clock::SystemClock::new())?.unix_millis() + 3_600_000}}),
        )?,
    )?;
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let binding = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::new(rig.project.join(".git"))?,
    )?;
    let assets = rig.assets.clone();
    let mut host = provenant_run::HostLaunchContext::from_environment(
        &rig.state,
        &rig.project,
        provenant_os::git::resolve_git_executable(None)
            .ok_or("git")?
            .canonicalize()?,
    );
    // Provider resolution uses the captured host search path when this
    // handoff has no retained requester PATH. Command entries keep literal
    // lookup, while a missing host search path cannot fall through to ambient.
    host.executable_search_path = vec![rig.root.join("provider/bin")];
    let registry = provenant_cli::run::Registry {
        roots: Some(&roots),
        home: Some(&rig.home),
        cwd: Some(&rig.project),
        assets: Some(&assets),
        state_root: Some(&rig.state),
        project_id: Some(binding.project_id()),
        host: Some(&host),
        ..Default::default()
    };
    let attempt_id = AttemptId::from_bytes([1; 16]);
    let attempt = rig.state.join(format!("attempts/{attempt_id}"));
    let paths = provenant_run::LaunchPaths {
        attempt_id,
        operation_id: OperationId::parse("host-preparation")?,
        task_index: 0,
        lane_depth: 1,
        deadline_unix_ms: u64::MAX,
        scratch: attempt.join("scratch"),
        temporary: attempt.join("tmp"),
        temporary_alias: None,
        provider_state: attempt.join("provider-state"),
    };
    for path in [&paths.scratch, &paths.temporary, &paths.provider_state] {
        fs::create_dir_all(path)?;
    }
    let mut task: provenant_run::TaskRequest = serde_json::from_value(json!({
        "prompt_digest":provenant_records::CanonicalV1::file_digest(b"fixture host-native"),
        "route":{"kind":"adapter","provider":"host-native","name":"ci-fixer"}, "account":"pro", "authority_digest":Digest::from_bytes([4;32]), "provider_timeout_seconds":20, "delivery_id":null
    }))?;
    // The Claude token-pipe and redaction contract pinned below needs an
    // isolated, sandboxed lane: host access uses native login and carries no
    // secret input, and the token refresh only runs under a sandbox.
    task.profile
        .knobs
        .insert("lanes.access".into(), serde_json::json!("isolated"));
    task.profile
        .knob_sources
        .insert("lanes.access".into(), provenant_records::Layer::Launch);
    task.profile
        .knobs
        .insert("lanes.sandbox".into(), serde_json::json!("on"));
    task.profile
        .knob_sources
        .insert("lanes.sandbox".into(), provenant_records::Layer::Launch);
    let mut absent = task.clone();
    absent.route = provenant_run::RequestedRoute::Adapter {
        required_family: None,
        extra: Default::default(),
        provider: "host-native".into(),
        name: "absent".into(),
    };
    let error =
        provenant_run::Providers::prepare(&registry, &absent, "fixture host-native", &paths, None)
            .err()
            .ok_or("unconfigured host-native entry was accepted")?;
    assert!(error.to_string().contains("domains.fabric.host_native"));
    assert!(!error.to_string().contains("absent"));
    assert_eq!(
        error.fallback_outcome,
        Some(provenant_records::run::PreparationFailure::AdapterUnavailable)
    );
    assert_eq!(fs::read_dir(&paths.temporary)?.count(), 0);
    let mut unsupported = task.clone();
    unsupported.route = provenant_run::RequestedRoute::Adapter {
        required_family: None,
        extra: Default::default(),
        provider: "cursor".into(),
        name: "fixture".into(),
    };
    let error = provenant_run::Providers::prepare(&registry, &unsupported, "fixture", &paths, None)
        .err()
        .ok_or("unsupported named entry was accepted")?;
    assert_eq!(error.to_string(), "cursor has no named model-less entries");
    assert_eq!(fs::read_dir(&paths.temporary)?.count(), 0);
    unsupported.route = provenant_run::RequestedRoute::Adapter {
        required_family: None,
        extra: Default::default(),
        provider: "command".into(),
        name: "fixture".into(),
    };
    let error = provenant_run::Providers::prepare(&registry, &unsupported, "fixture", &paths, None)
        .err()
        .ok_or("unconfigured command was accepted")?;
    assert_eq!(
        error.to_string(),
        "command fixture is not configured in domains.fabric.commands"
    );
    assert_eq!(fs::read_dir(&paths.temporary)?.count(), 0);
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.routing.routes.receipt-fixture]\nmodel='claude/claude-sonnet-5-5'\neffort='medium'"
    )?;
    let mut named = task.clone();
    named.route = provenant_run::RequestedRoute::Named {
        required_family: None,
        extra: Default::default(),
        name: "receipt-fixture".into(),
        effort: None,
    };
    let named_launch = provenant_run::Providers::prepare(
        &registry,
        &named,
        "synthetic-prompt-secret-2719",
        &paths,
        None,
    )?;
    assert_eq!(
        named_launch.route.model.as_deref(),
        Some("claude/claude-sonnet-5-5")
    );
    assert_eq!(named_launch.route.effort.as_deref(), Some("medium"));
    assert_eq!(named_launch.route.source.as_deref(), Some("named_route"));
    assert_eq!(json!(named_launch.route.account_source), "pin");
    let receipt = serde_json::to_string(&named_launch.route)?;
    assert!(!receipt.contains("synthetic-prompt-secret-2719"));
    assert!(!receipt.contains("credential-sentinel-2719-violet-fox"));
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.routing.pools]\nsecret-fixture = [{{ model = 'claude/claude-sonnet-5-5', effort = 'medium' }}]"
    )?;
    let mut pooled = task.clone();
    pooled.route = provenant_run::RequestedRoute::Review {
        required_family: None,
        extra: Default::default(),
        name: "secret-fixture".into(),
        effort: None,
        excluded_families: vec![],
        preferred_families: vec![],
        distinct_families: false,
        require_distinct: false,
    };
    let pool_launch = provenant_run::Providers::prepare(
        &registry,
        &pooled,
        "prompt-sentinel-2719-indigo-owl",
        &paths,
        None,
    )?;
    assert_eq!(pool_launch.route.source.as_deref(), Some("pool"));
    assert_eq!(
        serde_json::to_value(&pool_launch.route)?["pool_selection"]["pool"],
        "secret-fixture"
    );
    assert!(
        String::from_utf8_lossy(&pool_launch.stdin).contains("prompt-sentinel-2719-indigo-owl")
    );
    assert!(pool_launch.secret_input.is_some());
    let receipt = serde_json::to_string(&pool_launch.route)?;
    assert!(!receipt.contains("prompt-sentinel-2719-indigo-owl"));
    assert!(!receipt.contains("credential-sentinel-2719-violet-fox"));
    named.account = None;
    let automatic = provenant_run::Providers::prepare(
        &registry,
        &named,
        "synthetic-prompt-secret-2719",
        &paths,
        None,
    )?;
    assert_eq!(json!(automatic.route.account_source), "automatic");
    let launch =
        provenant_run::Providers::prepare(&registry, &task, "fixture host-native", &paths, None)?;
    assert_eq!(launch.route.provider.as_deref(), Some("claude"));
    assert_eq!(
        launch.route.model.as_deref(),
        Some("claude/claude-sonnet-5-5")
    );
    assert_eq!(launch.route.effort.as_deref(), Some("medium"));
    assert_eq!(launch.route.host_native.as_deref(), Some("ci-fixer"));
    let argument = |flag| {
        launch
            .argv
            .windows(2)
            .find(|pair| pair[0] == flag)
            .map(|pair| &pair[1])
    };
    assert_eq!(
        argument("--agent").and_then(|value| value.to_str()),
        Some("ci-fixer")
    );
    let definition: Value = serde_json::from_str(
        argument("--agents")
            .and_then(|value| value.to_str())
            .ok_or("agents")?,
    )?;
    assert_eq!(
        definition["ci-fixer"]["prompt"],
        "Repair failing CI checks."
    );
    assert!(String::from_utf8(launch.stdin)?.contains("fixture host-native"));
    assert!(launch.secret_input.is_some());
    assert!(launch.confinement.is_some());

    Ok(())
}

fn claude_dispatch(host_native: bool, pool: bool) -> Result {
    let rig = claude_fixture()?;
    // Open-network Claude dispatch must not require a Rust installation.
    assert!(!rig.home.join(".cargo").exists());
    assert!(!rig.home.join(".rustup").exists());
    let cleanup = rig.process_cleanup();
    // The fake account refresh and private-prompt contract below depend on
    // isolated, sandboxed preparation; host access uses the native login.
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[knobs]\n'lanes.access'='isolated'\n'lanes.sandbox'='on'\n"
    )?;
    let account = rig.home.join(".claude-pro");
    if host_native {
        writeln!(
            OpenOptions::new()
                .append(true)
                .open(rig.state.join("config.toml"))?,
            "\n[domains.fabric.host_native.ci-fixer]\nkind = 'claude-agent'\nmodel = 'claude/claude-sonnet-5-5'\neffort = 'medium'\ndescription = 'Repair CI'\nprompt = 'Repair failing CI checks.'"
        )?;
    } else if pool {
        writeln!(
            OpenOptions::new()
                .append(true)
                .open(rig.state.join("config.toml"))?,
            "\n[domains.routing.pools]\nsecret-fixture = [{{ model = 'claude/claude-sonnet-5-5', effort = 'medium' }}]"
        )?;
    }
    let graph_route = if pool {
        json!({"alias":"secret-fixture"})
    } else if host_native {
        json!({"adapter":"host-native","name":"ci-fixer"})
    } else {
        json!({"adapter":"claude","model":"claude-sonnet-5-5","effort":"medium"})
    };
    let mut node = json!({
        "id":"provider", "prompt":if host_native { "fixture host-native" } else if pool { "prompt-sentinel-2719-indigo-owl" } else { "reply OK" },
        "access":"read_only", "attempt":{"account":"pro"}
    });
    if host_native {
        node["routes"] = json!([
            graph_route,
            {"adapter":"claude","model":"claude-sonnet-5-5","effort":"medium"}
        ]);
    } else {
        node["route"] = graph_route;
    }
    let lane = run_graph_provider(&rig, "fixture-claude", node)?;
    if !cfg!(target_os = "macos") {
        assert_eq!(lane["state"], "rejected", "{lane}");
        assert_eq!(lane["settlement_class"], "pre_launch_refusal", "{lane}");
        assert_eq!(lane["cause"], "unsupported_platform", "{lane}");
        assert!(lane["started_at"].is_null(), "{lane}");
        assert!(lane["applied_route"].is_null(), "{lane}");
        assert!(account.join("refreshed").exists());
        rig.assert_v1_root_untouched()?;
        cleanup.disarm();
        return Ok(());
    }
    assert_eq!(lane["state"], "succeeded", "{lane}");
    assert_eq!(lane["account"], "pro");
    if pool {
        assert_eq!(lane["requested_route"]["kind"], "named");
        assert_eq!(
            lane["applied_route"]["pool_selection"]["pool"],
            "secret-fixture"
        );
        let receipt = serde_json::to_string(&lane["applied_route"])?;
        assert!(!receipt.contains("prompt-sentinel-2719-indigo-owl"));
        assert!(!receipt.contains("credential-sentinel-2719-violet-fox"));
    }
    assert_eq!(lane["observed_route"]["model"], "claude/claude-sonnet-5-5");
    if host_native {
        assert_eq!(lane["requested_route"]["provider"], "host-native");
        assert_eq!(lane["applied_route"]["host_native"], "ci-fixer");
        assert_eq!(
            lane["applied_route"]["source"],
            "domains.fabric.host_native.ci-fixer"
        );
    }
    assert!(account.join("refreshed").exists());
    let attempt = rig
        .state
        .join("attempts")
        .join(lane["attempt_id"].as_str().ok_or("attempt")?);
    if pool {
        // The sentinel does reach the attempt, so its absence below is evidence.
        assert!(
            fs::read_to_string(attempt.join("prompt.txt"))?
                .contains("prompt-sentinel-2719-indigo-owl")
        );
        // Every launched attempt writes these, so a missing one fails the
        // test rather than hiding a leak. prompt.txt holds the prompt by design.
        for name in [
            "launch.json",
            "process.json",
            "terminal-commit.json",
            "result.md",
        ] {
            let artifact = fs::read_to_string(attempt.join(name))?;
            assert!(
                !artifact.contains("prompt-sentinel-2719-indigo-owl"),
                "{name}"
            );
            assert!(
                !artifact.contains("credential-sentinel-2719-violet-fox"),
                "{name}"
            );
        }
    }
    let authority: Value =
        serde_json::from_slice(&fs::read(attempt.join("credential-authority.json"))?)?;
    assert_eq!(authority["actor"], lane["attempt_id"]);
    assert_eq!(
        authority["source"]["path"],
        account.join(".credentials.json").to_str().ok_or("source")?
    );
    assert_eq!(authority["purpose"], "lane dispatch");
    for name in [
        "launch.json",
        "attempt.json",
        "stdout.log",
        "stderr.log",
        "credential-authority.json",
    ] {
        if let Ok(bytes) = fs::read(attempt.join(name)) {
            assert!(
                !String::from_utf8_lossy(&bytes).contains("credential-sentinel-2719-violet-fox")
            );
        }
    }
    rig.assert_v1_root_untouched()?;
    cleanup.disarm();
    Ok(())
}

/// Whether graph fixtures can launch confined providers here.
fn graph_fixture_available() -> Result<bool> {
    if !cfg!(target_os = "macos") {
        provenant_test_support::skip_sandbox_dependent_test(
            "graph fixture skipped: native confinement requires macOS",
        )?;
        return Ok(false);
    }
    let executor = provenant_os::exec::SystemExecutor::new(1)?;
    let cancel = provenant_core::CancelToken::new();
    if let Err(error) = provenant_confinement::permissions::system_backend(
        &provenant_confinement::permissions::BackendContext {
            executor: &executor,
            cancel: &cancel,
            #[cfg(target_os = "macos")]
            env: &[],
        },
    ) {
        provenant_test_support::skip_sandbox_dependent_test(format!(
            "graph fixture skipped: {error}"
        ))?;
        return Ok(false);
    }
    Ok(true)
}

fn simultaneous_first_launches_pass_cutover_guard() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let _cleanup = rig.process_cleanup();
    fs::write(
        rig.home.join(".claude-pro/.credentials.json"),
        br#"{"claudeAiOauth":{"accessToken":"credential-sentinel-2719-violet-fox","expiresAt":4102444800000}}"#,
    )?;
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.routing.pools]\njunior = [{{ model = 'claude/claude-sonnet-5-5', effort = 'medium' }}]"
    )?;
    let binary = option_env!("CARGO_BIN_EXE_provenant").ok_or("binary")?;
    let mut children = Vec::new();
    for index in 0..4 {
        children.push(
            std::process::Command::new(binary)
                .current_dir(&rig.project)
                .env_clear()
                .envs(rig.env.iter().cloned())
                .arg("--state-dir")
                .arg(&rig.state)
                .args([
                    "run",
                    "task",
                    &format!("parallel fixture {index}"),
                    "--route",
                    "junior",
                    "--json",
                ])
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn()?,
        );
    }
    let mut attempts = Vec::new();
    for child in children {
        let output = child.wait_with_output()?;
        let text = format!(
            "{} {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!text.contains("UPGRADE_DRAIN_REQUIRED"), "{text}");
        assert!(output.status.success(), "{text}");
        let result: Value = serde_json::from_slice(&output.stdout)?;
        let graph = result["data"]["checkpoint"]["graph_id"]
            .as_str()
            .ok_or_else(|| format!("launch named no graph: {result}"))?;
        let node = result["data"]["checkpoint"]["nodes"][0]["id"]
            .as_str()
            .ok_or_else(|| format!("launch named no node: {result}"))?;
        attempts.push((graph.to_owned(), node.to_owned()));
    }

    // These attempts run on this host, so their wait only observes: recovery
    // is for terminal *remote* attempts, whose peer owns the settlement. One
    // explicit host tick drives the graph settlement owner for every local run.
    for (graph, node) in &attempts {
        let target = format!("{graph}/{node}#1");
        let waited = rig.command(&["wait", &target, "--timeout", "30s", "--json"])?;
        assert_eq!(code(&waited), 0, "{target}: {waited:?}");
    }
    let tick = rig.command(&["tick", "--json"])?;
    assert_eq!(code(&tick), 0, "graph settlement tick: {tick:?}");

    for (graph, _) in &attempts {
        let checkpoint = rig.checkpoint(graph)?;
        let node = checkpoint["nodes"]
            .as_array()
            .and_then(|nodes| nodes.first())
            .ok_or_else(|| format!("{graph}: graph node missing after tick: {checkpoint}"))?;
        assert_eq!(node["state"], "succeeded", "{graph}: {checkpoint}");
    }
    Ok(())
}

fn writer_registry_fixture() -> Result<TestRig> {
    let rig = policy_codex_fixture()?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n[domains.routing.pools]\njunior=[{model='codex/gpt-6-luna',effort='low'}]\n",
    )?;
    let seeded = provenant_os::fixture::git_command()
        .current_dir(&rig.project)
        .args(["commit", "--allow-empty", "-qm", "base"])
        .output()?;
    assert!(seeded.status.success(), "{seeded:?}");
    Ok(rig)
}

fn writer_fixture_diagnostics(rig: &TestRig) -> String {
    let mut notes = String::new();
    if let Ok(entries) = fs::read_dir(
        rig.project
            .join(".worktrees/shared-writer/.fixture-shared-barrier"),
    ) {
        notes.push_str(&format!(
            "markers: {:?}\n",
            entries
                .take(8)
                .flatten()
                .map(|entry| entry.file_name())
                .collect::<Vec<_>>()
        ));
    }
    if let Ok(entries) = fs::read_dir(rig.state.join("attempts")) {
        for entry in entries.take(8).flatten() {
            for name in [
                "terminal-pending.json",
                "terminal-effects.json",
                "result.md",
                "stderr.log",
            ] {
                if let Ok(bytes) = fs::read(entry.path().join(name)) {
                    let summary = if name == "terminal-pending.json" {
                        serde_json::from_slice::<Value>(&bytes).ok().map(|value| {
                            json!({
                                "state":value["state"], "outcome":value["outcome"],
                                "reason":value["reason"], "cause":value["cause"]
                            })
                            .to_string()
                        })
                    } else {
                        None
                    };
                    let text =
                        summary.unwrap_or_else(|| String::from_utf8_lossy(&bytes).into_owned());
                    notes.push_str(&format!(
                        "{} {name}: {}\n",
                        entry.file_name().to_string_lossy(),
                        text.chars().take(4096).collect::<String>()
                    ));
                }
            }
        }
    }
    notes
}

// Spec: docs/specs/run-launch.md#admission-and-custody
/// Two related graph lanes hold one checkout at once, then commit separate
/// paths from private Git views. One history publishes; the divergent sibling
/// is merged by the host and published, so neither replaces the other.
fn shared_worktree_writers_commit_disjoint_paths() -> Result {
    shared_worktree_writers_case(false)
}

fn shared_worktree_writers_keep_sibling_edits_uncommitted() -> Result {
    shared_worktree_writers_case(true)
}

fn shared_worktree_writers_case(dirty_after_commit: bool) -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = writer_registry_fixture()?;
    let _cleanup = rig.process_cleanup();
    let account = rig.root.join("codex");
    let key = provenant_providers::identity::codex_account(&fs::read(account.join("auth.json"))?)
        .ok_or("fixture account key")?;
    support::register_account(&rig, "codex", "fixture", &key, &account)?;
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[knobs]\n'lanes.max_concurrency'=2\n'lanes.sandbox'='on'"
    )?;

    let git = provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?;
    fs::write(rig.project.join("first-owned.txt"), "base first\n")?;
    fs::write(rig.project.join("second-owned.txt"), "base second\n")?;
    fs::write(rig.project.join(".gitignore"), ".fixture-shared-barrier/\n")?;
    let base = rig.execute(
        &git,
        &[
            "add",
            "--",
            "first-owned.txt",
            "second-owned.txt",
            ".gitignore",
        ],
        None,
    )?;
    assert_eq!(code(&base), 0, "{base:?}");
    let base = rig.execute(&git, &["commit", "-qm", "shared writer base"], None)?;
    assert_eq!(code(&base), 0, "{base:?}");
    let base_tip = rig.execute(&git, &["rev-parse", "HEAD"], None)?;
    assert_eq!(code(&base_tip), 0, "{base_tip:?}");
    let base_tip = String::from_utf8(base_tip.stdout.bytes)?.trim().to_owned();

    let worktree = rig.project.join(".worktrees/shared-writer");
    let added = rig.execute(
        &git,
        &[
            "worktree",
            "add",
            "-qb",
            "shared-writer",
            worktree.to_str().ok_or("worktree path")?,
        ],
        None,
    )?;
    assert_eq!(code(&added), 0, "{added:?}");
    let barrier = worktree.join(".fixture-shared-barrier");
    fs::create_dir_all(&barrier)?;

    let document = rig.root.join("shared-worktree-writers.json");
    let barrier_text = barrier.to_str().ok_or("barrier path")?;
    let first_prompt = if dirty_after_commit {
        format!(
            "fixture shared worktree writer first\nSHARED_WORKTREE_BARRIER: {barrier_text}\nSHARED_WORKTREE_DIRTY_AFTER_COMMIT"
        )
    } else {
        format!("fixture shared worktree writer first\nSHARED_WORKTREE_BARRIER: {barrier_text}")
    };
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "shared-worktree-writers",
            "nodes": [
                {
                    "id": "first",
                    "prompt": first_prompt,
                    "access": "worktree_write",
                    "worktree": worktree,
                    "write_scope": ["first-owned.txt"],
                    "route": {"adapter": "codex", "model": "gpt-6-luna", "effort": "low"}
                },
                {
                    "id": "second",
                    "prompt": format!("fixture shared worktree writer second\nSHARED_WORKTREE_BARRIER: {barrier_text}"),
                    "access": "worktree_write",
                    "worktree": worktree,
                    "write_scope": ["second-owned.txt"],
                    "route": {"adapter": "codex", "model": "gpt-6-luna", "effort": "low"}
                }
            ]
        }))?,
    )?;

    let settled = rig
        .run_and_wait(
            &["--file", document.to_str().ok_or("graph document")?],
            "40s",
        )
        .map_err(|error| format!("{error}; {}", writer_fixture_diagnostics(&rig)))?;
    let checkpoint = &settled.checkpoint;
    let nodes = checkpoint["nodes"].as_array().ok_or("graph nodes")?;
    assert_eq!(nodes.len(), 2, "{checkpoint}");
    for node in nodes {
        assert!(node["attempts"][0]["attempt_ref"].is_string(), "{node}");
    }
    for marker in [
        "first-ready",
        "second-ready",
        "first-staged",
        "second-staged",
        "first-committed",
        "second-committed",
    ] {
        assert!(
            barrier.join(marker).is_file(),
            "provider did not reach {marker}: {}",
            writer_fixture_diagnostics(&rig)
        );
    }

    // Both lanes ran concurrently from the same tip. The first publication is
    // a compare-and-swap of the host branch; the second diverges and the host
    // merges it, so both lanes' histories land without either replacing the
    // other.
    if dirty_after_commit {
        let second = nodes
            .iter()
            .find(|node| node["id"] == "second")
            .ok_or("second shared-worktree writer")?;
        assert_eq!(second["state"], "failed", "{checkpoint}");
        assert_eq!(second["attempts"][0]["stop"], "uncommitted", "{checkpoint}");
        let attempt_ref = second["attempts"][0]["attempt_ref"]
            .as_str()
            .ok_or("second attempt reference")?;
        let attempt = attempt_ref.rsplit('/').next().ok_or("second attempt id")?;
        let terminal: Value = serde_json::from_slice(&fs::read(
            rig.state
                .join("attempts")
                .join(attempt)
                .join("terminal-pending.json"),
        )?)?;
        assert!(
            terminal["state"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("first-owned.txt")),
            "sibling's post-commit edit was not retained as uncommitted: {terminal}"
        );
        assert_eq!(
            fs::read_to_string(worktree.join("first-owned.txt"))?,
            "first lane late uncommitted edit\n"
        );
    } else {
        let succeeded = nodes
            .iter()
            .filter(|node| node["state"] == "succeeded")
            .count();
        assert_eq!(
            succeeded,
            2,
            "{checkpoint}; {}",
            writer_fixture_diagnostics(&rig)
        );
    }
    for entry in fs::read_dir(rig.state.join("attempts"))?.flatten() {
        let Ok(bytes) = fs::read(entry.path().join("terminal-pending.json")) else {
            continue;
        };
        let record: Value = serde_json::from_slice(&bytes)?;
        assert!(
            !record["state"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("retained in the attempt's private Git")),
            "a divergent lane was retained instead of merged: {record}"
        );
    }

    let worktree_arg = worktree.to_str().ok_or("worktree path")?;
    let tree_files = rig.execute(
        &git,
        &["-C", worktree_arg, "ls-tree", "-r", "--name-only", "HEAD"],
        None,
    )?;
    assert_eq!(code(&tree_files), 0, "{tree_files:?}");
    let tree_files = String::from_utf8(tree_files.stdout.bytes)?;
    for path in ["first-owned.txt", "second-owned.txt"] {
        assert!(
            tree_files.contains(path),
            "published tree lacks {path}: {tree_files}"
        );
    }
    for (path, expected) in [
        ("first-owned.txt", "first lane change"),
        ("second-owned.txt", "second lane change"),
    ] {
        let content = rig.execute(
            &git,
            &["-C", worktree_arg, "show", &format!("HEAD:{path}")],
            None,
        )?;
        assert_eq!(code(&content), 0, "{content:?}");
        assert_eq!(
            String::from_utf8(content.stdout.bytes)?.trim(),
            expected,
            "the host merge lost {path}"
        );
    }
    let parents = rig.execute(
        &git,
        &[
            "-C",
            worktree_arg,
            "rev-list",
            "--parents",
            "-n",
            "1",
            "HEAD",
        ],
        None,
    )?;
    assert_eq!(code(&parents), 0, "{parents:?}");
    assert_eq!(
        String::from_utf8(parents.stdout.bytes)?
            .split_whitespace()
            .count(),
        3,
        "the published tip is not a two-parent host merge"
    );
    let base_is_ancestor = rig.execute(
        &git,
        &[
            "-C",
            worktree_arg,
            "merge-base",
            "--is-ancestor",
            &base_tip,
            "HEAD",
        ],
        None,
    )?;
    assert_eq!(code(&base_is_ancestor), 0, "{base_is_ancestor:?}");
    Ok(())
}

// Spec: docs/specs/run.md#writer-pin-and-re-pin
fn dirty_writer_mode_launches_direct_graph(mode: &str) -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = writer_registry_fixture()?;
    let _cleanup = rig.process_cleanup();
    fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[gc]\nfree_floor='1B'\n[knobs]\n'lanes.writer_dirty'='{mode}'\n[domains.routing.pools]\njunior=[{{model='codex/gpt-6-luna',effort='low'}}]\n"
        ),
    )?;
    let made = rig.command(&[
        "worktree",
        "create",
        "dirty-lane",
        "--base",
        "HEAD",
        "--json",
    ])?;
    assert_eq!(code(&made), 0, "{made:?}");
    let tree = rig.project.join(".worktrees/dirty-lane");
    fs::write(tree.join("retained.txt"), "draft")?;
    let git_head = || -> Result<String> {
        let result = provenant_os::fixture::git_command()
            .current_dir(&tree)
            .args(["rev-parse", "HEAD"])
            .output()?;
        assert!(result.status.success());
        Ok(String::from_utf8(result.stdout)?.trim().to_owned())
    };
    let before = git_head()?;
    let lane = run_graph_provider_with_wait(
        &rig,
        &format!("dirty-{}", mode.replace('_', "-")),
        json!({
            "id":"writer", "prompt":"fixture writer", "access":"worktree_write", "worktree":tree,
            "route":{"alias":"junior"}
        }),
        "30s",
    )?;
    assert!(!lane["started_at"].is_null(), "{lane}");
    let after = git_head()?;
    if mode == "wip_commit" {
        assert_ne!(before, after);
    } else {
        assert_eq!(before, after);
    }
    assert_eq!(fs::read_to_string(tree.join("retained.txt"))?, "draft");
    Ok(())
}

fn continue_in_place_launches_direct_writer_graph() -> Result {
    dirty_writer_mode_launches_direct_graph("continue_in_place")
}

fn wip_commit_launches_direct_writer_graph() -> Result {
    dirty_writer_mode_launches_direct_graph("wip_commit")
}

// Spec: docs/specs/run.md#writer-pin-and-re-pin
fn unheld_dirty_tree_adoption_warns_with_commit() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = writer_registry_fixture()?;
    let _cleanup = rig.process_cleanup();
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n[domains.routing.pools]\njunior=[{model='codex/gpt-6-luna',effort='low'}]\n",
    )?;
    let made = rig.command(&[
        "worktree",
        "create",
        "dirty-lane",
        "--base",
        "HEAD",
        "--json",
    ])?;
    assert_eq!(code(&made), 0, "{made:?}");
    let tree = rig.project.join(".worktrees/dirty-lane");
    fs::write(tree.join("retained.txt"), "draft")?;
    let git_head = || -> Result<String> {
        let result = provenant_os::fixture::git_command()
            .current_dir(&tree)
            .args(["rev-parse", "HEAD"])
            .output()?;
        assert!(result.status.success());
        Ok(String::from_utf8(result.stdout)?.trim().to_owned())
    };
    let before = git_head()?;
    let graph = rig.root.join("dirty-adoption.json");
    fs::write(
        &graph,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "dirty-adoption",
            "nodes": [{
                "id": "writer", "prompt": "fixture writer", "access": "worktree_write",
                "worktree": tree, "route": {"alias": "junior"}
            }]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", graph.to_str().ok_or("graph")?], "30s")?;
    assert!(
        settled.launch_value["error"].is_null(),
        "{}",
        settled.launch_value
    );
    let after = git_head()?;
    assert_ne!(
        before, after,
        "the unheld tree must be adopted as a WIP commit"
    );
    assert_eq!(fs::read_to_string(tree.join("retained.txt"))?, "draft");
    let warning = settled.launch_value["warnings"]
        .as_array()
        .and_then(|warnings| {
            warnings
                .iter()
                .find(|warning| warning["code"] == "WORKTREE_ADOPTED_DIRTY")
        })
        .ok_or("missing WORKTREE_ADOPTED_DIRTY warning")?;
    assert!(
        warning["message"]
            .as_str()
            .is_some_and(|message| message.contains(after.as_str()) && message.contains("WIP")),
        "the warning must name the WIP commit: {warning}"
    );
    Ok(())
}

/// Distinct branch launches start directly without repository-wide waiting.
fn distinct_branch_writer_launches_start_without_shared_waits() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = writer_registry_fixture()?;
    let _cleanup = rig.process_cleanup();
    let binary = option_env!("CARGO_BIN_EXE_provenant").ok_or("binary")?;
    let barrier = std::sync::Barrier::new(2);
    let live = rig.root.join("distinct-branch-live");
    fs::create_dir_all(&live)?;
    let live_path = live.to_str().ok_or("live barrier path")?;
    std::thread::scope(|scope| -> Result {
        let mut launches = Vec::new();
        for index in 0..2 {
            let barrier = &barrier;
            let rig = &rig;
            launches.push(scope.spawn(move || {
                barrier.wait();
                let prompt = format!(
                    "fixture distinct branch writer\nSHARED_WORKTREE_BARRIER: {live_path}\nDISTINCT_BRANCH_WRITER: {index}"
                );
                std::process::Command::new(binary)
                    .current_dir(&rig.project)
                    .env_clear()
                    .envs(rig.env.iter().cloned())
                    .arg("--state-dir")
                    .arg(&rig.state)
                    .args([
                        "run",
                        "task",
                        &prompt,
                        "--route",
                        "junior",
                        "--mode",
                        "worktree-write",
                        "--branch",
                        &format!("parallel-{index}"),
                        "--base",
                        "HEAD",
                        "--json",
                    ])
                    .output()
            }));
        }
        let mut graph_ids = Vec::new();
        for launch in launches {
            let output = launch.join().map_err(|_| "launch thread panicked")??;
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            let response: Value = serde_json::from_slice(&output.stdout)?;
            let node = &response["data"]["checkpoint"]["nodes"][0];
            assert!(
                node["attempts"][0]["attempt_ref"].is_string(),
                "distinct branch launch must start without a shared-repository retry: {response}; {}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert_eq!(node["launch_retry"], Value::Null, "{response}");
            graph_ids.push((
                response["data"]["checkpoint"]["graph_id"]
                    .as_str()
                    .ok_or("graph id")?
                    .to_owned(),
                node["id"].as_str().ok_or("node id")?.to_owned(),
            ));
        }
        for index in 0..2 {
            await_fixture_marker(&live.join(format!("{index}-ready")))?;
        }
        // Every provider now holds its distinct worktree lease at once.
        fs::write(live.join("release"), b"release")?;
        // Local attempt completion is observed separately from graph advancement.
        // Drive the host settlement owner after both attempts finish, instead of
        // depending on a scheduled tick racing the graph wait.
        for (graph, node) in &graph_ids {
            let target = format!("{graph}/{node}#1");
            let waited = rig.command(&["wait", &target, "--timeout", "30s", "--json"])?;
            assert_eq!(code(&waited), 0, "{target}: {waited:?}");
        }
        let tick = rig.command(&["tick", "--json"])?;
        assert_eq!(code(&tick), 0, "graph settlement tick: {tick:?}");
        for (graph, _) in graph_ids {
            let waited = rig.command(&["wait", &graph, "--timeout", "30s", "--json"])?;
            assert_eq!(
                code(&waited),
                0,
                "{graph}: {}",
                writer_fixture_diagnostics(&rig)
            );
        }
        Ok(())
    })?;
    Ok(())
}

/// A failed binding remains visible while an independent node is pending.
fn pending_graph_reports_pre_attempt_writer_failure() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    for wait in [false, true] {
        let rig = writer_registry_fixture()?;
        let _cleanup = rig.process_cleanup();
        let key = provenant_providers::identity::codex_account(
            br#"{"tokens":{"account_id":"fixture-one"}}"#,
        )
        .ok_or("account")?;
        support::register_account(&rig, "codex", "fixture", &key, &rig.root.join("codex"))?;
        let document = rig.root.join("mixed.json");
        fs::write(
            &document,
            serde_json::to_vec(
                &json!({"schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":"mixed-failure","nodes":[
                    {"id":"writer","prompt":"write code","access":"worktree_write","worktree":rig.project.join(".worktrees/missing"),"write_scope":["."],"route":{"adapter":"codex","model":"gpt-6-luna"}},
                    {"id":"slow","prompt":"fixture slow registry","access":"read_only","route":{"adapter":"codex","model":"gpt-6-luna"}}
                ]}),
            )?,
        )?;
        let doc = document.to_str().ok_or("document")?;
        let (_, response) = rig.launch(&["--file", doc])?;
        if wait {
            // The independent node keeps the graph unsettled for a waiter too.
            let waited = rig.command(&["wait", "mixed-failure", "--timeout", "1s", "--json"])?;
            assert_ne!(code(&waited), 0, "{waited:?}");
        }
        // Composite launches return an accepted handle while the graph runs.
        assert_eq!(response["status"], "ok", "{response}");
        assert_eq!(response["data"]["status"], "pending", "{response}");
        let nodes = response["data"]["checkpoint"]["nodes"]
            .as_array()
            .ok_or("nodes")?;
        let writer = nodes
            .iter()
            .find(|node| node["id"] == "writer")
            .ok_or("writer")?;
        assert_eq!(
            writer["advance_code"], "writer_binding_unavailable",
            "{response}"
        );
        assert_eq!(writer["attempts"], json!([]), "{response}");
        assert!(
            !writer["writer_binding_pending"].as_bool().unwrap_or(false),
            "{response}"
        );
        let slow = nodes
            .iter()
            .find(|node| node["id"] == "slow")
            .ok_or("slow")?;
        assert_eq!(slow["state"], "running", "{response}");
        assert!(
            slow["warnings"].as_array().is_some_and(|warnings| warnings
                .iter()
                .any(|warning| warning["code"] == "SETTING_LAYER_IGNORED"
                    && warning["source"]["layer"] == "detected")),
            "{response}"
        );
        assert_eq!(
            response["error"]["code"],
            writer["advance_owner_code"]
                .as_str()
                .or_else(|| writer["advance_code"].as_str())
                .ok_or("code")?,
            "{response}"
        );
        assert_eq!(
            response["error"]["message"], writer["advance_note"],
            "{response}"
        );
    }
    Ok(())
}

/// A quota refusal with no generated work redraws the same alias in the graph.
fn graph_read_only_alias_retries_another_member_after_empty_launch_quota() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n[domains.routing.pools]\nretry-test=[{model='codex/gpt-6-luna',weight=1,effort='low'},{model='codex/gpt-6.1-terra',weight=0,effort='low'}]\n",
    )?;
    for (label, account) in [("one", "fixture-one"), ("two", "fixture-two")] {
        let directory = rig.root.join(format!("codex-{label}"));
        fs::create_dir_all(&directory)?;
        let auth = serde_json::to_vec(&json!({"tokens":{"account_id":account}}))?;
        fs::write(directory.join("auth.json"), &auth)?;
        let key = provenant_providers::identity::codex_account(&auth).ok_or("account key")?;
        support::register_account(&rig, "codex", label, &key, &directory)?;
    }
    fs::write(
        rig.project.join("graph.json"),
        serde_json::to_vec(&json!({
            "schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":"quota-redraw","nodes":[{
                "id":"read","prompt":"fixture graph redraw","access":"read_only","route":{"alias":"retry-test"}
            }]
        }))?,
    )?;
    let started = rig.run_and_wait(&["--file", "graph.json"], "30s")?;
    assert_eq!(started.exit(), 0, "{:?}", started.wait);
    let status = json!({"data": {"checkpoint": started.checkpoint.clone()}});
    assert_eq!(
        status["data"]["checkpoint"]["nodes"][0]["state"], "succeeded",
        "{status}"
    );
    // Graph retry archives the settled quota attempt and creates a new sealed
    // key for the same alias. The shared store has one run per graph attempt.
    let node = &status["data"]["checkpoint"]["nodes"][0];
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous attempts")?;
    let attempts = node["attempts"].as_array().ok_or("attempts")?;
    assert_eq!(previous.len(), 1, "{status}");
    assert_eq!(attempts.len(), 1, "{status}");
    assert_eq!(previous[0]["outcome"], "usage_limited", "{status}");
    assert_eq!(attempts[0]["outcome"], "succeeded", "{status}");
    assert_eq!(previous[0]["route"]["alias"], "retry-test", "{status}");
    assert_eq!(attempts[0]["route"], previous[0]["route"], "{status}");
    assert_ne!(attempts[0]["key"], previous[0]["key"], "{status}");
    assert_eq!(attempts[0]["key"]["retry_generation"], 1, "{status}");
    assert_eq!(
        attempts[0]["key"]["previous_attempt_ref"], previous[0]["attempt_ref"],
        "{status}"
    );
    let attempt_id = |attempt: &Value| -> Result<String> {
        Ok(attempt["attempt_ref"]
            .as_str()
            .ok_or("attempt reference")?
            .rsplit_once('/')
            .ok_or("qualified attempt reference")?
            .1
            .to_owned())
    };
    let first_id = attempt_id(&previous[0])?;
    let second_id = attempt_id(&attempts[0])?;
    let lanes = rig.command(&["status", "quota-redraw", "--json"])?;
    assert_eq!(code(&lanes), 0, "{lanes:?}");
    let lanes: Value = serde_json::from_slice(&lanes.stdout.bytes)?;
    let rows: Vec<_> = lanes["data"]["rows"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .filter(|row| row["kind"] == "attempt")
        .collect();
    assert_eq!(rows.len(), 2, "{lanes}");
    let first = rows
        .iter()
        .find(|row| {
            row["attempt_id"]
                .as_str()
                .is_some_and(|id| id.ends_with(&first_id))
        })
        .ok_or_else(|| format!("first attempt {first_id}: {lanes}"))?;
    let second = rows
        .iter()
        .find(|row| {
            row["attempt_id"]
                .as_str()
                .is_some_and(|id| id.ends_with(&second_id))
        })
        .ok_or("retry attempt")?;
    assert_eq!(first["state"], "quota_limited", "{lanes}");
    assert_eq!(
        first["applied_route"]["model"], "codex/gpt-6-luna",
        "{lanes}"
    );
    assert_ne!(first["attempt_id"], second["attempt_id"], "{lanes}");
    assert!(first["superseded_by"].is_null(), "{lanes}");
    assert!(second["retry_of"].is_null(), "{lanes}");
    let database = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    let retained: Vec<u8> = database.query_row(
        "SELECT record FROM attempts WHERE id=?1",
        [&second_id],
        |row| row.get(0),
    )?;
    let retained: provenant_run::AttemptRecord = serde_json::from_slice(&retained)?;
    let excluded = retained
        .profile
        .knobs
        .get("routing.graph_exclude")
        .ok_or("excluded spent model")?;
    assert_eq!(excluded, &json!(["codex/gpt-6-luna"]));
    assert_eq!(second["state"], "succeeded", "{lanes}");
    assert_eq!(
        second["applied_route"]["model"], "codex/gpt-6.1-terra",
        "the spent member is excluded: {lanes}"
    );
    cleanup.disarm();
    Ok(())
}

/// A quota stop after output redraws the alias for either lane class. Writers
/// must retain the first member's files and receive continuation instructions.
fn partial_quota_alias_fixture(writer: bool) -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    fs::write(
        rig.state.join("config.toml"),
        "schema_version=1\n[gc]\nfree_floor='1B'\n[domains.routing]\nsettlement_retries=1\n[domains.routing.pools]\npartial-quota=[{model='codex/gpt-6-luna',weight=1,effort='low'},{model='codex/gpt-6.1-terra',weight=0,effort='low'}]\n",
    )?;
    for (label, account) in [("one", "fixture-one"), ("two", "fixture-two")] {
        let directory = rig.root.join(format!("codex-{label}"));
        fs::create_dir_all(&directory)?;
        let auth = serde_json::to_vec(&json!({"tokens":{"account_id":account}}))?;
        fs::write(directory.join("auth.json"), &auth)?;
        let key = provenant_providers::identity::codex_account(&auth).ok_or("account key")?;
        support::register_account(&rig, "codex", label, &key, &directory)?;
    }
    if writer {
        let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
        assert_eq!(
            code(&rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?),
            0
        );
    }
    if writer {
        let created = rig.command(&[
            "worktree",
            "create",
            "partial-quota",
            "--base",
            "HEAD",
            "--json",
        ])?;
        assert_eq!(code(&created), 0, "{created:?}");
    }
    let mut node = json!({
        "id":"work", "prompt": if writer {
            "fixture partial quota redraw: writer partial quota"
        } else {
            "fixture partial quota redraw: read-only partial quota"
        },
        "access": if writer { "worktree_write" } else { "read_only" },
        "route":{"alias":"partial-quota"}
    });
    if writer {
        node["worktree"] = json!(".worktrees/partial-quota");
        node["delivery"] = json!("none");
    }
    fs::write(
        rig.project.join("graph.json"),
        serde_json::to_vec(&json!({
            "schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":"partial-quota","nodes":[node]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", "graph.json"], "30s")?;
    assert_eq!(
        settled.exit(),
        if writer { 1 } else { 0 },
        "{:?}",
        settled.wait
    );
    let result = json!({"data": {"checkpoint": settled.checkpoint.clone()}});
    let node = &result["data"]["checkpoint"]["nodes"][0];
    let previous = node["previous_attempts"]
        .as_array()
        .ok_or("previous attempts")?;
    let current = node["attempts"].as_array().ok_or("current attempts")?;
    assert_eq!(previous.len(), 1, "{result}");
    assert_eq!(current.len(), 1, "{result}");
    assert_eq!(previous[0]["outcome"], "usage_limited", "{result}");
    assert_eq!(current[0]["key"]["retry_generation"], 1, "{result}");
    assert_eq!(
        current[0]["key"]["previous_attempt_ref"], previous[0]["attempt_ref"],
        "{result}"
    );
    let attempt_id = |attempt: &Value| -> Result<String> {
        Ok(attempt["attempt_ref"]
            .as_str()
            .ok_or("attempt reference")?
            .rsplit_once('/')
            .ok_or("qualified reference")?
            .1
            .to_owned())
    };
    let first_id = attempt_id(&previous[0])?;
    let second_id = attempt_id(&current[0])?;
    let status = rig.command(&["status", "partial-quota", "--json"])?;
    assert_eq!(code(&status), 0, "{status:?}");
    let lanes: Value = serde_json::from_slice(&status.stdout.bytes)?;
    let rows: Vec<_> = lanes["data"]["rows"]
        .as_array()
        .ok_or("rows")?
        .iter()
        .filter(|row| row["kind"] == "attempt")
        .collect();
    assert_eq!(rows.len(), 2, "{lanes}");
    let first = rows
        .iter()
        .find(|row| {
            row["attempt_id"]
                .as_str()
                .is_some_and(|id| id.ends_with(&first_id))
        })
        .ok_or_else(|| format!("first: {first_id}: {lanes}"))?;
    let second = rows
        .iter()
        .find(|row| {
            row["attempt_id"]
                .as_str()
                .is_some_and(|id| id.ends_with(&second_id))
        })
        .ok_or("second")?;
    let database = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    let sealed: Vec<u8> = database.query_row(
        "SELECT record FROM attempts WHERE id=?1",
        [&second_id],
        |row| row.get(0),
    )?;
    let sealed: provenant_run::AttemptRecord = serde_json::from_slice(&sealed)?;
    assert_eq!(
        sealed
            .context
            .and_then(|context| context.writer_predecessor),
        writer.then(|| first_id.parse()).transpose()?,
        "graph writer predecessor must survive admission"
    );
    assert_eq!(first["state"], "quota_limited", "{lanes}");
    assert_eq!(first["usage"]["tokens"]["output"], 2280, "{lanes}");
    assert_eq!(
        first["applied_route"]["model"], "codex/gpt-6-luna",
        "{lanes}"
    );
    assert_eq!(
        second["applied_route"]["model"], "codex/gpt-6.1-terra",
        "spent member must be excluded: {lanes}"
    );
    // The graph owns retry lineage; each provider launch is a separate attempt.
    assert_ne!(first["attempt_id"], second["attempt_id"], "{lanes}");
    assert!(first["superseded_by"].is_null(), "{lanes}");
    assert!(second["retry_of"].is_null(), "{lanes}");
    assert_eq!(
        second["state"],
        if writer { "uncommitted" } else { "succeeded" },
        "{lanes}"
    );
    cleanup.disarm();
    Ok(())
}

fn named_route_writer_retries_quota_with_partial_work() -> Result {
    partial_quota_alias_fixture(true)
}

fn named_route_read_only_retries_quota_with_partial_output() -> Result {
    partial_quota_alias_fixture(false)
}

fn codex_capacity_settles_without_quota_refusal() -> Result {
    let message = "Selected model is at capacity. Please try a different model.";
    let stdout = format!(
        "{{\"type\":\"thread.started\",\"thread_id\":\"01234567-89ab-cdef-0123-456789abcdef\"}}\n{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"{message}\",\"codex_error_info\":\"server_overloaded\"}}}}\n"
    );
    let (rig, terminal) = persisted_attempt_with(
        "codex",
        "codex/gpt-6.1-sol",
        ("work", "codex-fixture"),
        stdout.as_bytes(),
        b"",
        1,
        PersistedAttemptOptions {
            host_registry: true,
            ..Default::default()
        },
    )?;
    assert!(matches!(
        terminal.state,
        provenant_run::AttemptState::Terminal {
            outcome: provenant_run::Outcome::ModelUnavailable,
            ..
        }
    ));
    // A staged settlement retry appends its note after the safe owner reason.
    assert!(matches!(
        &terminal.state,
        provenant_run::AttemptState::Terminal { reason: Some(reason), .. }
            if reason.starts_with(provenant_records::diagnostic::ProviderFailureFact::Capacity.reason())
                && !reason.contains(message)
    ));
    let record = provenant_quota::AccountRecord::decode(&fs::read(
        rig.state.join("quota/codex-fixture/codex.json"),
    )?)?;
    assert!(record.refusals.is_empty());
    assert_eq!(record.capacity_cooldowns.len(), 1);
    assert_eq!(record.capacity_cooldowns[0].model, "gpt-6.1-sol");
    assert_eq!(
        record.capacity_cooldowns[0].account.account_key,
        "codex-fixture"
    );
    assert_eq!(
        record.capacity_cooldowns[0].expires_unix_seconds
            - record.capacity_cooldowns[0].observed_unix_seconds,
        600
    );
    Ok(())
}

/// Finish one attempt on `stdout` as provider output and return the quota
/// record its refusal persisted for the applied account.
fn persisted_refusal(
    provider: &str,
    model: &str,
    (label, key): (&str, &str),
    stdout: &[u8],
) -> Result<provenant_quota::AccountRecord> {
    let (rig, terminal) = persisted_attempt(provider, model, (label, key), stdout, b"", 1)?;
    assert!(matches!(
        terminal.state,
        provenant_run::AttemptState::Terminal {
            outcome: provenant_run::Outcome::QuotaLimited,
            ..
        }
    ));
    Ok(provenant_quota::AccountRecord::decode(&fs::read(
        rig.state.join(format!("quota/{key}/{provider}.json")),
    )?)?)
}

/// Publish sealed captures through the production holder and provider registry.
fn persisted_attempt(
    provider: &str,
    model: &str,
    (label, key): (&str, &str),
    stdout: &[u8],
    stderr: &[u8],
    exit_code: i64,
) -> Result<(TestRig, provenant_run::AttemptRecord)> {
    persisted_attempt_with(
        provider,
        model,
        (label, key),
        stdout,
        stderr,
        exit_code,
        PersistedAttemptOptions::default(),
    )
}

/// The graph and node every persisted attempt belongs to: its work key is
/// `persisted-graph/review#1`, which is also how the CLI names it.
const PERSISTED_GRAPH: &str = "persisted-graph";
const PERSISTED_NODE: &str = "review";

/// CLI targets resolve through the graph's checkpoint, so record one running
/// node whose only attempt is the persisted one.
fn seed_graph_checkpoint(
    state: &provenant_core::StateRoot,
    project: provenant_core::ProjectId,
    actor: provenant_core::ActorId,
    attempt_ref: String,
    directory: &std::path::Path,
) -> Result {
    use provenant_core::{CancelToken, Clock, WaitBudget};
    use provenant_fabric_runtime::graph::{
        AccessMode, AttemptKey, AttemptObservation, AttemptOwner, FileJournal, GraphDocument,
        GraphExecution, GraphRoute, NodeInput, Replay,
    };
    struct Pending(String, String);
    impl AttemptOwner for Pending {
        type Error = std::io::Error;
        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }
        fn actor(&self) -> String {
            self.0.clone()
        }
        fn observe_or_start(
            &mut self,
            _key: &AttemptKey,
            _node: NodeInput<'_>,
            _route: &GraphRoute,
            _access: AccessMode,
            _worktree: Option<&str>,
            _replay: Replay<'_>,
        ) -> std::io::Result<AttemptObservation> {
            Ok(AttemptObservation::Pending {
                attempt_ref: Some(self.1.clone()),
            })
        }
    }
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 30)?;
    let document: GraphDocument = serde_json::from_value(json!({
        "schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":PERSISTED_GRAPH,
        "nodes":[{"id":PERSISTED_NODE,"access":"read_only","prompt":"fixture","route":{"alias":"senior"}}]
    }))?;
    let mut journal = FileJournal::open(state, project, PERSISTED_GRAPH, budget, &cancel, &clock)?;
    journal.bind(GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: directory.to_owned(),
        document: document.clone(),
    })?;
    provenant_fabric_runtime::graph::advance_with_budget(
        &document,
        &mut Pending(actor.to_string(), attempt_ref),
        &mut journal,
        &Default::default(),
        &Default::default(),
    )?;
    Ok(())
}

/// Persist a settled composite through the graph runtime without launching a
/// provider. Its parent outputs are the runtime's declared export aggregate.
fn seed_composite_output_graph(rig: &TestRig, graph_id: &str, root_ids: &[&str]) -> Result {
    seed_composite_output_graph_with_gate(rig, graph_id, root_ids, false)
}

fn seed_composite_output_graph_with_gate(
    rig: &TestRig,
    graph_id: &str,
    root_ids: &[&str],
    include_gate: bool,
) -> Result {
    use provenant_core::{CancelToken, Clock, RootInputs, WaitBudget};
    use provenant_fabric_runtime::graph::{
        AccessMode, AttemptKey, AttemptObservation, AttemptOwner, FileJournal, GraphAttemptOutcome,
        GraphDocument, GraphExecution, GraphRoute, NodeInput, Replay,
    };
    use provenant_os::clock::SystemClock;

    struct TerminalOwner {
        actor: String,
        host: String,
        next: u8,
        response: String,
    }
    impl AttemptOwner for TerminalOwner {
        type Error = std::io::Error;

        fn worktree_layout(&self) -> provenant_config::WorktreeLayoutPort {
            provenant_config::PortTable::builtin().worktree_layout
        }

        fn actor(&self) -> String {
            self.actor.clone()
        }

        fn observe_or_start(
            &mut self,
            _key: &AttemptKey,
            _node: NodeInput<'_>,
            _route: &GraphRoute,
            _access: AccessMode,
            _worktree: Option<&str>,
            _replay: Replay<'_>,
        ) -> std::io::Result<AttemptObservation> {
            let mut id_bytes = [0; 16];
            id_bytes[15] = self.next;
            self.next = self.next.saturating_add(1);
            let attempt_id = provenant_core::AttemptId::from_bytes(id_bytes);
            let mut result =
                provenant_records::result_capture::ResultCapture::new(Some("VERDICT: FAIL"));
            result.push(self.response.as_bytes());
            Ok(AttemptObservation::Terminal {
                attempt_ref: Some(format!("{}/{}", self.host, attempt_id)),
                outcome: GraphAttemptOutcome::Succeeded,
                launched: true,
                result: Some(Box::new(result.finish())),
                result_warning: None,
                result_path: None,
                branch: None,
                commit: None,
                settlement_class: Some(provenant_records::run::SettlementClass::Completed),
                stop: None,
                cause: None,
            })
        }
    }

    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let resolved_roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let project = provenant_config::bind_project(
        &resolved_roots,
        provenant_config::ProjectLocation::new(rig.project.join(".git"))?,
    )?
    .project_id();
    let identity =
        provenant_cli::fabric::Context::open(resolved_roots.clone(), &rig.home, &rig.project)?
            .identity;
    let mut nodes: Vec<Value> = root_ids
        .iter()
        .map(|id| {
            json!({
                "id": id,
                "kind": "composite",
                "access": "read_only",
                "composite": {
                    "nodes": [{
                        "id": "review",
                        "access": "read_only",
                        "prompt": "review fixture",
                        "route": {"alias": "senior"}
                    }],
                    "exports": [{"node": "review", "outputs": ["result", "verdict", "findings"]}]
                }
            })
        })
        .collect();
    if include_gate {
        nodes.push(json!({
            "id": "approval",
            "kind": "gate",
            "access": "read_only",
            "depends_on": [root_ids.first().ok_or("gate fixture needs an output root")?],
            "condition": {"type": "budget"}
        }));
    }
    let document: GraphDocument = serde_json::from_value(json!({
        "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
        "graph_id": graph_id,
        "nodes": nodes
    }))?;
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 30)?;
    let mut journal = FileJournal::open(
        &resolved_roots.state,
        project,
        graph_id,
        budget,
        &cancel,
        &clock,
    )?;
    journal.bind(GraphExecution {
        peer_origin_context: None,
        peer_submission_digest: None,
        requester_path: None,
        extra: Default::default(),
        bases: None,
        directory: rig.project.clone(),
        document: document.clone(),
    })?;
    let response = format!(
        "```findings\n{}\n```\nVERDICT: FAIL\n",
        json!({"schema_version": 1, "findings": [{
            "id": "F1", "severity": "high", "file": "src/lib.rs", "line": 1,
            "summary": "The failing path is reachable", "status": "open",
            "evidence": "Input x reaches the failure", "proposed_fix": "Handle x",
            "trigger": {"sequence": "Invoke the operation with x", "reach": "default_path", "observed": true},
            "triage": {"decision": "confirmed", "reason": "Input x reproduces the issue",
                "worth_fixing": true, "root_cause": "unchecked input x",
                "blocking_class": "default_path_defect", "shared_flaw": false}
        }]})
    );
    provenant_fabric_runtime::graph::advance_with_budget(
        &document,
        &mut TerminalOwner {
            actor: identity.inbox.actor.to_string(),
            host: identity.host.to_string(),
            next: 1,
            response,
        },
        &mut journal,
        &Default::default(),
        &Default::default(),
    )?;
    Ok(())
}

/// Add one planner-owned descendant to the persisted fixture without creating
/// an attempt. Output selection must keep it under its declared patch owner.
fn append_owned_expansion_child(rig: &TestRig, graph_id: &str, owner: &str, child: &str) -> Result {
    use provenant_core::{CancelToken, Clock, RootInputs, WaitBudget};
    use provenant_fabric_runtime::graph::{FileJournal, GraphJournal};
    use provenant_os::clock::SystemClock;

    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let resolved_roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let project = provenant_config::bind_project(
        &resolved_roots,
        provenant_config::ProjectLocation::new(rig.project.join(".git"))?,
    )?
    .project_id();
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 30)?;
    let mut journal = FileJournal::open(
        &resolved_roots.state,
        project,
        graph_id,
        budget,
        &cancel,
        &clock,
    )?;
    let mut checkpoint = journal
        .load(graph_id)?
        .ok_or("graph fixture checkpoint is missing")?;
    checkpoint.nodes.push(serde_json::from_value(json!({
        "id": child,
        "state": "running",
        "worktree": null,
        "attempts": []
    }))?);
    checkpoint.expansions.push(serde_json::from_value(json!({
        "source": owner,
        "nodes": [{"id": child, "kind": "task", "access": "read_only", "prompt": "expanded fixture"}],
        "patch": {"revision": 1, "digest": "sha256:fixture", "parent": owner}
    }))?);
    journal.save(&checkpoint)?;
    Ok(())
}

#[derive(Default)]
struct PersistedAttemptOptions {
    host_registry: bool,
    writer: bool,
    nonterminal: bool,
    lost_before_route: bool,
    stalled_import: bool,
    stop_reason: Option<provenant_supervisor::machine::StopReason>,
}

fn persisted_attempt_with(
    provider: &str,
    model: &str,
    (label, key): (&str, &str),
    stdout: &[u8],
    stderr: &[u8],
    exit_code: i64,
    options: PersistedAttemptOptions,
) -> Result<(TestRig, provenant_run::AttemptRecord)> {
    use provenant_core::{ActorId, AttemptId, CancelToken, Clock, Digest, OperationId, RootInputs};
    use provenant_os::clock::SystemClock;
    use provenant_os::exec::Termination;
    use provenant_os::fs::Directory;
    use provenant_records::custody::Scope;
    use provenant_records::{
        CanonicalV1,
        run::{CanonicalRequest, HarnessProfile, RequestedRoute, RouteRecord, TaskRequest},
    };
    use provenant_run::{ExecutionContext, PreparedRun, Request, RunStore};
    use provenant_supervisor::custody::CaptureTotals;
    use provenant_supervisor::custody::ExitObservation;
    use provenant_supervisor::custody::PublicationState;
    use provenant_supervisor::custody::SettlementEvidence;

    let rig = TestRig::new()?;
    if options.stalled_import {
        let git = provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?;
        let seeded = rig.execute(&git, &["commit", "--allow-empty", "-qm", "seed"], None)?;
        assert_eq!(code(&seeded), 0);
        let created = rig.command(&[
            "worktree",
            "create",
            "receipt-writer",
            "--base",
            "HEAD",
            "--json",
        ])?;
        assert_eq!(
            code(&created),
            0,
            "{}",
            String::from_utf8_lossy(&created.stdout.bytes)
        );
    }
    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    fs::create_dir_all(&rig.state)?;
    fs::set_permissions(&rig.state, fs::Permissions::from_mode(0o700))?;
    let project_id = provenant_config::bind_project(
        &roots,
        provenant_config::ProjectLocation::new(rig.project.join(".git"))?,
    )?
    .project_id();
    let actor_id = ActorId::from_bytes([22; 16]);
    let execution = ExecutionContext {
        state_root: roots.state.clone(),
        project_id,
        actor_id,
        read_prompts: true,
    };
    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let call = Request {
        clock: &clock,
        cancel: &cancel,
    };
    let store = RunStore::open(&execution, &call)?;
    let attempt_id = AttemptId::from_bytes([24; 16]);
    let applied = RouteRecord {
        selection_context: Default::default(),
        host_native: None,
        effort_warning: None,
        availability_warning: None,
        extra: Default::default(),
        provider: Some(provider.into()),
        model: Some(model.into()),
        effort: None,
        account_label: Some(label.into()),
        account_key: Some(key.into()),
        source: Some("fixture_route".into()),
        pool_selection: None,
        ..Default::default()
    };
    let prompt = "reply OK";
    let mut prepared = PreparedRun {
        attempt_id,
        operation_id: OperationId::parse(&format!("{provider}-cooldown"))?,
        request: CanonicalRequest {
            extra: Default::default(),
            chair: None,
            fresh_continuation: None,
            schema_version: 1,
            task: TaskRequest {
                limit_extensions: Default::default(),
                context: Some(provenant_records::run::WorkContext {
                    graph_id: Some(PERSISTED_GRAPH.into()),
                    node_id: Some(PERSISTED_NODE.into()),
                    attempt: Some(1),
                    ..Default::default()
                }),
                extra: Default::default(),
                build_heavy: false,
                title: None,
                base: None,
                fixture: None,
                head: None,
                source_head: None,
                base_ref: None,
                profile: HarnessProfile::default(),
                prompt_digest: CanonicalV1::file_digest(prompt.as_bytes()),
                route: RequestedRoute::Model {
                    required_family: None,
                    extra: Default::default(),
                    provider: provider.into(),
                    model: model.into(),
                    effort: None,
                },
                account: None,
                authority_digest: Digest::from_bytes([26; 32]),
                writer: None,
                provider_timeout_seconds: 60,
                delivery_id: None,
                deliver: None,
                access: Default::default(),
            },
            parent: None,
            lane_depth: None,
            parent_attempt: None,
        },
        prompt: prompt.into(),
        created_at: clock.wall_now()?,
    };
    if options.writer {
        prepared.request.task.writer = Some(provenant_records::run::WriterRequest {
            extra: Default::default(),
            custody_project: Some(project_id),
            project: rig.project.clone(),
            worktree: rig.project.join(".worktrees/receipt-writer"),
        });
    }
    store.create(&prepared, &call)?;
    // Attempt references are `HOST/ATTEMPT` with this host's real identity.
    let host = provenant_cli::fabric::Context::open(roots.clone(), &rig.home, &rig.project)?
        .identity
        .host;
    seed_graph_checkpoint(
        &roots.state,
        project_id,
        actor_id,
        format!("{host}/{attempt_id}"),
        &rig.project,
    )?;
    let started_at = clock.wall_now()?;
    let mut running = store.record(attempt_id, &call)?;
    running.revision = 2;
    if options.stalled_import {
        running.generation = 1;
    }
    running.resolved_route = Some(applied.clone());
    running.applied_route = Some(applied.clone());
    running.started_at = Some(started_at);
    running.provider_launched = Some(true);
    running.state = provenant_run::AttemptState::Running {
        extra: Default::default(),
        child_wait: None,
    };
    let running_bytes = CanonicalV1::bytes(&running)?.as_bytes().to_vec();
    let database = rusqlite::Connection::open(roots.state.as_path().join("run.sqlite3"))?;
    database.execute(
        "UPDATE attempts SET revision=?1,record=?2 WHERE id=?3",
        rusqlite::params![2_i64, running_bytes, attempt_id.to_string()],
    )?;

    if options.nonterminal && !options.stalled_import {
        return Ok((rig, running));
    }

    if options.lost_before_route {
        running.applied_route = None;
        running.resolved_route = None;
        running.state = provenant_run::AttemptState::Terminal {
            extra: Default::default(),
            cause: None,
            terminal_note: None,
            stop: None,
            outcome: provenant_run::Outcome::Lost,
            exit_code: None,
            finished_at: clock.wall_now()?,
            reason: Some("lost before recording a route".into()),
        };
        // Version 2 records carry the evidence that justifies the decision.
        running.terminal_basis = Some(provenant_run::TerminalBasis::Lost {
            reason: "lost before recording a route".into(),
        });
        let bytes = CanonicalV1::bytes(&running)?.as_bytes().to_vec();
        database.execute(
            "UPDATE attempts SET terminal=1,record=?1 WHERE id=?2",
            rusqlite::params![bytes, attempt_id.to_string()],
        )?;
        return Ok((rig, running));
    }
    let attempt_dir = roots
        .state
        .as_path()
        .join("attempts")
        .join(attempt_id.to_string());
    let provider_state = attempt_dir.join("provider-state");
    fs::create_dir_all(&provider_state)?;
    let evidence = SettlementEvidence::DarwinCensusAndCustodyLease;
    let exit = ExitObservation {
        publication: PublicationState::Durable,
        scope: Scope {
            attempt: attempt_id,
            generation: running.generation,
        },
        termination: Some(Termination::Exit(exit_code)),
        never_spawned: false,
        launch_refusal: None,
        stop_reason: options.stop_reason,
        delivered_signals: vec![],
        reaped: vec![],
        omitted_reaped: 0,
        spared: vec![],
        cancel_delivered_before_exit: None,
        provider_identity_conflict: false,
        provider_identity_evidence_incomplete: false,
        provider_identity_eof_fragment: false,
        omitted_spared: 0,
        warnings: vec![],
        omitted_warnings: 0,
        terminal_observed: true,
        unresolved_cleanup: false,
        unresolved_pids: vec![],
        settlement_evidence: evidence,
        stdout: CaptureTotals::default(),
        stderr: CaptureTotals::default(),
    };
    let mut sealed_exit = serde_json::to_value(&exit)?;
    let fields = sealed_exit.as_object_mut().ok_or("exit fixture")?;
    fields.remove("publication");
    fields.insert("schema_version".into(), 1.into());
    let exit_bytes = serde_json::to_vec(&sealed_exit)?;
    let mut exit_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(attempt_dir.join("process-exit.json"))?;
    exit_file.write_all(&exit_bytes)?;
    exit_file.sync_all()?;

    // Fixture provider output enters Registry.decode through RunStore::finish.
    let mut stdout_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(attempt_dir.join("stdout.log"))?;
    stdout_file.write_all(stdout)?;
    stdout_file.sync_all()?;
    let mut stderr_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(attempt_dir.join("stderr.log"))?;
    stderr_file.write_all(stderr)?;
    stderr_file.sync_all()?;
    let attempt = Directory::open_anchor(&attempt_dir)?;
    if options.stalled_import {
        use std::os::unix::fs::MetadataExt;
        let writer = prepared.request.task.writer.as_ref().ok_or("writer")?;
        let slot = rig
            .state
            .join("worktrees")
            .join(project_id.to_string())
            .join(provenant_confinement::worktrees::state_dir_name(
                &writer.worktree,
            ));
        fs::create_dir_all(&slot)?;
        let scope = exit.scope;
        let launch = provenant_run::prepare_writer(writer, &rig.state, project_id)?;
        let head = rig.execute(
            &provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?,
            &["rev-parse", "HEAD"],
            None,
        )?;
        let base = provenant_core::GitOid::parse(std::str::from_utf8(&head.stdout.bytes)?.trim())?;
        let binding = provenant_supervisor::custody::WriterBinding::from_verified(
            launch.worktree.repo().root_dir(),
            launch.worktree.repo().private_dir(),
            launch.branch.as_str(),
            base,
        )?;
        drop(
            provenant_supervisor::fixture::acquire_writer_with_binding(
                Directory::open_anchor(&slot)?,
                scope,
                binding,
                call.lock_budget(),
                &cancel,
                &clock,
            )
            .map_err(|error| format!("acquire fixture writer: {error}"))?,
        );
        let reservation = slot
            .join(scope.attempt.to_string())
            .join("reservation.json");
        let mut value: Value = serde_json::from_slice(&fs::read(&reservation)?)?;
        let metadata = fs::metadata(&attempt_dir)?;
        value["launch_state"] = "settling".into();
        value["guardian"] = json!({"boot":value["boot"], "pid":123, "native_start":1, "group_id":123, "session_id":123});
        value["unresolved_cleanup"] = false.into();
        value["census_incomplete"] = false.into();
        value["attempt_device"] = metadata.dev().into();
        value["attempt_inode"] = metadata.ino().into();
        fs::write(reservation, serde_json::to_vec(&value)?)?;
        for (name, value) in [
            (
                "launch.json",
                json!({"schema_version":1,"scope":scope,"requester":actor_id}),
            ),
            (
                "settlement-progress.json",
                json!({"schema_version":1,"scope":scope,"phase":"import","attempts":3,"head":null,"base":null,"owner":null,"owner_since_ms":0,"retry_after_ms":0}),
            ),
        ] {
            let mut file = OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(attempt_dir.join(name))?;
            file.write_all(&serde_json::to_vec(&value)?)?;
            file.sync_all()?;
        }
        return Ok((rig, running));
    }
    let terminal = if options.writer {
        // Publish real terminal artifacts through the production commit path.
        // No launch grants are recorded, matching older writer attempts.
        store.publish_terminal(
            attempt_id,
            running.revision,
            &provenant_run::TerminalPublication {
                fact: provenant_records::settlement::classify::settle(
                    &provenant_records::settlement::SettlementEvidence::fixture(
                        provenant_records::settlement::LaneRole::Reader,
                        provenant_run::Outcome::Succeeded,
                        None,
                    ),
                ),
                evidence: None,
                finished_at: clock.wall_now()?,
                started_at: running.started_at,
                provider_ms: None,
                result: "OK",
                redacted: false,
                resolved_route: Some(applied.clone()),
                applied_route: Some(applied.clone()),
                observed_route: Some(applied),
                usage: Default::default(),
                session: None,
            },
            &exit,
            &call,
        )?
    } else {
        store
            .finish(
                attempt_id,
                &attempt,
                &exit,
                &provenant_cli::run::Registry {
                    roots: options.host_registry.then_some(&roots),
                    // The holder names the state root that owns shared quota.
                    state_root: Some(roots.state.as_path()),
                    ..Default::default()
                },
                &call,
            )
            .map_err(|error| format!("finish persisted provider fixture: {error:?}"))?
    };
    Ok((rig, terminal))
}

fn receipt_output_resolves_the_work_key() -> Result {
    let (rig, terminal) = persisted_attempt(
        "codex",
        "codex/gpt-6.1-sol",
        ("work", "fixture"),
        b"{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        b"",
        0,
    )?;
    let key = terminal.key.to_string();
    let attempt = terminal.attempt_id.to_string();
    // The graph (one node), the node and the numbered attempt name the same one.
    let targets = [
        PERSISTED_GRAPH.to_owned(),
        format!("{PERSISTED_GRAPH}/{PERSISTED_NODE}"),
        key.clone(),
    ];
    let actor = provenant_run::fact(terminal.clone())?
        .reviewer
        .ok_or("reviewer fact")?
        .actor_id;
    // The receipt is one grep-able line naming the role, the applied model, its
    // resolution source and the attempt; the human form is the JSON fields.
    let mut first: Option<Value> = None;
    for target in &targets {
        let output = rig.command(&["output", target, "--part", "receipt", "--json"])?;
        assert_eq!(
            code(&output),
            0,
            "{}",
            String::from_utf8_lossy(&output.stderr.bytes)
        );
        let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
        let data = &data["data"];
        let receipt = data["receipt"].as_str().ok_or("receipt line")?;
        assert!(!receipt.contains('\n'), "{receipt}");
        assert!(receipt.starts_with("Reviewer: "), "{receipt}");
        for part in [
            "codex/gpt-6.1-sol",
            "explicit",
            key.as_str(),
            attempt.as_str(),
        ] {
            assert!(receipt.contains(part), "{part}: {receipt}");
        }
        let attribution = data["reviewer_provenance"]
            .as_str()
            .ok_or("reviewer provenance")?;
        assert!(attribution.contains(&actor.to_string()), "{attribution}");
        assert_eq!(data["reviewer"]["provenance"], "unknown");
        assert_eq!(data["reviewer"]["actor_id"], actor.to_string());
        assert_eq!(data["key"], serde_json::to_value(&terminal.key)?);
        assert_eq!(data["attempt_id"], attempt);
        assert_eq!(data["resolved_from"], "explicit");
        assert_eq!(data["role"], "reviewer");
        let expected = format!("{receipt}\n{attribution}\n");
        let human = rig.command(&["output", target, "--part", "receipt", "--full"])?;
        assert_eq!(
            code(&human),
            0,
            "{}",
            String::from_utf8_lossy(&human.stderr.bytes)
        );
        assert_eq!(String::from_utf8(human.stdout.bytes)?, expected);
        let compact = rig.command(&["output", target, "--part", "receipt"])?;
        assert_eq!(code(&compact), 0);
        assert!(compact.stdout.bytes.len() <= 2048);
        assert_eq!(String::from_utf8(compact.stdout.bytes)?, expected);
        // Every name for the one attempt reads the same receipt.
        match &first {
            Some(first) => assert_eq!(data, first, "{target}"),
            None => first = Some(data.clone()),
        }
    }
    Ok(())
}

fn receipt_output_carries_catalogue_family_and_role_for_opencode_lane() -> Result {
    let stream = [
        r#"{"type":"text","sessionID":"ses_a","part":{"text":"OK"}}"#,
        r#"{"type":"step_finish","sessionID":"ses_a","part":{"reason":"stop"}}"#,
    ]
    .map(|line| format!("{line}\n"))
    .concat();
    let (rig, record) = persisted_attempt(
        "opencode",
        "opencode/opencode-go/hy4-flash-free",
        ("work", "fixture"),
        stream.as_bytes(),
        b"",
        0,
    )?;
    let target = record.key.to_string();
    let output = rig.command(&["output", &target, "--part", "receipt", "--json"])?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
    let data = &data["data"];
    assert_eq!(data["adapter"], "opencode");
    assert_eq!(data["model"], "opencode/opencode-go/hy4-flash-free");
    assert_eq!(data["family"], "tencent");
    assert_eq!(data["effort"], "unknown");
    assert_eq!(data["effort_source"], "unknown");
    assert_eq!(data["resolved_from"], "explicit");
    assert_eq!(data["role"], "reviewer");
    let receipt = data["receipt"].as_str().ok_or("receipt line")?;
    for part in [
        "opencode/opencode-go/hy4-flash-free@unknown",
        "tencent",
        "resolved from explicit",
    ] {
        assert!(receipt.contains(part), "{part}: {receipt}");
    }
    Ok(())
}

fn receipt_families_follow_effective_catalogue_overrides() -> Result {
    let (rig, record) = persisted_attempt_with(
        "codex",
        "codex/gpt-6.1-sol",
        ("work", "fixture"),
        b"{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
        b"",
        0,
        PersistedAttemptOptions {
            writer: true,
            ..Default::default()
        },
    )?;
    fs::write(
        rig.state.join("config.toml"),
        "schema_version = 1\n[gc]\nfree_floor = '1B'\n[[catalogue.models]]\nmodel = 'codex/gpt-6.1-sol'\nfamily = 'owner-family'\nevidence_ref = 'owner fact'\nefforts = ['low', 'medium', 'high', 'xhigh', 'max']\n",
    )?;
    let output = rig.command(&[
        "output",
        &record.key.to_string(),
        "--part",
        "receipt",
        "--json",
    ])?;
    assert_eq!(
        code(&output),
        0,
        "{}",
        String::from_utf8_lossy(&output.stderr.bytes)
    );
    let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_eq!(data["data"]["family"], "owner-family");
    assert_eq!(data["data"]["reviewer"]["family"], "owner-family");
    assert!(
        data["data"]["receipt"]
            .as_str()
            .ok_or("receipt")?
            .contains("owner-family")
    );
    assert!(
        data["data"]["reviewer_provenance"]
            .as_str()
            .ok_or("provenance")?
            .contains("owner-family")
    );
    Ok(())
}

fn receipt_output_classifies_writers_and_refuses_running_attempts() -> Result {
    for options in [
        PersistedAttemptOptions {
            writer: true,
            ..Default::default()
        },
        PersistedAttemptOptions {
            nonterminal: true,
            ..Default::default()
        },
    ] {
        let writer = options.writer;
        let (rig, record) = persisted_attempt_with(
            "codex",
            "codex/gpt-6.1-sol",
            ("work", "fixture"),
            b"{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"output_tokens\":1}}\n",
            b"",
            0,
            options,
        )?;
        let exact = record.key.to_string();
        let output = rig.command(&["output", &exact, "--part", "receipt", "--json"])?;
        let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
        if writer {
            assert_eq!(code(&output), 0, "{data}");
            assert_eq!(data["data"]["role"], "writer");
            let line = data["data"]["receipt"].as_str().ok_or("receipt line")?;
            assert!(line.starts_with("Writer: codex/gpt-6.1-sol@unknown (openai;"));
            let human = rig.command(&["output", &exact, "--part", "receipt", "--full"])?;
            assert_eq!(code(&human), 0);
            assert_eq!(data["data"]["reviewer"]["provenance"], "observed");
            assert_eq!(data["data"]["reviewer"]["family"], "openai");
            let provenance = data["data"]["reviewer_provenance"]
                .as_str()
                .ok_or("provenance line")?;
            assert_eq!(
                String::from_utf8(human.stdout.bytes)?,
                format!("{line}\n{provenance}\n")
            );
        } else {
            assert_ne!(code(&output), 0, "{data}");
            assert_eq!(data["error"]["code"], "NONTERMINAL");
            assert_eq!(
                data["error"]["message"],
                "receipt requires a settled attempt"
            );
        }
    }
    Ok(())
}

fn output_names_the_attempt_it_reads_and_writes_or_locates_parts() -> Result {
    let (rig, terminal) = persisted_attempt(
        "codex",
        "codex/gpt-6.1-sol",
        ("work", "fixture"),
        b"",
        b"provider 500: upstream failed\n",
        1,
    )?;
    let attempt = terminal.attempt_id.to_string();
    let target = terminal.key.to_string();
    // A graph or a node names its settled attempt, and the reply says which one.
    for named in [
        PERSISTED_GRAPH.to_owned(),
        format!("{PERSISTED_GRAPH}/{PERSISTED_NODE}"),
    ] {
        let output = rig.command(&["output", &named, "--part", "stderr", "--json"])?;
        let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
        assert_eq!(code(&output), 0, "{data}");
        assert_eq!(data["data"]["attempt_id"], attempt);
    }
    // A failed attempt's result names its provider error and its result path.
    let output = rig.command(&["output", &target, "--json"])?;
    let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_eq!(code(&output), 0, "{data}");
    assert!(data["data"]["changed_files"].is_null(), "{data}");
    let human = rig.command(&["output", &target])?;
    // A null header is omitted from the human summary rather than printed as
    // unavailable (#3807).
    assert!(!String::from_utf8_lossy(&human.stdout.bytes).contains("changed files"));
    assert_eq!(data["data"]["state"], "failed");
    assert_eq!(
        data["data"]["provider_error"],
        "provider 500: upstream failed"
    );
    let schema = provenant_records::wire::data_schema("output").ok_or("output schema")?;
    provenant_records::wire::schema::validate(&schema, &data["data"])?;
    let result_path: provenant_records::StructuredPathWire =
        serde_json::from_value(data["data"]["result_path"].clone())?;
    assert!(result_path.to_path_buf()?.ends_with("result.md"));
    // Targeted status repeats the failed attempt's provider error and result
    // path through the same evidence projection as output.
    let listing = rig.command(&["status", &target])?;
    assert_eq!(code(&listing), 0, "{listing:?}");
    let human = String::from_utf8(listing.stdout.bytes)?;
    let line = human
        .lines()
        .find(|line| line.starts_with(target.as_str()))
        .ok_or_else(|| human.clone())?;
    assert!(line.contains("failed"), "{human}");
    let machine = rig.command(&["status", &target, "--json"])?;
    assert_eq!(code(&machine), 0, "{machine:?}");
    let machine = support::last_json_record(&machine.stdout.bytes)?;
    let digests = machine["data"]["digests"]
        .as_array()
        .ok_or("target status digests")?;
    let digest = digests.first().ok_or("failed attempt digest")?;
    assert_eq!(digest["provider_error"], data["data"]["provider_error"]);
    assert!(
        digest["result_path"]
            .as_str()
            .is_some_and(|path| path.ends_with("result.md")),
        "{digest}"
    );
    let path = rig.command(&["output", &target, "--part", "stderr", "--path", "--json"])?;
    let data: Value = serde_json::from_slice(&path.stdout.bytes)?;
    assert_eq!(code(&path), 0, "{data}");
    assert!(
        serde_json::from_value::<provenant_records::StructuredPathWire>(
            data["data"]["path"].clone()
        )
        .ok()
        .and_then(|path| path.to_path_buf().ok())
        .is_some_and(|path| path.ends_with("stderr.log")),
        "{data}"
    );
    let saved = rig.root.join("saved.txt");
    let written = rig.command(&[
        "output",
        &target,
        "--part",
        "stderr",
        "--to",
        saved.to_str().ok_or("saved path is not UTF-8")?,
        "--json",
    ])?;
    let data: Value = serde_json::from_slice(&written.stdout.bytes)?;
    assert_eq!(code(&written), 0, "{data}");
    assert_eq!(std::fs::read(&saved)?, b"provider 500: upstream failed\n");
    Ok(())
}

// Spec: docs/specs/cli.md#output-references-and-bounded-tails pins root selection,
// explicit composite output, ambiguity choices and the typed result envelope.
fn composite_graph_output_uses_declared_roots_and_exports() -> Result {
    let rig = TestRig::new()?;
    seed_composite_output_graph(&rig, "composite-output", &["panel"])?;

    for target in ["composite-output", "composite-output/panel"] {
        let output = rig.command(&["output", target, "--json"])?;
        let data = support::last_json_record(&output.stdout.bytes)?;
        assert_eq!(code(&output), 0, "{data}");
        let selected = &data["data"]["selected"];
        assert_eq!(data["data"]["graph"], "composite-output");
        assert_eq!(data["data"]["node"], "panel");
        let excerpt = data["data"]["bytes"]["data"]
            .as_str()
            .ok_or("composite result bytes")?;
        assert!(excerpt.contains("VERDICT: FAIL"), "{excerpt}");
        assert!(excerpt.contains("```findings"), "{excerpt}");
        assert_eq!(selected["verdict"], "VERDICT: FAIL");
        assert_eq!(selected["findings"].as_array().map(Vec::len), Some(1));
        assert_eq!(selected["findings_available"], true);
        let schema = provenant_records::wire::data_schema("output").ok_or("output schema")?;
        provenant_records::wire::schema::validate(&schema, &data["data"])?;
    }
    let human_output = rig.command(&["output", "composite-output"])?;
    let human_output = String::from_utf8_lossy(&human_output.stdout.bytes);
    assert!(
        human_output.contains("review verdict: VERDICT: FAIL"),
        "{human_output}"
    );
    assert!(
        human_output.contains("settlement: succeeded"),
        "{human_output}"
    );
    assert!(
        human_output.contains("findings: 1 (available)"),
        "{human_output}"
    );
    let full_output = rig.command(&["output", "composite-output", "--full"])?;
    let full_output = String::from_utf8_lossy(&full_output.stdout.bytes);
    assert!(
        full_output.contains(
            "finding: [high] src/lib.rs:1 — The failing path is reachable (fix: Handle x)"
        ),
        "{full_output}"
    );

    let status_output = rig.command(&["status", "composite-output/panel", "--json"])?;
    assert_eq!(code(&status_output), 0, "{status_output:?}");
    let status = support::last_json_record(&status_output.stdout.bytes)?;
    let digest = status["data"]["digests"]
        .as_array()
        .and_then(|digests| {
            digests
                .iter()
                .find(|digest| digest["review_verdict"] == "VERDICT: FAIL")
        })
        .ok_or_else(|| format!("status omitted composite verdict: {status}"))?;
    assert_eq!(digest["state"], "succeeded");
    assert_eq!(digest["findings_count"], 1);
    assert_eq!(digest["findings_available"], true);
    let human_status = rig.command(&["status", "composite-output/panel", "--full"])?;
    let human_status = String::from_utf8_lossy(&human_status.stdout.bytes);
    assert!(
        human_status.contains("verdict=VERDICT: FAIL"),
        "{human_status}"
    );
    assert!(
        human_status.contains("findings=1 (available)"),
        "{human_status}"
    );

    seed_composite_output_graph_with_gate(&rig, "composite-gate-output", &["panel"], true)?;
    let gated_output = rig.command(&["output", "composite-gate-output", "--json"])?;
    let gated_data = support::last_json_record(&gated_output.stdout.bytes)?;
    assert_eq!(code(&gated_output), 0, "{gated_data}");
    assert_eq!(gated_data["data"]["node"], "panel");

    seed_composite_output_graph(&rig, "multi-output", &["alpha", "beta"])?;
    append_owned_expansion_child(
        &rig,
        "multi-output",
        "alpha--review",
        "alpha--review--slice",
    )?;
    let ambiguous_output = rig.command(&["output", "multi-output", "--json"])?;
    assert_ne!(code(&ambiguous_output), 0);
    let ambiguous = support::last_json_record(&ambiguous_output.stdout.bytes)?;
    assert_eq!(ambiguous["error"]["code"], "AMBIGUOUS_TARGET");
    let message = ambiguous["error"]["message"]
        .as_str()
        .ok_or("ambiguity message")?;
    assert!(message.contains("multi-output/alpha"), "{message}");
    assert!(message.contains("multi-output/beta"), "{message}");
    assert!(!message.contains("alpha--review"), "{message}");
    assert!(!message.contains("alpha--review--slice"), "{message}");
    assert!(!message.contains("beta--review"), "{message}");
    let explicit = rig.command(&["output", "multi-output/alpha", "--json"])?;
    assert_eq!(
        code(&explicit),
        0,
        "{}",
        String::from_utf8_lossy(&explicit.stdout.bytes)
    );
    Ok(())
}

fn receipt_output_reports_unknown_route_for_settled_lost_attempt() -> Result {
    let (rig, record) = persisted_attempt_with(
        "codex",
        "codex/gpt-6.1-sol",
        ("work", "fixture"),
        b"",
        b"",
        0,
        PersistedAttemptOptions {
            lost_before_route: true,
            ..Default::default()
        },
    )?;
    let target = record.key.to_string();
    let attempt_id = record.attempt_id;
    let output = rig.command(&["output", &target, "--part", "receipt", "--json"])?;
    let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
    assert_eq!(code(&output), 0, "{data}");
    for field in [
        "adapter",
        "model",
        "effort",
        "effort_source",
        "family",
        "resolved_from",
    ] {
        assert_eq!(data["data"][field], "unknown", "{field}: {data}");
    }
    assert_eq!(data["data"]["reviewer"]["provenance"], "unknown");
    let actor = provenant_run::fact(record)?
        .reviewer
        .ok_or("reviewer fact")?
        .actor_id;
    assert_eq!(data["data"]["reviewer"]["actor_id"], actor.to_string());
    // The human form is the JSON receipt and attribution, naming the attempt.
    let receipt = data["data"]["receipt"].as_str().ok_or("receipt line")?;
    assert!(receipt.contains(&target), "{receipt}");
    assert!(receipt.contains(&attempt_id.to_string()), "{receipt}");
    let attribution = data["data"]["reviewer_provenance"]
        .as_str()
        .ok_or("reviewer provenance")?;
    assert!(attribution.contains(&actor.to_string()), "{attribution}");
    let human = rig.command(&["output", &target, "--part", "receipt", "--full"])?;
    assert_eq!(code(&human), 0);
    assert_eq!(
        String::from_utf8(human.stdout.bytes)?,
        format!("{receipt}\n{attribution}\n")
    );
    Ok(())
}

fn agy_denial_keeps_raw_step_out_of_terminal_diagnostics() -> Result {
    let step = b"{\"event\":\"step_update\",\"step_update\":{\"conversation_id\":\"fixture-session\",\"step_type\":\"tool_call\",\"text_delta\":\"cat /fixture/private.txt\"}}\n";
    let stdout = [
        step.as_slice(),
        include_bytes!("fixtures/providers/agy/denied-result.jsonl").as_slice(),
    ]
    .concat();
    let (rig, terminal) = persisted_attempt(
        "agy",
        "agy/gemini-3.8-flash",
        ("work", "google-fixture"),
        &stdout,
        b"",
        0,
    )?;
    assert!(matches!(
        &terminal.state,
        provenant_run::AttemptState::Terminal {
            outcome: provenant_run::Outcome::PermissionDenied,
            reason: Some(reason),
            ..
        } if reason.contains("RunCommand") && !reason.contains("cat /fixture/private.txt") && !reason.contains("/fixture/private.txt")
    ));
    let lanes = rig.command(&["status", &terminal.key.to_string(), "--all", "--json"])?;
    assert_eq!(code(&lanes), 0, "{:?}", lanes.stderr.bytes);
    let lanes: Value = serde_json::from_slice(&lanes.stdout.bytes)?;
    let lane = &lanes["data"]["rows"][0];
    assert_eq!(lane["state"], "permission_denied");
    assert_eq!(lane["settlement_class"], "failed");
    for diagnostic in [&lane["reason"], &lane["settlement"]["reason"]] {
        let diagnostic = diagnostic.as_str().ok_or("failure diagnostic")?;
        assert!(!diagnostic.is_empty());
        assert!(!diagnostic.contains("cat /fixture/private.txt"));
        assert!(!diagnostic.contains("/fixture/private.txt"));
    }
    let captured = rig
        .state
        .join("attempts")
        .join(terminal.attempt_id.to_string())
        .join("stdout.log");
    let captured = fs::read_to_string(captured)?;
    assert!(captured.contains("RunCommand"));
    assert!(captured.contains("cat /fixture/private.txt"));
    Ok(())
}

fn agy_denied_command_reaches_result_without_entering_terminal_diagnostics() -> Result {
    let denial = include_bytes!("fixtures/providers/agy/command-denied.stderr");
    // Synthetic partial stdout and the real stderr-only failure case.
    let partial = br#"{"event":"step_update","step_update":{"conversation_id":"fixture-session","step_type":"agent_response","text_delta":"I verified part of the claim."}}"#;
    let failed_response = br#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"I verified part of the claim.","error":"command permission denied","usage":{"input_tokens":0,"output_tokens":0}}}"#;
    for stdout in [
        b"".as_slice(),
        partial.as_slice(),
        failed_response.as_slice(),
    ] {
        let (rig, terminal) = persisted_attempt(
            "agy",
            "agy/gemini-3.8-flash",
            ("work", "google-fixture"),
            stdout,
            denial,
            1,
        )?;
        assert!(matches!(
            terminal.state,
            provenant_run::AttemptState::Terminal {
                outcome: provenant_run::Outcome::Failed,
                ..
            }
        ));
        let lanes = rig.command(&["status", &terminal.key.to_string(), "--all", "--json"])?;
        assert_eq!(code(&lanes), 0, "{:?}", lanes.stderr.bytes);
        let lanes: Value = serde_json::from_slice(&lanes.stdout.bytes)?;
        let lane = &lanes["data"]["rows"][0];
        assert_eq!(lane["state"], "failed");
        assert_eq!(lane["settlement_class"], "failed");
        for diagnostic in [&lane["reason"], &lane["settlement"]["reason"]] {
            let diagnostic = diagnostic.as_str().ok_or("failure diagnostic")?;
            assert!(!diagnostic.is_empty());
            assert!(!diagnostic.contains(r#""command" permission"#), "{lanes}");
            assert!(!diagnostic.contains("jetski:"), "{lanes}");
        }
        let output = rig.command(&["output", &terminal.key.to_string(), "--json"])?;
        assert_eq!(code(&output), 0, "{:?}", output.stderr.bytes);
        let output: Value = serde_json::from_slice(&output.stdout.bytes)?;
        let result = output["data"]["bytes"]["data"]
            .as_str()
            .ok_or("result bytes")?;
        assert!(result.contains(r#""command" permission"#), "{output}");
        if !stdout.is_empty() {
            assert!(
                result.starts_with("I verified part of the claim."),
                "{output}"
            );
        }
    }
    // A valid successful answer wins even when stderr contains a denial notice.
    let success = br###"{"event":"init","conversation_id":"fixture-session","init":{"model":"gemini-3.8-flash"}}
{"event":"result","result":{"conversation_id":"fixture-session","status":"SUCCESS","response":"## Findings\nVerified.\n## Evidence\nChecked the claim.\n```handoff\n{\"schema_version\":2,\"status\":\"done\",\"remaining\":[],\"decisions\":[],\"verify\":[],\"note\":\"verified\"}\n```","error":null,"usage":{"input_tokens":0,"output_tokens":0}}}"###;
    let (rig, terminal) = persisted_attempt(
        "agy",
        "agy/gemini-3.8-flash",
        ("work", "google-fixture"),
        success,
        denial,
        0,
    )?;
    assert!(matches!(
        terminal.state,
        provenant_run::AttemptState::Terminal {
            outcome: provenant_run::Outcome::Succeeded,
            ..
        }
    ));
    let output = rig.command(&["output", &terminal.key.to_string(), "--json"])?;
    assert_eq!(code(&output), 0, "{:?}", output.stderr.bytes);
    let output: Value = serde_json::from_slice(&output.stdout.bytes)?;
    let result = output["data"]["bytes"]["data"]
        .as_str()
        .ok_or("result bytes")?;
    assert!(
        result.starts_with("## Findings\nVerified.\n## Evidence\nChecked the claim."),
        "{output}"
    );
    Ok(())
}

fn opencode_free_pool_cools_second_model() -> Result {
    use provenant_records::{
        ResolvedRoute, RouteConfidentiality, RouteEligibility, RouteReadiness,
    };
    let stdout = br#"{"type":"error","error":{"type":"provider.quota","message":"free tier exhausted","response":{"body":{"error":{"type":"FreeUsageLimitError","message":"fixture free allowance exhausted"}}}}}"#;
    let quota_record = persisted_refusal(
        "opencode",
        "opencode/opencode/deepseek-v4.1-flash-free",
        ("open-code-free", "keyless-free"),
        stdout,
    )?;
    assert_eq!(quota_record.refusals.len(), 1);
    assert_eq!(
        quota_record.refusals[0].pool.as_deref(),
        Some("opencode-free")
    );
    let now = quota_record.refusals[0].observed_unix_seconds;

    let second = ResolvedRoute {
        selection_context: Default::default(),
        diagnostics: Default::default(),
        user_skills: true,
        access: Default::default(),
        extra: Default::default(),
        adapter: "opencode".into(),
        model: "opencode/glm-5.3-flash-free".into(),
        effort: None,
        catalogue_revision: "fixture-catalogue".into(),
        account_key: Some("keyless-free".into()),
        host: "fixture-host".into(),
        alternatives: Default::default(),
        exclusions: vec![],
        eligibility: RouteEligibility::Eligible,
        readiness: RouteReadiness::Ready {
            availability_warning: None,
            extra: Default::default(),
            availability_ref: "fixture-preflight".into(),
            expires_unix_seconds: now + 300,
        },
        confidentiality: RouteConfidentiality {
            extra: Default::default(),
            evidence_ref: "fixture-access".into(),
        },
        pool_selection: None,
    };
    let pools = vec!["opencode-free".to_owned()];
    assert!(matches!(
        provenant_quota::Admission {
            freshness: &provenant_quota::DEFAULT_FRESHNESS,
            policy: &provenant_records::policy::Policy::default(),
            policies: &provenant_providers::quota_policies(provenant_providers::REGISTRY),
            now_unix_seconds: now,
            records: std::slice::from_ref(&quota_record),
            pools: &pools,
        }
        .check(&second),
        Err(provenant_quota::QuotaError::Blocked(
            provenant_quota::AccountBlock::FreeTierRefusal
        ))
    ));
    Ok(())
}

fn opencode_free_limit_records_provider_retry_after() -> Result {
    let stdout = br#"{"type":"error","error":{"type":"provider.free-limit","status":429,"retryAfterMs":5624100}}"#;
    let record = persisted_refusal(
        "opencode",
        "opencode/opencode/deepseek-v4.1-flash-free",
        ("open-code-free", "keyless-free"),
        stdout,
    )?;
    let refusal = &record.refusals[0];
    assert_eq!(refusal.pool.as_deref(), Some("opencode-free"));
    // Refusals have whole-second timestamps, so milliseconds round up.
    assert_eq!(
        refusal.resets_unix_seconds,
        Some(refusal.observed_unix_seconds + 5625)
    );
    assert_eq!(
        refusal.expires_unix_seconds(&provenant_quota::DEFAULT_FRESHNESS)?,
        refusal.observed_unix_seconds + 5625
    );
    Ok(())
}

fn opencode_free_reset_cools_pool_until_reset_and_restores() -> Result {
    use provenant_records::{
        ResolvedRoute, RouteConfidentiality, RouteEligibility, RouteReadiness,
    };
    let fixture_stdout = include_bytes!("../tests/fixtures/providers/opencode/free-limit.jsonl");
    let quota_record = persisted_refusal(
        "opencode",
        "opencode/opencode/deepseek-v4.1-flash-free",
        ("open-code-free", "keyless-free"),
        fixture_stdout,
    )?;
    assert_eq!(quota_record.refusals.len(), 1);
    let refusal = &quota_record.refusals[0];
    assert_eq!(refusal.pool.as_deref(), Some("opencode-free"));
    let now = refusal.observed_unix_seconds;
    let resets = now + 240;
    assert_eq!(refusal.resets_unix_seconds, Some(resets));

    let first = ResolvedRoute {
        selection_context: Default::default(),
        diagnostics: Default::default(),
        user_skills: true,
        access: Default::default(),
        extra: Default::default(),
        adapter: "opencode".into(),
        model: "opencode/deepseek-v4.1-flash-free".into(),
        effort: None,
        catalogue_revision: "fixture-catalogue".into(),
        account_key: Some("keyless-free".into()),
        host: "fixture-host".into(),
        alternatives: Default::default(),
        exclusions: vec![],
        eligibility: RouteEligibility::Eligible,
        readiness: RouteReadiness::Ready {
            availability_warning: None,
            extra: Default::default(),
            availability_ref: "fixture-preflight".into(),
            expires_unix_seconds: resets + 300,
        },
        confidentiality: RouteConfidentiality {
            extra: Default::default(),
            evidence_ref: "fixture-access".into(),
        },
        pool_selection: None,
    };
    let mut second = first.clone();
    second.model = "opencode/glm-5.3-flash-free".into();

    let pools = vec!["opencode-free".to_owned()];
    let admit = |route: &ResolvedRoute, at| {
        provenant_quota::Admission {
            freshness: &provenant_quota::DEFAULT_FRESHNESS,
            policy: &provenant_records::policy::Policy::default(),
            policies: &provenant_providers::quota_policies(provenant_providers::REGISTRY),
            now_unix_seconds: at,
            records: std::slice::from_ref(&quota_record),
            pools: &pools,
        }
        .check(route)
    };

    // Both free models are refused until the stated reset time.
    for at in [now, now + 120, resets - 1] {
        for route in [&first, &second] {
            assert!(matches!(
                admit(route, at),
                Err(provenant_quota::QuotaError::Blocked(
                    provenant_quota::AccountBlock::FreeTierRefusal
                ))
            ));
        }
    }

    // At and after the reset passes, both free models are admitted again.
    admit(&first, resets)?;
    admit(&second, resets)?;
    admit(&first, resets + 10)?;
    admit(&second, resets + 10)?;

    // Missing, null and negative values fall back; long provider waits are retained.
    for (retry_ms, expected_offset) in [
        (None, None),
        (Some(serde_json::Value::Null), None),
        (Some(serde_json::json!(-5000)), None),
        (Some(serde_json::json!(999_999_999)), Some(1_000_000)),
    ] {
        let mut err = serde_json::json!({
            "type": "provider.quota",
            "message": "free tier exhausted",
            "response": {
                "body": {
                    "error": {
                        "type": "FreeUsageLimitError",
                        "message": "fixture free allowance exhausted"
                    }
                }
            }
        });
        if let Some(val) = retry_ms {
            err["retryAfterMs"] = val;
        }
        let payload = serde_json::to_vec(&serde_json::json!({
            "type": "error",
            "error": err
        }))?;
        let record = persisted_refusal(
            "opencode",
            "opencode/opencode/deepseek-v4.1-flash-free",
            ("open-code-free", "keyless-free"),
            &payload,
        )?;
        let record_now = record.refusals[0].observed_unix_seconds;
        assert_eq!(
            record.refusals[0].resets_unix_seconds,
            expected_offset.map(|offset| record_now + offset),
            "failed for retry_ms: {err:?}"
        );
    }

    Ok(())
}

fn agy_individual_quota_cools_model_until_revalidation() -> Result {
    use provenant_records::{
        ResolvedRoute, RouteConfidentiality, RouteEligibility, RouteReadiness,
    };
    let stdout = br#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"Individual quota reached. Resets in 7h23m.","usage":{"input_tokens":0,"output_tokens":0}}}"#;
    let quota_record = persisted_refusal(
        "agy",
        "agy/gemini-3.8-flash",
        ("work", "google-fixture"),
        stdout,
    )?;
    assert_eq!(quota_record.refusals.len(), 1);
    let refusal = &quota_record.refusals[0];
    assert_eq!(
        (refusal.model.as_str(), refusal.pool.as_deref()),
        ("gemini-3.8-flash", None)
    );
    let now = refusal.observed_unix_seconds;
    let resets = now + 7 * 3600 + 23 * 60;
    assert_eq!(refusal.resets_unix_seconds, Some(resets));

    let mut route = ResolvedRoute {
        selection_context: Default::default(),
        diagnostics: Default::default(),
        user_skills: true,
        access: Default::default(),
        extra: Default::default(),
        adapter: "agy".into(),
        model: "gemini-3.8-flash".into(),
        effort: None,
        catalogue_revision: "fixture-catalogue".into(),
        account_key: Some("google-fixture".into()),
        host: "fixture-host".into(),
        alternatives: Default::default(),
        exclusions: vec![],
        eligibility: RouteEligibility::Eligible,
        readiness: RouteReadiness::Ready {
            availability_warning: None,
            extra: Default::default(),
            availability_ref: "fixture-preflight".into(),
            expires_unix_seconds: resets + 300,
        },
        confidentiality: RouteConfidentiality {
            extra: Default::default(),
            evidence_ref: "fixture-access".into(),
        },
        pool_selection: None,
    };
    let admit = |route: &ResolvedRoute, now_unix_seconds| {
        provenant_quota::Admission {
            freshness: &provenant_quota::DEFAULT_FRESHNESS,
            policy: &provenant_records::policy::Policy::default(),
            policies: &provenant_providers::quota_policies(provenant_providers::REGISTRY),
            now_unix_seconds,
            records: std::slice::from_ref(&quota_record),
            pools: &[],
        }
        .check(route)
    };
    // An agy refusal holds the model briefly, then revalidates even though the
    // provider stated a later reset (docs/specs/routing.md).
    for at in [now, now + 299] {
        assert!(matches!(
            admit(&route, at),
            Err(provenant_quota::QuotaError::Blocked(
                provenant_quota::AccountBlock::ScopedRefusal
            ))
        ));
    }
    assert!(now + 300 < resets);
    admit(&route, now + 300)?;
    route.model = "gemini-3.8-pro".into();
    admit(&route, now)?;
    Ok(())
}

// Spec: docs/specs/retry-owner.md#recovery-preserves-work-and-budget
fn declared_stop_writer_retry_uses_the_public_cli() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let mut rig = policy_codex_fixture()?;
    let _cleanup = rig.process_cleanup();
    let account =
        provenant_providers::identity::codex_account(br#"{"tokens":{"account_id":"fixture-one"}}"#)
            .ok_or("account key")?;
    support::register_account(&rig, "codex", "fixture", &account, &rig.root.join("codex"))?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let out = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&out), 0, "{out:?}");
    let tree = rig.project.join(".worktrees/retry-stop");
    let out = rig.execute(
        &git,
        &[
            "worktree",
            "add",
            "-qb",
            "retry-stop",
            tree.to_str().ok_or("tree")?,
        ],
        None,
    )?;
    assert_eq!(code(&out), 0, "{out:?}");
    let lane = run_graph_provider_with_wait(
        &rig,
        "retry-stop",
        json!({
            "id":"writer", "prompt":"fixture partial stop", "access":"worktree_write",
            "worktree":tree, "route":{"adapter":"codex","model":"gpt-6-luna"},
            "on_stop":{"stopped_early":"chair"}
        }),
        "30s",
    )?;
    assert_eq!(lane["state"], "review_required", "{lane}");
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let identity = provenant_cli::fabric::Context::open(roots, &rig.home, &rig.project)?.identity;
    let directory = rig
        .state
        .join("fabric/graphs")
        .join(identity.project.to_string());
    let snapshot = || -> Result<std::collections::BTreeMap<std::path::PathBuf, Vec<u8>>> {
        let mut files = std::collections::BTreeMap::new();
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let name = entry.file_name().to_string_lossy().into_owned();
            if (name.starts_with("graph-retry-stop.") && !name.ends_with(".lock"))
                || name == "retry-stop.events.jsonl"
            {
                files.insert(entry.path(), fs::read(entry.path())?);
            }
        }
        let pending = directory.join("pending/retry-stop.pending");
        if pending.exists() {
            files.insert(pending.clone(), fs::read(pending)?);
        }
        Ok(files)
    };
    let before = snapshot()?;
    let brief = rig.root.join("retry-brief.md");
    let saved_env = rig.env.clone();
    for (k, v) in &mut rig.env {
        if k == "PATH" {
            *v = std::ffi::OsString::from("/fixture/changed/path");
        }
    }
    // Also assert that a refused retry with invalid extension from a changed PATH leaves checkpoint unchanged
    let out = rig.command(&[
        "retry",
        "retry-stop",
        "--extend",
        "limits.unconfigured=1",
        "--json",
    ])?;
    assert_ne!(code(&out), 0, "{out:?}");
    assert_eq!(snapshot()?, before);

    rig.env = saved_env;
    fs::write(&brief, "Complete the original task.")?;
    let out = rig.command(&[
        "retry",
        "retry-stop/writer",
        "--brief-file",
        brief.to_str().ok_or("brief")?,
        "--json",
    ])?;
    let reply: Value = serde_json::from_slice(&out.stdout.bytes)?;
    assert_eq!(code(&out), 0, "{reply}; {out:?}");
    let rows = reply["data"]["rows"].as_array().ok_or("retry rows")?;
    assert!(
        rows.iter()
            .any(|row| row["kind"] == "attempt" && row["attempt_number"] == 2),
        "{reply}"
    );
    Ok(())
}

// Spec: docs/specs/run.md#lane-git-and-import
// The inherited lane Git binding must not become the nested fixture writer's Git.
fn nested_writer_ignores_outer_lane_git() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let temp = tempfile::tempdir()?;
    let wrapper = temp.path().join("outer-git");
    fs::write(&wrapper, "#!/bin/sh\nexit 91\n")?;
    fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o755))?;
    let output = std::process::Command::new(std::env::current_exe()?)
        .args(["--exact", "nested_writer_fixture_child"])
        .env("PROVENANT_GIT", &wrapper)
        .output()?;
    assert!(
        output.status.success(),
        "nested writer failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

/// Name the origin's default branch the way a clone records it. These fixtures
/// add a remote without fetching, and the forge context has no compiled
/// main/master fallback.
/// Spec: docs/specs/run-git.md#one-resolved-forge-context-per-command
fn declare_origin_head(rig: &TestRig, git: &std::path::Path) -> Result {
    let branch = rig.execute(git, &["symbolic-ref", "--short", "HEAD"], None)?;
    assert_eq!(code(&branch), 0, "{branch:?}");
    let branch = String::from_utf8(branch.stdout.bytes.clone())?;
    let target = format!("refs/remotes/origin/{}", branch.trim());
    let out = rig.execute(
        git,
        &["symbolic-ref", "refs/remotes/origin/HEAD", &target],
        None,
    )?;
    assert_eq!(code(&out), 0, "{out:?}");
    Ok(())
}

fn nested_writer_fixture_child() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let _cleanup = rig.process_cleanup();
    for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
        fs::write(rig.project.join(name), "original\n")?;
    }
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let remote = rig.root.join("remote.git");
    for args in [
        vec!["init", "--bare", remote.to_str().ok_or("remote")?],
        vec!["add", "."],
        vec!["commit", "-qm", "base"],
        vec!["remote", "add", "origin", remote.to_str().ok_or("remote")?],
        vec![
            "worktree",
            "add",
            "-qb",
            "nested-writer",
            ".worktrees/nested-writer",
        ],
    ] {
        let out = rig.execute(&git, &args, None)?;
        assert_eq!(code(&out), 0, "{out:?}");
    }
    declare_origin_head(&rig, &git)?;
    let document = rig.project.join("nested-graph.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "nested-graph",
            "nodes": [{"id":"writer", "prompt":"fixture writer shell", "access":"worktree_write",
                "worktree":".worktrees/nested-writer", "delivery":"push",
                "attempt":{"preset":"light"},
                "route":{"adapter":"codex","model":"gpt-6-luna","effort":"low"}}]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", "nested-graph.json"], "25s")?;
    assert_eq!(
        settled.exit(),
        0,
        "{:?}; {}",
        settled.wait,
        settled.checkpoint
    );
    assert_eq!(
        settled.checkpoint["nodes"][0]["state"], "succeeded",
        "{}",
        settled.checkpoint
    );
    Ok(())
}

fn graph_writer_restarts_fresh() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    // Each case owns its repository, state and provider. Overlap their stop and
    // restart cycles while retaining all three independent boundary cases.
    std::thread::scope(|scope| -> Result {
        let cases = [(true, false), (false, false), (true, true)]
            .into_iter()
            .map(|(alternative, dirty)| {
                scope.spawn(move || {
                    graph_writer_restart_case(alternative, dirty).map_err(|error| error.to_string())
                })
            })
            .collect::<Vec<_>>();
        for case in cases {
            case.join().map_err(|_| "restart case panicked")??;
        }
        Ok(())
    })
}

fn graph_writer_restart_case(alternative: bool, dirty: bool) -> Result {
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    fs::write(
        rig.state.join("config.toml"),
        format!(
            "schema_version=1\n[knobs]\n'lanes.sandbox'='on'\n[gc]\nfree_floor='1B'\n[domains.run]\ncontinuation_copy_entries=100000\n[domains.routing.pools]\nwriter-restart=[{{model='codex/gpt-6-luna',weight=1,effort='low'}}{}]\n",
            if alternative {
                ",{model='codex/gpt-6.1-terra',weight=0,effort='low'}"
            } else {
                ""
            }
        ),
    )?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let out = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&out), 0, "{out:?}");
    let tree = rig.project.join(".worktrees/auto-writer");
    let out = rig.execute(
        &git,
        &[
            "worktree",
            "add",
            "-qb",
            "auto-writer",
            tree.to_str().ok_or("tree")?,
        ],
        None,
    )?;
    assert_eq!(code(&out), 0, "{out:?}");
    let prompt = if dirty {
        "fixture policy continuation fixture fresh continuation fixture dirty stop"
    } else {
        "fixture policy continuation fixture fresh continuation"
    };
    let lane = run_graph_provider_with_wait(
        &rig,
        "auto-continuation",
        json!({
            "id":"writer", "prompt":prompt, "access":"worktree_write", "worktree":tree,
            "route": {"alias":"writer-restart"}
        }),
        "30s",
    )?;
    let attempt_dir = rig
        .state
        .join("attempts")
        .join(lane["attempt_id"].as_str().ok_or("attempt")?);
    // The helper reads the node's current attempt. A stopped writer is
    // restarted in place, so that is the successor, not the stopped
    // attempt. The successor is refused before launch when the exclusion
    // leaves no route; its refusal is checked on its record below.
    if alternative {
        assert_eq!(
            lane["state"],
            "succeeded",
            "{lane}\nprovider stderr: {}",
            fs::read_to_string(attempt_dir.join("stderr.log")).unwrap_or_default()
        );
    }
    if alternative {
        assert_eq!(
            fs::read_to_string(tree.join("auto-finished.txt"))?,
            "original brief completed"
        );
    } else {
        assert!(!tree.join("auto-finished.txt").exists());
    }
    let db = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    let mut query = db.prepare("SELECT record FROM attempts ORDER BY sequence")?;
    let records: Vec<Vec<u8>> = query
        .query_map([], |row| row.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    let attempts = records
        .iter()
        .map(|raw| serde_json::from_slice::<provenant_run::AttemptRecord>(raw))
        .collect::<std::result::Result<Vec<_>, _>>()?;
    assert_eq!(attempts.len(), 2);
    // The first attempt is the stopped writer: it settled as uncommitted
    // when it left edits behind, and as needing review otherwise.
    let stopped = if dirty {
        provenant_records::run::Outcome::Uncommitted
    } else {
        provenant_records::run::Outcome::ReviewRequired
    };
    assert!(
        matches!(
            &attempts[0].state,
            provenant_records::run::AttemptState::Terminal { outcome, .. } if *outcome == stopped
        ),
        "{:?}",
        attempts[0].state
    );
    if dirty {
        // The stopped writer committed nothing; its retained edit reached
        // the fresh successor, which committed it with the rest.
        let out = rig.execute(
            &git,
            &[
                "-C",
                tree.to_str().ok_or("tree")?,
                "show",
                "--name-only",
                "--format=",
                "HEAD",
            ],
            None,
        )?;
        assert!(
            String::from_utf8_lossy(&out.stdout.bytes).contains("auto-worktree.txt"),
            "{out:?}"
        );
    }
    assert_ne!(attempts[0].attempt_id, attempts[1].attempt_id);
    assert_eq!(attempts[0].superseded_by, None);
    assert_eq!(attempts[1].retry_of, None);
    assert_eq!(
        attempts[1].profile.knobs.get("routing.graph_exclude"),
        Some(&json!(["codex/gpt-6-luna"]))
    );
    if alternative {
        assert_eq!(
            attempts[1]
                .applied_route
                .as_ref()
                .ok_or("successor route")?
                .model
                .as_deref(),
            Some("codex/gpt-6.1-terra")
        );
        assert!(matches!(
            attempts[1].state,
            provenant_records::run::AttemptState::Terminal {
                outcome: provenant_records::run::Outcome::Succeeded,
                ..
            }
        ));
    } else {
        // A single-member user pool is exhausted by the predecessor
        // exclusion. The successor is refused before provider launch.
        assert_ne!(attempts[1].provider_launched, Some(true));
        assert_eq!(
            attempts
                .iter()
                .filter(|attempt| attempt.provider_launched == Some(true))
                .count(),
            1
        );
    }
    cleanup.disarm();
    Ok(())
}

/// A real owner observation must retain a non-adapter preparation refusal.
fn graph_preparation_refusal_retains_non_adapter_cause() -> Result {
    let rig = policy_codex_fixture()?;
    let _cleanup = rig.process_cleanup();
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let committed = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&committed), 0, "{committed:?}");
    let routes = [
        json!([{"adapter": "codex", "model": "gpt-6-luna", "effort": "low"}]),
        json!([
            {"adapter": "codex", "model": "gpt-6-luna", "effort": "low"},
            {"adapter": "codex", "model": "gpt-6-luna", "effort": "medium"}
        ]),
    ];
    let nodes = routes
        .iter()
        .enumerate()
        .map(|(index, routes)| {
            json!({
                "id": format!("lane-{index}"), "prompt": "reply OK", "access": "read_only",
                "attempt": {"account": "not-registered"}, "routes": routes
            })
        })
        .collect::<Vec<_>>();
    let document = rig.project.join("preparation-refusal.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "preparation-refusal", "nodes": nodes
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", "preparation-refusal.json"], "5s")?;
    let response = json!({"data": {"checkpoint": settled.checkpoint.clone()}});
    assert_eq!(settled.exit(), 1, "{response}");
    for (index, _) in routes.iter().enumerate() {
        let node = response["data"]["checkpoint"]["nodes"]
            .as_array()
            .ok_or("nodes")?
            .iter()
            .find(|node| node["id"] == format!("lane-{index}"))
            .ok_or("node")?;
        assert_eq!(
            node["attempts"].as_array().ok_or("attempts")?.len(),
            1,
            "{node}"
        );
        assert_eq!(
            node["attempts"][0]["stop"], "unregistered_account",
            "{node}"
        );
        assert_eq!(node["state"], "failed", "{response}");
        assert_eq!(node["attempts"][0]["launched"], false, "{node}");
        assert_eq!(
            node["attempts"][0]["outcome"],
            json!({"preparation_refused": "unregistered_account"}),
            "{node}"
        );
        assert_eq!(node["advance_code"], "unregistered_account", "{node}");
        assert_eq!(
            node["advance_note"],
            provenant_records::run::CauseKind::UnregisteredAccount.detail(),
            "{node}"
        );
    }
    Ok(())
}

fn run_graph_provider(rig: &TestRig, graph_id: &str, node: Value) -> Result<Value> {
    run_graph_provider_with_wait(rig, graph_id, node, "5s")
}

// Spec: docs/specs/agent-native.md#31-who-advances-a-graph
// A detached launch is read by nobody and no tick runs: the supervisor that
// settles the lane advances its graph, so the graph settles by itself.
fn a_detached_graph_settles_without_a_reader_or_a_tick() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let _cleanup = rig.process_cleanup();
    let account =
        provenant_providers::identity::codex_account(br#"{"tokens":{"account_id":"fixture-one"}}"#)
            .ok_or("account key")?;
    support::register_account(&rig, "codex", "fixture", &account, &rig.root.join("codex"))?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let commit = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&commit), 0, "{commit:?}");
    let document = rig.root.join("detached.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "detached",
            "nodes": [
                {"id":"first", "prompt":"fixture read only", "access":"read_only",
                    "route":{"adapter":"codex", "model":"gpt-6-luna"}},
                {"id":"second", "prompt":"fixture read only", "access":"read_only",
                    "depends_on":["first"], "route":{"adapter":"codex", "model":"gpt-6-luna"}}
            ]
        }))?,
    )?;
    let (launch, value) =
        rig.launch(&["--file", document.to_str().ok_or("document")?, "--no-wait"])?;
    assert_eq!(code(&launch), 0, "{launch:?}");
    let graph = value["data"]["checkpoint"]["graph_id"]
        .as_str()
        .ok_or("graph id")?
        .to_owned();
    // Only the checkpoint file is read from here on: no status, result or wait.
    let settled = provenant_test_support::wait_for(
        "detached graph settles",
        std::time::Duration::from_secs(60),
        || rig.checkpoint(&graph).ok(),
        |checkpoint| {
            checkpoint.as_ref().is_some_and(|checkpoint| {
                checkpoint["nodes"]
                    .as_array()
                    .is_some_and(|nodes| nodes.iter().all(|node| node["state"] == "succeeded"))
            })
        },
    )?;
    assert!(
        settled.is_some(),
        "the detached graph did not settle without a reader"
    );
    Ok(())
}

// Spec: docs/specs/retry-owner.md#recovery-preserves-work-and-budget
fn detached_graph_retry_reports_discarded_exclusion() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    let account =
        provenant_providers::identity::codex_account(br#"{"tokens":{"account_id":"fixture-one"}}"#)
            .ok_or("account key")?;
    support::register_account(&rig, "codex", "fixture", &account, &rig.root.join("codex"))?;
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    let commit = rig.execute(&git, &["commit", "--allow-empty", "-qm", "base"], None)?;
    assert_eq!(code(&commit), 0, "{commit:?}");
    let document = rig.root.join("stale-exclusion.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "stale-exclusion",
            "exclude": ["legacy-bare-model"],
            "nodes": [{"id":"reader", "prompt":"fixture read only", "access":"read_only",
                "route":{"adapter":"codex", "model":"gpt-6-luna"}}]
        }))?,
    )?;
    // The author's own unresolved exclusion on first launch must error visibly at admission.
    let refusal = rig.command(&["run", "--file", document.to_str().ok_or("document")?])?;
    assert_ne!(code(&refusal), 0, "{refusal:?}");
    let refusal_text = format!(
        "{} {}",
        String::from_utf8_lossy(&refusal.stdout.bytes),
        String::from_utf8_lossy(&refusal.stderr.bytes)
    );
    assert!(refusal_text.contains("legacy-bare-model"), "{refusal_text}");

    // Initial launch succeeds without the unresolvable exclusion.
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "stale-exclusion",
            "nodes": [{"id":"reader", "prompt":"fixture read only", "access":"read_only",
                "route":{"adapter":"codex", "model":"gpt-6-luna"}}]
        }))?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "30s")?;
    assert_eq!(
        settled.checkpoint["nodes"][0]["state"], "succeeded",
        "{}",
        settled.checkpoint
    );

    // Carry over a stale exclusion into the admitted journal record for retry.
    use provenant_core::{CancelToken, Clock, RootInputs, WaitBudget};
    use provenant_fabric_runtime::graph::{FileJournal, GraphJournal};
    use provenant_os::clock::SystemClock;

    let mut inputs = RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let resolved_roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let project = provenant_config::bind_project(
        &resolved_roots,
        provenant_config::ProjectLocation::new(rig.project.join(".git"))?,
    )?
    .project_id();

    let clock = SystemClock::new();
    let cancel = CancelToken::new();
    let budget = WaitBudget::cli(clock.mono_now(), 30)?;
    let mut execution = FileJournal::execution(&resolved_roots.state, project, "stale-exclusion")?
        .ok_or("execution not found")?;
    execution.document.exclude = vec!["legacy-bare-model".into()];
    let mut checkpoint =
        FileJournal::read_checkpoint(&resolved_roots.state, project, "stale-exclusion")?
            .ok_or("checkpoint not found")?;
    checkpoint.plan_digest =
        provenant_fabric_runtime::graph::graph_plan_digest(&execution.document)?.to_string();

    let graphs_dir = resolved_roots
        .state
        .as_path()
        .join("fabric/graphs")
        .join(project.to_string());
    let _ = fs::remove_file(graphs_dir.join("graph-stale-exclusion.json"));
    let _ = fs::remove_file(graphs_dir.join("graph-stale-exclusion.reserved"));
    let _ = fs::remove_file(graphs_dir.join("stale-exclusion.events.jsonl"));

    let mut journal = FileJournal::open(
        &resolved_roots.state,
        project,
        "stale-exclusion",
        budget,
        &cancel,
        &clock,
    )?;
    journal.bind(execution)?;
    journal.save(&checkpoint)?;
    drop(journal);

    let retry = rig.command(&["retry", "stale-exclusion/reader", "--json"])?;
    assert_eq!(code(&retry), 0, "{retry:?}");
    let wait = rig.command(&["wait", "stale-exclusion", "--timeout", "30s", "--json"])?;
    assert_eq!(code(&wait), 0, "{wait:?}");
    let checkpoint = rig.checkpoint("stale-exclusion")?;
    assert_eq!(checkpoint["nodes"][0]["state"], "succeeded", "{checkpoint}");
    assert_eq!(
        checkpoint["nodes"][0]["attempts"][0]["launched"], true,
        "{checkpoint}"
    );
    let status = rig.command(&["status", "stale-exclusion", "--full"])?;
    assert_eq!(code(&status), 0, "{status:?}");
    let text = String::from_utf8_lossy(&status.stdout.bytes);
    assert!(
        text.contains("dropping unrecognised carried graph exclusion")
            && text.contains("legacy-bare-model"),
        "{text}"
    );
    cleanup.disarm();
    Ok(())
}

fn light_graph_delivers_and_applies_preset_per_node() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    let git = provenant_os::git::resolve_git_executable(None).ok_or("git")?;
    for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
        fs::write(rig.project.join(name), "original\n")?;
    }
    let remote = rig.root.join("remote.git");
    for args in [
        vec!["init", "--bare", remote.to_str().ok_or("remote")?],
        vec!["add", "."],
        vec!["commit", "-qm", "base"],
        vec!["remote", "add", "origin", remote.to_str().ok_or("remote")?],
        vec![
            "worktree",
            "add",
            "-qb",
            "light-writer",
            ".worktrees/light-writer",
        ],
    ] {
        let out = rig.execute(&git, &args, None)?;
        assert_eq!(code(&out), 0, "{out:?}");
    }
    declare_origin_head(&rig, &git)?;
    let route = json!({"adapter":"codex","model":"gpt-6-luna","effort":"low"});
    let document = rig.project.join("light-graph.json");
    fs::write(
        &document,
        serde_json::to_vec(
            &json!({"schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":"light-graph","nodes":[
                {"id":"writer","prompt":"fixture writer shell","access":"worktree_write","worktree":".worktrees/light-writer","delivery":"push","attempt":{"preset":"light"},"route":route},
                {"id":"reader","prompt":"fixture read only","access":"read_only","route":route}
            ]}),
        )?,
    )?;
    let settled = rig.run_and_wait(&["--file", "light-graph.json"], "30s")?;
    let response = json!({"data": {"checkpoint": settled.checkpoint.clone()}});
    assert_eq!(settled.exit(), 0, "{response}");
    let nodes = response["data"]["checkpoint"]["nodes"]
        .as_array()
        .ok_or("nodes")?;
    let db = rusqlite::Connection::open(rig.state.join("run.sqlite3"))?;
    for node in nodes {
        let reference = node["attempts"][0]["attempt_ref"]
            .as_str()
            .ok_or("attempt")?;
        let id = reference.rsplit_once('/').ok_or("reference")?.1;
        let bytes: Vec<u8> =
            db.query_row("SELECT record FROM attempts WHERE id=?1", [id], |row| {
                row.get(0)
            })?;
        let record: provenant_run::AttemptRecord = serde_json::from_slice(&bytes)?;
        if node["id"] == "writer" {
            assert_eq!(
                record.profile.knobs.get("lanes.receipts"),
                Some(&json!("none"))
            );
            assert!(record.delivery.is_some(), "{record:?}");
            let pushed = rig.execute(
                &git,
                &[
                    "--git-dir",
                    remote.to_str().ok_or("remote")?,
                    "rev-parse",
                    "refs/heads/light-writer",
                ],
                None,
            )?;
            assert_eq!(code(&pushed), 0, "{pushed:?}");
        } else {
            assert_ne!(
                record.profile.knobs.get("lanes.receipts"),
                Some(&json!("none"))
            );
        }
    }
    cleanup.disarm();
    Ok(())
}

fn run_graph_provider_with_wait(
    rig: &TestRig,
    graph_id: &str,
    node: Value,
    wait: &str,
) -> Result<Value> {
    let unlisted = node["route"]["model"] == "opencode/opencode/uncatalogued-fixture-model";
    let document = rig.root.join(format!("{graph_id}.json"));
    fs::write(
        &document,
        serde_json::to_vec(
            &json!({"schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":graph_id,"nodes":[node]}),
        )?,
    )?;
    let settled = rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], wait)?;
    if unlisted {
        assert!(
            envelope_warns(&settled.launch_value, "not in the catalogue"),
            "{}",
            settled.launch_value
        );
    }
    let response = &settled.launch_value;
    // The wait reports how the graph ended: settled, unsuccessful, needing
    // input or still running when its budget expired.
    assert!(
        [0, 1, 5, 124].contains(&settled.exit()),
        "{response}; {:?}",
        settled.wait
    );
    assert!(response["error"].is_null(), "{response}");
    let lane = provider_lane(rig, &settled.checkpoint["nodes"][0])?;
    if graph_id == "fixture-claude" && !lane["started_at"].is_null() {
        let stderr = String::from_utf8_lossy(&settled.launch.stderr.bytes);
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.starts_with("lane policy: "))
                .count(),
            1,
            "host graph child launch must report once, including candidate fallback: {stderr}"
        );
    }
    Ok(lane)
}
// Project each node from its durable attempt, including a refused successor's
// previous provider attempt. Multi-node fixtures share the CLI launch and wait.
fn provider_lane(rig: &TestRig, node: &Value) -> Result<Value> {
    // The lane is the attempt that ran the provider: a retry refused before
    // launch (a cooled free pool, say) points back at it.
    let latest = &node["attempts"][0];
    let reference = match (&latest["launched"], &latest["key"]["previous_attempt_ref"]) {
        (Value::Bool(false), Value::String(previous)) => Some(previous.as_str()),
        _ => latest["attempt_ref"].as_str(),
    }
    .ok_or_else(|| format!("attempt reference missing: {node}"))?;
    let (_, attempt) = reference.split_once('/').ok_or("attempt reference")?;
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let identity =
        provenant_cli::fabric::Context::open(roots.clone(), &rig.home, &rig.project)?.identity;
    let clock = provenant_os::clock::SystemClock::new();
    let cancel = provenant_core::CancelToken::new();
    let call = provenant_run::Request {
        clock: &clock,
        cancel: &cancel,
    };
    let context = provenant_run::ExecutionContext {
        state_root: roots.state,
        project_id: identity.project,
        actor_id: identity.inbox.actor,
        read_prompts: true,
    };
    let store = provenant_run::RunStore::open(&context, &call)?;
    let record = store.record(attempt.parse()?, &call)?;
    let lane = serde_json::to_value(provenant_cli::run::project_lane(
        &record,
        &[],
        rig.state.as_path(),
        None,
        false,
    ))?;
    Ok(lane)
}

fn opencode_usage_limit_stops_hanging_provider() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let mut rig = TestRig::new()?;
    let cleanup = rig.process_cleanup();
    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("opencode"))?;
    register_opencode_plans(&rig)?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    // Settlement takes about as long as the helper's default wait, so a slow
    // runner can see the lane still running. The stop reason below is the
    // real bound; this wait only has to outlast settlement.
    let lane = run_graph_provider_with_wait(
        &rig,
        "opencode-hanging-limit",
        json!({
            "id":"provider", "prompt":"free limit then hang", "access":"read_only",
            "route":{"adapter":"opencode","model":"opencode/opencode/glm-5.3-flash-free"}
        }),
        "60s",
    )?;
    assert_eq!(lane["state"], "quota_limited", "{lane}");
    let attempt = rig
        .state
        .join("attempts")
        .join(lane["attempt_id"].as_str().ok_or("attempt")?);
    let exit: Value = serde_json::from_slice(&fs::read(attempt.join("process-exit.json"))?)?;
    // Cleanup, rather than a natural exit or the attempt wall deadline, must
    // have ended the provider.
    assert_eq!(exit["stop_reason"], "post_terminal_cleanup", "{exit}");
    assert_eq!(exit["terminal_observed"], true, "{exit}");
    cleanup.disarm();
    Ok(())
}

/// A provider that outlives its lane's done declaration, quiet after OpenCode's
/// `background_wait` notice, is stopped after the hinted grace and settles as
/// a normal completion from the declaration, with the forced-exit warning.
fn opencode_done_then_background_wait_settles_succeeded() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let mut rig = TestRig::new()?;
    let cleanup = rig.process_cleanup();
    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("opencode"))?;
    register_opencode_plans(&rig)?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    let started = std::time::Instant::now();
    let lane = run_graph_provider_with_wait(
        &rig,
        "opencode-done-background",
        json!({
            "id":"provider", "prompt":"done then background wait", "access":"read_only",
            "route":{"adapter":"opencode","model":"opencode/opencode/glm-5.3-flash-free"}
        }),
        // Inside the runner's per-test limit, so a missed stop reports its
        // evidence instead of timing out.
        "20s",
    )?;
    let attempt = rig
        .state
        .join("attempts")
        .join(lane["attempt_id"].as_str().ok_or("attempt")?);
    let evidence = || {
        let mut names: Vec<_> = fs::read_dir(&attempt)
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        let read = |name: &str| fs::read_to_string(attempt.join(name)).unwrap_or_default();
        format!(
            "{lane}\nfiles: {names:?}\nstop-intent: {}\ndeclarations: {}\nprocess-exit: {}\nstderr: {}",
            read("stop-intent.json"),
            read("declarations.jsonl"),
            read("process-exit.json"),
            read("stderr.log"),
        )
    };
    assert_eq!(lane["state"], "succeeded", "{}", evidence());
    // The hinted grace, not the configured 45s or the fixture's 120s park,
    // ended the provider.
    assert!(
        started.elapsed() < std::time::Duration::from_secs(25),
        "{}",
        evidence()
    );
    let exit: Value = serde_json::from_slice(&fs::read(attempt.join("process-exit.json"))?)?;
    assert_eq!(exit["stop_reason"], "declared_done", "{exit}");
    let warning = fs::read_to_string(attempt.join("done-exit-warning.json"))?;
    assert!(
        warning.contains("LANE_EXIT_AFTER_DONE_FORCED")
            && warning.contains("lanes.done_exit_grace_seconds"),
        "{warning}"
    );
    cleanup.disarm();
    Ok(())
}

/// A provider still writing after done is not cut off: with a 2s grace and
/// output every half second for six seconds, it exits on its own.
fn opencode_done_then_chatter_is_not_cut_off() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let mut rig = TestRig::new()?;
    let cleanup = rig.process_cleanup();
    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("opencode"))?;
    register_opencode_plans(&rig)?;
    let config = rig.state.join("config.toml");
    let text = fs::read_to_string(&config)?;
    fs::write(
        &config,
        text.replacen(
            "[knobs]\n",
            "[knobs]\n'lanes.done_exit_grace_seconds'=2\n",
            1,
        ),
    )?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    let lane = run_graph_provider_with_wait(
        &rig,
        "opencode-done-chatter",
        json!({
            "id":"provider", "prompt":"done then chatter", "access":"read_only",
            "route":{"adapter":"opencode","model":"opencode/opencode/glm-5.3-flash-free"}
        }),
        "60s",
    )?;
    assert_eq!(lane["state"], "succeeded", "{lane}");
    let attempt = rig
        .state
        .join("attempts")
        .join(lane["attempt_id"].as_str().ok_or("attempt")?);
    let exit: Value = serde_json::from_slice(&fs::read(attempt.join("process-exit.json"))?)?;
    assert!(exit["stop_reason"].is_null(), "{exit}");
    assert!(!attempt.join("done-exit-warning.json").exists());
    cleanup.disarm();
    Ok(())
}

fn opencode_stderr_live_quota() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    for (prompt_text, expected, stop_reason) in [
        (
            "stderr refusal then hang",
            "quota_limited",
            Some("post_terminal_cleanup"),
        ),
        ("stderr quota mention", "succeeded", None),
    ] {
        let mut rig = TestRig::new()?;
        let cleanup = rig.process_cleanup();
        let bin = rig.root.join("provider/bin");
        fs::create_dir_all(&bin)?;
        rig.copy_executable(&std::env::current_exe()?, &bin.join("opencode"))?;
        register_opencode_plans(&rig)?;
        rig.env.retain(|(key, _)| key != "PATH");
        rig.env.push((
            "PATH".into(),
            format!("{}:/usr/bin:/bin", bin.display()).into(),
        ));
        // As in opencode_usage_limit_stops_hanging_provider, the wait only
        // has to outlast settlement; the stop reason is the real bound.
        let lane = run_graph_provider_with_wait(
            &rig,
            "stderr-quota",
            json!({
                "id":"provider", "prompt":prompt_text, "access":"read_only",
                "route":{"adapter":"opencode","model":"opencode/opencode/glm-5.3-flash-free"}
            }),
            "60s",
        )?;
        assert_eq!(lane["state"], expected, "{prompt_text}: {lane}");
        if expected == "succeeded" {
            assert_eq!(
                lane["observed_route"]["model"], "opencode/opencode/glm-5.3-flash-free",
                "{lane}"
            );
        }
        let attempt = rig
            .state
            .join("attempts")
            .join(lane["attempt_id"].as_str().ok_or("attempt")?);
        let exit: Value = serde_json::from_slice(&fs::read(attempt.join("process-exit.json"))?)?;
        assert_eq!(
            exit["stop_reason"].as_str(),
            stop_reason,
            "{prompt_text}: {exit}"
        );
        assert_eq!(
            exit["terminal_observed"],
            stop_reason.is_some(),
            "{prompt_text}: {exit}"
        );
        cleanup.disarm();
    }
    Ok(())
}

fn codex_writer_shell_edits_instructions_and_keeps_private_logs() -> Result {
    writer_shell_edits_instructions_and_keeps_private_logs("codex")
}

fn claude_writer_shell_edits_instructions_and_keeps_private_logs() -> Result {
    writer_shell_edits_instructions_and_keeps_private_logs("claude")
}

/// Medium: a real confined writer shell for one primary adapter; each adapter
/// is its own case so a writer launch fits one test's budget. The files are
/// tracked before launch so quarantine/protected-root regressions cannot hide
/// behind a newly created, unprotected instruction filename.
fn writer_shell_edits_instructions_and_keeps_private_logs(adapter: &str) -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    {
        let rig = if adapter == "claude" {
            claude_fixture()?
        } else {
            policy_codex_fixture()?
        };
        let cleanup = rig.process_cleanup();
        let git = provenant_os::git::resolve_git_executable(None).ok_or("Git unavailable")?;
        for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
            fs::write(rig.project.join(name), "original instructions\n")?;
        }
        fs::write(rig.project.join(".gitignore"), "setup-assets/\n")?;
        for args in [
            vec![
                "add",
                "AGENTS.md",
                "CLAUDE.md",
                "GLOBAL-AGENTS.md",
                ".gitignore",
            ],
            vec!["commit", "-qm", "instructions"],
        ] {
            let out = rig.execute(&git, &args, None)?;
            assert_eq!(code(&out), 0, "{out:?}");
        }
        // A plain Git worktree has no Provenant creation receipt. Setup scripts
        // may leave ignored files and links without making it unsafe to launch.
        let created = rig.execute(
            &git,
            &[
                "worktree",
                "add",
                "-b",
                "shell-evidence",
                ".worktrees/shell-evidence",
                "HEAD",
            ],
            None,
        )?;
        assert_eq!(code(&created), 0, "{created:?}");
        let tree = rig.project.join(".worktrees/shell-evidence");
        fs::create_dir_all(tree.join("setup-assets"))?;
        fs::write(tree.join("setup-assets/installed.txt"), "setup output\n")?;
        std::os::unix::fs::symlink("installed.txt", tree.join("setup-assets/current"))?;
        let mut node = json!({
            "id":"writer", "prompt":"fixture writer shell", "access":"worktree_write",
            "worktree":".worktrees/shell-evidence", "delivery":"none",
            "attempt":{"preset":"light"},
            "route": if adapter == "claude" {
                json!({"adapter":"claude","model":"claude-sonnet-5-5","effort":"medium"})
            } else {
                json!({"adapter":"codex","model":"gpt-6-luna","effort":"low"})
            }
        });
        if adapter == "claude" {
            node["attempt"]["account"] = json!("pro");
        }
        let lane = run_graph_provider_with_wait(&rig, "shell-evidence", node, "30s")?;
        assert_eq!(lane["state"], "succeeded", "{lane}");
        assert_eq!(
            fs::read_to_string(tree.join("setup-assets/current"))?,
            "setup output\n"
        );
        for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
            assert_eq!(
                fs::read_to_string(tree.join(name))?,
                "edited by lane shell\n"
            );
        }
        assert!(!tree.join("shell-scratch").exists());
        // Settlement must import the shell's private Git commit intact.
        let head = rig.execute(
            &git,
            &["-C", tree.to_str().ok_or("tree")?, "show", "HEAD:AGENTS.md"],
            None,
        )?;
        assert_eq!(code(&head), 0, "{head:?}");
        assert_eq!(head.stdout.bytes, b"edited by lane shell\n");
        let id = lane["attempt_id"].as_str().ok_or("attempt")?;
        let output = rig.command(&["output", "shell-evidence/writer#1", "--json"])?;
        let data: Value = serde_json::from_slice(&output.stdout.bytes)?;
        assert_eq!(code(&output), 0, "{data}");
        assert!(
            data["data"]["bytes"]["data"]
                .as_str()
                .is_some_and(|text| text
                    .contains("No delivery was requested; this work has not been delivered.")),
            "{data}"
        );
        let paths = data["data"]["changed_files"]
            .as_array()
            .ok_or("changed files")?;
        let paths = paths
            .iter()
            .map(|path| {
                let path: provenant_records::StructuredPathWire =
                    serde_json::from_value(path.clone())?;
                path.to_path_buf().map_err(Into::into)
            })
            .collect::<Result<Vec<std::path::PathBuf>>>()?;
        for name in ["AGENTS.md", "CLAUDE.md", "GLOBAL-AGENTS.md"] {
            assert!(paths.contains(&tree.join(name)), "{paths:?}");
        }
        // Changed files are host-fact narration, shown by the full view.
        // Spec: docs/specs/lane-contracts.md#result-projection
        let human = rig.command(&["output", "shell-evidence/writer#1", "--full"])?;
        let human = String::from_utf8_lossy(&human.stdout.bytes);
        assert!(
            human.contains(&tree.join("AGENTS.md").display().to_string()),
            "{human}"
        );
        let attempt = rig.state.join("attempts").join(id);
        let result = fs::read_to_string(attempt.join("result.md"))?;
        assert!(
            result.contains("shell completed\nghp_abcdefghijklmnopqrstuvwxyz0123456789"),
            "{result}"
        );
        assert_eq!(
            fs::read_to_string(attempt.join("stderr.log"))?,
            "shell stderr ghp_abcdefghijklmnopqrstuvwxyz0123456789\n"
        );
        assert_private_retention_and_projected_exports(&attempt)?;
        cleanup.disarm();
    }
    Ok(())
}

/// Medium: the public --model front door must warn, launch and preserve the
/// provider's failure rather than refusing the uncatalogued ID at admission.
fn uncatalogued_cli_model_launches_and_surfaces_provider_failure() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    let auth = br#"{"tokens":{"account_id":"fixture-one"}}"#;
    let key = provenant_providers::identity::codex_account(auth).ok_or("account key")?;
    support::register_account(&rig, "codex", "fixture", &key, &rig.root.join("codex"))?;
    let mut launches = Vec::new();
    for (prompt, expected) in [
        ("fixture uncatalogued success", 0),
        ("fixture uncatalogued refusal", 1),
    ] {
        let (launch, value) = rig.launch(&[
            "task",
            prompt,
            "--model",
            "codex/uncatalogued-fixture-model",
        ])?;
        launches.push((expected, launch, value));
    }
    for (expected, launch, value) in launches {
        let settled = rig.wait_launched(launch, value, "30s")?;
        assert_eq!(settled.exit(), expected, "{:?}", settled.wait);
        assert!(
            envelope_warns(&settled.launch_value, "not in the catalogue"),
            "{}",
            settled.launch_value
        );
        let node = settled.checkpoint["nodes"][0]["id"]
            .as_str()
            .ok_or("node id")?;
        let target = format!("{}/{node}#1", settled.graph);
        let output = rig.command(&["output", &target, "--part", "stderr", "--json"])?;
        assert_eq!(code(&output), 0, "{output:?}");
        if expected == 1 {
            assert!(
                String::from_utf8_lossy(&output.stdout.bytes)
                    .contains("fixture provider rejected uncatalogued model"),
                "{output:?}"
            );
        }
    }
    cleanup.disarm();
    Ok(())
}

fn assert_private_retention_and_projected_exports(root: &std::path::Path) -> Result {
    let _mode = provenant_redact::scoped(provenant_redact::Mode::Secrets);
    use provenant_confinement::publication::{Destination, Projector};
    let secret = b"ghp_abcdefghijklmnopqrstuvwxyz0123456789";
    let projector = Projector::new([secret.to_vec()])?;
    // All retained artifacts are owner-only evidence, including decoded results
    // and handoffs. Only the destination projection is safe for export.
    assert_eq!(fs::metadata(root)?.permissions().mode() & 0o077, 0);
    let mut pending = vec![root.to_owned()];
    while let Some(path) = pending.pop() {
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                assert_eq!(
                    entry.metadata()?.permissions().mode() & 0o077,
                    0,
                    "{}",
                    entry.path().display()
                );
                pending.push(entry.path());
            } else if kind.is_file() {
                assert_eq!(
                    entry.metadata()?.permissions().mode() & 0o077,
                    0,
                    "{}",
                    entry.path().display()
                );
                let bytes = fs::read(entry.path())?;
                if std::str::from_utf8(&bytes).is_ok() {
                    let exported = projector.project(Destination::ArtifactExport, &bytes)?;
                    assert!(
                        !exported
                            .bytes()
                            .windows(secret.len())
                            .any(|window| window == secret),
                        "exported plaintext in {}",
                        entry.path().display()
                    );
                    assert!(exported.matches_source(Destination::ArtifactExport, &bytes));
                    assert_eq!(
                        fs::read(entry.path())?,
                        bytes,
                        "export changed local evidence"
                    );
                }
            }
        }
    }
    Ok(())
}

fn raw_capture_settlement_keeps_final_answer_and_redacts_disclosure() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    for mode in ["plain", "escaped"] {
        let lane = run_graph_provider(
            &rig,
            &format!("printed-{mode}"),
            json!({
                "id":"provider", "prompt":format!("fixture printed credential {mode}"), "access":"read_only",
                "route":{"adapter":"codex","model":"gpt-6-luna","effort":"low"}
            }),
        )?;
        assert_eq!(lane["state"], "succeeded", "{lane}");
        let id = lane["attempt_id"].as_str().ok_or("attempt")?;
        let attempt = rig.state.join("attempts").join(id);
        assert_eq!(
            fs::read_to_string(attempt.join("result.md"))?,
            format!(
                "Review in progress.\nFinal answer: credential ghp_abcdefghijklmnopqrstuvwxyz0123456789{DONE_FENCE}"
            )
        );
        assert_eq!(
            fs::read(attempt.join("stderr.log"))?,
            b"diagnostic ghp_abcdefghijklmnopqrstuvwxyz0123456789"
        );
        let stdout = fs::read_to_string(attempt.join("stdout.log"))?;
        for line in stdout.lines() {
            assert!(
                serde_json::from_str::<Value>(line).is_ok(),
                "raw JSONL must remain parseable"
            );
        }
        assert!(stdout.contains("Final answer:"));
        assert!(stdout.contains(if mode == "escaped" {
            r"\u0067hp_"
        } else {
            "ghp_"
        }));
        let target = format!("printed-{mode}/provider#1");
        for part in ["result", "stderr"] {
            let output = rig.command(&["output", &target, "--part", part, "--json"])?;
            assert_eq!(code(&output), 0, "{output:?}");
            let local = String::from_utf8(output.stdout.bytes)?;
            assert!(
                local.contains("ghp_abcdefghijklmnopqrstuvwxyz0123456789"),
                "{local}"
            );
        }
        assert_private_retention_and_projected_exports(&attempt)?;
    }
    // A genuinely damaged retained frame must not turn the preceding progress
    // into a task result, even when the provider later exits with a done handoff.
    let lane = run_graph_provider(
        &rig,
        "printed-corrupt",
        json!({
            "id":"provider", "prompt":"fixture printed credential corrupt", "access":"read_only", "require_findings":true,
            "route":{"adapter":"codex","model":"gpt-6-luna","effort":"low"}
        }),
    )?;
    assert_eq!(lane["state"], "unsettled", "{lane}");
    let id = lane["attempt_id"].as_str().ok_or("attempt")?;
    let attempt = rig.state.join("attempts").join(id);
    assert!(
        fs::read(attempt.join("result.md"))?.is_empty(),
        "progress must not be published as a result"
    );
    let serialized = serde_json::to_string(&lane)?;
    assert!(
        serialized.contains("evidence defect at stdout.log line 3"),
        "{lane}"
    );
    let status = rig.command(&["status", "printed-corrupt", "--json"])?;
    let status: Value = serde_json::from_slice(&status.stdout.bytes)?;
    let node = status["data"]["rows"]
        .as_array()
        .ok_or("status rows")?
        .iter()
        .find(|row| row["kind"] == "node" && row["node_id"] == "provider")
        .ok_or("provider node")?;
    assert_eq!(node["cause_code"], "provider_capture_defect", "{node}");
    assert!(
        node["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("stdout.log line 3")),
        "{node}"
    );
    cleanup.disarm();
    Ok(())
}

fn pool_receipt_excludes_prompt_and_credential_from_artifacts() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    claude_dispatch(false, true)
}

fn graph_node_reads_full_upstream_result_from_its_inputs_directory() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    // This probe asserts the upstream files' read/write confinement boundary.
    writeln!(
        OpenOptions::new()
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[knobs]\n'lanes.sandbox'='on'"
    )?;
    let cleanup = rig.process_cleanup();
    for path in [
        ".cargo/bin",
        ".cargo/registry",
        ".cargo/git",
        "Library/pnpm",
        "Library/Caches/pnpm",
        ".cache/node",
        ".rustup/toolchains",
        ".codex",
        ".claude/hooks",
        ".kiro/settings",
        ".gemini/config",
        ".cursor/extensions",
        ".npm",
    ] {
        fs::create_dir_all(rig.home.join(path))?;
    }
    fs::write(rig.home.join(".rustup/settings.toml"), "")?;
    let route = json!({"adapter":"claude","model":"claude/claude-sonnet-5-5","effort":"medium","account":"pro"});
    fs::write(
        rig.project.join("graph.json"),
        serde_json::to_vec(
            &json!({"schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":"full-inputs","nodes":[
                {"id":"producer","use":"task","prompt":"fixture large result","access":"read_only","route":route},
                {"id":"Review","use":"task","prompt":"fixture case result Review","access":"read_only","route":route},
                {"id":"review","use":"task","prompt":"fixture case result review","access":"read_only","route":route},
                {"id":"consumer","use":"task","prompt":"fixture read upstream file","access":"read_only",
                 "after":["producer","Review","review"],
                 "inputs":[{"node":"producer","outputs":["result"]},
                           {"node":"Review","outputs":["result"]},
                           {"node":"review","outputs":["result"]}],"route":route}
            ]}),
        )?,
    )?;
    let started = rig.command(&["run", "--file", "graph.json", "--json"])?;
    assert_eq!(
        code(&started),
        0,
        "{}",
        String::from_utf8_lossy(&started.stdout.bytes)
    );
    let waited = rig.command(&["wait", "full-inputs", "--timeout", "30s", "--json"])?;
    assert_eq!(code(&waited), 0, "{waited:?}");
    let status = rig.command(&["status", "full-inputs", "--json"])?;
    assert_eq!(code(&status), 0, "{status:?}");
    let status: Value = serde_json::from_slice(&status.stdout.bytes)?;
    assert!(
        status["data"]["rows"].as_array().is_some_and(|rows| {
            rows.iter().any(|row| {
                row["kind"] == "graph"
                    && row["graph_id"] == "full-inputs"
                    && row["state"] == "complete"
            })
        }),
        "{status}"
    );
    // Status deliberately returns unified rows. Inspect the durable checkpoint
    // to verify full input transport and its confinement boundary separately.
    let identity = rig.command(&["fabric", "identity", "--json"])?;
    assert_eq!(code(&identity), 0);
    let identity: Value = serde_json::from_slice(&identity.stdout.bytes)?;
    let project = serde_json::from_value(identity["data"]["project"].clone())?;
    let mut inputs = provenant_core::RootInputs::new(rig.home.clone(), rig.project.clone());
    inputs.state_dir = Some(rig.state.clone());
    let roots = inputs.resolve(&provenant_os::fs::SystemPathResolver)?;
    let checkpoint = provenant_fabric_runtime::graph::FileJournal::read_checkpoint(
        &roots.state,
        project,
        "full-inputs",
    )?
    .ok_or("full-inputs checkpoint")?;
    let checkpoint = serde_json::to_value(checkpoint)?;
    let nodes = checkpoint["nodes"].as_array().ok_or("nodes")?;
    let producer = &nodes[0]["outputs"]["result"];
    assert_eq!(producer["truncated"], true, "{status}");
    assert!(producer["excerpt"].as_str().ok_or("excerpt")?.len() <= 4096);
    let consumer = nodes
        .iter()
        .find(|node| node["id"] == "consumer")
        .ok_or("consumer")?;
    let excerpt = consumer["outputs"]["result"]["excerpt"]
        .as_str()
        .ok_or("consumer excerpt")?;
    let full = (0..2000)
        .map(|n| format!("finding {n:04} body\n"))
        .collect::<String>()
        + "END-OF-LARGE-RESULT";
    assert_eq!(
        without_done(excerpt),
        format!(
            "read {} bytes; tail END-OF-LARGE-RESULT; sibling write denied true; parent listing denied true; Review=case-result-Review; review=case-result-review",
            full.len()
        ),
        "{status}"
    );
    cleanup.disarm();
    Ok(())
}

fn graph_settlement_records_a_failed_advance_for_status() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = claude_fixture()?;
    let cleanup = rig.process_cleanup();
    for path in [
        ".cargo/bin",
        ".cargo/registry",
        ".cargo/git",
        "Library/pnpm",
        "Library/Caches/pnpm",
        ".cache/node",
        ".rustup/toolchains",
        ".codex",
        ".claude/hooks",
        ".kiro/settings",
        ".gemini/config",
        ".cursor/extensions",
        ".npm",
    ] {
        fs::create_dir_all(rig.home.join(path))?;
    }
    fs::write(rig.home.join(".rustup/settings.toml"), "")?;
    let route = json!({"adapter":"claude","model":"claude/claude-sonnet-5-5","effort":"medium","account":"pro"});
    // The dependant names a worktree that was never created, so starting it
    // fails when the first node settles and the guardian advances the graph.
    fs::write(
        rig.project.join("graph.json"),
        serde_json::to_vec(
            &json!({"schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,"graph_id":"broken","nodes":[
                {"id":"first","prompt":"reply OK","access":"read_only","route":route},
                {"id":"second","prompt":"reply OK","access":"worktree_write","worktree":".worktrees/missing","depends_on":["first"],"route":route}
            ]}),
        )?,
    )?;
    let started = rig.command(&["run", "--file", "graph.json", "--json"])?;
    assert_eq!(
        code(&started),
        0,
        "{}",
        String::from_utf8_lossy(&started.stdout.bytes)
    );
    // Status only observes: the guardian's advance is the sole writer here.
    let status = provenant_test_support::wait_for(
        "graph advance error",
        std::time::Duration::from_secs(30),
        || {
            let status = rig.command(&["status", "broken", "--json"])?;
            assert_eq!(code(&status), 0);
            Ok(serde_json::from_slice::<Value>(&status.stdout.bytes)?)
        },
        |status: &Result<Value>| {
            status
                .as_ref()
                .is_ok_and(|status| status["data"]["rows"][0]["reason"].as_str().is_some())
        },
    )
    .map_err(std::io::Error::other)??;
    let error = status["data"]["rows"][0]["reason"]
        .as_str()
        .ok_or("advance error")?;
    // Human rows are bounded, and a missing worktree's reason goes on to name
    // its path, so the view must carry the reason's leading clause (#3835).
    let clause = error.split(';').next().unwrap_or(error);
    let human = rig.command(&["status", "broken"])?;
    assert!(
        String::from_utf8_lossy(&human.stdout.bytes).contains(clause),
        "{}",
        String::from_utf8_lossy(&human.stdout.bytes)
    );
    cleanup.disarm();
    Ok(())
}

#[cfg(target_os = "macos")]
fn graph_launch_reports_provider_update_after_wait_budget() -> Result {
    let mut rig = TestRig::new()?;
    let _cleanup = rig.process_cleanup();
    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("agy"))?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));
    let keychain = rig.home.join("Library/Keychains/login.keychain-db");
    fs::create_dir_all(keychain.parent().ok_or("keychain parent")?)?;
    fs::write(keychain, "fixture")?;
    // `run` takes no wait; the launch allowance bounds a busy provider fence.
    writeln!(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(rig.state.join("config.toml"))?,
        "\n[domains.fabric.graph]\nlaunch_wait_seconds=2\nwriter_provision_seconds=2"
    )?;
    let lock = provenant_os::provider_fence::acquire(
        &rig.state,
        "agy",
        provenant_os::fs::LockMode::Exclusive,
    )?;
    use std::os::unix::fs::MetadataExt;
    let metadata = fs::metadata(rig.state.join("provider-updates/agy.lock"))?;
    let lane = run_graph_provider_with_wait(
        &rig,
        "busy-provider",
        json!({
            "id":"provider", "prompt":format!("report lease status {} {}", metadata.dev(), metadata.ino()),
            "access":"read_only", "route":{"adapter":"agy","model":"gemini-3.8-flash"}
        }),
        "1s",
    )?;
    assert_eq!(lane["state"], "rejected", "{lane}");
    assert_eq!(lane["settlement_class"], "pre_launch_refusal", "{lane}");
    assert!(lane["started_at"].is_null(), "{lane}");
    assert!(lane["applied_route"].is_null(), "{lane}");
    assert_eq!(
        lane["skipped_routes"][0]["cause"], "provider_updating",
        "{lane}"
    );
    drop(lock);
    Ok(())
}

fn graph_codex_commit_source_starts_and_returns_a_verdict() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    fs::write(
        rig.project.join("review-subject.txt"),
        "pinned review subject\n",
    )?;
    provenant_os::fixture::run_git(&rig.project, &["add", "review-subject.txt"])?;
    provenant_os::fixture::run_git(&rig.project, &["commit", "-qm", "fixture subject"])?;
    let head = provenant_os::fixture::run_git(&rig.project, &["rev-parse", "HEAD"])?;
    let head = std::str::from_utf8(&head)?.trim();
    let lane = run_graph_provider(
        &rig,
        "codex-commit-source",
        json!({
            "id":"review", "use":"task", "prompt":"fixture commit source verdict",
            // This probe asserts the immutable source view's denied writes.
            "attempt":{"sandbox":"on"},
            "access":"read_only", "source":{"type":"commit", "commit":head},
            "route":{"adapter":"codex", "model":"gpt-6-luna", "effort":"low"}
        }),
    )?;
    assert_eq!(lane["state"], "succeeded", "{lane}");
    let result = rig
        .state
        .join("attempts")
        .join(lane["attempt_id"].as_str().ok_or("attempt id")?)
        .join("result.md");
    assert!(
        fs::read_to_string(result)?.contains("VERDICT: PASS"),
        "{lane}"
    );
    assert!(!rig.project.join("review-write-sentinel").exists());
    cleanup.disarm();
    Ok(())
}

fn graph_codex_rollout_binds_observed_route_and_missing_rollout_is_explicit() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    for (id, brief, has_rollout) in [
        ("rollout-present", "reply OK", true),
        ("rollout-missing", "fixture missing rollout", false),
    ] {
        let lane = run_graph_provider(
            &rig,
            id,
            json!({
                "id":"provider", "prompt":brief, "access":"read_only",
                "route":{"adapter":"codex","model":"gpt-6-luna","effort":"low"}
            }),
        )?;
        if has_rollout {
            assert_eq!(lane["state"], "succeeded", "{lane}");
            assert_eq!(
                lane["observed_route"]["model"], "codex/gpt-6-luna",
                "{lane}"
            );
            assert!(
                lane["transcript"]["session"]
                    .as_str()
                    .is_some_and(|session| !session.is_empty()),
                "{lane}"
            );
        } else {
            assert_eq!(lane["state"], "succeeded", "{lane}");
            assert!(lane["cause"].is_null(), "{lane}");
            let warnings: Vec<provenant_records::run::SettlementSignal> =
                serde_json::from_value(lane["signals"].clone())?;
            assert!(
                warnings.contains(&provenant_records::run::SettlementSignal::IdentityUnobserved)
            );
            assert!(lane["observed_route"].is_null(), "{lane}");
            assert!(
                lane["transcript"]["session"]
                    .as_str()
                    .is_some_and(|session| !session.is_empty()),
                "{lane}"
            );
            assert!(lane["transcript"]["path"].is_null(), "{lane}");
        }
    }
    cleanup.disarm();
    Ok(())
}

fn graph_host_native_launch_uses_the_provider_contract() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    claude_dispatch(true, false)
}

// Public CLI invariant: absent quota is diagnostic, route selection is exact,
// and a provider refusal cannot turn into a successful smoke receipt.
fn provider_checks_preserve_routes_and_settlement_causes() -> Result {
    let rig = policy_codex_fixture()?;
    let _cleanup = rig.process_cleanup();
    for (label, identity) in [("pass", "fixture-one"), ("fail", "fixture-fail")] {
        let directory = rig.root.join(format!("smoke-{label}"));
        fs::create_dir_all(&directory)?;
        let auth = serde_json::to_vec(&json!({"tokens":{"account_id":identity}}))?;
        fs::write(directory.join("auth.json"), &auth)?;
        let key =
            provenant_providers::identity::codex_account(&auth).ok_or("fixture account key")?;
        support::register_account(&rig, "codex", label, &key, &directory)?;
    }
    let pass = "codex/pass/gpt-6-luna";
    let fail = "codex/fail/gpt-6-luna";
    let out = rig.command(&[
        "check",
        "providers",
        "--route",
        pass,
        "--route",
        fail,
        "--json",
    ])?;
    assert_eq!(code(&out), 0);
    let data: Value = serde_json::from_slice(&out.stdout.bytes)?;
    let rows = data["data"]["rows"].as_array().ok_or("readiness rows")?;
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row["quota"]["coverage"] == "unknown" && row["attempt_id"].is_null())
    );
    let out = rig.command(&["check", "providers", "--route", pass, "--json"])?;
    let data: Value = serde_json::from_slice(&out.stdout.bytes)?;
    let rows = data["data"]["rows"].as_array().ok_or("selected row")?;
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["route"], pass);
    // The native graph fixture is confined on supported CI hosts. Readiness
    // and unknown-quota selection above run on every platform.
    if !graph_fixture_available()? {
        return Ok(());
    }
    let out = rig.command(&[
        "check",
        "providers",
        "--live",
        "--route",
        pass,
        "--route",
        fail,
        "--json",
    ])?;
    assert_eq!(code(&out), 1, "{out:?}");
    let data: Value = serde_json::from_slice(&out.stdout.bytes)?;
    assert_eq!(data["data"]["live"], true);
    let rows = data["data"]["rows"].as_array().ok_or("live rows")?;
    assert_eq!(rows.len(), 2);
    let passed = rows
        .iter()
        .find(|row| row["route"] == pass)
        .ok_or("passing row")?;
    let failed = rows
        .iter()
        .find(|row| row["route"] == fail)
        .ok_or("failing row")?;
    assert_eq!(passed["status"], "pass");
    assert_eq!(passed["cause"], "completed");
    assert_eq!(failed["status"], "fail");
    assert_eq!(failed["cause"], "auth_required");
    // Both routes are probed in one invocation, each with its own attempt and
    // its own settlement cause: neither may report the other's custody refusal.
    let passed_attempt = passed["attempt_id"].as_str().ok_or("passing attempt")?;
    let failed_attempt = failed["attempt_id"].as_str().ok_or("failing attempt")?;
    assert_ne!(passed_attempt, failed_attempt);
    let out = rig.command(&[
        "check",
        "providers",
        "--live",
        "--route",
        pass,
        "--set",
        "concurrency=1",
        "--json",
    ])?;
    assert_eq!(code(&out), 0);
    rig.assert_v1_root_untouched()
}

/// Spec: docs/specs/cli.md#warnings-are-typed-values
fn run_json_carries_launch_warning_source_without_warning_stderr() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let rig = policy_codex_fixture()?;
    let cleanup = rig.process_cleanup();
    let auth = br#"{"tokens":{"account_id":"fixture-one"}}"#;
    let account =
        provenant_providers::identity::codex_account(auth).ok_or("Codex fixture account")?;
    support::register_account(&rig, "codex", "fixture", &account, &rig.root.join("codex"))?;
    let config = rig.state.join("config.toml");
    let mut settings: toml_edit::DocumentMut = fs::read_to_string(&config)?.parse()?;
    settings["unknown"] = toml_edit::value("fixture");
    fs::write(&config, settings.to_string())?;
    let document = rig.root.join("config-warning.json");
    fs::write(
        &document,
        serde_json::to_vec(&json!({
            "schema_version": support::GRAPH_DOCUMENT_SCHEMA_VERSION,
            "graph_id": "config-warning",
            "nodes": [{
                "id": "reader",
                "prompt": "fixture config warning",
                "access": "read_only",
                "route": {"adapter": "codex", "model": "gpt-6-luna"}
            }]
        }))?,
    )?;

    let (out, envelope) = rig.launch(&["--file", document.to_str().ok_or("document path")?])?;
    assert_eq!(code(&out), 0, "{out:?}");
    let warnings = envelope["warnings"].as_array().ok_or("warnings array")?;
    let warning = warnings
        .iter()
        .find(|warning| warning["code"] == "CONFIG_KEY_IGNORED")
        .ok_or("ignored config key warning")?;
    assert_eq!(warning["source"]["layer"], "detected", "{warning}");
    assert_eq!(
        warning["source"]["origin"], "warning:CONFIG_KEY_IGNORED",
        "{warning}"
    );
    assert!(
        warnings.iter().all(|warning| {
            warning["code"].as_str().is_some() && warning["source"]["layer"].as_str().is_some()
        }),
        "every envelope warning needs a code and source: {envelope}"
    );
    assert!(
        !String::from_utf8_lossy(&out.stderr.bytes).contains("warning:"),
        "JSON warning was also written to stderr: {out:?}"
    );
    cleanup.disarm();
    Ok(())
}

/// Issue #3531: an exact model present in the cached discovered layer must
/// resolve through the same effective catalogue `route list` uses, so launch
/// emits no "not in the catalogue" warning. A genuinely unknown model still
/// warns.
fn discovered_exact_model_launch_has_no_catalogue_warning() -> Result {
    if !graph_fixture_available()? {
        return Ok(());
    }
    let mut rig = TestRig::new()?;
    let cleanup = rig.process_cleanup();
    let bin = rig.root.join("provider/bin");
    fs::create_dir_all(&bin)?;
    rig.copy_executable(&std::env::current_exe()?, &bin.join("opencode"))?;
    register_opencode_plans(&rig)?;
    rig.env.retain(|(key, _)| key != "PATH");
    rig.env.push((
        "PATH".into(),
        format!("{}:/usr/bin:/bin", bin.display()).into(),
    ));

    // Publish a discovery snapshot for an exact model absent from the bundled
    // catalogue, using the same private layout the discovery refresh writes.
    let directory = rig.state.join("model-discovery");
    fs::create_dir_all(&directory)?;
    fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
    let snapshot = provenant_routing::DiscoverySnapshot {
        adapter: "opencode".into(),
        observed_at: 1_700_000_000,
        models: vec![provenant_routing::DiscoveredModel {
            model: provenant_routing::ModelId::parse("opencode/opencode/hy4-flash-free")?,
            efforts: Vec::new(),
            controls_known: false,
            effort_suffix: false,
            service_tiers: Vec::new(),
        }],
    };
    let path = directory.join("opencode.json");
    fs::write(&path, serde_json::to_vec(&snapshot)?)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;

    let run_one = |name: &str, model: &str| -> Result<support::Settled> {
        let document = rig.root.join(format!("{name}.json"));
        fs::write(
            &document,
            serde_json::to_vec(&json!({
                "schema_version":support::GRAPH_DOCUMENT_SCHEMA_VERSION,
                "graph_id":name,
                "nodes":[{
                    "id":"provider", "prompt":"exact discovered model", "access":"read_only",
                    "route":{"adapter":"opencode","model":model}
                }]
            }))?,
        )?;
        rig.run_and_wait(&["--file", document.to_str().ok_or("document")?], "30s")
    };

    let discovered = run_one("discovered-exact", "opencode/opencode/hy4-flash-free")?;
    assert_eq!(
        discovered.launch_value["error"],
        Value::Null,
        "{:?}",
        discovered.launch_value
    );
    assert!(
        !envelope_warns(&discovered.launch_value, "not in the catalogue"),
        "discovered exact model warned: {}",
        discovered.launch_value
    );

    let unknown = run_one("unknown-exact", "opencode/opencode/uncatalogued-3531")?;
    assert_eq!(
        unknown.launch_value["error"],
        Value::Null,
        "{:?}",
        unknown.launch_value
    );
    assert!(
        envelope_warns(&unknown.launch_value, "not in the catalogue"),
        "unknown model did not warn: {}",
        unknown.launch_value
    );

    cleanup.disarm();
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    #[cfg(target_os = "macos")]
    if std::env::args_os().next().is_some_and(|arg| {
        std::path::Path::new(&arg)
            .file_name()
            .is_some_and(|name| name == "agy")
    }) {
        return if agy_lease_fixture().is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
    let result = if args
        .first()
        .is_some_and(|s| s == "exec" || s == "run" || s == "--version" || s == "auth" || s == "login")
        // Claude options such as graph input `--add-dir` may precede `-p`.
        || args.iter().any(|s| s == "-p")
    {
        fixture()
    } else {
        // `#[test]` is stripped by rustc in this custom harness, before the
        // dead-code lint can catch it. Test cases here are ordinary functions.
        let source: String = include_str!("graph_provider.rs")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .flat_map(str::chars)
            .filter(|character| !character.is_whitespace())
            .collect();
        let test_attribute = ["#", "[", "test", "]"].concat();
        let conditional_attribute = ["#", "[", "cfg_attr"].concat();
        if source.contains(&test_attribute) || source.contains(&conditional_attribute) {
            let _ = writeln!(
                io::stderr(),
                "dispatch fixture: use ordinary functions, not test or cfg_attr attributes"
            );
            return ExitCode::FAILURE;
        }
        type NamedTest = (&'static str, fn() -> Result);
        let tests: &[NamedTest] = &[
            (
                "a_detached_graph_settles_without_a_reader_or_a_tick",
                a_detached_graph_settles_without_a_reader_or_a_tick,
            ),
            (
                "detached_graph_retry_reports_discarded_exclusion",
                detached_graph_retry_reports_discarded_exclusion,
            ),
            (
                "provider_checks_preserve_routes_and_settlement_causes",
                provider_checks_preserve_routes_and_settlement_causes,
            ),
            (
                "run_json_carries_launch_warning_source_without_warning_stderr",
                run_json_carries_launch_warning_source_without_warning_stderr,
            ),
            (
                "pending_graph_reports_pre_attempt_writer_failure",
                pending_graph_reports_pre_attempt_writer_failure,
            ),
            (
                "distinct_branch_writer_launches_start_without_shared_waits",
                distinct_branch_writer_launches_start_without_shared_waits,
            ),
            (
                "shared_worktree_writers_commit_disjoint_paths",
                shared_worktree_writers_commit_disjoint_paths,
            ),
            (
                "shared_worktree_writers_keep_sibling_edits_uncommitted",
                shared_worktree_writers_keep_sibling_edits_uncommitted,
            ),
            (
                "simultaneous_first_launches_pass_cutover_guard",
                simultaneous_first_launches_pass_cutover_guard,
            ),
            (
                "codex_writer_shell_edits_instructions_and_keeps_private_logs",
                codex_writer_shell_edits_instructions_and_keeps_private_logs,
            ),
            (
                "claude_writer_shell_edits_instructions_and_keeps_private_logs",
                claude_writer_shell_edits_instructions_and_keeps_private_logs,
            ),
            (
                "graph_preparation_refusal_retains_non_adapter_cause",
                graph_preparation_refusal_retains_non_adapter_cause,
            ),
            (
                "light_graph_delivers_and_applies_preset_per_node",
                light_graph_delivers_and_applies_preset_per_node,
            ),
            (
                "uncatalogued_cli_model_launches_and_surfaces_provider_failure",
                uncatalogued_cli_model_launches_and_surfaces_provider_failure,
            ),
            (
                "writer_cli_launches_from_worktree_root",
                writer_cli_launches_from_worktree_root,
            ),
            (
                "writer_cli_branch_binds_the_new_worktree",
                writer_cli_branch_binds_the_new_worktree,
            ),
            (
                "writer_cli_branch_with_remote_base_from_primary_checkout",
                writer_cli_branch_with_remote_base_from_primary_checkout,
            ),
            (
                "writer_cli_branch_with_remote_base_from_linked_checkout",
                writer_cli_branch_with_remote_base_from_linked_checkout,
            ),
            (
                "writer_cli_branch_from_linked_checkout_uses_primary_layout",
                writer_cli_branch_from_linked_checkout_uses_primary_layout,
            ),
            (
                "writer_cli_branch_from_separate_git_directory_uses_saved_primary",
                writer_cli_branch_from_separate_git_directory_uses_saved_primary,
            ),
            (
                "writer_cli_branch_from_bare_linked_checkout_uses_common_layout",
                writer_cli_branch_from_bare_linked_checkout_uses_common_layout,
            ),
            (
                "writer_cli_launches_from_worktree_subdirectory",
                writer_cli_launches_from_worktree_subdirectory,
            ),
            (
                "writer_cli_launches_from_primary_checkout",
                writer_cli_launches_from_primary_checkout,
            ),
            (
                "remote_only_writer_cli_starts_at_remote_tip",
                remote_only_writer_cli_starts_at_remote_tip,
            ),
            #[cfg(target_os = "macos")]
            (
                "graph_launch_reports_provider_update_after_wait_budget",
                graph_launch_reports_provider_update_after_wait_budget,
            ),
            (
                "graph_settlement_records_a_failed_advance_for_status",
                graph_settlement_records_a_failed_advance_for_status,
            ),
            (
                "graph_node_reads_full_upstream_result_from_its_inputs_directory",
                graph_node_reads_full_upstream_result_from_its_inputs_directory,
            ),
            (
                "opencode_done_then_background_wait_settles_succeeded",
                opencode_done_then_background_wait_settles_succeeded,
            ),
            (
                "opencode_done_then_chatter_is_not_cut_off",
                opencode_done_then_chatter_is_not_cut_off,
            ),
            ("opencode_stderr_live_quota", opencode_stderr_live_quota),
            (
                "opencode_usage_limit_stops_hanging_provider",
                opencode_usage_limit_stops_hanging_provider,
            ),
            (
                "pool_receipt_excludes_prompt_and_credential_from_artifacts",
                pool_receipt_excludes_prompt_and_credential_from_artifacts,
            ),
            (
                "raw_capture_settlement_keeps_final_answer_and_redacts_disclosure",
                raw_capture_settlement_keeps_final_answer_and_redacts_disclosure,
            ),
            (
                "receipt_output_reports_unknown_route_for_settled_lost_attempt",
                receipt_output_reports_unknown_route_for_settled_lost_attempt,
            ),
            (
                "output_names_the_attempt_it_reads_and_writes_or_locates_parts",
                output_names_the_attempt_it_reads_and_writes_or_locates_parts,
            ),
            (
                "composite_graph_output_uses_declared_roots_and_exports",
                composite_graph_output_uses_declared_roots_and_exports,
            ),
            (
                "receipt_output_resolves_the_work_key",
                receipt_output_resolves_the_work_key,
            ),
            (
                "receipt_output_carries_catalogue_family_and_role_for_opencode_lane",
                receipt_output_carries_catalogue_family_and_role_for_opencode_lane,
            ),
            (
                "receipt_families_follow_effective_catalogue_overrides",
                receipt_families_follow_effective_catalogue_overrides,
            ),
            (
                "receipt_output_classifies_writers_and_refuses_running_attempts",
                receipt_output_classifies_writers_and_refuses_running_attempts,
            ),
            (
                "opencode_usage_limit_settlement_is_bounded",
                opencode_usage_limit_settlement_is_bounded,
            ),
            (
                "declared_stop_writer_retry_uses_the_public_cli",
                declared_stop_writer_retry_uses_the_public_cli,
            ),
            (
                "continue_in_place_launches_direct_writer_graph",
                continue_in_place_launches_direct_writer_graph,
            ),
            (
                "wip_commit_launches_direct_writer_graph",
                wip_commit_launches_direct_writer_graph,
            ),
            (
                "unheld_dirty_tree_adoption_warns_with_commit",
                unheld_dirty_tree_adoption_warns_with_commit,
            ),
            ("graph_writer_restarts_fresh", graph_writer_restarts_fresh),
            ("nested_writer_fixture_child", nested_writer_fixture_child),
            (
                "nested_writer_ignores_outer_lane_git",
                nested_writer_ignores_outer_lane_git,
            ),
            (
                "host_native_preparation_uses_the_provider_contract",
                host_native_preparation_uses_the_provider_contract,
            ),
            (
                "graph_host_native_launch_uses_the_provider_contract",
                graph_host_native_launch_uses_the_provider_contract,
            ),
            (
                "graph_codex_commit_source_starts_and_returns_a_verdict",
                graph_codex_commit_source_starts_and_returns_a_verdict,
            ),
            (
                "graph_codex_rollout_binds_observed_route_and_missing_rollout_is_explicit",
                graph_codex_rollout_binds_observed_route_and_missing_rollout_is_explicit,
            ),
            (
                "graph_read_only_alias_retries_another_member_after_empty_launch_quota",
                graph_read_only_alias_retries_another_member_after_empty_launch_quota,
            ),
            (
                "named_route_writer_retries_quota_with_partial_work",
                named_route_writer_retries_quota_with_partial_work,
            ),
            (
                "named_route_read_only_retries_quota_with_partial_output",
                named_route_read_only_retries_quota_with_partial_output,
            ),
            (
                "graph_opencode_observes_v2_wal_session",
                graph_opencode_observes_v2_wal_session,
            ),
            (
                "opencode_free_pool_cools_second_model",
                opencode_free_pool_cools_second_model,
            ),
            (
                "opencode_free_limit_records_provider_retry_after",
                opencode_free_limit_records_provider_retry_after,
            ),
            (
                "opencode_free_reset_cools_pool_until_reset_and_restores",
                opencode_free_reset_cools_pool_until_reset_and_restores,
            ),
            (
                "agy_individual_quota_cools_model_until_revalidation",
                agy_individual_quota_cools_model_until_revalidation,
            ),
            (
                "agy_denied_command_reaches_result_without_entering_terminal_diagnostics",
                agy_denied_command_reaches_result_without_entering_terminal_diagnostics,
            ),
            (
                "agy_denial_keeps_raw_step_out_of_terminal_diagnostics",
                agy_denial_keeps_raw_step_out_of_terminal_diagnostics,
            ),
            (
                "codex_capacity_settles_without_quota_refusal",
                codex_capacity_settles_without_quota_refusal,
            ),
            (
                "public_implement_steers_and_resumes_the_same_local_codex_session",
                public_implement_steers_and_resumes_the_same_local_codex_session,
            ),
            (
                "discovered_exact_model_launch_has_no_catalogue_warning",
                discovered_exact_model_launch_has_no_catalogue_warning,
            ),
            (
                "claude_pinned_reader_refused_at_start_succeeds_after_rereading_newer_token",
                claude_pinned_reader_refused_at_start_succeeds_after_rereading_newer_token,
            ),
            (
                "claude_pinned_reader_refused_at_start_without_newer_token_settles_once",
                claude_pinned_reader_refused_at_start_without_newer_token_settles_once,
            ),
            (
                "claude_writer_token_lost_after_work_keeps_handoff_path",
                claude_writer_token_lost_after_work_keeps_handoff_path,
            ),
            (
                "claude_unpinned_alias_single_member_pool_refused_at_start_retries_same_route",
                claude_unpinned_alias_single_member_pool_refused_at_start_retries_same_route,
            ),
            (
                "claude_writer_deadline_after_refusal_with_dirty_work_keeps_lane_token_lost",
                claude_writer_deadline_after_refusal_with_dirty_work_keeps_lane_token_lost,
            ),
            (
                "claude_alias_quota_and_refusal_after_retry_spent_excludes_model",
                claude_alias_quota_and_refusal_after_retry_spent_excludes_model,
            ),
        ];
        let names: Vec<_> = tests.iter().map(|(name, _)| *name).collect();
        provenant_supervisor::fixture::run_libtest(&args, &names, |name| {
            let (_, test) = tests
                .iter()
                .find(|(candidate, _)| *candidate == name)
                .ok_or_else(|| io::Error::other(format!("unknown test: {name}")))?;
            test().map_err(|e| io::Error::other(e.to_string()))
        })
        .map_err(Into::into)
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = writeln!(io::stderr(), "dispatch fixture: {error}");
            ExitCode::FAILURE
        }
    }
}
