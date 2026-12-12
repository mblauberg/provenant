use super::verify_installed_smoke_argv;
use provenant_cli::{CommonArgs, Upgrade};
use std::path::{Path, PathBuf};

#[test]
fn verification_child_receives_the_verify_host_flag() {
    let args = Upgrade {
        common: CommonArgs::default(),
        yes: false,
        from_source: None,
        tag: None,
        hosts: String::new(),
        keep: false,
        verify: true,
        verify_only: true,
        dry_run: false,
        host: Some("remote".to_owned()),
        route: None,
        set: Vec::new(),
    };
    let argv = verify_installed_smoke_argv(
        PathBuf::from("/bin/provenant"),
        Path::new("/state"),
        None,
        &args,
        180,
    );
    let captured: Vec<_> = argv.iter().map(|arg| arg.to_string_lossy()).collect();
    assert!(
        captured
            .windows(2)
            .any(|pair| pair == ["--verify-host", "remote"])
    );
    assert!(captured.windows(2).any(|pair| pair == ["--timeout", "180"]));
    assert!(!captured.iter().any(|arg| arg == "--host"));
}
