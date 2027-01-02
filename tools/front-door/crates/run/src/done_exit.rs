//! A lane that declared done ends when its provider goes quiet.
//!
//! Some provider CLIs keep running after their final turn, for example while
//! they wait on a background shell job the model started. Once the lane's
//! accepted declaration is `done` and the provider has been quiet for
//! `lanes.done_exit_grace_seconds`, Run asks custody to stop it with the
//! typed `DeclaredDone` reason. The guardian then ends the provider tree in
//! its ordinary stop path and settlement completes from the declaration.
//! Spec: docs/specs/supervisor.md#a-quiet-provider-after-done-is-ended
use crate::{RECORD_LIMIT, Result, RunError, RunStore, artifacts::read_sealed};
use provenant_core::WallTime;
use provenant_records::{
    Layer, Limit,
    declaration::DeclarationEvidence,
    run::{AttemptRecord, CauseKind, Outcome},
    warning::{self, Warning},
};
use provenant_supervisor::{
    ProviderActivity,
    custody::{self, CustodyError},
    machine::StopReason,
};

/// Attempt file holding the sealed warning message, read into the record.
pub(crate) const WARNING_FILE: &str = "done-exit-warning.json";
const SETTING: &str = "lanes.done_exit_grace_seconds";

/// A due stop and the facts its warning names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DoneExit {
    /// The grace that applied, in seconds.
    pub grace_seconds: u64,
    /// The configured grace and the layer that set it.
    pub configured_seconds: u64,
    pub source: Layer,
    /// The adapter's turn-finished hint shortened the configured grace.
    pub hinted: bool,
    /// Quiet time observed since the later of the declaration and the last output.
    pub quiet_seconds: u64,
}

/// Whether a provider that is still alive after a `done` declaration has been
/// quiet long enough to stop. Quiet counts from the later of the declaration
/// and the last output, so a provider still writing is never cut off. The
/// adapter's turn-finished hint shortens the grace to
/// [`provenant_records::DONE_EXIT_HINTED_GRACE_SECONDS`] when that is shorter.
pub(crate) fn due(
    grace: &Limit,
    declared_at: WallTime,
    activity: ProviderActivity,
    now: WallTime,
) -> Option<DoneExit> {
    if grace.value == 0 {
        return None;
    }
    let quiet_since = activity
        .last_output
        .map_or(declared_at, |last| last.max(declared_at));
    let hinted =
        activity.turn_finished && provenant_records::DONE_EXIT_HINTED_GRACE_SECONDS < grace.value;
    let grace_seconds = if hinted {
        provenant_records::DONE_EXIT_HINTED_GRACE_SECONDS
    } else {
        grace.value
    };
    // A clock that moved backwards has not gone quiet.
    let quiet_micros = now
        .as_micros()
        .saturating_sub(quiet_since.as_micros())
        .max(0)
        .unsigned_abs();
    (u128::from(quiet_micros) >= u128::from(grace_seconds) * 1_000_000).then_some(DoneExit {
        grace_seconds,
        configured_seconds: grace.value,
        source: grace.source,
        hinted,
        quiet_seconds: quiet_micros / 1_000_000,
    })
}

/// Whether a provider exit settles as a natural completion: no host stop, or
/// the done-exit stop.
pub(crate) fn natural_end(stop: Option<StopReason>) -> bool {
    matches!(stop, None | Some(StopReason::DeclaredDone))
}

/// The done-exit success gate. The stop's TERM leaves a signal exit, which the
/// provider decoder reads as a failure; an accepted, valid `done` declaration
/// is what the lane finished on, so it settles as succeeded. Only a failure
/// with no detected cause is the stop's own: a cause the decoder found, such
/// as an identity mismatch, is kept. Writer validation can still veto it
/// afterwards, as for any success.
pub(crate) fn completes(
    stop: Option<StopReason>,
    outcome: Outcome,
    cause: Option<CauseKind>,
    declared: &DeclarationEvidence,
) -> bool {
    stop == Some(StopReason::DeclaredDone)
        && cause.is_none()
        && provenant_records::settlement::classify::budget_completed(outcome, declared)
}

