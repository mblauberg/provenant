//! The one command target form, `NAME[/NODE[#N]]`, as `docs/specs/cli.md#Targets`
//! defines it. Parsing is syntactic: whether the graph or node exists is the
//! resolver's question, answered later as `NOT_FOUND`.

use std::fmt;
use std::num::NonZeroU32;
use std::str::FromStr;

use provenant_records::work_key::{NODE_ID_BYTES, valid_node};

/// Longest graph name in bytes.
pub const NAME_BYTES: usize = 48;

/// One parsed target: a graph, optionally narrowed to a node and an attempt.
/// An attempt only has meaning with a node, so `Display` omits it otherwise.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub name: String,
    pub node: Option<String>,
    pub attempt: Option<NonZeroU32>,
}

/// One variant per distinct fault. Each renders as one line that shows the
/// accepted form.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    #[error("empty target; use NAME[/NODE[#N]]")]
    Empty,
    #[error("a name starts with a lowercase letter; use NAME[/NODE[#N]]")]
    NameStart,
    #[error("a name has lowercase letters, digits and hyphens only; use NAME[/NODE[#N]]")]
    NameCharacter,
    #[error("a name has single hyphens and does not end in one; use NAME[/NODE[#N]]")]
    NameHyphen,
    #[error("a name is at most {NAME_BYTES} bytes; use NAME[/NODE[#N]]")]
    NameTooLong,
    #[error("a node is missing after '/'; use NAME[/NODE[#N]]")]
    NodeEmpty,
    #[error("a node has letters, digits, '.', '_' and '-' only; use NAME[/NODE[#N]]")]
    NodeCharacter,
    #[error("a node is at most {NODE_ID_BYTES} bytes; use NAME[/NODE[#N]]")]
    NodeTooLong,
    #[error("a target has one '/', between name and node; use NAME[/NODE[#N]]")]
    TooManySegments,
    #[error("an attempt needs a node before '#'; use NAME[/NODE[#N]]")]
    AttemptWithoutNode,
    #[error("an attempt is a positive decimal without a leading zero; use NAME[/NODE[#N]]")]
    AttemptNotNumber,
    #[error("attempts count from 1, so #0 names nothing; use NAME[/NODE[#N]]")]
    AttemptZero,
}

impl Target {
    pub fn parse(spelling: &str) -> Result<Target, TargetError> {
        if spelling.is_empty() {
            return Err(TargetError::Empty);
        }
        let mut segments = spelling.split('/');
        let head = segments.next().unwrap_or_default();
        let node_part = segments.next();
        if segments.next().is_some() {
            return Err(TargetError::TooManySegments);
        }
        let Some(node_part) = node_part else {
            if head.contains('#') {
                return Err(TargetError::AttemptWithoutNode);
            }
            let name = parse_name(head)?;
            return Ok(Target {
                name,
                node: None,
                attempt: None,
            });
        };
        let name = parse_name(head)?;
        let (node, attempt) = match node_part.split_once('#') {
            Some((node, attempt)) => (node, Some(parse_attempt(attempt)?)),
            None => (node_part, None),
        };
        check_node(node)?;
        Ok(Target {
            name,
            node: Some(node.to_owned()),
            attempt,
        })
    }
}

impl FromStr for Target {
    type Err = TargetError;

    fn from_str(spelling: &str) -> Result<Self, Self::Err> {
        Self::parse(spelling)
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.name)?;
        if let Some(node) = &self.node {
            write!(f, "/{node}")?;
            if let Some(attempt) = self.attempt {
                write!(f, "#{attempt}")?;
            }
        }
        Ok(())
    }
}

/// Parse a graph name, folding capitals to lower case with a warning. The
/// shared `valid_name` owns the character rules; graph names additionally keep
/// single hyphens only.
fn parse_name(name: &str) -> Result<String, TargetError> {
    if name.is_empty() {
        return Err(TargetError::Empty);
    }
    if name.len() > NAME_BYTES {
        return Err(TargetError::NameTooLong);
    }
    if !name
        .chars()
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
    {
        return Err(TargetError::NameStart);
    }
    let (folded, changed) = provenant_core::valid_name(name).ok_or(TargetError::NameCharacter)?;
    if folded.contains('_') {
        return Err(TargetError::NameCharacter);
    }
    if folded.contains("--") || folded.ends_with('-') {
        return Err(TargetError::NameHyphen);
    }
    if changed {
        provenant_records::warning::warn(
            provenant_records::warning::Warning::new(
                provenant_records::warning::NAME_CASE_FOLDED,
                format!("folded `{name}` to `{folded}`"),
                provenant_records::warning::detected_source(
                    provenant_records::warning::NAME_CASE_FOLDED,
                ),
            )
            .subject(folded.clone()),
        );
    }
    Ok(folded)
}

