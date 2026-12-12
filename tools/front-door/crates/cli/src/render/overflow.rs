use super::{MAX_RESULT_BYTES, RenderError, RenderMode, render};
use provenant_records::warning::{RESULT_TOO_LARGE, Warning};
use provenant_records::{CommandResult, Outcome};
use serde::Serialize;
use std::io::{self, Write};

/// How an unpublished overflow is presented. A successful publication always
/// keeps the command outcome and adds the artifact pointer and warning.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverflowPolicy {
    /// Page the complete result once, warn on stderr and keep the result's
    /// status. The envelope and the exit code both stay with the result.
    Proceed,
    /// Keep the legacy refusal only when publication cannot provide a report.
    Refuse,
}

/// Overflow publication is an I/O seam supplied by the composition root. A
/// committed result is passed once; this function never calls its owner again.
pub fn render_or_publish<T: Serialize>(
    result: &CommandResult<T>,
    mode: RenderMode<'_>,
    writer: &mut impl Write,
    stderr: &mut impl Write,
    publish: impl FnOnce(&CommandResult<T>) -> io::Result<provenant_records::AbsolutePath>,
    policy: OverflowPolicy,
) -> Result<Outcome, RenderError> {
    let launch_receipt = result.error.is_some()
        && matches!(
            result.command.as_str(),
            "run" | "dispatch" | "resume" | "submit"
        )
        && match mode {
            RenderMode::Human { text, .. } | RenderMode::Compact { text, .. } => !text.is_empty(),
            RenderMode::Json => false,
        };
    let first = if launch_receipt {
        // Failed launches still own a receipt. Keep it on stdout and the
        // diagnostic on stderr, just as JSON keeps both in its envelope.
        let receipt = CommandResult {
            schema_version: result.schema_version,
            command: result.command.clone(),
            status: result.status,
            data: &result.data,
            error: None,
            warnings: Vec::new(),
            next: Vec::new(),
        };
        (|| {
            let mut receipt_bytes = Vec::new();
            let mut diagnostic_bytes = Vec::new();
            render(&receipt, mode, &mut receipt_bytes)?;
            render(result, mode, &mut diagnostic_bytes)?;
            if receipt_bytes.len().saturating_add(diagnostic_bytes.len()) > MAX_RESULT_BYTES {
                return Err(RenderError::TooLarge);
            }
            // Reuse the renderer's flush and broken-pipe policy after the
            // complete two-stream result has passed the size checks.
            render(&receipt, mode, writer)?;
            render(result, mode, stderr)
        })()
    } else if !matches!(mode, RenderMode::Json) && result.error.is_some() {
        render(result, mode, stderr)
    } else {
        render(result, mode, writer)
    };
    match first {
        Ok(()) => Ok(result.status),
        Err(RenderError::TooLarge) => {
            #[derive(Serialize)]
            struct Overflow {
                artifact: Option<provenant_records::AbsolutePath>,
            }
            let published = publish(result);
            // Once the complete result is safely published, size alone cannot
            // turn its real outcome into a command failure.
            let policy = if published.is_ok() {
                OverflowPolicy::Proceed
            } else {
                policy
            };
            match policy {
                OverflowPolicy::Refuse => {
                    let (code, message, artifact, repair) = match &published {
                        Ok(path) => (
                            "RESULT_TOO_LARGE",
                            "result exceeds 1 MiB; read the published artifact",
                            Some(path.clone()),
                            "Read the published artifact named in data.artifact for the full result; request a smaller page.",
                        ),
                        Err(_) => (
                            "IO",
                            "cannot publish oversized result; the recorded operation must not be repeated",
                            None,
                            "Inspect the artifact publication error, correct the output path or permissions, then rerun the command.",
                        ),
                    };
                    let mut failure =
                        CommandResult::new(&result.command, Outcome::Error, Overflow { artifact });
                    failure.warnings = result.warnings.clone();
                    failure.error = Some(provenant_records::CommandError::new(
                        code,
                        message,
                        None,
                        vec![provenant_records::command_result::NextStep::condition(
                            repair,
                        )],
                    ));
                    // Human transport includes the pointer using the same typed
                    // path record, escaped as JSON; JSON carries it in data.
                    let human = match &failure.data.artifact {
                        Some(path) => format!(
                            "provenant: {code}: {message}; {}\n",
                            serde_json::to_string(path).map_err(RenderError::Encode)?
                        ),
                        None => format!("provenant: {code}: {message}\n"),
                    };
                    let fallback_mode = match mode {
                        RenderMode::Json => RenderMode::Json,
                        RenderMode::Human { .. } | RenderMode::Compact { .. } => {
                            RenderMode::Human {
                                text: &human,
                                read_only: false,
                                summary: None,
                            }
                        }
                    };
                    if matches!(fallback_mode, RenderMode::Json) {
                        render(&failure, fallback_mode, writer)?;
                    } else {
                        let text_result = CommandResult::new(&result.command, Outcome::Error, ());
                        render(&text_result, fallback_mode, stderr)?;
                    }
                    // A published overflow is handed back so a Refuse caller
                    // exits 3, matching the Error envelope; a failed publication
                    // is already an Error envelope and exits 3 either way.
                    if published.is_ok() {
                        Err(RenderError::TooLarge)
                    } else {
                        Ok(Outcome::Error)
                    }
                }
                OverflowPolicy::Proceed => match published {
                    Ok(path) => {
                        // The complete result is paged once. The pointer keeps
                        // the result's ORIGINAL status so the envelope status
                        // and the exit code agree: a published overflow is not
                        // a command failure.
                        let path_text =
                            serde_json::to_string(&path).map_err(RenderError::Encode)?;
                        // Human transport names the pointer in the same typed
                        // path record; JSON carries it in data.artifact.
                        let human =
                            format!("provenant: result exceeds 1 MiB; paged to {path_text}\n");
                        let fallback_mode = match mode {
                            RenderMode::Json => RenderMode::Json,
                            RenderMode::Human { .. } | RenderMode::Compact { .. } => {
                                RenderMode::Human {
                                    text: &human,
                                    read_only: false,
                                    summary: None,
                                }
                            }
                        };
                        // The paged envelope keeps every warning the reader
                        // already has and the one the page itself raises. Under
                        // --json the cap notice is typed in that envelope, never
                        // written to stderr; human mode routes it through warn.
                        let mut paged = CommandResult::new(
                            &result.command,
                            result.status,
                            Overflow {
                                artifact: Some(path),
                            },
                        );
                        paged.warnings = result.warnings.clone();
                        let notice = Warning::new(
                            RESULT_TOO_LARGE,
                            format!(
                                "[RESULT_TOO_LARGE] {} exceeds 1 MiB (source: COMMAND_RESULT_MAX_BYTES); paged to the owner-published artefact; proceeding",
                                result.command
                            ),
                         provenant_records::warning::detected_source(RESULT_TOO_LARGE))
                        .next_step(provenant_records::command_result::NextStep::condition("Read the published artifact named in data.artifact for the full result; request a smaller page."));
                        // An edge that already wrote a private report named its
                        // path in the cap warning; do not add a second one.
                        let has_cap_warning = paged
                            .warnings
                            .iter()
                            .any(|warning| warning.code.as_ref() == RESULT_TOO_LARGE.as_str());
                        if matches!(mode, RenderMode::Json) {
                            if !has_cap_warning {
                                paged.warnings.push(notice);
                            }
                        } else if !has_cap_warning {
                            provenant_records::warning::warn(notice);
                        }
                        render(&paged, fallback_mode, writer)?;
                        Ok(result.status)
                    }
                    Err(_) => {
                        // A failed publication is a real IO failure: the
                        // recorded operation must not be repeated and the
                        // command exits 3 with its Error envelope.
                        let mut failure = CommandResult::new(
                            &result.command,
                            Outcome::Error,
                            Overflow { artifact: None },
                        );
                        failure.error = Some(provenant_records::CommandError::new(
                            "IO",
                            "cannot publish oversized result; the recorded operation must not be repeated",
                            None,
                            vec![provenant_records::command_result::NextStep::condition(
                                "Inspect the artifact publication error, correct the output path or permissions, then rerun the command.",
                            )],
                        ));
                        let human = "provenant: IO: cannot publish oversized result; the recorded operation must not be repeated\n";
                        let fallback_mode = match mode {
                            RenderMode::Json => RenderMode::Json,
                            RenderMode::Human { .. } | RenderMode::Compact { .. } => {
                                RenderMode::Human {
                                    text: human,
                                    read_only: false,
                                    summary: None,
                                }
                            }
                        };
                        if matches!(fallback_mode, RenderMode::Json) {
                            render(&failure, fallback_mode, writer)?;
                        } else {
                            render(&failure, fallback_mode, stderr)?;
                        }
                        Ok(Outcome::Error)
                    }
                },
            }
        }
        Err(error) => Err(error),
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refused_launch_keeps_its_human_receipt_and_error_on_separate_streams()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut result = CommandResult::new("run", Outcome::Refused, ());
        result.error = Some(provenant_records::CommandError::new(
            "REFUSED",
            "both lanes refused",
            None,
            vec![provenant_records::command_result::NextStep::condition(
                "Resolve both lane rejection reasons, then rerun `provenant run`.",
            )],
        ));
        let receipt = "run run-id\nworktree /fixture/lane (branch)\nfirst rejected: disk floor\nsecond rejected: preparation refused\n";
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let status = render_or_publish(
            &result,
            RenderMode::Human {
                text: receipt,
                read_only: false,
                summary: None,
            },
            &mut output,
            &mut errors,
            |_| unreachable!("bounded receipt does not need publication"),
            OverflowPolicy::Refuse,
        )?;
        assert_eq!(status, Outcome::Refused);
        assert_eq!(String::from_utf8(output)?, receipt);
        assert!(String::from_utf8(errors)?.contains("error [REFUSED]: both lanes refused"));

        // An oversized receipt must publish the complete result without writing
        // either the receipt or diagnostic as a partial two-stream result.
        let oversized_receipt = format!("{receipt}{}", "x".repeat(MAX_RESULT_BYTES));
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let mut published = 0;
        let outcome = render_or_publish(
            &result,
            RenderMode::Human {
                text: &oversized_receipt,
                read_only: false,
                summary: None,
            },
            &mut output,
            &mut errors,
            |_| {
                published += 1;
                provenant_records::AbsolutePath::new(std::path::Path::new("/fixture/result.json"))
                    .map_err(io::Error::other)
            },
            OverflowPolicy::Refuse,
        );
        assert!(matches!(outcome, Ok(Outcome::Refused)), "{outcome:?}");
        assert_eq!(published, 1);
        // The typed path record serialises the root-relative form of the path.
        assert!(String::from_utf8(output)?.contains("fixture/result.json"));
        assert!(!String::from_utf8(errors)?.contains("RESULT_TOO_LARGE"));
        Ok(())
    }

    #[test]
    fn published_oversize_keeps_outcome_and_unpublished_oversize_reports_io()
    -> Result<(), Box<dyn std::error::Error>> {
        let result = CommandResult::new("dispatch", Outcome::Ok, "x".repeat(MAX_RESULT_BYTES));
        let mut output = Vec::new();
        let mut published = 0;
        let outcome = render_or_publish(
            &result,
            RenderMode::Json,
            &mut output,
            &mut Vec::new(),
            |_| {
                published += 1;
                provenant_records::AbsolutePath::new(std::path::Path::new("/fixture/result.json"))
                    .map_err(io::Error::other)
            },
            OverflowPolicy::Refuse,
        );
        assert!(matches!(outcome, Ok(Outcome::Ok)), "{outcome:?}");
        assert_eq!(published, 1);
        let value: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(value["status"], "ok");
        assert!(value["error"].is_null());
        assert!(value["data"]["artifact"].is_object());
        assert!(
            value["warnings"]
                .as_array()
                .unwrap()
                .iter()
                .any(|warning| { warning["code"] == "RESULT_TOO_LARGE" })
        );
        output.clear();
        render_or_publish(
            &result,
            RenderMode::Json,
            &mut output,
            &mut Vec::new(),
            |_| Err(io::ErrorKind::StorageFull.into()),
            OverflowPolicy::Refuse,
        )?;
        let value: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(value["error"]["code"], "IO");
        assert!(value["data"]["artifact"].is_null());
        Ok(())
    }

    #[test]
    fn published_overflow_proceeds_with_the_envelope_status()
    -> Result<(), Box<dyn std::error::Error>> {
        let result = CommandResult::new("dispatch", Outcome::Ok, "x".repeat(MAX_RESULT_BYTES));
        let mut output = Vec::new();
        let mut errors = Vec::new();
        let outcome = render_or_publish(
            &result,
            RenderMode::Json,
            &mut output,
            &mut errors,
            |_| {
                provenant_records::AbsolutePath::new(std::path::Path::new("/fixture/result.json"))
                    .map_err(io::Error::other)
            },
            OverflowPolicy::Proceed,
        );
        // The paged envelope keeps `ok`; the caller exits with this same status
        // so a script's exit code can never disagree with its envelope.
        assert!(matches!(outcome, Ok(Outcome::Ok)), "{outcome:?}");
        let value: serde_json::Value = serde_json::from_slice(&output)?;
        assert_eq!(value["status"], "ok");
        assert!(value["error"].is_null());
        assert!(value["data"]["artifact"].is_object());
        assert!(
            value["warnings"]
                .as_array()
                .ok_or("warnings")?
                .iter()
                .any(|warning| warning["code"] == "RESULT_TOO_LARGE"),
            "{value}"
        );
        let stderr = String::from_utf8(errors)?;
        assert!(stderr.is_empty(), "{stderr}");
        Ok(())
    }
}