fn message(exit: &DoneExit) -> String {
    let hint = if exit.hinted {
        format!(
            "; the adapter reported its turn finished, shortening the configured {}s",
            exit.configured_seconds
        )
    } else {
        String::new()
    };
    format!(
        "{}: provider still running {}s after the lane declared done and went quiet; stopped after {SETTING} = {}s (source: {}){hint}",
        warning::LANE_EXIT_AFTER_DONE_FORCED.as_str(),
        exit.quiet_seconds,
        exit.grace_seconds,
        exit.source.as_str(),
    )
}

/// The forced-exit warning rebuilt from a durable stop request, for an attempt
/// whose holder stopped before it sealed [`WARNING_FILE`]. Only a request that
/// `declared_done` owns yields it, so a competing stop never does; the grace
/// and its source come from the lane's recorded limits.
pub(crate) fn recovered_warning(reason: StopReason, grace: Option<&Limit>) -> Option<String> {
    let grace = grace.filter(|_| reason == StopReason::DeclaredDone)?;
    Some(format!(
        "{}: provider still running after the lane declared done and went quiet; stopped after {SETTING} = {}s (source: {}); recovered from the stop request",
        warning::LANE_EXIT_AFTER_DONE_FORCED.as_str(),
        grace.value,
        grace.source.as_str(),
    ))
}

/// Request the done-exit stop, then announce it. The warning is sealed and
/// emitted only once `declared_done` owns the attempt's stop request: when
/// another stop already won, that reason keeps its own cause and nothing is
/// announced. The guardian calls the holder synchronously from the loop that
/// reads the request, so the warning is sealed before the guardian acts on it,
/// and a crash between the two repeats here as an already-requested stop.
fn stop_then_announce(
    attempt: &provenant_os::fs::Directory,
    subject: String,
    exit: &DoneExit,
    request: impl FnOnce() -> custody::Result<custody::StopReceipt>,
) -> Result<bool> {
    match request() {
        Ok(custody::StopReceipt::Requested | custody::StopReceipt::AlreadyRequested) => {}
        Err(CustodyError::StopConflict) => return Ok(false),
        Err(error) => return Err(RunError::Io(std::io::Error::other(error.to_string()))),
    }
    let message = message(exit);
    if read_sealed(attempt, WARNING_FILE, RECORD_LIMIT)?.is_none() {
        crate::artifacts::seal(
            attempt,
            WARNING_FILE,
            &crate::db::bytes(&message)?,
            RECORD_LIMIT,
        )?;
    }
    warning::warn(
        Warning::new(
            warning::LANE_EXIT_AFTER_DONE_FORCED,
            message,
            warning::detected_source(warning::LANE_EXIT_AFTER_DONE_FORCED),
        )
        .subject(subject)
        .source(provenant_records::provenance::Source {
            layer: exit.source,
            origin: Some(SETTING.into()),
        })
        .once_per_change(),
    );
    Ok(true)
}