fn check_node(node: &str) -> Result<(), TargetError> {
    if node.is_empty() {
        return Err(TargetError::NodeEmpty);
    }
    if !valid_node(node) {
        // `valid_node` rejects both faults; tell them apart for the message.
        return Err(
            if node.len() > NODE_ID_BYTES
                && node
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
            {
                TargetError::NodeTooLong
            } else {
                TargetError::NodeCharacter
            },
        );
    }
    Ok(())
}

fn parse_attempt(digits: &str) -> Result<NonZeroU32, TargetError> {
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(TargetError::AttemptNotNumber);
    }
    if digits == "0" {
        return Err(TargetError::AttemptZero);
    }
    if digits.starts_with('0') {
        return Err(TargetError::AttemptNotNumber);
    }
    digits
        .parse::<NonZeroU32>()
        .map_err(|_| TargetError::AttemptNotNumber)
}

/// What a verb needs its target to name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Want {
    /// A graph, a node or an attempt: a bare `NAME` is the whole graph.
    Work,
    /// One attempt. A bare `NAME` is its only node, and a node without `#N`
    /// is its newest attempt, or with `settled` its newest settled one.
    Attempt { settled: bool },
    /// One output source. A bare graph selects its unique top-level node,
    /// including a composite that owns declared aggregate outputs.
    Output,
}

/// A target checked against its graph's one checkpoint.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resolved {
    pub graph: String,
    pub node: Option<String>,
    /// The attempt number, set when the target selects one attempt.
    pub number: Option<NonZeroU32>,
    /// `HOST/ATTEMPT` of the selected attempt, once it has launched.
    pub attempt_ref: Option<String>,
}

impl Resolved {
    /// The canonical spelling, `NAME[/NODE[#N]]`.
    pub fn target(&self) -> Target {
        Target {
            name: self.graph.clone(),
            node: self.node.clone(),
            attempt: self.number,
        }
    }

    /// The run store key of the selected attempt.
    pub fn work_key(
        &self,
        project: provenant_core::ProjectId,
    ) -> Option<provenant_records::WorkKey> {
        provenant_records::WorkKey::new(
            project,
            self.graph.clone(),
            self.node.clone()?,
            self.number?.get(),
        )
        .ok()
    }
}

/// Resolution faults. Each names the target as the caller spelled it and carries
/// the close matches of a name that was not found.
#[derive(Debug, thiserror::Error)]
pub enum ResolveError<E> {
    #[error("NOT_FOUND: {target}{}", close(.candidates))]
    NotFound {
        target: String,
        candidates: Vec<String>,
    },
    #[error("AMBIGUOUS_TARGET: {target} has several nodes; use one of {}", .candidates.join(", "))]
    Ambiguous {
        target: String,
        candidates: Vec<String>,
    },
    #[error(transparent)]
    Read(E),
}

impl<E> ResolveError<E> {
    /// A `NOT_FOUND` whose candidates are the close matches of `query` in
    /// `universe`, ranked by the one shared ranker.
    pub fn not_found<'a>(
        target: impl Into<String>,
        query: &str,
        universe: impl IntoIterator<Item = &'a str>,
    ) -> Self {
        let candidates = provenant_core::close_matches(query, universe)
            .into_iter()
            .map(str::to_owned)
            .collect();
        Self::NotFound {
            target: target.into(),
            candidates,
        }
    }

    /// The close matches carried by a `NOT_FOUND`, empty for other faults.
    pub fn candidates(&self) -> &[String] {
        match self {
            Self::NotFound { candidates, .. } => candidates,
            _ => &[],
        }
    }

    /// The target as spelled by the caller, for faults that name one.
    pub fn target(&self) -> Option<&str> {
        match self {
            Self::NotFound { target, .. } | Self::Ambiguous { target, .. } => Some(target),
            Self::Read(_) => None,
        }
    }
}

/// Strip a typed code that a fault's `Display` carries when the envelope
/// already names that code. Otherwise a human renderer prints it twice.
pub fn fault_message(code: &str, text: &str) -> String {
    let prefix = format!("{code}: ");
    text.strip_prefix(&prefix).unwrap_or(text).to_owned()
}

fn close(matches: &[String]) -> String {
    if matches.is_empty() {
        String::new()
    } else {
        format!("; close matches: {}", matches.join(", "))
    }
}

/// Most candidates an ambiguity lists.
const CANDIDATES: usize = 20;

fn composite_output(progress: &provenant_fabric_runtime::graph::NodeProgress) -> bool {
    !progress.children.is_empty()
}

