use super::*;
use std::{
    os::unix::fs::PermissionsExt,
    path::PathBuf,
};

#[test]
fn lane_build_lock_is_pinned_and_readable_but_not_writable() -> Result<(), ProviderError> {
    use provenant_confinement::permissions::PathScope;

    let state = tempfile::tempdir().map_err(|_| ProviderError::InvalidPath)?;
    let project = tempfile::tempdir().map_err(|_| ProviderError::InvalidPath)?;
    std::fs::write(
        state.path().join("config.toml"),
        "[admission.build]\nslots = 5\n",
    )
    .map_err(|_| ProviderError::InvalidPath)?;
    std::fs::create_dir(project.path().join(".provenant"))
        .map_err(|_| ProviderError::InvalidPath)?;
    std::fs::write(
        project.path().join(".provenant/config.toml"),
        "[admission.build]\nslots = 2\n",
    )
    .map_err(|_| ProviderError::InvalidPath)?;
    let prompt = Prompt::new("fixture".into());
    let mut route = route("codex", "fixture-model");
    route.account_key = None;
    let plan = fixture_access_plan(Access::WorktreeWrite, Some("login"), false);
    let mut input = fixture_input(&route, &plan, &prompt, std::path::Path::new("/fixture/repo"), None);
    input.provenant.state = state.path();
    input.provenant.project = project.path();

    let launch = crate::codex::Codex.prepare(input)?;
    let admission_state = launch
        .env
        .iter()
        .find(|(key, _)| key == provenant_core::consumer_env::ADMISSION_SLOT_STATE)
        .map(|(_, value)| PathBuf::from(value.as_os_str()))
        .ok_or(ProviderError::InvalidPath)?;
    assert_eq!(admission_state, state.path());
    let config = launch
        .env
        .iter()
        .find(|(key, _)| key == "PROVENANT_ADMISSION_CONFIG")
        .and_then(|(_, value)| {
            serde_json::from_str::<provenant_config::ResolvedAdmissionClass>(value.to_str()?).ok()
        })
        .ok_or(ProviderError::InvalidPath)?;
    assert_eq!(config.name, "build");
    assert_eq!(config.slots, 2, "the project override must be pinned");

    let slot_root = state.path().join("admission/build");
    assert!(
        launch
            .profile
            .spec
            .runtime_reads
            .iter()
            .any(|grant| { grant.path == slot_root && grant.scope == PathScope::Subtree })
    );
    assert!(
        !launch
            .profile
            .spec
            .state_writes
            .iter()
            .any(|grant| grant.path.starts_with(&slot_root))
    );
    assert_eq!(
        std::fs::metadata(slot_root.join("slot-0.lock"))
            .map_err(|_| ProviderError::InvalidPath)?
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    Ok(())
}
