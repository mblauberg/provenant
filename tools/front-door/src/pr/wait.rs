//! Bounded CI polling for a pinned PR head. No progress goes to JSON stdout.
use super::Result;
use provenant_core::retry::{Backoff, RetryCause, is_transient};
use provenant_os::exec::Termination;
use std::{
    path::Path,
    time::{Duration, Instant},
};

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub(super) struct Failure {
    pub code: &'static str,
    pub message: String,
}
pub(super) fn failure(
    code: &'static str,
    message: impl Into<String>,
) -> Box<dyn std::error::Error> {
    Box::new(Failure {
        code,
        message: message.into(),
    })
}
/// First and longest pause between retries of a transient GitHub read.
const RETRY_FIRST: Duration = Duration::from_secs(1);
const RETRY_LAST: Duration = Duration::from_secs(15);
const RATE_LIMIT_FALLBACK: Duration = Duration::from_secs(60);
const UNKNOWN_RESET: &str = "unknown";

/// Reads GitHub within one deadline, retrying transient failures with backoff.
/// Persistent or non-transient failures return at once for the caller to refuse.
pub(super) struct Reader<'a> {
    pub state: &'a Path,
    pub project: &'a Path,
    pub deadline: Instant,
    pub retry_command: String,
}
impl Reader<'_> {
    #[allow(clippy::disallowed_methods)]
    pub fn read(&self, argv: &[&str]) -> Result<provenant_os::exec::ExecOutcome> {
        self.request(argv, false)
    }

    #[allow(clippy::disallowed_methods)]
    pub fn request(
        &self,
        argv: &[&str],
        mutation: bool,
    ) -> Result<provenant_os::exec::ExecOutcome> {
        let backoff = Backoff::new(RETRY_FIRST, 2, RETRY_LAST);
        let mut retries = 0_u64;
        loop {
            let left = self.deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(failure("CI_TIMEOUT", "GitHub wait budget expired"));
            }
            let mut args = argv.to_vec();
            if args.starts_with(&["gh", "api"]) {
                args.insert(2, "--include");
            }
            let mut output = match super::forge_execute(
                self.state,
                self.project,
                &args,
                &provenant_config::ports::Request::new(
                    self.deadline,
                    provenant_core::CancelToken::new(),
                )
                .capped(Duration::from_secs(60)),
                false,
                None,
            ) {
                Ok(output) => output,
                Err(error) if !mutation && error.is::<super::TimedOut>() => {
                    let left = self.deadline.saturating_duration_since(Instant::now());
                    std::thread::sleep(backoff.delay(retries).min(left));
                    retries = retries.saturating_add(1);
                    continue;
                }
                Err(error) => return Err(error),
            };
            let (headers, body) = strip_headers(&output.stdout.bytes);
            output.stdout.bytes = body;
            if output.termination == Termination::Exit(0) {
                return Ok(output);
            }
            if let Some(status) = http_status(&headers) {
                output
                    .stderr
                    .bytes
                    .extend_from_slice(format!("\nHTTP {status}\n").as_bytes());
            }
            let stderr = String::from_utf8_lossy(&output.stderr.bytes);
            let stdout = String::from_utf8_lossy(&output.stdout.bytes);
            let limited = is_rate_limit(&headers, &stderr, &stdout);
            if !limited
                && (mutation
                    || !is_transient(RetryCause::CommandOutput {
                        stderr: &stderr,
                        stdout: &stdout,
                    }))
            {
                return Ok(output);
            }
            if limited {
                let (delay, reset) = rate_delay(&headers, Duration::from_secs(60));
                let delay = delay.max(Duration::from_secs(1));
                provenant_records::warning::warn(
                    provenant_records::warning::Warning::new(
                        provenant_records::warning::GH_RATE_LIMITED,
                        format!("GitHub rate limit; waiting for reset {reset}"),
                        provenant_records::warning::detected_source(
                            provenant_records::warning::GH_RATE_LIMITED,
                        ),
                    )
                    .once_per_change(),
                );
                let left = self.deadline.saturating_duration_since(Instant::now());
                if delay >= left {
                    return Err(failure(
                        "RATE_LIMITED",
                        format!(
                            "GitHub rate limit; reset {reset}; next: {}",
                            self.retry_command
                        ),
                    ));
                }
                std::thread::sleep(delay);
                retries = retries.saturating_add(1);
                continue;
            }
            let left = self.deadline.saturating_duration_since(Instant::now());
            std::thread::sleep(backoff.delay(retries).max(Duration::from_secs(1)).min(left));
            retries = retries.saturating_add(1);
        }
    }
}