fn output_roots(
    checkpoint: &provenant_fabric_runtime::graph::GraphCheckpoint,
    document: Option<&provenant_fabric_runtime::graph::GraphDocument>,
) -> Vec<String> {
    use std::collections::BTreeSet;

    let mut declared = BTreeSet::new();
    let mut expansion_children = BTreeSet::new();
    if let Some(document) = document {
        declared.extend(
            document
                .nodes
                .iter()
                .filter(|node| {
                    node.kind != Some(provenant_fabric_runtime::graph::NodeKind::Gate)
                        && node.condition.is_none()
                })
                .map(|node| node.id.clone()),
        );
    } else {
        declared.extend(
            checkpoint
                .nodes
                .iter()
                .filter(|node| node.gate.is_none())
                .map(|node| node.id.clone()),
        );
    }

    for expansion in &checkpoint.expansions {
        let owner = expansion
            .patch
            .as_ref()
            .and_then(|patch| patch.parent.as_deref())
            .or_else(|| {
                (expansion.patch.is_none() && !expansion.source.is_empty())
                    .then_some(expansion.source.as_str())
            });
        if owner.is_some() {
            expansion_children.extend(expansion.nodes.iter().map(|node| node.id.clone()));
        } else {
            declared.extend(
                expansion
                    .nodes
                    .iter()
                    .filter(|node| {
                        node.kind != Some(provenant_fabric_runtime::graph::NodeKind::Gate)
                            && node.condition.is_none()
                    })
                    .map(|node| node.id.clone()),
            );
        }
    }

    let composite_children: BTreeSet<_> = checkpoint
        .nodes
        .iter()
        .flat_map(|node| node.children.iter().cloned())
        .collect();
    checkpoint
        .nodes
        .iter()
        .filter(|node| {
            declared.contains(&node.id)
                && !composite_children.contains(&node.id)
                && !expansion_children.contains(&node.id)
        })
        .map(|node| node.id.clone())
        .collect()
}

/// Resolve `target` by reading only its own graph's checkpoint: `read` is
/// called once, with the target's name, so no other graph is ever opened.
/// `graph_names` lists the project's graph names and runs only when that one
/// read finds nothing, to rank close matches: a hit never pays for the size of
/// the project's history.
pub fn resolve<E>(
    target: &Target,
    want: Want,
    graph_names: impl FnOnce() -> Vec<String>,
    read: impl FnOnce(&str) -> Result<Option<provenant_fabric_runtime::graph::GraphCheckpoint>, E>,
) -> Result<Resolved, ResolveError<E>> {
    resolve_inner(target, want, graph_names, |name| {
        read(name).map(|checkpoint| checkpoint.map(|checkpoint| (None, checkpoint)))
    })
}

/// Resolve graph output with its retained document as the topology authority.
/// This excludes host gates and owned expansions before selecting or listing
/// result-bearing roots, even when a gate has not yet produced a checkpoint
/// result.
pub fn resolve_with_document<E>(
    target: &Target,
    want: Want,
    graph_names: impl FnOnce() -> Vec<String>,
    read: impl FnOnce(
        &str,
    ) -> Result<
        Option<(
            provenant_fabric_runtime::graph::GraphDocument,
            provenant_fabric_runtime::graph::GraphCheckpoint,
        )>,
        E,
    >,
) -> Result<Resolved, ResolveError<E>> {
    resolve_inner(target, want, graph_names, |name| {
        read(name).map(|record| record.map(|(document, checkpoint)| (Some(document), checkpoint)))
    })
}

