//! Scriptable in-memory boundaries for driver and lane tests.
use super::{LandingError, model::*, ports::*};
use provenant_cli::domains::MergeMethod;
use std::collections::{BTreeMap, BTreeSet, VecDeque};

/// One required check a fake base branch declares.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequiredCiCheck {
    pub name: String,
    pub app_id: Option<u64>,
}

#[derive(Default)]
pub struct FakeForge {
    pub target_branch: String,
    pub shared_target: Option<std::rc::Rc<std::cell::RefCell<String>>>,
    pub move_after_merge: Option<(u64, String)>,
    pub pull_requests: BTreeMap<u64, PullRequestInfo>,
    pub draft_after_gate: Option<(u64, std::rc::Rc<std::cell::Cell<bool>>)>,
    pub stacks: BTreeMap<u64, Vec<StackMember>>,
    pub heads: BTreeMap<u64, String>,
    pub head_reads: BTreeMap<u64, VecDeque<String>>,
    pub approvals_at_head: BTreeMap<(u64, String), Vec<Approval>>,
    pub check_runs: BTreeMap<String, Vec<GateEvidence>>,
    pub check_sequences: BTreeMap<String, VecDeque<Vec<GateEvidence>>>,
    pub required_ci_policies: BTreeMap<String, Option<Vec<RequiredCiCheck>>>,
    pub move_head_after_checks: BTreeMap<String, String>,
    pub move_base_after_checks: BTreeMap<String, String>,
    pub mergeability_after_checks: BTreeMap<String, Mergeability>,
    pub check_timeouts: Vec<std::time::Duration>,
    pub next_observation_interval: Option<std::time::Duration>,
    pub labels: BTreeMap<u64, Vec<String>>,
    pub direct_push: bool,
    pub lose_merge_response: bool,
    pub lose_merge_response_at: Option<u64>,
    pub hide_merge_commit_at: Option<u64>,
    pub refuse_merge: Option<u64>,
    /// A 405 caused by a review requirement the owner cannot satisfy.
    pub review_required_merge: Option<u64>,
    /// Pull requests merged with the owner's admin authority.
    pub admin_merges: Vec<u64>,
    pub fail_settle_write_on_refusal: bool,
    pub fail_merge: Option<u64>,
    pub fail_fetch_after_merge: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub fail_fetch_on_refusal: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub fail_approvals: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub fail_checks: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    /// Review-gate contexts a test declares, read from the port in production.
    pub review_gate_contexts: Vec<String>,
    pub valid_merge_ids: bool,
    pub merges: Vec<(u64, String, MergeMethod)>,
    pub merge_attempts: Vec<u64>,
    pub stack_merge_attempts: Vec<u64>,
    pub events: Vec<String>,
    pub reverts: Vec<(u64, String, String, String)>,
}
impl FakeForge {
    /// The required checks this fake declares for `base_branch`; `None` is an
    /// unreadable policy.
    fn required_ci_policy(
        &self,
        base_branch: &str,
    ) -> Result<Option<Vec<RequiredCiCheck>>, LandingError> {
        Ok(self
            .required_ci_policies
            .get(base_branch)
            .cloned()
            .unwrap_or(None))
    }
}