// `gh api --include --paginate --slurp` interleaves headers with the
// slurped JSON array. Remove each response header while retaining the pages.
fn strip_headers(bytes: &[u8]) -> (String, Vec<u8>) {
    let mut headers = String::new();
    let mut body = Vec::new();
    let mut position = 0;
    let mut quoted = false;
    let mut escaped = false;
    while position < bytes.len() {
        if !quoted
            && bytes[position..].starts_with(b"HTTP/")
            && (position == 0 || matches!(bytes[position - 1], b'\n' | b'[' | b','))
        {
            let rest = &bytes[position..];
            let end = rest
                .windows(4)
                .position(|part| part == b"\r\n\r\n")
                .map(|i| (i, 4))
                .or_else(|| {
                    rest.windows(2)
                        .position(|part| part == b"\n\n")
                        .map(|i| (i, 2))
                });
            if let Some((end, separator)) = end {
                headers.push_str(&String::from_utf8_lossy(&rest[..end]));
                headers.push('\n');
                position += end + separator;
                continue;
            }
        }
        let byte = bytes[position];
        if quoted {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                quoted = false;
            }
        } else if byte == b'"' {
            quoted = true;
        }
        body.push(byte);
        position += 1;
    }
    (headers, body)
}
fn http_status(headers: &str) -> Option<u16> {
    headers
        .lines()
        .filter_map(|line| {
            let mut parts = line.split_whitespace();
            parts
                .next()?
                .starts_with("HTTP/")
                .then(|| parts.next()?.parse().ok())
                .flatten()
        })
        .next_back()
}
fn is_rate_limit(headers: &str, stderr: &str, stdout: &str) -> bool {
    let text = format!("{headers} {stderr} {stdout}").to_ascii_lowercase();
    text.lines()
        .any(|line| line.starts_with("http/") && line.split_whitespace().nth(1) == Some("429"))
        || text.contains("http 429")
        || text.contains("rate limit")
        || text.contains("abuse detection")
        || (http_status(headers) == Some(403)
            && (text.contains("x-ratelimit-remaining: 0") || text.contains("retry-after:")))
}
#[allow(clippy::disallowed_methods)]
fn rate_delay(headers: &str, fallback: Duration) -> (Duration, String) {
    rate_delay_at(headers, fallback, jiff::Timestamp::now().as_second())
}

/// The retry delay and the time it ends, for a response received at `now`
/// (Unix seconds).
fn rate_delay_at(headers: &str, fallback: Duration, now: i64) -> (Duration, String) {
    let mut retry = None;
    let mut reset = None;
    let mut remaining = None;
    for line in headers.lines() {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.eq_ignore_ascii_case("retry-after") {
            retry = value.trim().parse::<u64>().ok().or_else(|| {
                let date = value.trim().strip_suffix(" GMT")?;
                let timestamp =
                    jiff::Timestamp::strptime("%a, %d %b %Y %H:%M:%S %z", format!("{date} +0000"))
                        .ok()?;
                Some(timestamp.as_second().saturating_sub(now).max(0) as u64)
            });
        } else if name.eq_ignore_ascii_case("x-ratelimit-reset") {
            reset = value.trim().parse::<i64>().ok();
        } else if name.eq_ignore_ascii_case("x-ratelimit-remaining") {
            remaining = value.trim().parse::<u64>().ok();
        }
    }
    // A secondary limit can include the unrelated primary window's headers.
    // Only an exhausted primary window (remaining exactly 0) makes its reset
    // the retry time; otherwise retry after a minute rather than waiting for
    // that window to reset.
    let reset = reset.filter(|_| remaining == Some(0));
    let fallback = fallback.max(RATE_LIMIT_FALLBACK);
    let delay = retry
        .map(Duration::from_secs)
        .or_else(|| reset.map(|at| Duration::from_secs(at.saturating_sub(now).max(0) as u64)))
        .unwrap_or(fallback);
    // Report the time the chosen delay ends, whichever header chose it.
    let at = now.saturating_add(i64::try_from(delay.as_secs()).unwrap_or(i64::MAX));
    let label = if reset.is_none() && retry.is_none() {
        UNKNOWN_RESET.to_owned()
    } else {
        jiff::Timestamp::from_second(at).map_or_else(|_| at.to_string(), |time| time.to_string())
    };
    (delay, label)
}
#[cfg(test)]
#[allow(dead_code, unused_imports)] // Also compiled, unrun, by the harness-less worktrees driver.
mod tests {
    use super::super::observer::Check;
    use super::super::status::{CiCheck, CiCompletion, Required, ci_completion};
    use super::*;
    use provenant_core::GitOid;
    use serde_json::json;

