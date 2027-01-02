use super::*;
use provenant_config::{ForeignWorktrees, ProjectGcSettings};

#[test]
fn a_pass_that_keeps_foreign_work_leaves_its_branches_and_its_preview()
-> Result<(), Box<dyn std::error::Error>> {
    // The branch was on the remote before a lane first pushed to it.
    let settings = ProjectGcSettings {
        foreign_worktrees: ForeignWorktrees::Keep,
        remote_min_tip_age_days: Some(0),
        ..Default::default()
    };
    landed_branches_stay(RefOrigin::Adopted, &settings, true)
}

#[test]
fn a_kept_ref_pattern_keeps_the_remote_branch_too() -> Result<(), Box<dyn std::error::Error>> {
    let settings = ProjectGcSettings {
        keep_paths: vec!["refs/heads/lane/*".into()],
        remote_min_tip_age_days: Some(0),
        ..Default::default()
    };
    landed_branches_stay(RefOrigin::Created, &settings, false)
}

fn landed_branches_stay(
    origin: RefOrigin,
    settings: &ProjectGcSettings,
    preview_stays_owed: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let fixture = CleanupFixture::new()?;
    fixture.with_context(|context, cancel| {
        let ledger = RefLedger::for_context(context)?;
        let branch = GitRefName::branch("lane/changed").unwrap();
        let record = ledger.record(
            worktrees::RefObservation {
                endpoint: fixture.endpoint(),
                reference: branch.clone(),
                origin,
                tip: fixture.landed,
                recorded_at: provenant_core::WallTime::from_unix_seconds(1).unwrap(),
                attempt_id: None,
                operation_id: None,
            },
            context.clock,
            cancel,
        )?;
        let target = LandingTarget {
            reference: Some(GitRefName::branch("main").unwrap()),
            tip: fixture.landed,
        };
        let sweep = Sweep::new(false).with_retention(&FixtureRetention, settings);
        let outcomes = fixture.with_retirement(context, cancel, &record, |retirement| {
            let mut all = sweep_remote(
                context,
                &ledger,
                &record,
                Some(&target),
                &[],
                &sweep,
                retirement,
                cancel,
            );
            all.extend(collect(
                context,
                Some(target.clone()),
                &sweep,
                &EmptyRetirementLookup,
                Some(retirement),
                cancel,
            ));
            Ok(all)
        })?;
        assert!(
            outcomes
                .iter()
                .all(|outcome| outcome.outcome == ArtefactState::Retained),
            "{outcomes:?}"
        );
        let remote = fixture.remote.to_str().unwrap();
        assert_eq!(
            remote_tip(context, "bound", remote, &branch).unwrap(),
            Some(fixture.landed)
        );
        assert_eq!(worktrees::first_foreign_pass(context)?, preview_stays_owed);
        Ok(())
    })?;
    Ok(())
}