fn resolve_inner<E>(
    target: &Target,
    want: Want,
    graph_names: impl FnOnce() -> Vec<String>,
    read: impl FnOnce(
        &str,
    ) -> Result<
        Option<(
            Option<provenant_fabric_runtime::graph::GraphDocument>,
            provenant_fabric_runtime::graph::GraphCheckpoint,
        )>,
        E,
    >,
) -> Result<Resolved, ResolveError<E>> {
    use provenant_fabric_runtime::graph::AttemptState;
    let (document, checkpoint) =
        read(&target.name)
            .map_err(ResolveError::Read)?
            .ok_or_else(|| {
                ResolveError::not_found(
                    target.name.clone(),
                    &target.name,
                    graph_names().iter().map(String::as_str),
                )
            })?;
    let node = match (&target.node, want) {
        (Some(node), _) => Some(node.clone()),
        (None, Want::Work) => None,
        (None, Want::Attempt { .. }) => match checkpoint.nodes.as_slice() {
            [only] => Some(only.id.clone()),
            nodes => {
                return Err(ResolveError::Ambiguous {
                    target: target.to_string(),
                    candidates: nodes
                        .iter()
                        .take(CANDIDATES)
                        .map(|node| format!("{}/{}", target.name, node.id))
                        .collect(),
                });
            }
        },
        (None, Want::Output) => {
            let roots = output_roots(&checkpoint, document.as_ref());
            match roots.as_slice() {
                [only] => Some(only.clone()),
                [] => {
                    return Err(ResolveError::NotFound {
                        target: target.name.clone(),
                        candidates: Vec::new(),
                    });
                }
                nodes => {
                    return Err(ResolveError::Ambiguous {
                        target: target.to_string(),
                        candidates: nodes
                            .iter()
                            .take(CANDIDATES)
                            .map(|node| format!("{}/{node}", target.name))
                            .collect(),
                    });
                }
            }
        }
    };
    let Some(node) = node else {
        return Ok(Resolved {
            graph: target.name.clone(),
            node: None,
            number: None,
            attempt_ref: None,
        });
    };
    let progress = checkpoint
        .nodes
        .iter()
        .find(|candidate| candidate.id == node)
        .ok_or_else(|| {
            ResolveError::not_found(
                format!("{}/{node}", target.name),
                &node,
                checkpoint
                    .nodes
                    .iter()
                    .map(|candidate| candidate.id.as_str()),
            )
        })?;
    let numbered: Vec<_> = progress
        .recorded_attempts()
        .filter_map(|attempt| Some((attempt, NonZeroU32::new(attempt.key.attempt)?)))
        .collect();
    let attempt_numbers: Vec<String> = numbered.iter().map(|(_, n)| n.to_string()).collect();
    let selected = match (target.attempt, want) {
        (Some(number), _) => Some(
            numbered
                .iter()
                .find(|(_, n)| *n == number)
                .copied()
                .ok_or_else(|| {
                    ResolveError::not_found(
                        target.to_string(),
                        &number.to_string(),
                        attempt_numbers.iter().map(String::as_str),
                    )
                })?,
        ),
        (None, Want::Work) => None,
        (None, Want::Attempt { settled }) => {
            let newest = numbered.last().copied();
            let newest_settled = numbered
                .iter()
                .rfind(|(attempt, _)| attempt.state == AttemptState::Terminal)
                .copied();
            // A node that has never settled still has a newest attempt to read.
            if settled {
                newest_settled.or(newest)
            } else {
                newest
            }
        }
        (None, Want::Output) if composite_output(progress) => None,
        (None, Want::Output) => numbered
            .iter()
            .rfind(|(attempt, _)| attempt.state == AttemptState::Terminal)
            .copied()
            .or_else(|| numbered.last().copied()),
    };
    let composite_output = want == Want::Output && composite_output(progress);
    if target.attempt.is_none() && want != Want::Work && !composite_output && selected.is_none() {
        return Err(ResolveError::NotFound {
            target: format!("{}/{node} has no attempt", target.name),
            candidates: Vec::new(),
        });
    }
    Ok(Resolved {
        graph: target.name.clone(),
        node: Some(node),
        number: selected.map(|(_, number)| number),
        attempt_ref: selected.and_then(|(attempt, _)| attempt.attempt_ref.clone()),
    })
}

#[cfg(test)]
#[path = "target_continuation_invariants.rs"]
mod continuation_invariants;

#[cfg(test)]
mod tests {
    use super::*;
    use provenant_records::warning::{NAME_CASE_FOLDED, capture};

    /// The name catalogue grows with a project's whole history, so only a miss
    /// may read it.
    #[test]
    fn a_found_graph_never_lists_the_catalogue() {
        let graph = checkpoint("fix", &[("review", &["terminal"])]);
        let listed = std::cell::Cell::new(0);
        let names = || {
            listed.set(listed.get() + 1);
            vec!["fix".to_owned()]
        };
        for (spelling, want, lists) in [
            ("fix", Want::Work, 0),
            ("fix", Want::Output, 0),
            ("fix/review#1", Want::Attempt { settled: true }, 0),
            ("fix/absent", Want::Work, 0),
            ("fx", Want::Work, 1),
        ] {
            listed.set(0);
            let target = Target::parse(spelling).unwrap();
            let _ = resolve(&target, want, names, |name| {
                Ok::<_, std::convert::Infallible>((name == "fix").then(|| graph.clone()))
            });
            assert_eq!(listed.get(), lists, "{spelling}");
        }
    }