    fn state_for(head: &str, checks: &[Check], required: &[Required]) -> CiCompletion {
        let normalized: Vec<_> = checks
            .iter()
            .map(|check| CiCheck {
                head: check.head.clone(),
                name: check.name.clone(),
                bucket: check.bucket.clone(),
                app: check.app,
            })
            .collect();
        ci_completion("OPEN", head, &normalized, required, &[])
    }
    fn state(checks: &[Check], required: &[Required]) -> CiCompletion {
        let head = checks.first().map_or("", |check| check.head.as_str());
        state_for(head, checks, required)
    }

    fn head() -> GitOid {
        GitOid::parse(&"1".repeat(40)).expect("head")
    }
    fn at(text: &str) -> jiff::Timestamp {
        text.parse().expect("timestamp")
    }
    fn check(name: &str, bucket: &str) -> Check {
        Check {
            head: "head".into(),
            name: name.into(),
            job_id: None,
            bucket: bucket.into(),
            app: None,
            app_slug: None,
            conclusion: None,
            registered: Some(at("2020-01-01T00:00:00Z")),
            url: None,
            excerpt: String::new(),
        }
    }
    fn need(name: &str) -> Required {
        Required {
            name: name.into(),
            app: None,
        }
    }

    #[test]
    fn recorded_rollups_only_complete_green_for_their_current_head() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/ci-rollups.json")).expect("fixture");
        let head = fixture["head"].as_str().expect("head");
        let required = [need("build")];
        let parse = |key: &str| {
            let rollup = &fixture[key];
            let runs = json!({
                "total_count": rollup["total_count"],
                "check_runs": rollup["check_runs"]
            });
            let statuses = rollup["statuses"].clone();
            super::super::observer::parse_pages(&[runs], &[statuses], head)
        };

        let queued = parse("queued_required").expect("queued rollup");
        assert_eq!(state_for(head, &queued, &required), CiCompletion::Pending);

        let stale = &fixture["stale_pass"];
        let stale_page = json!({
            "total_count": stale["total_count"],
            "check_runs": stale["check_runs"]
        });
        assert!(
            super::super::observer::parse_pages(&[stale_page], &[stale["statuses"].clone()], head)
                .is_none()
        );

        let empty = parse("no_checks").expect("empty rollup");
        assert_eq!(state_for(head, &empty, &[]), CiCompletion::Pending);

