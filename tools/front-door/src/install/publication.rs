/// Publish, then migrate only once publication succeeded. Both steps record
/// into the one `state` the caller reports from, so a stop made by migration
/// is still visible after a failure.
pub(super) fn after_publication<S, T, U, E>(
    state: &mut S,
    publish: impl FnOnce(&mut S) -> Result<T, E>,
    migrate: impl FnOnce(&mut S) -> Result<U, E>,
) -> Result<(T, U), E> {
    let published = publish(state)?;
    let migrated = migrate(state)?;
    Ok((published, migrated))
}

/// Recheck the destination store immediately before publication. The earlier
/// install preflight reports incompatibility to dry-run callers; this activation
/// check closes the gap before the binary link or agent stop can change state.
pub(super) fn preflight_before_publication<S, T, U, E>(
    state: &mut S,
    preflight: impl FnOnce(&mut S) -> Result<(), E>,
    publish: impl FnOnce(&mut S) -> Result<T, E>,
    migrate: impl FnOnce(&mut S) -> Result<U, E>,
) -> Result<(T, U), E> {
    preflight(state)?;
    after_publication(state, publish, migrate)
}