    #[test]
    // Spec: docs/specs/cli.md#every-name-refusal-lists-close-matches
    fn capitalised_names_fold_and_warn() {
        let (parsed, warnings) = capture(|| Target::parse("Fix-Login/writer#2").unwrap());
        assert_eq!(parsed.name, "fix-login");
        assert_eq!(parsed.node.as_deref(), Some("writer"));
        assert_eq!(parsed.attempt, NonZeroU32::new(2));
        assert!(
            warnings
                .iter()
                .any(|w| w.code.as_ref() == NAME_CASE_FOLDED.0),
            "{warnings:?}"
        );
    }

    fn target(name: &str, node: Option<&str>, attempt: Option<u32>) -> Target {
        Target {
            name: name.into(),
            node: node.map(Into::into),
            attempt: attempt.and_then(NonZeroU32::new),
        }
    }

    #[test]
    fn accepts_each_depth() {
        let cases = [
            ("fix-login", target("fix-login", None, None)),
            ("a", target("a", None, None)),
            ("build2", target("build2", None, None)),
            ("fix/review", target("fix", Some("review"), None)),
            (
                "fix/Review_1.a-b",
                target("fix", Some("Review_1.a-b"), None),
            ),
            ("fix/review#1", target("fix", Some("review"), Some(1))),
            ("fix/review#12", target("fix", Some("review"), Some(12))),
            (
                "fix/review#4294967295",
                target("fix", Some("review"), Some(u32::MAX)),
            ),
            ("fix/7", target("fix", Some("7"), None)),
        ];
        for (spelling, expected) in cases {
            assert_eq!(Target::parse(spelling), Ok(expected), "{spelling}");
        }
    }

    #[test]
    fn round_trips_through_display() {
        for spelling in ["fix-login", "fix/review", "fix/review#3", "a1-b2/x.y_z-0#9"] {
            let parsed = Target::parse(spelling).unwrap();
            assert_eq!(parsed.to_string(), spelling);
            assert_eq!(Target::parse(&parsed.to_string()), Ok(parsed));
            assert_eq!(spelling.parse::<Target>(), Target::parse(spelling));
        }
    }

    #[test]
    fn name_length_boundary() {
        let longest = format!("a{}", "b".repeat(NAME_BYTES - 1));
        assert_eq!(Target::parse(&longest).unwrap().name, longest);
        let over = format!("{longest}b");
        assert_eq!(Target::parse(&over), Err(TargetError::NameTooLong));
    }

    #[test]
    fn node_length_boundary() {
        let longest = "n".repeat(NODE_ID_BYTES);
        assert_eq!(
            Target::parse(&format!("g/{longest}")).unwrap().node,
            Some(longest.clone())
        );
        assert_eq!(
            Target::parse(&format!("g/{longest}n")),
            Err(TargetError::NodeTooLong)
        );
    }

    #[test]
    fn refuses_each_fault() {
        let cases = [
            ("", TargetError::Empty),
            ("1fix", TargetError::NameStart),
            ("-fix", TargetError::NameStart),
            ("42", TargetError::NameStart),
            ("fix_login", TargetError::NameCharacter),
            ("fix login", TargetError::NameCharacter),
            ("fix.login", TargetError::NameCharacter),
            ("fix-", TargetError::NameHyphen),
            ("fix--login", TargetError::NameHyphen),
            ("/node", TargetError::Empty),
            ("fix/", TargetError::NodeEmpty),
            ("fix/#2", TargetError::NodeEmpty),
            ("fix/no de", TargetError::NodeCharacter),
            ("fix/a:b", TargetError::NodeCharacter),
            ("fix/a#b", TargetError::AttemptNotNumber),
            ("fix/a/b", TargetError::TooManySegments),
            ("fix/a/b/c", TargetError::TooManySegments),
            ("fix#2", TargetError::AttemptWithoutNode),
            ("fix/a#", TargetError::AttemptNotNumber),
            ("fix/a#0", TargetError::AttemptZero),
            ("fix/a#00", TargetError::AttemptNotNumber),
            ("fix/a#01", TargetError::AttemptNotNumber),
            ("fix/a#-1", TargetError::AttemptNotNumber),
            ("fix/a#+1", TargetError::AttemptNotNumber),
            ("fix/a#1x", TargetError::AttemptNotNumber),
            ("fix/a#1#2", TargetError::AttemptNotNumber),
            ("fix/a#4294967296", TargetError::AttemptNotNumber),
        ];
        for (spelling, expected) in cases {
            assert_eq!(Target::parse(spelling), Err(expected), "{spelling:?}");
        }
    }

    #[test]
    fn letter_led_names_that_look_like_hex_stay_names() {
        for spelling in [
            "deadbeef",
            "abc",
            "face-lift",
            "abcdef0123456789abcdef0123456789",
        ] {
            assert!(provenant_fabric_runtime::graph::template::fold_graph_name(spelling).is_ok());
            for suffix in ["", "/writer", "/writer#2"] {
                let target = format!("{spelling}{suffix}");
                let parsed = Target::parse(&target).unwrap();
                assert_eq!(parsed.name, spelling);
                assert_eq!(parsed.to_string(), target);
            }
        }
    }

