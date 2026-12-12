use super::*;

#[test]
fn unreadable_reservation_keeps_a_landed_remote_branch() -> Result<(), Box<dyn std::error::Error>> {
    let fixture = CleanupFixture::new()?;
    provenant_os::fixture::run_git(&fixture.project, &["merge", "--no-edit", "-q", "lane/old"])?;
    let landed = GitOid::parse(
        String::from_utf8(provenant_os::fixture::run_git(
            &fixture.project,
            &["rev-parse", "HEAD"],
        )?)?
        .trim(),
    )?;
    fixture.with_context(|context, cancel| {
        let ledger = RefLedger::for_context(context)?;
        let record = record_old_ref(
            context,
            &ledger,
            fixture.endpoint(),
            "lane/old",
            fixture.unlanded,
            cancel,
        )?;
        let target = LandingTarget {
            reference: Some(GitRefName::branch("main").unwrap()),
            tip: landed,
        };
        context
            .project_state
            .mkdir(std::ffi::OsStr::new("damaged-slot"), 0o700)?;
        let slot = context
            .project_state
            .open_verified_directory(std::ffi::OsStr::new("damaged-slot"))?;
        slot.mkdir(std::ffi::OsStr::new("bad-attempt"), 0o700)?;
        std::fs::write(
            slot.current_path()
                .expect("custody slot path")
                .join("bad-attempt")
                .join("reservation.json"),
            b"{",
        )
        .expect("write unreadable reservation fixture");

        let (result, warnings) = provenant_records::warning::capture(|| {
            fixture.with_retirement(context, cancel, &record, |retirement| {
                Ok(sweep_remote(
                    context,
                    &ledger,
                    &record,
                    Some(&target),
                    &[],
                    &remote_fixture_sweep(),
                    retirement,
                    cancel,
                ))
            })
        });
        let outcomes = result?;
        let remote = outcomes
            .iter()
            .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
            .ok_or(worktrees::WorktreeError::InvalidRequest)?;
        assert_eq!(remote.outcome, ArtefactState::Retained, "{remote:?}");
        assert!(
            warnings.iter().any(|warning| {
                warning
                    .message
                    .contains("branch kept because writer custody could not be proven")
                    && warning
                        .message
                        .contains("damaged-slot/bad-attempt/reservation.json")
            }),
            "{warnings:?}"
        );
        assert_eq!(
            remote_tip(
                context,
                "bound",
                fixture.remote.to_str().unwrap(),
                &GitRefName::branch("lane/old").unwrap()
            )
            .unwrap(),
            Some(fixture.unlanded),
            "the remote branch survives unreadable custody evidence"
        );
        Ok(())
    })?;
    Ok(())
}
