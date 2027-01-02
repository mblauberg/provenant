//! What clean-up must keep however well landing is proven.
// Spec: docs/specs/supervisor.md#pruning-and-gc-need-proof
use super::*;

/// A settled, merged lane with declared output, ready for collection.
struct Delivered<'a> {
    lane: WorktreeInfo,
    retirement: HostRetirementFixture,
    upstream: GitOid,
    evidence: provenant_records::custody::LandedEvidence,
    regenerable: [String; 1],
    fixture: &'a Fixture,
}

impl<'a> Delivered<'a> {
    fn new(
        fixture: &'a Fixture,
        test: &TestContext<'_>,
        context: &WorktreeContext<'_>,
        name: &str,
    ) -> Result<Self, Box<dyn Error>> {
        fixture.run(&["branch", "-M", "main"])?;
        declare_forge_default(fixture)?;
        fs::write(fixture.root.join("tracked"), "committed")?;
        fixture.run(&["add", "tracked"])?;
        fixture.run(&["commit", "-m", "track a file"])?;
        fs::write(fixture.root.join(".git/info/exclude"), "build/\n*.env\n")?;
        let lane = gc_merged_worktree(test, context, name)?;
        let retirement = HostRetirementFixture::new(test)?;
        retirement.seed_lane(context, &lane)?;
        let upstream = fixture.head()?;
        Ok(Self {
            lane,
            retirement,
            upstream,
            evidence: gc_landing_evidence(fixture, upstream)?,
            regenerable: ["build".into()],
            fixture,
        })
    }

    fn write(&self, relative: &str, text: &str) -> Result<PathBuf, Box<dyn Error>> {
        let path = self.lane.path.join(relative);
        fs::create_dir_all(path.parent().ok_or("parent")?)?;
        fs::write(&path, text)?;
        Ok(path)
    }

    fn policy<'p>(
        &'p self,
        mode: CollectionMode,
        keep_paths: &'p [String],
    ) -> WorktreeGcPolicy<'p> {
        WorktreeGcPolicy {
            upstream: Some(self.upstream),
            terminal: &|_| true,
            no_live_lanes: &|_| true,
            regenerable: &self.regenerable,
            keep: &[],
            written_before_ns: i128::MAX,
            dry_run: false,
            include_foreign: false,
            retirement_port: Some(&self.retirement),
            retirement_feeds: Some(&self.retirement),
            mode,
            proof: Some(&self.evidence),
            upstream_reference: None,
            integration_patterns: &[],
            excluded_paths: keep_paths,
        }
    }

    fn collect(
        &self,
        context: &WorktreeContext<'_>,
        mode: CollectionMode,
        keep_paths: &[String],
    ) -> Result<WorktreeGcReport, WorktreeError> {
        collect(
            context,
            std::slice::from_ref(&self.lane),
            &self.policy(mode, keep_paths),
            &cancel(),
        )
    }

    fn remove(
        &self,
        context: &WorktreeContext<'_>,
        before_delete: impl FnOnce(),
    ) -> Result<(), WorktreeError> {
        let entries = context.facts.fresh_inventory(context, &cancel())?;
        let entry = entries
            .iter()
            .find(|entry| canonicalize(&entry.path).ok().as_ref() == Some(&self.lane.path))
            .ok_or(WorktreeError::NotFound)?;
        super::super::lifecycle::remove_tree_when_before_delete(
            context,
            entry,
            self.lane.head,
            &cancel(),
            &|_| Ok(()),
            Some(&Default::default()),
            false,
            |_, _, _| {
                before_delete();
                Ok(())
            },
        )
        .map(drop)
    }

    fn git(&self, arguments: &[&str]) -> Result<(), Box<dyn Error>> {
        run_in_worktree(self.fixture, &self.lane.path, arguments).map(drop)
    }
}

const MODES: [CollectionMode; 3] = [
    CollectionMode::Outputs,
    CollectionMode::Worktrees,
    CollectionMode::LandingCleanup,
];

fn detail(report: &WorktreeGcReport) -> &str {
    report
        .candidates
        .first()
        .and_then(|row| row.detail.as_deref())
        .unwrap_or_default()
}

#[test]
fn a_kept_path_inside_output_keeps_the_output_and_the_checkout() -> Result<(), Box<dyn Error>> {
    for mode in MODES {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let delivered = Delivered::new(&fixture, &test, &context, "kept-output")?;
        let saved = delivered.write("build/deep/saved", "only copy")?;
        let absolute = saved.to_string_lossy().into_owned();
        for pattern in ["build/deep/saved", "build/deep/*", &absolute] {
            let report = delivered.collect(&context, mode, &[pattern.to_owned()])?;
            assert!(saved.exists(), "{mode:?} {pattern}: {report:#?}");
            assert!(
                mode == CollectionMode::Outputs || detail(&report).contains("keep_paths"),
                "{mode:?} {pattern}: {report:#?}"
            );
        }
        let report = delivered.collect(&context, mode, &[])?;
        assert!(!saved.exists(), "{mode:?}: {report:#?}");
    }
    Ok(())
}