impl RunStore {
    /// Stop a live provider whose lane declared done and then went quiet, and
    /// announce it once the stop is the attempt's own (see [`stop_then_announce`]).
    pub(crate) fn apply_done_exit_policy(
        &self,
        record: &AttemptRecord,
        handle: &custody::CustodyHandle,
        activity: ProviderActivity,
        now: WallTime,
    ) -> Result<bool> {
        let Some(grace) = record
            .limits
            .as_ref()
            .and_then(|limits| limits.done_exit_grace_seconds.as_ref())
        else {
            return Ok(false);
        };
        let attempt = self.attempt_dir(record.attempt_id, false)?;
        let Some(declared_at) = crate::declaration::done_declared_at(&attempt) else {
            return Ok(false);
        };
        let Some(exit) = due(grace, declared_at, activity, now) else {
            return Ok(false);
        };
        stop_then_announce(&attempt, record.attempt_id.to_string(), &exit, || {
            custody::stop_if_unrequested(handle, StopReason::DeclaredDone)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_records::LimitStrength;

    fn at(seconds: i64) -> WallTime {
        WallTime::from_micros(1_000_000_000_000 + seconds * 1_000_000).unwrap()
    }
    fn grace(seconds: u64) -> Limit {
        Limit::new(seconds, Layer::Host, LimitStrength::Default)
    }
    fn activity(last_output: Option<i64>, turn_finished: bool) -> ProviderActivity {
        ProviderActivity {
            last_output: last_output.map(at),
            turn_finished,
        }
    }

    /// Done, then alive and quiet: the stop is due exactly at the grace, and
    /// the warning names the grace and its source.
    #[test]
    fn a_quiet_provider_after_done_is_stopped_at_the_grace() {
        let declared = at(10);
        assert_eq!(
            due(&grace(45), declared, activity(Some(9), false), at(54)),
            None
        );
        let exit = due(&grace(45), declared, activity(Some(9), false), at(55)).unwrap();
        assert_eq!(
            exit,
            DoneExit {
                grace_seconds: 45,
                configured_seconds: 45,
                source: Layer::Host,
                hinted: false,
                quiet_seconds: 45,
            }
        );
        let text = message(&exit);
        assert!(text.starts_with("LANE_EXIT_AFTER_DONE_FORCED: "), "{text}");
        assert!(
            text.contains("lanes.done_exit_grace_seconds = 45s (source: host)"),
            "{text}"
        );
    }

    /// Output after the declaration restarts the quiet period, so a provider
    /// still working after done is never cut off early.
    #[test]
    fn output_after_done_is_not_cut_off() {
        let declared = at(10);
        for now in 11..200 {
            assert_eq!(
                due(
                    &grace(45),
                    declared,
                    activity(Some(now - 1), false),
                    at(now)
                ),
                None
            );
        }
        assert!(due(&grace(45), declared, activity(Some(100), false), at(145)).is_some());
    }

    /// The shape of a real Codex review (#4266): progress messages, the declare
    /// command, minutes of silence, then the review itself. Under the default
    /// grace it arrives; one that never comes still ends at the grace.
    #[test]
    fn a_codex_review_written_in_silence_after_done_survives_the_default_grace() {
        let grace = crate::limits::done_exit_grace(&Default::default()).unwrap();
        let declared = 61;
        let until_stopped = |frames: &[(i64, &'static str)]| {
            let (mut kept, mut last) = (Vec::new(), None);
            for now in 0..3_600 {
                for (_, frame) in frames.iter().filter(|(at, _)| *at == now) {
                    kept.push(*frame);
                    last = Some(now);
                }
                if now >= declared
                    && due(&grace, at(declared), activity(last, false), at(now)).is_some()
                {
                    return (kept, now);
                }
            }
            panic!("a silent provider was never stopped");
        };
        let mut frames = vec![
            (0, "thread.started"),
            (1, "turn.started"),
            (20, "agent_message: progress"),
            (40, "agent_message: progress"),
            (60, "command_execution started: provenant declare --stdin"),
            (declared, "command_execution completed"),
        ];
        assert_eq!(until_stopped(&frames).1, declared + 600);
        frames.extend([
            (declared + 420, "agent_message: findings and VERDICT"),
            (declared + 421, "turn.completed"),
        ]);
        assert_eq!(until_stopped(&frames).0.len(), frames.len());
    }

    /// The adapter's turn-finished hint shortens the grace, never lengthens it,
    /// and zero turns the policy off.
    #[test]
    fn the_turn_finished_hint_only_shortens_the_grace() {
        let declared = at(10);
        let hinted = provenant_records::DONE_EXIT_HINTED_GRACE_SECONDS as i64;
        let exit = due(
            &grace(45),
            declared,
            activity(Some(10), true),
            at(10 + hinted),
        )
        .unwrap();
        assert!(exit.hinted);
        assert_eq!(
            exit.grace_seconds,
            provenant_records::DONE_EXIT_HINTED_GRACE_SECONDS
        );
        assert!(message(&exit).contains("shortening the configured 45s"));
        let exit = due(&grace(2), declared, activity(Some(10), true), at(12)).unwrap();
        assert!(!exit.hinted);
        assert_eq!(exit.grace_seconds, 2);
        assert_eq!(
            due(&grace(0), declared, activity(None, true), at(10_000)),
            None
        );
    }

    /// The forced-exit warning is announced only when the done-exit stop owns
    /// the request: a stop that already won keeps its reason, and the attempt
    /// carries no warning. An own repeated request announces once on disk.
    #[test]
    fn the_warning_is_announced_only_when_the_done_exit_stop_owns_the_request()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let attempt = provenant_os::fs::Directory::open_anchor(temp.path())?;
        let exit = due(&grace(45), at(0), activity(None, false), at(45)).ok_or("due")?;
        let (owned, warnings) = warning::capture(|| {
            stop_then_announce(&attempt, "attempt".into(), &exit, || {
                Err(CustodyError::StopConflict)
            })
        });
        assert!(!owned?);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert!(read_sealed(&attempt, WARNING_FILE, RECORD_LIMIT)?.is_none());

        for receipt in [
            custody::StopReceipt::Requested,
            custody::StopReceipt::AlreadyRequested,
        ] {
            let (owned, warnings) = warning::capture(|| {
                stop_then_announce(&attempt, "attempt".into(), &exit, || Ok(receipt))
            });
            assert!(owned?);
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert_eq!(
                warnings[0].code,
                warning::LANE_EXIT_AFTER_DONE_FORCED.as_str()
            );
        }
        let sealed = read_sealed(&attempt, WARNING_FILE, RECORD_LIMIT)?.ok_or("sealed")?;
        assert!(String::from_utf8(sealed)?.contains("LANE_EXIT_AFTER_DONE_FORCED"));
        Ok(())
    }

    /// A crash between the stop request and the sealed warning still leaves
    /// the warning derivable from the owned request; a competing stop never
    /// yields it.
    #[test]
    fn the_warning_is_recovered_only_from_an_owned_done_exit_stop() {
        let limit = grace(45);
        let text = recovered_warning(StopReason::DeclaredDone, Some(&limit)).unwrap();
        assert!(text.starts_with("LANE_EXIT_AFTER_DONE_FORCED: "), "{text}");
        assert!(
            text.contains("lanes.done_exit_grace_seconds = 45s (source: host)"),
            "{text}"
        );
        for other in [
            StopReason::SupervisorSignal,
            StopReason::ExplicitCancellation,
            StopReason::WallDeadline,
        ] {
            assert_eq!(recovered_warning(other, Some(&limit)), None);
        }
        assert_eq!(recovered_warning(StopReason::DeclaredDone, None), None);
    }

    /// Only the done-exit stop with an accepted done declaration completes;
    /// no other stop and no other declaration is upgraded.
    #[test]
    fn the_done_exit_stop_completes_only_from_a_done_declaration() {
        use provenant_records::handoff::{Handoff, HandoffStatus};
        let declaration = |status| {
            DeclarationEvidence::Accepted(Box::new(
                provenant_records::declaration::SealedDeclaration {
                    schema_version: 1,
                    sequence: 1,
                    request_id: "r".into(),
                    digest: provenant_records::CanonicalV1::file_digest(b"r"),
                    defaulted: Vec::new(),
                    handoff: Handoff {
                        schema_version: 2,
                        status,
                        note: "finished".into(),
                        remaining: Vec::new(),
                        decisions: Vec::new(),
                        verify: Vec::new(),
                        spec_concerns: Vec::new(),
                        write_scope: None,
                        blocked_on: None,
                        extra: Default::default(),
                    },
                },
            ))
        };
        let done = declaration(HandoffStatus::Done);
        let unfinished = declaration(HandoffStatus::StoppedEarly);
        let missing = DeclarationEvidence::Missing;
        let stop = Some(StopReason::DeclaredDone);
        // (stop, decoded outcome, decoded cause, declaration, completes)
        let rows: [(_, _, Option<CauseKind>, &DeclarationEvidence, bool); 9] = [
            (stop, Outcome::Failed, None, &done, true),
            (stop, Outcome::Succeeded, None, &done, true),
            (stop, Outcome::Failed, None, &unfinished, false),
            (stop, Outcome::Failed, None, &missing, false),
            // A cause the decoder found is not the stop's doing (#4174 F2).
            (
                stop,
                Outcome::Failed,
                Some(CauseKind::IdentityMismatch),
                &done,
                false,
            ),
            (
                stop,
                Outcome::Failed,
                Some(CauseKind::ProviderCaptureDefect { line: 1 }),
                &done,
                false,
            ),
            (
                stop,
                Outcome::Succeeded,
                Some(CauseKind::ProviderEarlyStop),
                &done,
                false,
            ),
            (
                Some(StopReason::SupervisorSignal),
                Outcome::Failed,
                None,
                &done,
                false,
            ),
            (None, Outcome::Failed, None, &done, false),
        ];
        for (stop, outcome, cause, declared, expected) in rows {
            assert_eq!(
                completes(stop, outcome, cause, declared),
                expected,
                "{stop:?} {outcome:?} {cause:?}"
            );
        }
        assert!(natural_end(None) && natural_end(stop));
        assert!(!natural_end(Some(StopReason::PostTerminalCleanup)));
    }
}