impl Forge for FakeForge {
    fn review_gate_contexts(&self) -> &[String] {
        &self.review_gate_contexts
    }
    fn observation_interval(&self) -> Option<std::time::Duration> {
        self.next_observation_interval
    }
    fn stack_members(&mut self, number: u64) -> Result<Vec<StackMember>, LandingError> {
        self.stacks
            .get(&number)
            .cloned()
            .ok_or_else(|| LandingError::Failed("missing stack".into()))
    }
    fn repository_identity(&mut self) -> Result<String, LandingError> {
        Ok("fake-repository".into())
    }
    fn pull_request(&mut self, number: u64) -> Result<PullRequestInfo, LandingError> {
        let mut pr = self
            .pull_requests
            .get(&number)
            .cloned()
            .ok_or_else(|| LandingError::Failed("missing pull request".into()))?;
        if self
            .draft_after_gate
            .as_ref()
            .is_some_and(|(pr, flag)| *pr == number && flag.get())
        {
            pr.draft = true;
        }
        self.events.push(format!(
            "pull_request:{number}:{:?}:{}",
            pr.mergeability, pr.head
        ));
        Ok(pr)
    }
    fn target_branch(&mut self) -> Result<String, LandingError> {
        Ok(self.target_branch.clone())
    }
    fn actor(&mut self) -> Result<String, LandingError> {
        Ok("chair".into())
    }
    fn head(&mut self, number: u64) -> Result<String, LandingError> {
        if let Some(head) = self
            .head_reads
            .get_mut(&number)
            .and_then(VecDeque::pop_front)
        {
            return Ok(head);
        }
        self.heads
            .get(&number)
            .cloned()
            .ok_or_else(|| LandingError::Failed("missing head".into()))
    }
    fn approvals(&mut self, number: u64, head: &str) -> Result<Vec<Approval>, LandingError> {
        if self.fail_approvals.as_ref().is_some_and(|flag| flag.get()) {
            return Err(LandingError::Failed("approvals unavailable".into()));
        }
        Ok(self
            .approvals_at_head
            .get(&(number, head.into()))
            .cloned()
            .unwrap_or_default())
    }
    fn approved_commits(&mut self, number: u64) -> Result<Vec<String>, LandingError> {
        if self.fail_approvals.as_ref().is_some_and(|flag| flag.get()) {
            return Err(LandingError::Failed("approvals unavailable".into()));
        }
        let mut commits = Vec::new();
        for ((pr, head), approvals) in &self.approvals_at_head {
            if *pr == number && !approvals.is_empty() && !commits.contains(head) {
                commits.push(head.clone());
            }
        }
        Ok(commits)
    }
    #[allow(clippy::disallowed_methods, reason = "simulate a slow forge in tests")]
    fn checks(&mut self, commit: &str) -> Result<Vec<GateEvidence>, LandingError> {
        self.events.push(format!("checks:{commit}"));
        if self.fail_checks.as_ref().is_some_and(|flag| flag.get()) {
            return Err(LandingError::Failed("checks unavailable".into()));
        }
        let observations = if let Some(observation) = self
            .check_sequences
            .get_mut(commit)
            .and_then(VecDeque::pop_front)
        {
            observation
        } else {
            self.check_runs.get(commit).cloned().unwrap_or_default()
        };
        if let Some(head) = self.move_head_after_checks.remove(commit)
            && let Some((number, pr)) = self
                .pull_requests
                .iter_mut()
                .find(|(_, pr)| pr.head == commit)
        {
            pr.head = head.clone();
            self.heads.insert(*number, head);
        }
        if let Some(base) = self.move_base_after_checks.remove(commit)
            && let Some(pr) = self.pull_requests.values_mut().find(|pr| pr.head == commit)
        {
            pr.base_branch = base;
        }
        if let Some(mergeability) = self.mergeability_after_checks.remove(commit)
            && let Some(pr) = self.pull_requests.values_mut().find(|pr| pr.head == commit)
        {
            pr.mergeability = mergeability;
        }
        Ok(observations)
    }
    fn observe_head(
        &mut self,
        pr: &EligiblePr,
        required_names: &[String],
        _timeout: std::time::Duration,
    ) -> Result<crate::pr::observer::HeadReading, LandingError> {
        use crate::pr::observer::{
            Check, Clock, HeadReading, MergeState, RequiredCheck, WallClock,
        };
        let expected = provenant_core::GitOid::parse(&pr.head)
            .map_err(|error| LandingError::Failed(format!("invalid PR head: {error}")))?;
        let policy = if required_names.is_empty() {
            self.required_ci_policy(&pr.base_branch)?
                .unwrap_or_default()
        } else {
            required_names
                .iter()
                .map(|name| RequiredCiCheck {
                    name: name.clone(),
                    app_id: None,
                })
                .collect()
        };
        let observations = self.checks(&pr.head)?;
        let current = self.pull_request(pr.number)?;
        let pr_head = provenant_core::GitOid::parse(&current.head).ok();
        let branch_ref = None;
        let mergeable = match current.mergeability {
            Mergeability::Clean => MergeState::Mergeable,
            Mergeability::Conflicting => MergeState::Conflicting,
            Mergeability::Unclean | Mergeability::Unknown => MergeState::Unknown,
        };
        let observed: Vec<_> = observations
            .iter()
            .filter(|observation| observation.commit == pr.head)
            .flat_map(|observation| &observation.checks)
            .map(|check| Check {
                head: pr.head.clone(),
                name: check.name.clone(),
                job_id: None,
                bucket: match &check.result {
                    GateResult::Passed => "pass",
                    GateResult::Failed => "fail",
                    GateResult::Pending | GateResult::Missing => "pending",
                    GateResult::Skipped | GateResult::Neutral => "skipping",
                }
                .into(),
                app: check.app_id,
                app_slug: check.issuer.clone(),
                conclusion: None,
                registered: None,
                url: None,
                excerpt: String::new(),
            })
            .collect();
        let required_policy: Vec<_> = policy
            .iter()
            .map(|requirement| RequiredCheck {
                name: requirement.name.clone(),
                app: requirement.app_id,
            })
            .collect();
        let ci_required: Vec<_> = required_policy
            .iter()
            .filter(|requirement| !self.review_gate_contexts.contains(&requirement.name))
            .collect();
        let required: Vec<_> = required_policy
            .iter()
            .filter(|requirement| !self.review_gate_contexts.contains(&requirement.name))
            .flat_map(|requirement| {
                observed
                    .iter()
                    .filter(|check| {
                        check.name == requirement.name
                            && requirement.app.is_none_or(|app| check.app == Some(app))
                    })
                    .cloned()
            })
            .collect();
        let head_agrees = pr_head == Some(expected);
        let review_only = !required_policy.is_empty() && ci_required.is_empty();
        let completion_checks: Vec<_> = if review_only {
            observed
                .iter()
                .filter(|check| !self.review_gate_contexts.contains(&check.name))
                .collect()
        } else {
            required.iter().collect()
        };
        let covered = (!ci_required.is_empty()
            && ci_required.iter().all(|requirement| {
                observed.iter().any(|check| {
                    check.name == requirement.name
                        && requirement.app.is_none_or(|app| check.app == Some(app))
                })
            }))
            || (review_only && !completion_checks.is_empty());
        let complete = head_agrees
            && covered
            && !completion_checks
                .iter()
                .any(|check| check.bucket == "pending");
        Ok(HeadReading {
            expected_head: expected,
            branch_ref,
            pr_head,
            mergeable,
            required_policy,
            observed,
            required,
            observed_at: WallClock.now(),
            complete,
            pending_reason: if complete {
                None
            } else if !head_agrees {
                Some("pull head moved".into())
            } else if !covered {
                Some("required CI policy is unavailable".into())
            } else {
                Some("a required check is queued or in progress".into())
            },
            retry_at: None,
        })
    }
    fn checks_with_timeout(
        &mut self,
        commit: &str,
        timeout: std::time::Duration,
    ) -> Result<Vec<GateEvidence>, LandingError> {
        self.check_timeouts.push(timeout);
        self.checks(commit)
    }
    fn merge(
        &mut self,
        number: u64,
        head: &str,
        method: MergeMethod,
    ) -> Result<String, LandingError> {
        if self.head(number)? != head {
            return Err(LandingError::Failed("head moved".into()));
        }
        self.events.push(format!("merge:{number}:{head}"));
        self.merge_attempts.push(number);
        if self.fail_merge == Some(number) {
            return Err(LandingError::Failed("transport unavailable".into()));
        }
        if self.review_required_merge == Some(number) {
            return Err(LandingError::RefusedWith {
                cause: "REVIEW_REQUIRED",
                message: format!("pull request #{number} is not mergeable: review required"),
                repair: "obtain an approving review the ruleset accepts".into(),
            });
        }
        if self.refuse_merge == Some(number) {
            if self.fail_settle_write_on_refusal {
                super::receipt::FAIL_SETTLE_WRITE.with(|flag| flag.set(true));
                self.fail_settle_write_on_refusal = false;
            }
            if let Some(flag) = &self.fail_fetch_on_refusal {
                flag.set(true);
            }
            return Err(LandingError::Refused("merge refused".into()));
        }
        self.merges.push((number, head.into(), method));
        if let Some(flag) = &self.fail_fetch_after_merge {
            flag.set(true);
        }
        let landed = if self.valid_merge_ids {
            format!("{:040x}", 2000 + number)
        } else {
            format!("landed-{number}")
        };
        if let Some(target) = &self.shared_target {
            *target.borrow_mut() = self
                .move_after_merge
                .as_ref()
                .filter(|(n, _)| *n == number)
                .map_or_else(|| landed.clone(), |(_, tip)| tip.clone());
        }
        if let Some(pr) = self.pull_requests.get_mut(&number) {
            pr.state = PullRequestState::Merged;
            pr.merged_commit =
                (self.hide_merge_commit_at != Some(number)).then_some(landed.clone());
        }
        if self.lose_merge_response || self.lose_merge_response_at == Some(number) {
            return Err(LandingError::Failed("lost response".into()));
        }
        Ok(landed)
    }
    fn merge_admin(
        &mut self,
        number: u64,
        head: &str,
        method: MergeMethod,
    ) -> Result<String, LandingError> {
        self.admin_merges.push(number);
        // Admin authority answers a review-requirement refusal, so clear it.
        self.review_required_merge = None;
        self.merge(number, head, method)
    }
    fn merge_stack(
        &mut self,
        number: u64,
        head: &str,
        method: MergeMethod,
    ) -> Result<String, LandingError> {
        self.stack_merge_attempts.push(number);
        let result = self.merge(number, head, method);
        if let Some(stack) = self
            .pull_requests
            .get(&number)
            .and_then(|pr| pr.stack.clone())
            && self
                .pull_requests
                .get(&number)
                .is_some_and(|pr| pr.state == PullRequestState::Merged)
            && let Some(members) = self.stacks.get_mut(&stack.number)
            && let Some(position) = members.iter().position(|member| member.number == number)
        {
            members[position].state = PullRequestState::Merged;
            if let Some(upper) = members[position + 1..]
                .iter()
                .find(|member| member.state == PullRequestState::Open)
                && let Some(pr) = self.pull_requests.get_mut(&upper.number)
            {
                pr.base_branch = stack.base_branch;
            }
        }
        result
    }
    fn may_push_directly(&mut self, _branch: &str) -> Result<bool, LandingError> {
        Ok(self.direct_push)
    }
    fn labels(&mut self, number: u64) -> Result<Vec<String>, LandingError> {
        Ok(self.labels.get(&number).cloned().unwrap_or_default())
    }
    fn supports_revert_forward(&self) -> bool {
        true
    }
    fn open_revert(
        &mut self,
        number: u64,
        branch: &str,
        target: &str,
        checks: &str,
    ) -> Result<u64, LandingError> {
        self.reverts
            .push((number, branch.into(), target.into(), checks.into()));
        Ok(9000 + number)
    }
}
/// Accepted Provenant review records by pull request, the receipts that
/// cannot be read as one, and an optional store-wide read failure.
#[derive(Default)]
pub struct FakeReviews {
    pub records: BTreeMap<u64, Vec<ReviewRecord>>,
    pub unusable: BTreeMap<u64, Vec<String>>,
    pub failure: Option<String>,
}
impl FakeReviews {
    pub fn of(records: BTreeMap<u64, Vec<ReviewRecord>>) -> Self {
        Self {
            records,
            ..Self::default()
        }
    }
}
impl ReviewRecords for FakeReviews {
    fn reviews(
        &self,
        number: u64,
        _head: &str,
        _since_micros: i64,
    ) -> Result<Reviews, LandingError> {
        if let Some(failure) = &self.failure {
            return Err(LandingError::Failed(failure.clone()));
        }
        Ok(Reviews {
            records: self.records.get(&number).cloned().unwrap_or_default(),
            unusable: self.unusable.get(&number).cloned().unwrap_or_default(),
        })
    }
}
#[derive(Default)]
pub struct FakeRepo {
    pub project_path: Option<std::path::PathBuf>,
    pub command_result: Option<Result<PublishResult, LandingError>>,
    pub command_publishes: bool,
    pub target: String,
    pub shared_target: Option<std::rc::Rc<std::cell::RefCell<String>>>,
    pub fail_fetch: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub valid_commit_ids: bool,
    pub target_ref: String,
    pub fetches: VecDeque<String>,
    pub conflicts: BTreeSet<(String, String)>,
    pub refs: BTreeMap<String, String>,
    pub trees: BTreeMap<String, String>,
    /// Paths between two commits or trees; any other pair changes `src/lib.rs`.
    pub paths: BTreeMap<(String, String), Vec<String>>,
    pub diffs: BTreeMap<(String, String), String>,
    pub parents: BTreeMap<String, Vec<String>>,
    pub pushes: Vec<(String, String, Option<String>)>,
    pub push_attempts: Vec<String>,
    pub pending_dir_to_observe: Option<std::path::PathBuf>,
    pub saw_pending_on_target_push: bool,
    pub refuse_push: bool,
    pub refuse_target_push: bool,
    pub fail_fetch_on_push_refusal: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub lose_push_response: bool,
    pub refuse_delete: bool,
    pub fail_local: bool,
    pub fail_local_at: Option<u64>,
    pub refuse_local: bool,
    pub local_followed: Vec<u64>,
}
impl Repo for FakeRepo {
    fn project_path(&self) -> Option<&std::path::Path> {
        self.project_path.as_deref()
    }
    fn publish_command(
        &mut self,
        _command: &provenant_records::landing::RepositoryCommand,
        attempt: &PendingAttempt,
    ) -> Result<PublishResult, LandingError> {
        if self.command_publishes {
            self.target = attempt.candidate.commit.clone();
        }
        self.command_result.take().unwrap_or_else(|| {
            Ok(PublishResult {
                landed: attempt
                    .candidate
                    .steps
                    .iter()
                    .map(|step| step.commit.clone())
                    .collect(),
                alarms: Vec::new(),
            })
        })
    }
    fn follow_local(&mut self, pr: &EligiblePr) -> Result<bool, LandingError> {
        self.local_followed.push(pr.number);
        if self.fail_local || self.fail_local_at == Some(pr.number) {
            Err(LandingError::LocalFollowUp(
                "local follow-up unavailable".into(),
            ))
        } else {
            Ok(!self.refuse_local)
        }
    }
    fn fetch_target(&mut self, branch: &str) -> Result<String, LandingError> {
        if self.fail_fetch.as_ref().is_some_and(|flag| flag.get()) {
            return Err(LandingError::Failed("fetch unavailable".into()));
        }
        if let Some(target) = &self.shared_target {
            self.target = target.borrow().clone();
        }
        if let Some(next) = self.fetches.pop_front() {
            self.target = next;
        }
        self.target_ref = branch.into();
        self.refs.insert(branch.into(), self.target.clone());
        Ok(self.target.clone())
    }
    fn fetch_target_untracked(&mut self, branch: &str) -> Result<String, LandingError> {
        if let Some(next) = self.fetches.pop_front() {
            self.target = next;
        }
        self.target_ref = branch.into();
        Ok(self.target.clone())
    }
    fn revert_commit(&mut self, _target: &str, landed: &str) -> Result<String, LandingError> {
        Ok(landed.into())
    }
    fn merge_tree(&mut self, base: &str, head: &str) -> Result<MergeTree, LandingError> {
        if self.conflicts.contains(&(base.into(), head.into())) {
            Ok(MergeTree::Conflict)
        } else {
            Ok(MergeTree::Tree(format!("tree-{base}-{head}")))
        }
    }
    fn commit_tree(
        &mut self,
        tree: &str,
        parents: &[String],
        _message: &str,
    ) -> Result<String, LandingError> {
        let commit = if self.valid_commit_ids {
            format!("{:040x}", self.parents.len() + 1000)
        } else {
            format!("commit-{}", self.parents.len())
        };
        self.parents.insert(commit.clone(), parents.into());
        self.trees.insert(commit.clone(), tree.into());
        Ok(commit)
    }
    fn push_ref(
        &mut self,
        name: &str,
        commit: &str,
        expected_old: Option<&str>,
    ) -> Result<(), LandingError> {
        self.push_attempts.push(name.into());
        if name == self.target_ref {
            self.saw_pending_on_target_push =
                self.pending_dir_to_observe.as_ref().is_some_and(|dir| {
                    std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_some())
                });
        }
        if self.refuse_push || (self.refuse_target_push && name == self.target_ref) {
            if let Some(flag) = &self.fail_fetch_on_push_refusal {
                flag.set(true);
            }
            return Err(LandingError::Refused("push refused".into()));
        }
        if self.refs.get(name).map(String::as_str) != expected_old {
            return Err(LandingError::Refused("ref moved".into()));
        }
        self.refs.insert(name.into(), commit.into());
        if name == self.target_ref {
            self.target = commit.into();
        }
        self.pushes
            .push((name.into(), commit.into(), expected_old.map(str::to_owned)));
        if self.lose_push_response && name == self.target_ref {
            return Err(LandingError::Failed("lost response".into()));
        }
        Ok(())
    }
    fn delete_ref(&mut self, name: &str, expected_old: &str) -> Result<(), LandingError> {
        if self.refuse_delete {
            return Err(LandingError::Failed("delete refused".into()));
        }
        if !self.refs.contains_key(name) {
            return Ok(());
        }
        if self.refs.get(name).map(String::as_str) != Some(expected_old) {
            return Err(LandingError::Failed("ref moved".into()));
        }
        self.refs.remove(name);
        Ok(())
    }
    fn list_refs(&mut self, prefix: &str) -> Result<Vec<(String, String)>, LandingError> {
        Ok(self
            .refs
            .iter()
            .filter(|(name, _)| name.starts_with(prefix))
            .map(|(name, commit)| (name.clone(), commit.clone()))
            .collect())
    }
    fn is_ancestor(&mut self, ancestor: &str, descendant: &str) -> Result<bool, LandingError> {
        let mut pending = vec![descendant.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(commit) = pending.pop() {
            if commit == ancestor {
                return Ok(true);
            }
            if seen.insert(commit.clone()) {
                pending.extend(self.parents.get(&commit).cloned().unwrap_or_default());
            }
        }
        Ok(false)
    }
    fn parents(&mut self, commit: &str) -> Result<Vec<String>, LandingError> {
        Ok(self.parents.get(commit).cloned().unwrap_or_default())
    }
    fn commit_time(&mut self, _commit: &str) -> Result<i64, LandingError> {
        Ok(0)
    }
    fn changed_paths(&mut self, from: &str, to: &str) -> Result<Vec<String>, LandingError> {
        Ok(self
            .paths
            .get(&(from.to_owned(), to.to_owned()))
            .cloned()
            .unwrap_or_else(|| vec!["src/lib.rs".into()]))
    }
    fn diff_content(&mut self, from: &str, to: &str) -> Result<String, LandingError> {
        Ok(self
            .diffs
            .get(&(from.to_owned(), to.to_owned()))
            .cloned()
            .unwrap_or_else(|| format!("{from}->{to}")))
    }
    fn tree_of(&mut self, commit: &str) -> Result<String, LandingError> {
        self.trees
            .get(commit)
            .cloned()
            .ok_or_else(|| LandingError::Failed("missing tree".into()))
    }
    fn merge_base(&mut self, left: &str, right: &str) -> Result<Option<String>, LandingError> {
        let mut pending = vec![left.to_owned()];
        let mut seen = BTreeSet::new();
        while let Some(commit) = pending.pop() {
            if self.is_ancestor(&commit, right)? {
                return Ok(Some(commit));
            }
            if seen.insert(commit.clone()) {
                pending.extend(self.parents.get(&commit).cloned().unwrap_or_default());
            }
        }
        Ok(None)
    }
}
#[derive(Default)]
pub struct FakeGate {
    pub results: VecDeque<GateEvidence>,
    pub observed: Vec<String>,
    pub set_draft_on_gate: Option<std::rc::Rc<std::cell::Cell<bool>>>,
    pub auto: bool,
    pub red_head: Option<String>,
    pub check_result: Option<GateResult>,
    pub omit_check: bool,
    pub wrong_tree: bool,
    pub wrong_issuer: bool,
    pub pool: Option<String>,
    pub duration_seconds: Option<u64>,
}
impl GateRunner for FakeGate {
    fn gate(
        &mut self,
        candidate: &Candidate,
        definition: &GateDefinition,
        _poll_seconds: u64,
    ) -> Result<GateEvidence, LandingError> {
        self.observed.push(candidate.commit.clone());
        if let Some(flag) = &self.set_draft_on_gate {
            flag.set(true);
        }
        if self.auto {
            let red = self
                .red_head
                .as_ref()
                .is_some_and(|head| candidate.steps.iter().any(|step| &step.pr.head == head));
            let result = self.check_result.clone().unwrap_or(if red {
                GateResult::Failed
            } else {
                GateResult::Passed
            });
            return Ok(GateEvidence {
                commit: candidate.commit.clone(),
                tree: if self.wrong_tree {
                    "other-tree".into()
                } else {
                    candidate.tree.clone()
                },
                definition_digest: definition.digest.clone(),
                checks: definition
                    .checks
                    .iter()
                    .filter(|_| !self.omit_check)
                    .map(|name| CheckEvidence {
                        name: name.clone(),
                        issuer: if self.wrong_issuer {
                            Some("wrong".into())
                        } else {
                            definition.issuer.clone()
                        },
                        app_id: None,
                        result: result.clone(),
                    })
                    .collect(),
                issuer: None,
                coverage: vec![],
                result,
                pool: self.pool.clone(),
                duration_seconds: self.duration_seconds,
                reused_from_commit: None,
                extra: Default::default(),
            });
        }
        self.results
            .pop_front()
            .ok_or_else(|| LandingError::Failed("missing gate result".into()))
    }
}
#[derive(Default)]
pub struct FakeAlarms(pub Vec<Alarm>, pub bool);
impl AlarmSink for FakeAlarms {
    fn post(&mut self, alarm: &Alarm) -> Result<(), LandingError> {
        if self.1 {
            return Err(LandingError::Failed("alarm unavailable".into()));
        }
        self.0.push(alarm.clone());
        Ok(())
    }
}