        let green = parse("all_green").expect("green rollup");
        assert_eq!(state_for(head, &green, &required), CiCompletion::Green);
    }

    /// The cached 18173986 reading: 24 success/skipped check runs and a
    /// pending `verdict` commit status. Wait, status and landing share the
    /// one completion: terminal state settles first, and a declared review
    /// gate is not CI.
    #[test]
    fn a_merged_pr_with_pending_review_gate_settles_a_complete_wait() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("fixtures/ci-18173986.json")).expect("fixture");
        let head = fixture["head"].as_str().expect("head");
        let runs = fixture["runs"].as_array().expect("runs");
        let statuses = fixture["statuses"].as_array().expect("statuses");
        let checks = super::super::observer::parse_pages(runs, statuses, head)
            .expect("cached observation parses");
        assert!(
            checks
                .iter()
                .any(|check| check.name == "verdict" && check.bucket == "pending"),
            "the cached reading holds a pending review gate"
        );
        let normalized: Vec<CiCheck> = checks
            .iter()
            .map(|check| CiCheck {
                head: check.head.clone(),
                name: check.name.clone(),
                bucket: check.bucket.clone(),
                app: check.app,
            })
            .collect();

        // No gate declared: the pending status is counted as CI; an open PR
        // waits, but MERGED settles even a complete wait.
        assert_eq!(
            ci_completion("OPEN", head, &normalized, &[], &[]),
            CiCompletion::Pending
        );
        let open = super::super::status::line_for(18173986, "OPEN", head, Some(&checks), &[]);
        assert_eq!(open.wait_verdict(false), None);
        assert_eq!(open.wait_verdict(true), None);
        let merged = super::super::status::line_for(18173986, "MERGED", head, Some(&checks), &[]);
        assert_eq!(merged.verdict(), Some(true));
        assert_eq!(merged.wait_verdict(false), Some(true));
        assert_eq!(merged.wait_verdict(true), Some(true));

        // The port declares `verdict` as a review gate: it is not CI, so the
        // open head is green and both waits settle.
        let gates = ["verdict".to_owned()];
        let required_gate = [need("verdict")];
        assert_eq!(
            ci_completion("OPEN", head, &normalized, &required_gate, &gates),
            CiCompletion::Green
        );
        let declared =
            super::super::status::line_for(18173986, "OPEN", head, Some(&checks), &gates);
        assert_eq!(declared.wait_verdict(false), Some(true));
        assert_eq!(declared.wait_verdict(true), Some(true));
    }

    #[test]
    fn rate_limit_headers_include_429_and_retry_after_dates() {
        for (headers, stderr, stdout, expected) in [
            ("HTTP/2 429 Too Many Requests", "", "", true),
            (
                "HTTP/2 409 Conflict\r\nX-RateLimit-Remaining: 0",
                "",
                "",
                false,
            ),
            ("HTTP/2 405 Method Not Allowed", "not mergeable", "", false),
            (
                "",
                "unexpected gh arguments: api --include repos/owner/repo/pulls/7",
                "",
                false,
            ),
        ] {
            assert_eq!(is_rate_limit(headers, stderr, stdout), expected);
        }
        let now = "2026-11-03T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second();
        let future = "2100-01-01T00:00:00Z"
            .parse::<jiff::Timestamp>()
            .unwrap()
            .as_second();
        let reset = format!("X-RateLimit-Reset: {future}\r\n");
        let primary = format!("X-RateLimit-Remaining: 0\r\n{reset}");
        let not_exhausted = format!("X-RateLimit-Remaining: 100\r\n{reset}");
        let retry_over_primary = format!("Retry-After: 17\r\n{primary}");
        for (headers, expected_delay, known_reset) in [
            (
                primary.as_str(),
                Duration::from_secs((future - now) as u64),
                true,
            ),
            (reset.as_str(), RATE_LIMIT_FALLBACK, false),
            (not_exhausted.as_str(), RATE_LIMIT_FALLBACK, false),
            ("", RATE_LIMIT_FALLBACK, false),
            ("Retry-After: 17\r\n", Duration::from_secs(17), true),
            (retry_over_primary.as_str(), Duration::from_secs(17), true),
            (
                "Retry-After: Fri, 01 Jan 2100 00:00:00 GMT\r\n",
                Duration::from_secs((future - now) as u64),
                true,
            ),
        ] {
            let (delay, label) = rate_delay_at(headers, Duration::from_secs(1), now);
            assert_eq!(delay, expected_delay, "{headers}");
            let expected_reset = if known_reset {
                jiff::Timestamp::from_second(now + i64::try_from(expected_delay.as_secs()).unwrap())
                    .unwrap()
                    .to_string()
            } else {
                UNKNOWN_RESET.to_owned()
            };
            assert_eq!(label, expected_reset, "{headers}");
        }
        let configured = RATE_LIMIT_FALLBACK * 2;
        assert_eq!(rate_delay_at("", configured, now).0, configured);
    }

    #[test]
    fn paginated_headers_are_removed_without_losing_pages() {
        let response = b"[HTTP/2 200 OK\r\nX-RateLimit-Remaining: 10\r\n\r\n{\"page\":1},\nHTTP/2 200 OK\r\nX-RateLimit-Remaining: 9\r\n\r\n{\"page\":2}]";
        let (headers, body) = strip_headers(response);
        assert!(headers.contains("X-RateLimit-Remaining: 9"));
        let pages: serde_json::Value = serde_json::from_slice(&body).expect("pages");
        assert_eq!(pages, json!([{"page":1},{"page":2}]));
        // Header-looking text and escaped quotes in JSON must not consume
        // the rest of a page or the next page's real headers.
        let response = b"[HTTP/2 200 OK\r\n\r\n{\"summary\":\"[HTTP/2,HTTP/ \\\"quoted\\\" \\\\ tail\"},HTTP/2 200 OK\r\n\r\n{\"page\":2}]";
        let (_, body) = strip_headers(response);
        let pages: serde_json::Value = serde_json::from_slice(&body).expect("pages");
        assert_eq!(
            pages,
            json!([{"summary":"[HTTP/2,HTTP/ \"quoted\" \\ tail"},{"page":2}])
        );
    }

    #[test]
    fn failing_legacy_status_fails_even_with_no_named_requirement() {
        let checks = [check("build", "pass"), check("legacy", "fail")];
        assert_eq!(state(&checks, &[]), CiCompletion::Failed);
    }
    #[test]
    fn ci_requires_registration_and_rejects_failed_unknown_or_pending_checks() {
        let required = vec![need("build"), need("lint")];
        assert_eq!(
            state(&[check("build", "pass")], &required),
            CiCompletion::Pending
        );
        assert_eq!(
            state(
                &[check("build", "pass"), check("lint", "pending")],
                &required
            ),
            CiCompletion::Pending
        );
        assert_eq!(
            state(&[check("build", "pass"), check("lint", "fail")], &required),
            CiCompletion::Failed
        );
        assert_eq!(
            state(
                &[check("build", "pass"), check("lint", "unknown")],
                &required
            ),
            CiCompletion::Unavailable
        );
        assert_eq!(
            state(
                &[
                    check("build", "pass"),
                    check("lint", "pass"),
                    check("optional", "fail")
                ],
                &required
            ),
            CiCompletion::Green
        );
        assert_eq!(state(&[], &[]), CiCompletion::Pending);
        assert_eq!(
            state(&[check("build", "skipping")], &[]),
            CiCompletion::Unavailable
        );
    }

    #[test]
    fn optional_in_progress_check_keeps_a_required_green_head_pending() {
        let checks = [check("build", "pass"), check("slow-optional", "pending")];
        assert_eq!(
            state_for("head", &checks, &[need("build")]),
            CiCompletion::Pending
        );
    }
    #[test]
    fn a_skipped_required_check_has_not_verified_the_head() {
        // Nothing passed: a skipped check alone verifies nothing.
        assert_eq!(
            state(&[check("build", "skipping")], &[]),
            CiCompletion::Unavailable
        );
    }

    /// A required check that concluded skipped cannot later pass, so holding
    /// a passing head pending on it hangs the wait forever (#4205). With
    /// every required check concluded and at least one pass, the head is
    /// green; with no pass at all it stays unavailable.
    #[test]
    fn a_concluded_skipped_required_check_does_not_hold_a_passing_head_pending() {
        let required = vec![need("build"), need("lint")];
        assert_eq!(
            state(
                &[check("build", "pass"), check("lint", "skipping")],
                &required
            ),
            CiCompletion::Green
        );
        assert_eq!(
            state(
                &[check("build", "skipping"), check("lint", "skipping")],
                &required
            ),
            CiCompletion::Unavailable
        );
        // Optional skipped jobs among everything reported are harmless.
        assert_eq!(
            state(&[check("build", "pass"), check("matrix", "skipping")], &[]),
            CiCompletion::Green
        );
    }
    #[test]
    fn a_required_check_from_another_app_does_not_satisfy_the_requirement() {
        let required = vec![Required {
            name: "build".into(),
            app: Some(15368),
        }];
        let mut forged = check("build", "pass");
        forged.app = Some(999);
        assert_eq!(state(&[forged], &required), CiCompletion::Pending);
        let mut genuine = check("build", "pass");
        genuine.app = Some(15368);
        assert_eq!(state(&[genuine], &required), CiCompletion::Green);
        // A forged failure from another app is not the required check either.
        let mut other = check("build", "fail");
        other.app = Some(999);
        let mut genuine = check("build", "pass");
        genuine.app = Some(15368);
        assert_eq!(state(&[other, genuine], &required), CiCompletion::Green);
    }
}