#[test]
fn a_bare_repository_inside_output_is_never_deleted() -> Result<(), Box<dyn Error>> {
    for mode in MODES {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let delivered = Delivered::new(&fixture, &test, &context, "bare-output")?;
        let bare = delivered.lane.path.join("build/deep/mirror.git");
        fs::create_dir_all(&bare)?;
        fixture.run(&["init", "--bare", bare.to_str().ok_or("path")?])?;
        // A damaged repository still holds objects worth keeping.
        for missing in ["nothing", "HEAD", "refs", "objects"] {
            let moved = (bare.join(missing), bare.join("moved"));
            if missing != "nothing" {
                fs::rename(&moved.0, &moved.1)?;
            }
            let report = delivered.collect(&context, mode, &[])?;
            assert!(
                bare.join("config").exists(),
                "{mode:?} without {missing}: {report:#?}"
            );
            if missing != "nothing" {
                fs::rename(&moved.1, &moved.0)?;
            }
        }
    }
    Ok(())
}

#[test]
fn an_edit_hidden_by_an_index_flag_keeps_the_checkout() -> Result<(), Box<dyn Error>> {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let delivered = Delivered::new(&fixture, &test, &context, "hidden-edit")?;
        let tracked = "tracked";
        delivered.git(&["update-index", flag, tracked])?;
        let edited = delivered.write(tracked, "only copy of this edit")?;
        let report = delivered.collect(&context, CollectionMode::Worktrees, &[])?;
        assert!(detail(&report).contains(tracked), "{flag}: {report:#?}");
        let error = delivered.remove(&context, || {}).unwrap_err();
        assert!(matches!(error, WorktreeError::Dirty(_)), "{flag}: {error}");
        assert_eq!(fs::read_to_string(&edited)?, "only copy of this edit");

        // A sparse checkout flags files that are not there, so nothing is lost.
        fs::remove_file(&edited)?;
        delivered.git(&["update-index", "--no-assume-unchanged", tracked])?;
        delivered.git(&["update-index", "--skip-worktree", tracked])?;
        delivered.collect(&context, CollectionMode::Worktrees, &[])?;
        assert!(!delivered.lane.path.exists(), "{flag}");
    }
    Ok(())
}

#[test]
fn a_file_made_after_the_main_checks_keeps_the_checkout() -> Result<(), Box<dyn Error>> {
    for name in ["secrets.env", "notes.txt"] {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let delivered = Delivered::new(&fixture, &test, &context, "late-file")?;
        let late = delivered.lane.path.join(name);
        let result = delivered.remove(&context, || fs::write(&late, "only copy").unwrap());
        assert!(
            matches!(
                result,
                Err(WorktreeError::IgnoredPaths(_) | WorktreeError::Dirty(_))
            ),
            "{name}: {result:?}"
        );
        assert_eq!(fs::read_to_string(&late)?, "only copy", "{name}");
    }
    Ok(())
}

#[test]
fn a_tip_held_only_by_a_branch_that_can_retire_is_pinned() -> Result<(), Box<dyn Error>> {
    for on_default in [true, false] {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let base = fixture.head()?;
        let delivered = Delivered::new(&fixture, &test, &context, "pinned")?;
        let other = GitRefName::branch("other")?;
        fixture.run(&["branch", "other", "main"])?;
        if !on_default {
            fixture.run(&["reset", "--hard", &base.to_string()])?;
        }
        let pin = GitRefName::preserved_tip(delivered.lane.head.to_string())?;
        delivered.remove(&context, || {})?;
        assert!(!delivered.lane.path.exists());
        assert_eq!(
            ref_tip(&context, &pin, &cancel())?,
            (!on_default).then_some(delivered.lane.head),
            "worktree, on default branch: {on_default}"
        );

        // The last branch over the commits goes in the same pass.
        let tip = ref_tip(&context, &other, &cancel())?.ok_or("other branch")?;
        assert_eq!(
            delete_ref_leased(&context, &other, tip, &cancel())?,
            RefDeletion::Removed
        );
        let pin = GitRefName::preserved_tip(tip.to_string())?;
        assert_eq!(
            ref_tip(&context, &pin, &cancel())?,
            (!on_default).then_some(tip),
            "branch, on default branch: {on_default}"
        );
    }
    Ok(())
}

#[test]
fn a_checkout_made_outside_provenant_is_listed_with_its_size_and_left_alone()
-> Result<(), Box<dyn Error>> {
    for mode in MODES {
        let fixture = Fixture::new()?;
        let test = TestContext::new(&fixture)?;
        let context = test.context();
        let delivered = Delivered::new(&fixture, &test, &context, "provenant-lane")?;
        let outside = gc_merged_unowned_worktree(&fixture, &context, "outside")?;
        let output = outside.path.join("build/output");
        fs::create_dir_all(output.parent().ok_or("parent")?)?;
        fs::write(&output, "built by someone else")?;
        let report = collect(
            &context,
            &[delivered.lane.clone(), outside.clone()],
            &delivered.policy(mode, &[]),
            &cancel(),
        )?;
        let row = report
            .candidates
            .iter()
            .find(|row| row.path == outside.path)
            .ok_or("outside checkout is not listed")?;
        assert!(output.exists(), "{mode:?}: {row:?}");
        assert!(
            row.bytes.is_some_and(|bytes| bytes > 0),
            "{mode:?}: {row:?}"
        );
        assert!(
            row.detail
                .as_deref()
                .is_some_and(|detail| detail.contains("only lists it")),
            "{mode:?}: {row:?}"
        );
        assert_eq!(
            delivered.lane.path.exists(),
            mode == CollectionMode::Outputs,
            "{mode:?}"
        );
    }
    Ok(())
}