#[cfg(test)]
#[allow(
    unused_imports,
    reason = "custom worktree harness includes tests without the test runner"
)]
mod tests {
    use super::*;

    #[test]
    fn stale_expected_old_push_is_refused() -> Result<(), LandingError> {
        let mut repo = FakeRepo {
            target: "new".into(),
            ..FakeRepo::default()
        };
        repo.fetch_target("main")?;
        assert!(matches!(
            repo.push_ref("main", "candidate", Some("old")),
            Err(LandingError::Refused(_))
        ));
        Ok(())
    }

    #[test]
    fn lost_merge_response_leaves_observable_forge_state() -> Result<(), LandingError> {
        let mut forge = FakeForge {
            lose_merge_response: true,
            ..FakeForge::default()
        };
        forge.heads.insert(7, "head".into());
        forge.pull_requests.insert(
            7,
            PullRequestInfo {
                number: 7,
                head: "head".into(),
                base_branch: "main".into(),
                author: "author".into(),
                state: PullRequestState::Open,
                mergeability: Mergeability::Unknown,
                merged_commit: None,
                stack: None,
                draft: false,
            },
        );
        assert!(forge.merge(7, "head", MergeMethod::Merge).is_err());
        let observed = forge.pull_request(7)?;
        assert_eq!(observed.state, PullRequestState::Merged);
        assert_eq!(observed.merged_commit.as_deref(), Some("landed-7"));
        Ok(())
    }

    #[test]
    fn lost_push_response_keeps_the_advanced_target_for_reconciliation() -> Result<(), LandingError>
    {
        let mut repo = FakeRepo {
            target: "base".into(),
            ..FakeRepo::default()
        };
        let base = repo.fetch_target("main")?;
        let commit = repo.commit_tree("tree", std::slice::from_ref(&base), "merge")?;
        repo.lose_push_response = true;
        assert!(repo.push_ref("main", &commit, Some(&base)).is_err());
        let observed = repo.fetch_target("main")?;
        assert_eq!(observed, commit);
        assert!(repo.is_ancestor(&base, &observed)?);
        assert_eq!(repo.tree_of(&observed)?, "tree");
        Ok(())
    }
}