    #[test]
    fn display_leaves_out_an_attempt_without_a_node() {
        assert_eq!(target("fix", None, Some(2)).to_string(), "fix");
    }

    // Every held-writer remedy must print a command this grammar accepts. A
    // resolved holder names a `GRAPH/NODE#N` target; the bare sweep fallback
    // names the attempt without pretending a 32-hex id is a target.
    // Spec: docs/specs/run-launch.md#writer-binding
    #[test]
    fn held_writer_remedies_print_parseable_targets() {
        use provenant_records::work_key::{WorkKey, held_writer_next};

        let holder = provenant_core::AttemptId::from_bytes([53; 16]);
        let key = WorkKey::new(
            provenant_core::ProjectId::from_bytes([1; 16]),
            "held-reuse",
            "writer",
            1,
        )
        .unwrap();
        let parse_target = |next: &str| -> String {
            let (_, tail) = next
                .split_once("`provenant reconcile ")
                .expect("reconcile command");
            let (target, _) = tail.split_once('`').expect("command close");
            target.to_owned()
        };

        // The submission preflight resolves the holder to its work key.
        let resolved = held_writer_next(Some(holder), Some(&key));
        let target = parse_target(&resolved);
        assert_eq!(
            Target::parse(&target).expect("resolved target").to_string(),
            key.to_string()
        );
        assert!(resolved.contains(&holder.to_string()), "{resolved}");
        assert!(!target.contains(&holder.to_string()), "{target}");

        // Pure diagnostics have no store: they advise the bare sweep and name
        // the attempt separately. Each of these is a real emission site.
        let bare = [
            held_writer_next(Some(holder), None),
            provenant_fabric_runtime::coordination::facade::FacadeError::WriterBusy {
                holder: Some(holder),
            }
            .diagnostic()
            .next
            .expect("busy remedy"),
            provenant_fabric_runtime::coordination::facade::FacadeError::WriterLeaseHeld {
                holder: Some(holder),
                branch: None,
                worktree: None,
                age: None,
                live: None,
            }
            .diagnostic()
            .next
            .expect("lease remedy"),
            provenant_run::RunError::Writer(
                provenant_confinement::worktrees::WorktreeError::WriterLeaseHeld {
                    holder,
                    branch: "holder".to_owned(),
                    worktree: std::path::PathBuf::from("/fixture/holder"),
                    age: "1h".to_owned(),
                    live: None,
                },
            )
            .diagnostic(provenant_records::diagnostic::Destination::Local)
            .next
            .expect("run diagnostic remedy"),
        ];
        for next in bare {
            assert!(next.contains(&holder.to_string()), "{next}");
            assert!(next.contains("`provenant reconcile`"), "{next}");
            assert!(!next.contains(&format!("reconcile {holder}`")), "{next}");
        }
    }

    fn checkpoint(
        name: &str,
        nodes: &[(&str, &[&str])],
    ) -> provenant_fabric_runtime::graph::GraphCheckpoint {
        let nodes: Vec<_> = nodes
            .iter()
            .map(|(id, attempts)| {
                let attempts: Vec<_> = attempts
                    .iter()
                    .enumerate()
                    .map(|(index, state)| serde_json::json!({"launched":true,"key":{"graph_id":name,"node_id":id,"route_index":0, "attempt": index + 1},"route":{"alias":"senior"},"state":state,"attempt_ref":format!("host/{id}-{}", index + 1),"launch_actor":"actor"}))
                    .collect();
                serde_json::json!({"id":id,"state":"running","worktree":null,"attempts":attempts})
            })
            .collect();
        serde_json::from_value(serde_json::json!({"schema_version":1,"graph_id":name,"plan_digest":"digest","nodes":nodes})).unwrap()
    }

