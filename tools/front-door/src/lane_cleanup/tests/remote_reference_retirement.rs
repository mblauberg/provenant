use super::*;

#[test]
fn cleanup_resolves_credentials_and_rejects_changed_endpoint()
-> Result<(), Box<dyn std::error::Error>> {
    let fixture = CleanupFixture::new()?;
    let url = format!("file://user:secret@localhost{}", fixture.remote.display());
    provenant_os::fixture::run_git(&fixture.project, &["remote", "set-url", "bound", &url])?;
    let identity = provenant_records::custody::endpoint_identity(&url);
    fixture.with_context(|context, _cancel| {
        let reference = GitRefName::branch("lane/old").unwrap();
        assert_eq!(
            remote_tip(context, "bound", &identity, &reference).unwrap(),
            Some(fixture.unlanded)
        );
        assert!(resolved_endpoint(context, "bound", "file://localhost/other.git").is_err());
        Ok(())
    })?;
    Ok(())
}

#[test]
fn cleanup_keeps_a_distinct_ssh_destination_principal() -> Result<(), Box<dyn std::error::Error>> {
    use provenant_os::fixture::run_git;
    let fixture = CleanupFixture::new()?;
    let path = fixture.remote.to_string_lossy();
    // Two SSH principals at one host and path that can select different
    // repositories, both advertising the same branch and tip.
    let alice = format!("ssh://alice@example.invalid{path}");
    let bob = format!("ssh://bob@example.invalid{path}");
    let alice_identity = provenant_records::custody::endpoint_identity(&alice);
    let bob_identity = provenant_records::custody::endpoint_identity(&bob);
    assert_ne!(alice_identity, bob_identity);
    // Delivery bound the lane to alice; the named remote is later changed
    // to bob, where a branch of the same name and tip is available.
    run_git(&fixture.project, &["remote", "set-url", "bound", &alice])?;
    fixture.with_context(|context, _cancel| {
        assert_eq!(
            resolved_endpoint(context, "bound", &alice_identity).unwrap(),
            alice
        );
        Ok(())
    })?;
    run_git(&fixture.project, &["remote", "set-url", "bound", &bob])?;
    fixture.with_context(|context, cancel| {
        // The recorded identity no longer matches the resolved principal.
        assert!(resolved_endpoint(context, "bound", &alice_identity).is_err());
        assert_eq!(
            resolved_endpoint(context, "bound", &bob_identity).unwrap(),
            bob
        );
        let ledger = RefLedger::for_context(context)?;
        let record = record_old_ref(
            context,
            &ledger,
            RefEndpoint::Remote {
                remote: "bound".into(),
                push_url: alice_identity,
            },
            "lane/old",
            fixture.unlanded,
            cancel,
        )?;
        let target = LandingTarget {
            reference: Some(GitRefName::branch("main").unwrap()),
            tip: fixture.landed,
        };
        let outcomes = fixture.with_retirement(context, cancel, &record, |retirement| {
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
        })?;
        let primary = outcomes
            .iter()
            .find(|outcome| outcome.artefact == Artefact::RemoteBranch)
            .unwrap();
        assert_eq!(primary.outcome, ArtefactState::Failed);
        assert!(
            primary
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("remote endpoint changed since delivery")),
            "{primary:?}"
        );
        Ok(())
    })?;
    Ok(())
}

#[test]
fn ancient_unlanded_local_and_remote_refs_survive_automatic_cleanup()
-> Result<(), Box<dyn std::error::Error>> {
    use provenant_os::fixture::run_git;

    let fixture = CleanupFixture::new()?;
    // Keep the endpoint candidates distinct so one cannot serve as
    // subsumption evidence for the other.
    run_git(
        &fixture.project,
        &[
            "checkout",
            "-qb",
            "lane/remote-old",
            &fixture.base.to_string(),
        ],
    )?;
    std::fs::write(
        fixture.project.join("remote-unlanded-work.txt"),
        "distinct remote-only unlanded work\n",
    )?;
    run_git(&fixture.project, &["add", "remote-unlanded-work.txt"])?;
    run_git(
        &fixture.project,
        &["commit", "-qm", "distinct remote unlanded work"],
    )?;
    let remote_unlanded = GitOid::parse(
        String::from_utf8(run_git(&fixture.project, &["rev-parse", "HEAD"])?)?.trim(),
    )?;
    run_git(&fixture.project, &["checkout", "-q", "main"])?;
    run_git(&fixture.project, &["push", "bound", "lane/remote-old"])?;
    run_git(&fixture.project, &["branch", "-D", "lane/remote-old"])?;
    run_git(&fixture.project, &["push", "bound", ":refs/heads/lane/old"])?;
    fixture.with_context(|context, cancel| {
        let ledger = RefLedger::for_context(context)?;
        assert_eq!(
            worktrees::ref_tip(
                context,
                &GitRefName::branch("lane/remote-old").unwrap(),
                cancel,
            )?,
            None,
            "remote-only branch must not have a local counterpart"
        );
        let target = LandingTarget {
            reference: Some(GitRefName::branch("main").unwrap()),
            tip: fixture.landed,
        };
        for (endpoint, branch, tip) in [
            (RefEndpoint::Local, "lane/old", fixture.unlanded),
            (fixture.endpoint(), "lane/remote-old", remote_unlanded),
        ] {
            let record = record_old_ref(context, &ledger, endpoint.clone(), branch, tip, cancel)?;
            let outcomes = if endpoint == RefEndpoint::Local {
                vec![
                    fixture.with_retirement(context, cancel, &record, |retirement| {
                        Ok(sweep_local(
                            context,
                            &ledger,
                            &record,
                            std::slice::from_ref(&target),
                            &remote_fixture_sweep(),
                            retirement,
                            cancel,
                        ))
                    })?,
                ]
            } else {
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
                })?
            };
            let primary = outcomes
                .iter()
                .find(|outcome| {
                    outcome.artefact
                        == if endpoint == RefEndpoint::Local {
                            Artefact::LocalBranch
                        } else {
                            Artefact::RemoteBranch
                        }
                })
                .unwrap();
            assert_eq!(primary.outcome, ArtefactState::Retained);
            assert_eq!(primary.head, Some(tip));
            assert_eq!(
                ledger.load(&endpoint, &GitRefName::branch(branch).unwrap())?,
                Some(record)
            );
        }
        assert_eq!(
            worktrees::ref_tip(context, &GitRefName::branch("lane/old").unwrap(), cancel)?,
            Some(fixture.unlanded)
        );
        assert_eq!(
            remote_tip(
                context,
                "bound",
                fixture.remote.to_str().unwrap(),
                &GitRefName::branch("lane/remote-old").unwrap()
            )
            .unwrap(),
            Some(remote_unlanded)
        );
        Ok(())
    })?;
    Ok(())
}
