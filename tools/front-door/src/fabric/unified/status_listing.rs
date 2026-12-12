//! Compact first phase of graph listing.
use super::*;
use provenant_fabric_runtime::graph::GraphStatus;

pub(super) fn compact_history(
    root: &provenant_core::StateRoot,
    project: provenant_core::ProjectId,
    name: &str,
) -> Result<Option<ListedGraph>, JournalError> {
    let (state, settled, nodes) = match FileJournal::read_status_summary(root, project, name) {
        Ok(Some(summary)) if summary.settled && !summary.possible_live => {
            (summary.state, true, summary.nodes)
        }
        Ok(Some(_)) => return Ok(None),
        Ok(None) => {
            // Older checkpoints have no projection. Inspect their lifecycle so
            // active work is expanded instead of being folded into history.
            match FileJournal::read_overview_checkpoint(root, project, name) {
                Ok(Some(checkpoint)) => {
                    let run = graph_snapshot(checkpoint);
                    if !matches!(run.status, GraphStatus::Complete | GraphStatus::Cancelled)
                        || run.checkpoint.nodes.iter().any(|node| {
                            node.recorded_attempts().any(|attempt| {
                                attempt.attempt_ref.is_some()
                                    && attempt.state != AttemptState::Terminal
                            })
                        })
                    {
                        return Ok(None);
                    }
                    ("unindexed".into(), false, 0)
                }
                Ok(None) => return Ok(None),
                Err(error) if error.is_unreadable() => ("unreadable".into(), false, 0),
                Err(error) => return Err(error),
            }
        }
        Err(error) if error.is_unreadable() => ("unreadable".into(), false, 0),
        Err(error) => return Err(error),
    };
    Ok(Some(ListedGraph {
        name: name.to_owned(),
        state,
        settled,
        nodes,
        template: None,
        created_micros: None,
        changed_micros: None,
        reason: None,
        digests: Vec::new(),
    }))
}

pub(super) fn listing_summary(
    listing: &Listing,
    _command_limit: u64,
    now_micros: i64,
) -> provenant_cli::Summary {
    let tally = ranked_tally(listing.rows.iter().map(listed_state));
    let mut headline = if tally.is_empty() && !listing.omitted.is_empty() {
        "graph history".to_owned()
    } else if tally.is_empty() {
        "no graphs".to_string()
    } else {
        tally
    };
    let live = live_lanes(listing);
    if live > 0 {
        headline = format!("{live} live lanes; {headline}");
    }

    let mut summary_rows = Vec::new();
    let mut shown_indices = std::collections::BTreeSet::new();

    for (i, graph) in listing.rows.iter().enumerate() {
        if StateRank::of(listed_state(graph)).needs_attention()
            || (graph.state == "cancelled" && !graph.settled)
        {
            let mut line = format!(
                "{} {} {} {}",
                graph.name,
                listed_state(graph),
                graph.template.as_deref().unwrap_or("-"),
                graph.nodes
            );
            if let Some(reason) = &graph.reason {
                line.push_str(&format!(": {reason}"));
            }
            summary_rows.push(line);
            shown_indices.insert(i);
        }
    }

    let live_cap = provenant_cli::limits::SUMMARY_ROWS;
    let live_slots = live_cap.saturating_sub(summary_rows.len());
    if live_slots > 0 {
        let mut added = 0;
        for (i, graph) in listing.rows.iter().enumerate() {
            if !shown_indices.contains(&i) && StateRank::of(listed_state(graph)).is_live() {
                summary_rows.push(format!(
                    "{} {} {} {}",
                    graph.name,
                    listed_state(graph),
                    graph.template.as_deref().unwrap_or("-"),
                    graph.nodes
                ));
                shown_indices.insert(i);
                added += 1;
                if added >= live_slots {
                    break;
                }
            }
        }
    }

    let omitted = listing.rows.len().saturating_sub(shown_indices.len());

    provenant_cli::Summary {
        lines: std::iter::once(headline)
            .chain(summary_rows)
            .chain(listing.omitted.iter().map(|(state, count)| {
                if state == "unindexed" {
                    format!("{count} graphs without a status summary; use --all to inspect them")
                } else {
                    format!("{count} {state} graph(s) not shown; use --all to list them")
                }
            }))
            .chain(admission_lines(listing, now_micros))
            .chain(summary_lines(&listing.stranded_work))
            .collect(),
        omitted,
    }
}

impl Factory {
    /// A published whole-graph summary proves the exact name exists. Detail is
    /// validated once by the subsequent status read, after any wake.
    pub(crate) fn graph_status_target(
        &self,
        selector: &str,
    ) -> Result<Option<GraphTarget>, FacadeError> {
        let target = provenant_cli::Target::parse(selector)
            .map_err(|_| FacadeError::invalid(InvalidInputDetail::Field("id".into())))?;
        if target.node.is_none()
            && FileJournal::read_status_summary(
                &self.context.roots.state,
                self.context.identity.project,
                &target.name,
            )
            .ok()
            .flatten()
            .is_some()
        {
            return Ok(Some(GraphTarget {
                graph: target.name,
                node: None,
                attempt: None,
            }));
        }
        self.graph_target(selector)
    }
}