    fn document(
        name: &str,
        nodes: Vec<serde_json::Value>,
    ) -> provenant_fabric_runtime::graph::GraphDocument {
        serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "graph_id": name,
            "nodes": nodes
        }))
        .unwrap()
    }

    #[test]
    fn resolution_reads_only_the_named_graph() {
        let graph = checkpoint("fix", &[("review", &["terminal", "running"])]);
        // Every other graph is unreadable; the resolver must never ask for one.
        let read = |name: &str| {
            if name == "fix" {
                Ok(Some(graph.clone()))
            } else {
                Err(format!("unreadable {name}"))
            }
        };
        for (spelling, want) in [
            ("fix", Want::Work),
            ("fix/review", Want::Work),
            ("fix/review#1", Want::Attempt { settled: true }),
            ("fix", Want::Attempt { settled: false }),
        ] {
            let target = Target::parse(spelling).unwrap();
            let resolved = resolve(&target, want, Vec::new, read).unwrap();
            assert_eq!(resolved.graph, "fix", "{spelling}");
        }
    }

    #[test]
    fn steer_and_output_reach_the_same_numbered_attempt() {
        let graph = checkpoint(
            "fix",
            &[
                ("review", &["terminal", "running", "terminal"]),
                ("plan", &["terminal"]),
            ],
        );
        for number in 1..=3u32 {
            let target = Target::parse(&format!("fix/review#{number}")).unwrap();
            let steer = resolve(&target, Want::Attempt { settled: false }, Vec::new, |_| {
                Ok::<_, std::convert::Infallible>(Some(graph.clone()))
            })
            .unwrap();
            let output = resolve(&target, Want::Attempt { settled: true }, Vec::new, |_| {
                Ok::<_, std::convert::Infallible>(Some(graph.clone()))
            })
            .unwrap();
            assert_eq!(steer, output);
            assert_eq!(
                steer.attempt_ref.as_deref(),
                Some(format!("host/review-{number}").as_str())
            );
            assert_eq!(steer.target(), target);
        }
    }

    #[test]
    fn a_node_reads_its_newest_attempt_and_output_its_newest_settled_one() {
        let graph = checkpoint("fix", &[("review", &["terminal", "running"])]);
        let node = Target::parse("fix/review").unwrap();
        let newest = resolve(&node, Want::Attempt { settled: false }, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(graph.clone()))
        })
        .unwrap();
        assert_eq!(newest.number, NonZeroU32::new(2));
        let settled = resolve(&node, Want::Attempt { settled: true }, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(graph.clone()))
        })
        .unwrap();
        assert_eq!(settled.number, NonZeroU32::new(1));
        let work = resolve(&node, Want::Work, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(graph.clone()))
        })
        .unwrap();
        assert_eq!(work.number, None);
    }

    #[test]
    fn a_bare_name_is_one_attempt_only_in_a_one_node_graph() {
        let one = checkpoint("fix", &[("task", &["terminal"])]);
        let bare = Target::parse("fix").unwrap();
        let resolved = resolve(&bare, Want::Attempt { settled: true }, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(one))
        })
        .unwrap();
        assert_eq!(resolved.node.as_deref(), Some("task"));
        let two = checkpoint("fix", &[("plan", &["terminal"]), ("build", &[])]);
        match resolve(&bare, Want::Attempt { settled: true }, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(two.clone()))
        }) {
            Err(ResolveError::Ambiguous { candidates, .. }) => {
                assert_eq!(candidates, ["fix/plan", "fix/build"]);
            }
            other => panic!("expected ambiguity, got {other:?}"),
        }
        assert_eq!(
            resolve(&bare, Want::Work, Vec::new, |_| Ok::<
                _,
                std::convert::Infallible,
            >(Some(two)))
            .unwrap()
            .node,
            None
        );
    }

    #[test]
    fn output_bare_graph_selects_a_unique_top_level_composite() {
        let mut graph = checkpoint("panel", &[("task", &[]), ("task--review", &["terminal"])]);
        graph.nodes[0].children = vec!["task--review".into()];
        for spelling in ["panel", "panel/task"] {
            let target = Target::parse(spelling).unwrap();
            let resolved = resolve(&target, Want::Output, Vec::new, |_| {
                Ok::<_, std::convert::Infallible>(Some(graph.clone()))
            })
            .unwrap();
            assert_eq!(resolved.node.as_deref(), Some("task"), "{spelling}");
            assert_eq!(resolved.number, None, "{spelling}");
            assert_eq!(resolved.attempt_ref, None, "{spelling}");
        }
    }

    #[test]
    fn output_ambiguity_lists_only_top_level_nodes() {
        let mut graph = checkpoint(
            "panel",
            &[
                ("task", &[]),
                ("task--review", &["terminal"]),
                ("adjacent", &["terminal"]),
            ],
        );
        graph.nodes[0].children = vec!["task--review".into()];
        let target = Target::parse("panel").unwrap();
        match resolve(&target, Want::Output, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(graph))
        }) {
            Err(ResolveError::Ambiguous { candidates, .. }) => {
                assert_eq!(candidates, ["panel/task", "panel/adjacent"]);
            }
            other => panic!("expected top-level output ambiguity, got {other:?}"),
        }
    }

    #[test]
    fn output_document_topology_ignores_gate_and_owned_expansion_nodes() {
        let target = Target::parse("mixed-output").unwrap();
        let mut graph = checkpoint(
            "mixed-output",
            &[
                ("panel", &[]),
                ("panel--review", &["terminal"]),
                ("approval", &[]),
            ],
        );
        graph.nodes[0].children = vec!["panel--review".into()];
        let doc = document(
            "mixed-output",
            vec![
                serde_json::json!({
                    "id": "panel", "kind": "composite", "access": "read_only",
                    "composite": {"nodes": [{"id": "review", "access": "read_only"}],
                        "exports": [{"node": "review", "outputs": ["result"]}]}
                }),
                serde_json::json!({
                    "id": "approval", "kind": "gate", "access": "read_only",
                    "condition": {"type": "budget"}
                }),
            ],
        );
        let resolved = resolve_with_document(&target, Want::Output, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some((doc, graph)))
        })
        .unwrap();
        assert_eq!(resolved.node.as_deref(), Some("panel"));
    }

    #[test]
    fn output_document_topology_keeps_multi_root_ambiguity_without_planner_child() {
        let target = Target::parse("expanded-output").unwrap();
        let mut graph = checkpoint(
            "expanded-output",
            &[
                ("planner", &["terminal"]),
                ("verify", &["terminal"]),
                ("planner--slice", &[]),
            ],
        );
        graph.expansions = serde_json::from_value(serde_json::json!([{
            "source": "planner",
            "nodes": [{"id": "planner--slice", "access": "read_only", "prompt": "expanded"}],
            "patch": {"revision": 1, "digest": "sha256:fixture", "parent": "planner"}
        }]))
        .unwrap();
        let doc = document(
            "expanded-output",
            vec![
                serde_json::json!({"id":"planner", "access":"read_only", "prompt":"plan"}),
                serde_json::json!({"id":"verify", "access":"read_only", "prompt":"verify"}),
            ],
        );
        match resolve_with_document(&target, Want::Output, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some((doc, graph)))
        }) {
            Err(ResolveError::Ambiguous { candidates, .. }) => {
                assert_eq!(
                    candidates,
                    ["expanded-output/planner", "expanded-output/verify"]
                );
            }
            other => panic!("expected two declared output roots, got {other:?}"),
        }
    }

    #[test]
    fn output_keeps_the_newest_settled_attempt_for_a_leaf_root() {
        let graph = checkpoint("single", &[("review", &["terminal", "running"])]);
        let target = Target::parse("single").unwrap();
        let resolved = resolve(&target, Want::Output, Vec::new, |_| {
            Ok::<_, std::convert::Infallible>(Some(graph))
        })
        .unwrap();
        assert_eq!(resolved.node.as_deref(), Some("review"));
        assert_eq!(resolved.number, NonZeroU32::new(1));
        assert_eq!(resolved.attempt_ref.as_deref(), Some("host/review-1"));
    }

    #[test]
    // Spec: docs/specs/cli.md#every-name-refusal-lists-close-matches
    fn missing_graphs_nodes_and_attempts_list_close_matches() {
        let graph = checkpoint("fix", &[("review", &["terminal"])]);
        let graphs = ["fix".to_owned()];
        let read =
            |name: &str| Ok::<_, std::convert::Infallible>((name == "fix").then(|| graph.clone()));

        // A one-edit typo of the graph name ranks the real graph first.
        let target = Target::parse("fx").unwrap();
        let error =
            resolve(&target, Want::Work, || graphs.to_vec(), read).expect_err("unknown graph");
        assert_eq!(error.candidates(), ["fix".to_owned()].as_slice());
        assert!(
            error
                .to_string()
                .contains("NOT_FOUND: fx; close matches: fix")
        );

        // A one-edit typo of the node name ranks the real node first.
        let target = Target::parse("fix/reveiw").unwrap();
        let error = resolve(
            &target,
            Want::Work,
            || graphs.to_vec(),
            |_| Ok::<_, std::convert::Infallible>(Some(graph.clone())),
        )
        .expect_err("unknown node");
        assert_eq!(error.candidates(), ["review".to_owned()].as_slice());
        assert!(error.to_string().contains("close matches: review"));

        // An unknown attempt lists the attempts the node actually recorded.
        let target = Target::parse("fix/review#2").unwrap();
        let error = resolve(
            &target,
            Want::Work,
            || graphs.to_vec(),
            |_| Ok::<_, std::convert::Infallible>(Some(graph.clone())),
        )
        .expect_err("unknown attempt");
        assert_eq!(error.candidates(), ["1".to_owned()].as_slice());
        assert!(error.to_string().contains("close matches: 1"));
    }
}
