use super::*;

/// Review settlements and graph-specific sources that could not be read.
#[derive(Debug, Default)]
pub struct LandingReviews {
    pub reviews: Vec<ReviewSettlement>,
    pub unusable: Vec<String>,
}

/// Read typed Provenant review settlements covering exactly `head`.
/// The graph settlement writes this projection; the query never reads verdict prose.
/// `since_micros` is the earliest write that could have reviewed `head` (the
/// head commit time), so settled graphs last written before it are never read
/// or reported.
pub fn landing_reviews(
    root: &StateRoot,
    project: ProjectId,
    head: provenant_core::GitOid,
    since_micros: i64,
) -> Result<LandingReviews, JournalError> {
    let mut result = LandingReviews::default();
    let ids = match FileJournal::graph_ids_modified_since(root, project, since_micros) {
        Ok(ids) => ids,
        Err(error) => {
            result.unusable.push(format!(
                "project {project}: cannot enumerate graph review sources: {error}"
            ));
            return Ok(result);
        }
    };
    for id in ids {
        let checkpoint = match FileJournal::read_checkpoint(root, project, &id) {
            Ok(Some(checkpoint)) => checkpoint,
            Ok(None) => continue,
            Err(error) => {
                result.unusable.push(error.for_graph(&id).to_string());
                continue;
            }
        };
        for node in &checkpoint.nodes {
            if node.state == NodeState::Succeeded
                && let Some(review) = node
                    .review_settlement
                    .as_ref()
                    .filter(|review| review.head == head)
            {
                result.reviews.push(review.clone());
            }
        }
    }
    Ok(result)
}
