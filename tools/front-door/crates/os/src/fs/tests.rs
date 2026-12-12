use super::*;

#[test]
fn symlink_unlink_checks_identity_and_preserves_targets_even_for_lock_names() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    std::fs::write(temp.path().join("target"), b"keep").unwrap();
    for leaf in ["link", "owner.lock", "Cargo.lock"] {
        let name = OsStr::new(leaf);
        // Use the OS fixture to create reserved names that ordinary mutations refuse.
        std::os::unix::fs::symlink("target", temp.path().join(leaf)).unwrap();
        let before = dir.metadata_at(name, false).unwrap();
        std::fs::rename(temp.path().join(leaf), temp.path().join("held-link")).unwrap();
        std::os::unix::fs::symlink("target", temp.path().join(leaf)).unwrap();
        assert!(matches!(
            dir.unlink_symlink(name, &before),
            Err(FsError::RaceRefused { .. })
        ));
        assert_eq!(
            std::fs::read_link(temp.path().join(leaf)).unwrap(),
            Path::new("target")
        );
        std::fs::remove_file(temp.path().join(leaf)).unwrap();
        std::fs::rename(temp.path().join("held-link"), temp.path().join(leaf)).unwrap();
        let observed = dir.metadata_at(name, false).unwrap();
        dir.unlink_symlink(name, &observed).unwrap();
        assert!(std::fs::symlink_metadata(temp.path().join(leaf)).is_err());
        assert_eq!(std::fs::read(temp.path().join("target")).unwrap(), b"keep");
    }
}

#[test]
fn writable_probe_leaves_the_directory_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();

    directory.probe_writable().unwrap();

    assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
}

#[test]
fn lock_openability_probe_does_not_disturb_a_live_holder() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new("writer.lock");
    assert!(!directory.probe_lock_openable(name).unwrap());
    let holder = directory.try_lock(name, LockMode::Exclusive).unwrap();
    assert!(directory.probe_lock_openable(name).unwrap());
    assert!(matches!(
        directory.try_lock(name, LockMode::Exclusive),
        Err(FsError::LockTimeout { .. })
    ));
    drop(holder);
    assert!(directory.try_lock(name, LockMode::Exclusive).is_ok());
}

#[test]
fn lock_openability_probe_refuses_an_unwritable_existing_lock() {
    use std::os::unix::fs::PermissionsExt;
    if os::effective_uid() == 0 {
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new("writer.lock");
    drop(directory.try_lock(name, LockMode::Exclusive).unwrap());
    let path = temp.path().join(name);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
    assert!(directory.probe_lock_openable(name).is_err());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).unwrap();
}

#[test]
fn retired_owner_lock_refuses_stale_and_shared_guards() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new("graph.lock");
    let shared = directory.try_lock(name, LockMode::Shared).unwrap();
    assert!(directory.retire_owner_lock(name, &shared).is_err());
    drop(shared);
    let guard = directory.try_lock(name, LockMode::Exclusive).unwrap();
    // This descriptor models a waiter that opened the old lock before
    // retirement but has not yet acquired it.
    let waiting = os::open_lock(&directory.file, name).unwrap();
    assert!(os::try_flock(&waiting, LockMode::Exclusive).is_err());
    directory.retire_owner_lock(name, &guard).unwrap();
    let replacement = directory.try_lock(name, LockMode::Exclusive).unwrap();
    assert!(directory.verify_held_lock(name, &guard).is_err());
    assert!(directory.retire_owner_lock(name, &guard).is_err());
    drop(guard);
    os::try_flock(&waiting, LockMode::Exclusive).unwrap();
    let stale = LockGuard {
        _file: waiting,
        exclusive: true,
        permission_facts: None,
    };
    assert!(directory.verify_held_lock(name, &stale).is_err());
    assert!(directory.verify_held_lock(name, &replacement).is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn clone_directory_is_recursive_independent_and_refuses_existing_destination() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("source/nested")).unwrap();
    std::fs::write(temp.path().join("source/nested/file"), b"source").unwrap();
    std::os::unix::fs::symlink("/outside", temp.path().join("source/link")).unwrap();
    std::fs::create_dir(temp.path().join("existing")).unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let source = dir.open_verified_directory(OsStr::new("source")).unwrap();
    assert!(
        dir.clone_directory_from(&source, OsStr::new("existing"))
            .is_err()
    );
    dir.clone_directory_from(&source, OsStr::new("clone"))
        .unwrap();
    std::fs::write(temp.path().join("clone/nested/file"), b"clone").unwrap();
    assert_eq!(
        std::fs::read(temp.path().join("source/nested/file")).unwrap(),
        b"source"
    );
    assert!(
        std::fs::symlink_metadata(temp.path().join("clone/link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn clone_file_refuses_existing_destination() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("source"), b"source").unwrap();
    std::fs::write(temp.path().join("existing"), b"existing").unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let source = dir.open_read(OsStr::new("source")).unwrap();
    assert!(
        dir.clone_file_from(&source, OsStr::new("existing"))
            .is_err()
    );
    assert_eq!(
        std::fs::read(temp.path().join("existing")).unwrap(),
        b"existing"
    );
}

#[test]
fn stable_read_bounds_bytes_and_retains_the_held_anchor() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("original")).unwrap();
    std::fs::write(temp.path().join("original/file"), b"data").unwrap();
    let directory = Directory::open_anchor(&temp.path().join("original")).unwrap();
    std::fs::rename(temp.path().join("original"), temp.path().join("held")).unwrap();
    std::fs::create_dir(temp.path().join("original")).unwrap();
    std::fs::write(temp.path().join("original/file"), b"other").unwrap();
    assert_eq!(
        directory.read_stable(OsStr::new("file"), 4).unwrap(),
        b"data"
    );
    assert!(matches!(
        directory.read_stable(OsStr::new("file"), 3),
        Err(FsError::TooLarge { limit: 3 })
    ));
    std::os::unix::fs::symlink("file", temp.path().join("held/link")).unwrap();
    assert!(directory.read_stable(OsStr::new("link"), 4).is_err());
    assert!(directory.read_stable(OsStr::new("../file"), 4).is_err());
}

#[test]
fn stable_read_metadata_refuses_identity_content_and_permission_changes() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("file"), b"data").unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let before = directory.metadata_at(OsStr::new("file"), false).unwrap();
    assert!(before.unchanged(&before));
    for changed in [
        Metadata {
            inode: before.inode + 1,
            ..before
        },
        Metadata {
            size: before.size + 1,
            ..before
        },
        Metadata {
            modified_ns: before.modified_ns + 1,
            ..before
        },
        Metadata {
            changed_ns: before.changed_ns + 1,
            ..before
        },
        Metadata {
            links: before.links + 1,
            ..before
        },
        Metadata {
            mode: before.mode ^ 0o100,
            ..before
        },
        Metadata {
            uid: before.uid + 1,
            ..before
        },
    ] {
        assert!(!before.unchanged(&changed));
    }
}

#[test]
fn restored_mtime_does_not_hide_a_content_change() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("file");
    std::fs::write(&path, b"data").unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let before = directory.metadata_at(OsStr::new("file"), false).unwrap();
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let modified = file.metadata().unwrap().modified().unwrap();
    // Repeat the update until the filesystem records a distinct change time.
    use std::os::unix::fs::FileExt;
    let after = provenant_test_support::wait_for(
        "filesystem change time",
        Duration::from_secs(5),
        || {
            assert_eq!(file.write_at(b"else", 0).unwrap(), 4);
            file.set_times(std::fs::FileTimes::new().set_modified(modified))
                .unwrap();
            directory.metadata_at(OsStr::new("file"), false).unwrap()
        },
        |after| before.changed_ns != after.changed_ns,
    )
    .unwrap();
    assert!(before.same_identity(&after));
    assert_eq!(before.size, after.size);
    assert_eq!(before.modified_ns, after.modified_ns);
    assert_ne!(before.changed_ns, after.changed_ns);
    assert!(!before.unchanged(&after));
    assert_eq!(after, Metadata::from_std(file.metadata().unwrap()));
}

#[test]
fn bounded_read_preserves_typed_io_errors() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("write-only");
    let file = File::create(&path).unwrap();
    let mut handle = FileHandle::regular(file, &path).unwrap();
    let error = handle.read_bounded(16).unwrap_err();
    let errno = error.raw_os_error();
    assert!(matches!(&error, FsError::ReadIo { path: failed, .. } if failed == &path));
    assert!(errno.is_some());
    let source = io::Error::from(error);
    assert_eq!(source.raw_os_error(), errno);
}

#[test]
fn require_durable_preserves_the_original_sync_error() {
    Publication::Durable.require_durable().unwrap();
    let sync_error =
        error("sync directory", Path::new("state"))(io::Error::from_raw_os_error(errno::ENOSPC));
    let error = Publication::VisibleDurabilityUnconfirmed { sync_error }
        .require_durable()
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(errno::ENOSPC));
    assert!(matches!(
        error,
        FsError::Io {
            operation: "sync directory",
            ..
        }
    ));
}
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{PermissionsExt, symlink};
#[cfg(any(test, feature = "fixture"))]
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Barrier};
#[cfg(any(test, feature = "fixture"))]
use std::time::{Duration, Instant};

fn names(dir: &Directory) -> Vec<OsString> {
    dir.entries().unwrap().collect::<Result<_>>().unwrap()
}

#[test]
fn entry_snapshot_refuses_over_budget_without_mutation() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    assert!(entry_names(&dir, 0).unwrap().is_empty());
    for name in ["a", "b", "c"] {
        dir.create_new(OsStr::new(name)).unwrap();
    }
    assert!(matches!(
        entry_names(&dir, 2),
        Err(FsError::EntryLimit { limit: 2 })
    ));
    assert_eq!(entry_names(&dir, 3).unwrap().len(), 3);
}

#[test]
fn directory_stream_resumes_from_an_opaque_cookie() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    for name in ["a", "b", "c"] {
        dir.create_new(OsStr::new(name)).unwrap();
    }
    let expected = names(&dir);
    let mut stream = dir.entries().unwrap();
    assert_eq!(stream.next().unwrap().unwrap(), expected[0]);
    let cookie = stream.position().unwrap();
    drop(stream);

    let mut resumed = dir.entries().unwrap();
    resumed.seek(cookie).unwrap();
    assert_eq!(resumed.next().unwrap().unwrap(), expected[1]);
}

#[test]
fn directory_positions_resume_across_blocks_without_repeating_or_missing_entries() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    for index in 0..513 {
        dir.create_new(OsStr::new(&format!("entry-{index:04}")))
            .unwrap();
    }
    let mut expected = names(&dir);
    expected.sort();
    let mut observed = Vec::new();
    let mut stream = dir.entries().unwrap();
    loop {
        for _ in 0..31 {
            let Some(name) = stream.next() else {
                observed.sort();
                assert_eq!(observed, expected);
                return;
            };
            observed.push(name.unwrap());
        }
        let position = stream.position().unwrap();
        drop(stream);
        stream = dir.entries().unwrap();
        stream.seek(position).unwrap();
    }
}

fn payload_root(temp: &Path, mode: u32) -> (Directory, Metadata) {
    let parent = Directory::open_anchor(temp).unwrap();
    parent.mkdir(OsStr::new("payload"), 0o700).unwrap();
    std::fs::set_permissions(temp.join("payload"), std::fs::Permissions::from_mode(mode)).unwrap();
    let expected = parent.metadata_at(OsStr::new("payload"), false).unwrap();
    (parent, expected)
}

#[test]
fn payload_disposal_allows_lock_names_without_following_links() {
    let temp = tempfile::tempdir().unwrap();
    let (parent, expected) = payload_root(temp.path(), 0o700);
    let tree = PayloadTree::claim(&parent, OsStr::new("payload"), &expected).unwrap();
    let dir = tree.directory();
    let root = temp.path().join("payload");
    dir.create_new(OsStr::new("Cargo.lock")).unwrap();
    assert!(matches!(
        dir.unlink(OsStr::new("Cargo.lock")),
        Err(FsError::ReservedLockName { .. })
    ));
    tree.unlink(OsStr::new("Cargo.lock")).unwrap();
    dir.mkdir(OsStr::new("directory.lock"), 0o755).unwrap();
    let child = tree.child(OsStr::new("directory.lock")).unwrap();
    child
        .directory()
        .create_new(OsStr::new("s-1.lock"))
        .unwrap();
    child.unlink(OsStr::new("s-1.lock")).unwrap();
    drop(child);
    tree.rmdir(OsStr::new("directory.lock")).unwrap();
    dir.create_new(OsStr::new("keep")).unwrap();
    symlink("keep", root.join("link.lock")).unwrap();
    tree.unlink(OsStr::new("link.lock")).unwrap();
    assert!(dir.metadata_at(OsStr::new("keep"), false).is_ok());
    for name in ["..", "a/b", "/absolute"] {
        assert!(matches!(
            tree.unlink(OsStr::new(name)),
            Err(FsError::InvalidComponent { .. })
        ));
        assert!(matches!(
            tree.rmdir(OsStr::new(name)),
            Err(FsError::InvalidComponent { .. })
        ));
    }
}

#[test]
fn payload_tree_claim_refuses_identity_mismatch() {
    let temp = tempfile::tempdir().unwrap();
    let (parent, stale) = payload_root(temp.path(), 0o700);
    let root = temp.path().join("payload");
    std::fs::rename(&root, temp.path().join("moved")).unwrap();
    std::fs::create_dir(&root).unwrap();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o700)).unwrap();
    std::fs::write(root.join("Cargo.lock"), b"live").unwrap();
    assert!(matches!(
        PayloadTree::claim(&parent, OsStr::new("payload"), &stale),
        Err(FsError::PayloadMismatch { .. })
    ));
    assert!(root.join("Cargo.lock").is_file());
}

#[test]
fn payload_tree_claim_refuses_non_private() {
    let temp = tempfile::tempdir().unwrap();
    for mode in [0o755, 0o750, 0o705, 0o770] {
        let (parent, expected) = payload_root(temp.path(), mode);
        assert!(matches!(
            PayloadTree::claim(&parent, OsStr::new("payload"), &expected),
            Err(FsError::NotPrivate { .. })
        ));
        std::fs::remove_dir(temp.path().join("payload")).unwrap();
    }
    // Narrow owner bits stay private; walkers widen them before removal.
    for mode in [0o700, 0o500] {
        let (parent, expected) = payload_root(temp.path(), mode);
        PayloadTree::claim(&parent, OsStr::new("payload"), &expected).unwrap();
        std::fs::remove_dir(temp.path().join("payload")).unwrap();
    }
    std::fs::write(temp.path().join("file"), b"").unwrap();
    let parent = Directory::open_anchor(temp.path()).unwrap();
    let expected = parent.metadata_at(OsStr::new("file"), false).unwrap();
    assert!(PayloadTree::claim(&parent, OsStr::new("file"), &expected).is_err());
}

#[test]
fn opens_a_directory_anchor() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    let dir = Directory::open_anchor(&path).unwrap();
    assert_eq!(dir.metadata().unwrap().kind, FileKind::Directory);
    assert_eq!(
        dir.metadata().unwrap(),
        Metadata::from_std(std::fs::metadata(path).unwrap())
    );
}
#[test]
fn refuses_every_non_normal_component_before_effects() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    for name in [
        "",
        ".",
        "..",
        "../escape",
        "/absolute",
        "a/b",
        "a/.",
        "a//",
        "./a",
        "nul\0x",
    ] {
        let name = OsStr::new(name);
        assert!(matches!(
            dir.create_new(name),
            Err(FsError::InvalidComponent { .. })
        ));
        assert!(matches!(
            dir.mkdir(name, 0o700),
            Err(FsError::InvalidComponent { .. })
        ));
        assert!(matches!(
            dir.unlink(name),
            Err(FsError::InvalidComponent { .. })
        ));
        assert!(matches!(
            dir.replace(OsStr::new("source"), &dir, name),
            Err(FsError::InvalidComponent { .. })
        ));
    }
    assert!(names(&dir).is_empty());
}
#[test]
fn git_ref_lock_publication_requires_the_held_single_link_inode() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let mut lock = dir.create_new(OsStr::new("branch.lock")).unwrap();
    lock.write_all(b"oid\n").unwrap();
    let other = dir.create_new(OsStr::new("other")).unwrap();
    assert!(matches!(
        dir.publish_git_ref_lock(OsStr::new("branch"), &other),
        Err(FsError::RaceRefused { .. })
    ));
    std::fs::hard_link(temp.path().join("branch.lock"), temp.path().join("alias")).unwrap();
    assert!(matches!(
        dir.discard_git_ref_lock(OsStr::new("branch"), &lock),
        Err(FsError::RaceRefused { .. })
    ));
    std::fs::remove_file(temp.path().join("alias")).unwrap();
    dir.publish_git_ref_lock(OsStr::new("branch"), &lock)
        .unwrap();
    assert_eq!(
        dir.read_bounded(OsStr::new("branch"), 10).unwrap(),
        b"oid\n"
    );
}

#[test]
fn creates_reads_syncs_duplicates_and_preserves_non_utf8_names() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let name = OsString::from("raw-λ");
    let mut file = dir.create_new(&name).unwrap();
    file.write_all(b"abcdef").unwrap();
    file.sync().unwrap();
    dir.sync().unwrap();
    assert_eq!(file.metadata().unwrap().mode & 0o777, 0o600);
    assert_eq!(
        dir.metadata_at(&name, false).unwrap(),
        file.metadata().unwrap()
    );
    assert_eq!(dir.read_bounded(&name, 6).unwrap(), b"abcdef");
    assert!(matches!(
        dir.read_bounded(&name, 5),
        Err(FsError::TooLarge { limit: 5 })
    ));
    let mut read = dir.open_read(&name).unwrap();
    let mut dup = read.duplicate().unwrap();
    let mut byte = [0];
    read.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [b'a']);
    dup.read_exact(&mut byte).unwrap();
    assert_eq!(byte, [b'b']);
    assert_eq!(names(&dir), std::slice::from_ref(&name));
    assert_eq!(names(&dir), std::slice::from_ref(&name));
    assert!(dir.create_new(&name).unwrap_err().is_exists());
    dir.unlink(&name).unwrap();
    assert_eq!(read.read_bounded(10).unwrap(), b"cdef");
}
#[test]
fn anchor_survives_ancestor_symlink_swap_without_writing_outside() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join("anchor")).unwrap();
    std::fs::create_dir(root.join("outside")).unwrap();
    let dir = Directory::open_anchor(&root.join("anchor")).unwrap();
    std::fs::rename(root.join("anchor"), root.join("held")).unwrap();
    symlink(root.join("outside"), root.join("anchor")).unwrap();
    dir.create_new(OsStr::new("owned")).unwrap();
    assert!(root.join("held/owned").is_file());
    assert!(!root.join("outside/owned").exists());
    let error = Directory::open_anchor(&root.join("anchor")).unwrap_err();
    assert!(matches!(error, FsError::Symlink { .. }));
    assert_eq!(error.raw_os_error(), Some(errno::ELOOP));
}
#[test]
fn final_symlinks_are_refused_and_unlinked_without_following() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::open_anchor(temp.path()).unwrap();
    root.mkdir(OsStr::new("directory"), 0o700).unwrap();
    root.create_new(OsStr::new("target")).unwrap();
    root.symlink(Path::new("target"), OsStr::new("file-link"))
        .unwrap();
    root.symlink(Path::new("directory"), OsStr::new("dir-link"))
        .unwrap();
    assert_eq!(
        root.metadata_at(OsStr::new("file-link"), false)
            .unwrap()
            .kind,
        FileKind::Symlink
    );
    assert_eq!(
        root.metadata_at(OsStr::new("file-link"), true)
            .unwrap()
            .kind,
        FileKind::Regular
    );
    for error in [
        root.open_read(OsStr::new("file-link")).unwrap_err(),
        root.open_verified_directory(OsStr::new("dir-link"))
            .unwrap_err(),
    ] {
        assert!(matches!(error, FsError::Symlink { .. }));
        assert_eq!(error.raw_os_error(), Some(errno::ELOOP));
    }
    let error = root.create_new(OsStr::new("file-link")).unwrap_err();
    assert!(matches!(error, FsError::Io { .. }));
    assert_eq!(error.raw_os_error(), Some(errno::EEXIST));
    root.unlink(OsStr::new("file-link")).unwrap();
    assert!(root.open_read(OsStr::new("target")).is_ok());
    let error = root.rmdir(OsStr::new("dir-link")).unwrap_err();
    assert!(error.is_not_directory());
    assert_eq!(error.raw_os_error(), Some(errno::ENOTDIR));
    root.unlink(OsStr::new("dir-link")).unwrap();
    root.rmdir(OsStr::new("directory")).unwrap();
}
#[test]
fn competing_noreplace_publishers_have_exactly_one_winner() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Arc::new(Directory::open_anchor(temp.path()).unwrap());
    let barrier = Arc::new(Barrier::new(3));
    let mut writers = Vec::new();
    for name in ["first", "second"] {
        dir.create_new(OsStr::new(name))
            .unwrap()
            .write_all(name.as_bytes())
            .unwrap();
        let (dir, barrier) = (dir.clone(), barrier.clone());
        writers.push(std::thread::spawn(move || {
            barrier.wait();
            dir.rename_noreplace(OsStr::new(name), &dir, OsStr::new("published"))
        }));
    }
    barrier.wait();
    let outcomes: Vec<_> = writers.into_iter().map(|t| t.join().unwrap()).collect();
    assert_eq!(outcomes.iter().filter(|o| o.is_ok()).count(), 1);
    assert_eq!(
        outcomes
            .iter()
            .filter(|o| o
                .as_ref()
                .is_err_and(|e| e.raw_os_error() == Some(crate::sys::errno::EEXIST)))
            .count(),
        1
    );
    let content = dir.read_bounded(OsStr::new("published"), 10).unwrap();
    assert!(content == b"first" || content == b"second");
    assert_eq!(names(&dir).len(), 2);
}
#[test]
fn replace_and_cross_directory_operations_are_atomic_primitives() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::open_anchor(temp.path()).unwrap();
    root.mkdir(OsStr::new("child"), 0o500).unwrap();
    let child = root.open_verified_directory(OsStr::new("child")).unwrap();
    child.make_writable().unwrap();
    assert_eq!(child.metadata().unwrap().mode & 0o700, 0o700);
    root.create_new(OsStr::new("a"))
        .unwrap()
        .write_all(b"A")
        .unwrap();
    child
        .create_new(OsStr::new("b"))
        .unwrap()
        .write_all(b"B")
        .unwrap();
    root.replace(OsStr::new("a"), &child, OsStr::new("b"))
        .unwrap();
    assert_eq!(child.read_bounded(OsStr::new("b"), 1).unwrap(), b"A");
    assert!(root.open_read(OsStr::new("a")).unwrap_err().is_not_found());
    child.unlink(OsStr::new("b")).unwrap();
    root.rmdir(OsStr::new("child")).unwrap();
}
#[test]
fn empty_bounds_and_adversarial_file_types_do_not_block() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    dir.create_new(OsStr::new("empty")).unwrap();
    assert_eq!(dir.read_bounded(OsStr::new("empty"), 0).unwrap(), b"");
    dir.create_new(OsStr::new("data"))
        .unwrap()
        .write_all(b"x")
        .unwrap();
    assert!(matches!(
        dir.read_bounded(OsStr::new("data"), 0),
        Err(FsError::TooLarge { .. })
    ));
    dir.mkdir(OsStr::new("directory"), 0o700).unwrap();
    assert!(matches!(
        dir.open_read(OsStr::new("directory")),
        Err(FsError::NotRegular { .. })
    ));
    // mkfifo has no shell dependencies and the open must never wait for a writer.
    os::tests::mkfifo(&temp.path().join("fifo")).unwrap();
    assert!(matches!(
        dir.open_read(OsStr::new("fifo")),
        Err(FsError::NotRegular { .. })
    ));
    let name = temporary_name().unwrap();
    assert_eq!(name.as_bytes().len(), STAGING_PREFIX.len() + 24);
    assert_ne!(name, temporary_name().unwrap());
}

#[test]
fn non_utf8_names_reach_the_os_without_replacement() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let name = OsString::from_vec(b"raw-\xff".to_vec());
    let file = match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp.path().join(&name))
    {
        Ok(file) => file,
        // APFS and similar filesystems refuse non-UTF-8 names, so no raw name can reach them.
        Err(error) if error.raw_os_error() == Some(libc::EILSEQ) => return,
        Err(error) => panic!("create raw-name file: {error}"),
    };
    drop(file);
    assert_eq!(names(&dir), std::slice::from_ref(&name));
    dir.open_read(&name).unwrap();
    dir.unlink(&name).unwrap();
    dir.create_new(&name).unwrap();
    assert_eq!(names(&dir), [name]);
}
#[derive(Clone, Copy)]
struct FixedClock(provenant_core::MonoTime);
impl Clock for FixedClock {
    fn wall_now(&self) -> std::result::Result<provenant_core::WallTime, provenant_core::TimeError> {
        Ok(provenant_core::UtcMicros::from_micros(0).unwrap())
    }
    fn mono_now(&self) -> provenant_core::MonoTime {
        self.0
    }
    fn wait_until(
        &self,
        _deadline: provenant_core::MonoTime,
    ) -> std::result::Result<(), provenant_core::TimeError> {
        unreachable!("fixed-time test clock never waits")
    }
}

fn one_second_budget() -> WaitBudget {
    WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1).unwrap()
}

#[test]
fn existing_lock_observation_through_directory_never_creates_a_lock() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let observed: &Directory = &directory;
    let name = OsStr::new("writer.lock");
    assert!(
        observed
            .try_lock_existing(name, LockMode::Exclusive)
            .unwrap_err()
            .is_not_found()
    );
    assert!(!temp.path().join(name).exists());
    let held = directory.try_lock(name, LockMode::Exclusive).unwrap();
    assert!(matches!(
        observed.try_lock_existing(name, LockMode::Exclusive),
        Err(FsError::LockTimeout { .. })
    ));
    drop(held);
    let _guard = observed
        .try_lock_existing(name, LockMode::Exclusive)
        .unwrap();
}

#[test]
fn existing_read_lock_waits_for_writer_and_respects_timeout() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new("writer.lock");
    let clock = FixedClock(provenant_core::MonoTime::from_micros(0));
    let cancel = CancelToken::new();
    assert!(
        dir.lock_existing(name, LockMode::Shared, one_second_budget(), &cancel, &clock)
            .unwrap_err()
            .is_not_found()
    );
    assert!(!temp.path().join(name).exists());
    let writer = dir.try_lock(name, LockMode::Exclusive).unwrap();
    assert!(matches!(
        dir.lock_existing(name, LockMode::Shared, one_second_budget(), &cancel,
            &FixedClock(provenant_core::MonoTime::from_micros(1_000_000))),
        Err(FsError::LockTimeout { timeout, .. }) if timeout.is_zero()
    ));
    std::thread::scope(|scope| {
        let (blocked_tx, blocked_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let (dir, cancel) = (&dir, &cancel);
        let waiter = scope.spawn(move || {
            dir.lock_existing_with_timeout(
                name,
                LockMode::Shared,
                Duration::from_secs(1),
                cancel,
                move |_| {
                    blocked_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                },
            )
            .unwrap()
        });
        blocked_rx.recv().unwrap();
        drop(writer);
        release_tx.send(()).unwrap();
        drop(waiter.join().unwrap());
    });
    cancel.cancel();
    assert!(matches!(
        dir.lock_existing(name, LockMode::Shared, one_second_budget(), &cancel, &clock),
        Err(FsError::Cancelled { .. })
    ));
}

// Spec: docs/specs/supervisor.md#stable-locks-and-atomic-writes
#[test]
fn verified_owner_lock_carries_permission_observations() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let guard = directory
        .try_lock(OsStr::new("facts.lock"), LockMode::Exclusive)
        .unwrap();
    let facts = guard.permission_facts().unwrap();
    assert_eq!(facts.directory_mode & 0o777, 0o700);
    assert_eq!(
        facts.opened_mode & 0o777,
        guard.metadata().unwrap().mode & 0o777
    );
    assert_eq!(facts.opened_mode, facts.after_mode);
}

#[test]
fn owner_lock_is_nonblocking_bounded_and_releases_only_when_its_guard_drops() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let clock = FixedClock(provenant_core::MonoTime::from_micros(0));
    let cancel = CancelToken::new();
    let first = dir
        .lock(
            OsStr::new("owner.lock"),
            LockMode::Shared,
            one_second_budget(),
            &cancel,
            &clock,
        )
        .unwrap();
    let second = dir
        .lock(
            OsStr::new("owner.lock"),
            LockMode::Shared,
            one_second_budget(),
            &cancel,
            &clock,
        )
        .unwrap();
    assert!(matches!(
        dir.lock(
            OsStr::new("owner.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &cancel,
            &FixedClock(provenant_core::MonoTime::from_micros(1_000_000)),
        ),
        Err(FsError::LockTimeout { timeout, .. }) if timeout.is_zero()
    ));
    drop(first);
    drop(second);
    assert!(
        dir.lock(
            OsStr::new("owner.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &cancel,
            &clock
        )
        .is_ok()
    );
}

#[test]
fn concrete_lock_preserves_typed_timeout_and_cancellation_errors() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let object: &Directory = &dir;
    let missing = match object.open_read(OsStr::new("missing")) {
        Err(error) => error,
        Ok(_) => panic!("opening a missing entry unexpectedly succeeded"),
    };
    assert!(matches!(&missing, FsError::Io { .. }));
    assert!(missing.is_not_found());
    let clock = FixedClock(provenant_core::MonoTime::from_micros(0));
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert!(matches!(
        object.lock(
            OsStr::new("typed.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &cancelled,
            &clock,
        ),
        Err(FsError::Cancelled { .. })
    ));

    let live = CancelToken::new();
    let held = object
        .lock(
            OsStr::new("typed.lock"),
            LockMode::Shared,
            one_second_budget(),
            &live,
            &clock,
        )
        .unwrap();
    assert!(matches!(
        object.lock(
            OsStr::new("typed.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &live,
            &FixedClock(provenant_core::MonoTime::from_micros(1_000_000)),
        ),
        Err(FsError::LockTimeout { .. })
    ));
    drop(held);
}

#[test]
fn owner_lock_refuses_cancelled_requests_hardlinks_and_writable_anchors() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let cancel = CancelToken::new();
    cancel.cancel();
    let clock = FixedClock(provenant_core::MonoTime::from_micros(0));
    assert!(matches!(
        dir.lock(
            OsStr::new("cancelled.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &cancel,
            &clock
        ),
        Err(FsError::Cancelled { .. })
    ));
    assert!(!temp.path().join("cancelled.lock").exists());

    let lock_path = temp.path().join("linked.lock");
    drop(dir.create_new(OsStr::new("linked.lock")).unwrap());
    std::fs::hard_link(&lock_path, temp.path().join("alias")).unwrap();
    assert!(matches!(
        dir.lock(
            OsStr::new("linked.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &CancelToken::new(),
            &clock
        ),
        Err(FsError::LockRefused {
            reason: LockRefusal::LinkCount,
            ..
        })
    ));

    std::fs::set_permissions(temp.path(), std::fs::Permissions::from_mode(0o777)).unwrap();
    let unsafe_dir = Directory::open_anchor(temp.path()).unwrap();
    assert!(matches!(
        unsafe_dir.lock(
            OsStr::new("unsafe.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &CancelToken::new(),
            &clock
        ),
        Err(FsError::LockRefused {
            reason: LockRefusal::AnchorPermissions,
            ..
        })
    ));
}

#[test]
fn concurrent_owner_lock_creation_of_one_new_name_succeeds_for_every_caller() {
    // Regression for #2671: macOS can fail the loser of a concurrent
    // openat(O_CREAT) of one new name with ENOENT.
    const ROUNDS: usize = 500;
    const CALLERS: usize = 3;
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let barrier = std::sync::Barrier::new(CALLERS);
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..CALLERS)
            .map(|_| {
                scope.spawn(|| {
                    for round in 0..ROUNDS {
                        let name = OsString::from(format!("round-{round}.lock"));
                        barrier.wait();
                        dir.lock(
                            &name,
                            LockMode::Shared,
                            one_second_budget(),
                            &CancelToken::new(),
                            &FixedClock(provenant_core::MonoTime::from_micros(0)),
                        )
                        .unwrap();
                    }
                })
            })
            .collect();
        for worker in workers {
            worker.join().unwrap();
        }
    });
}

#[test]
fn create_open_retries_transient_and_bounds_persistent_not_found() {
    let mut attempts = 0;
    let recovered = crate::sys::fs::retry_create_open(|| {
        attempts += 1;
        if attempts == 1 {
            return Err(io::Error::from_raw_os_error(errno::ENOENT));
        }
        Ok(attempts)
    })
    .unwrap();
    assert_eq!(recovered, 2);

    let mut attempts = 0;
    let error = crate::sys::fs::retry_create_open::<()>(|| {
        attempts += 1;
        Err(io::Error::from_raw_os_error(errno::ENOENT))
    })
    .unwrap_err();

    assert_eq!(attempts, crate::sys::fs::CREATE_OPEN_ATTEMPTS);
    assert_eq!(error.raw_os_error(), Some(errno::ENOENT));
}

#[test]
fn owner_lock_refuses_symlinked_lock_entries() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    dir.create_new(OsStr::new("target")).unwrap();
    symlink("target", temp.path().join("owner.lock")).unwrap();
    assert!(matches!(
        dir.lock(
            OsStr::new("owner.lock"),
            LockMode::Exclusive,
            one_second_budget(),
            &CancelToken::new(),
            &FixedClock(provenant_core::MonoTime::from_micros(0)),
        ),
        Err(FsError::Symlink { .. })
    ));
}

#[test]
fn enumeration_owns_its_stream_and_is_independent_of_anchor_lifetime() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    for name in ["first", "second"] {
        dir.create_new(OsStr::new(name)).unwrap();
    }
    let mut entries = dir.entries().unwrap();
    // Consume one entry, then independently enumerate both through a fresh stream.
    let first = entries.next().unwrap().unwrap();
    assert_eq!(names(&dir).len(), 2);
    drop(dir);
    let second = entries.next().unwrap().unwrap();
    assert_ne!(first, second);
    assert!(entries.next().is_none());
    assert!(entries.next().is_none());
}

#[test]
fn trailing_separators_do_not_bypass_anchor_final_symlink_refusal() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().canonicalize().unwrap();
    std::fs::create_dir(path.join("target")).unwrap();
    symlink("target", path.join("link")).unwrap();
    let mut link = path.join("link").into_os_string();
    link.push("///");
    let error = Directory::open_anchor(Path::new(&link)).unwrap_err();
    assert!(matches!(error, FsError::Symlink { .. }));
    assert_eq!(error.raw_os_error(), Some(errno::ELOOP));
    let mut target = path.join("target").into_os_string();
    target.push("///");
    assert!(Directory::open_anchor(Path::new(&target)).is_ok());
    assert!(Directory::root(true).is_ok());
}

#[test]
fn identity_observations_refuse_replacement_on_either_side_of_open() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    dir.mkdir(OsStr::new("before"), 0o700).unwrap();
    dir.mkdir(OsStr::new("replacement"), 0o700).unwrap();
    let before = dir.metadata_at(OsStr::new("before"), false).unwrap();
    let replacement = dir.metadata_at(OsStr::new("replacement"), false).unwrap();
    let name = OsStr::new("entry");
    assert!(verify_directory_identity(name, before, before, before, before.device).is_ok());
    // Explicit observations pin races without scheduler timing or private hooks.
    for (opened, after) in [
        (replacement, replacement),
        (before, replacement),
        (replacement, before),
    ] {
        assert!(matches!(
            verify_directory_identity(name, before, opened, after, before.device),
            Err(FsError::RaceRefused { .. })
        ));
    }
    assert!(matches!(
        verify_directory_identity(name, before, before, before, before.device.wrapping_add(1)),
        Err(FsError::CrossDevice { .. })
    ));
}
#[test]
fn verified_open_refuses_the_platform_device_mount() {
    let root = Directory::root(true).unwrap();
    let parent = root.metadata().unwrap();
    let device = root.metadata_at(OsStr::new("dev"), false).unwrap();
    // /dev is an independent device mount on both supported CI/host platforms.
    assert_ne!(parent.device, device.device);
    assert!(matches!(
        root.open_verified_directory(OsStr::new("dev")),
        Err(FsError::CrossDevice { .. })
    ));
}

#[test]
fn directory_symlinks_have_a_portable_typed_errno_and_nested_context() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::open_anchor(temp.path()).unwrap();
    root.mkdir(OsStr::new("child"), 0o700).unwrap();
    let child = root.open_directory(OsStr::new("child")).unwrap();
    child.symlink(Path::new("."), OsStr::new("link")).unwrap();
    let error = child.open_directory(OsStr::new("link")).unwrap_err();
    assert!(matches!(&error, FsError::Symlink { path, .. } if path == Path::new("child/link")));
    assert!(error.is_symlink());
    assert_eq!(error.raw_os_error(), Some(crate::sys::errno::ELOOP));
    let converted: io::Error = error.into();
    assert_eq!(converted.raw_os_error(), Some(crate::sys::errno::ELOOP));
    assert_eq!(
        converted.kind(),
        io::Error::from_raw_os_error(crate::sys::errno::ELOOP).kind()
    );
    let missing = child.open_read(OsStr::new("missing")).unwrap_err();
    assert!(missing.is_not_found());
    assert!(matches!(&missing, FsError::Io { path, .. } if path == Path::new("child/missing")));
}

#[test]
fn atomic_publication_replaces_or_refuses_and_always_removes_staging_entries() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new("published");
    assert!(matches!(
        dir.atomic_write(name, ".config.", b"old", PublishMode::NoReplace)
            .unwrap(),
        Publication::Durable
    ));
    let error = dir
        .atomic_write(name, ".config.", b"refused", PublishMode::NoReplace)
        .unwrap_err();
    assert!(error.is_exists());
    assert_eq!(dir.read_bounded(name, 10).unwrap(), b"old");
    assert!(matches!(
        dir.atomic_write(name, ".core.", b"new", PublishMode::Replace)
            .unwrap(),
        Publication::Durable
    ));
    assert_eq!(dir.read_bounded(name, 10).unwrap(), b"new");
    assert_eq!(names(&dir), [name]);
    dir.mkdir(OsStr::new("directory"), 0o700).unwrap();
    let error = dir
        .atomic_write(
            OsStr::new("directory"),
            ".config.",
            b"data",
            PublishMode::Replace,
        )
        .unwrap_err();
    assert_eq!(error.raw_os_error(), Some(crate::sys::errno::EISDIR));
    assert_eq!(names(&dir).len(), 2);
    dir.replace_link(name, Path::new("one")).unwrap();
    dir.replace_link(name, Path::new("two")).unwrap();
    assert_eq!(
        std::fs::read_link(temp.path().join(name)).unwrap(),
        Path::new("two")
    );
    assert_eq!(names(&dir).len(), 2);
    assert!(matches!(
        dir.atomic_write(name, "../invalid", b"data", PublishMode::Replace),
        Err(FsError::InvalidComponent { .. })
    ));
}

#[test]
fn both_publication_modes_report_visible_directory_sync_failure_without_retrying() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let mut sync_failure = FailAtomicWriteAt {
        phase: AtomicWritePhase::DirectorySync,
        errno: libc::EIO,
    };
    let first = dir
        .atomic_write_with_operations(
            OsStr::new("created"),
            ".stage.",
            b"visible",
            PublishMode::NoReplace,
            &mut sync_failure,
        )
        .unwrap();
    assert!(matches!(
        first,
        Publication::VisibleDurabilityUnconfirmed { sync_error }
            if sync_error.raw_os_error() == Some(libc::EIO)
    ));
    assert_eq!(
        dir.read_bounded(OsStr::new("created"), 7).unwrap(),
        b"visible"
    );
    assert_eq!(names(&dir), [OsString::from("created")]);

    dir.atomic_write(
        OsStr::new("replaced"),
        ".stage.",
        b"old",
        PublishMode::Replace,
    )
    .unwrap();
    let mut sync_failure = FailAtomicWriteAt {
        phase: AtomicWritePhase::DirectorySync,
        errno: libc::EIO,
    };
    let second = dir
        .atomic_write_with_operations(
            OsStr::new("replaced"),
            ".stage.",
            b"new",
            PublishMode::Replace,
            &mut sync_failure,
        )
        .unwrap();
    assert!(matches!(
        second,
        Publication::VisibleDurabilityUnconfirmed { sync_error }
            if sync_error.raw_os_error() == Some(libc::EIO)
    ));
    assert_eq!(dir.read_bounded(OsStr::new("replaced"), 3).unwrap(), b"new");
    assert_eq!(names(&dir).len(), 2);
}

struct FailAtomicWriteAt {
    phase: AtomicWritePhase,
    errno: i32,
}
impl AtomicWriteOperations for FailAtomicWriteAt {
    fn write(&mut self, file: &mut FileHandle, bytes: &[u8], path: &Path) -> Result<()> {
        if self.phase == AtomicWritePhase::Write {
            let partial = bytes.len() / 2;
            file.write_all(&bytes[..partial])
                .map_err(error("write staging file", path))?;
            Err(error("write staging file", path)(
                io::Error::from_raw_os_error(self.errno),
            ))
        } else {
            LocalAtomicWriteOperations.write(file, bytes, path)
        }
    }
    fn sync_file(&mut self, file: &FileHandle) -> Result<()> {
        if self.phase == AtomicWritePhase::FileSync {
            Err(error("fsync file", &file.path)(
                io::Error::from_raw_os_error(self.errno),
            ))
        } else {
            LocalAtomicWriteOperations.sync_file(file)
        }
    }
    fn rename(
        &mut self,
        directory: &Directory,
        temporary: &OsStr,
        name: &OsStr,
        mode: PublishMode,
    ) -> Result<()> {
        if self.phase == AtomicWritePhase::Rename {
            Err(FsError::Rename {
                from_path: directory.path.join(temporary),
                to_path: directory.path.join(name),
                source: io::Error::from_raw_os_error(self.errno),
            })
        } else {
            LocalAtomicWriteOperations.rename(directory, temporary, name, mode)
        }
    }
    fn sync_directory(&mut self, directory: &Directory) -> Result<()> {
        if self.phase == AtomicWritePhase::DirectorySync {
            Err(error("fsync directory", &directory.path)(
                io::Error::from_raw_os_error(self.errno),
            ))
        } else {
            LocalAtomicWriteOperations.sync_directory(directory)
        }
    }
}

#[test]
fn write_fsync_and_rename_faults_leave_the_previous_complete_file() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new("receipt.json");
    let old = b"old complete receipt";
    let new = b"new complete receipt";
    dir.atomic_write(name, ".receipt.", old, PublishMode::Replace)
        .unwrap();

    for (phase, errno) in [
        (AtomicWritePhase::Write, libc::ENOSPC),
        (AtomicWritePhase::FileSync, libc::EIO),
        (AtomicWritePhase::Rename, libc::EIO),
    ] {
        let mut faults = FailAtomicWriteAt { phase, errno };
        let error = dir
            .atomic_write_with_operations(name, ".receipt.", new, PublishMode::Replace, &mut faults)
            .unwrap_err();
        assert_eq!(error.raw_os_error(), Some(errno));
        assert_eq!(dir.read_bounded(name, 64).unwrap(), old);
        assert_eq!(names(&dir), [OsString::from("receipt.json")]);
    }
}

#[cfg(any(test, feature = "fixture"))]
struct PauseAtAtomicWritePhase {
    phase: AtomicWritePhase,
    socket: PathBuf,
}
#[cfg(any(test, feature = "fixture"))]
impl PauseAtAtomicWritePhase {
    fn pause(&mut self, phase: AtomicWritePhase) -> Result<()> {
        if self.phase == phase {
            let mut stream = UnixStream::connect(&self.socket)
                .map_err(error("fixture socket connect", &self.socket))?;
            stream
                .write_all(b"R")
                .map_err(error("fixture handshake", &self.socket))?;
            loop {
                std::thread::park();
            }
        }
        Ok(())
    }
}
#[cfg(any(test, feature = "fixture"))]
impl AtomicWriteOperations for PauseAtAtomicWritePhase {
    fn write(&mut self, file: &mut FileHandle, bytes: &[u8], path: &Path) -> Result<()> {
        self.pause(AtomicWritePhase::Write)?;
        LocalAtomicWriteOperations.write(file, bytes, path)
    }
    fn sync_file(&mut self, file: &FileHandle) -> Result<()> {
        self.pause(AtomicWritePhase::FileSync)?;
        LocalAtomicWriteOperations.sync_file(file)
    }
    fn rename(
        &mut self,
        directory: &Directory,
        temporary: &OsStr,
        name: &OsStr,
        mode: PublishMode,
    ) -> Result<()> {
        self.pause(AtomicWritePhase::Rename)?;
        LocalAtomicWriteOperations.rename(directory, temporary, name, mode)
    }
    fn sync_directory(&mut self, directory: &Directory) -> Result<()> {
        self.pause(AtomicWritePhase::DirectorySync)?;
        LocalAtomicWriteOperations.sync_directory(directory)
    }
}

#[cfg(any(test, feature = "fixture"))]
fn atomic_write_crash_fixture() {
    let (Some(root), Some(socket), Some(phase)) = (
        std::env::var_os("PROVENANT_TEST_ATOMIC_ROOT"),
        std::env::var_os("PROVENANT_TEST_ATOMIC_SOCKET"),
        std::env::var_os("PROVENANT_TEST_ATOMIC_PHASE"),
    ) else {
        return;
    };
    let phase = match phase.to_str() {
        Some("write") => AtomicWritePhase::Write,
        Some("file-sync") => AtomicWritePhase::FileSync,
        Some("rename") => AtomicWritePhase::Rename,
        Some("directory-sync") => AtomicWritePhase::DirectorySync,
        _ => panic!("unknown atomic write fixture phase"),
    };
    let dir = Directory::open_anchor(Path::new(&root)).unwrap();
    let mut faults = PauseAtAtomicWritePhase {
        phase,
        socket: PathBuf::from(socket),
    };
    let _ = dir.atomic_write_with_operations(
        OsStr::new("receipt.json"),
        ".receipt.",
        b"new complete receipt",
        PublishMode::Replace,
        &mut faults,
    );
    panic!("fixture passed its requested crash boundary");
}

#[cfg(any(test, feature = "fixture"))]
fn kill_fixture(
    child: &mut crate::sys::raw_exec::OwnedPid,
    reaper: &crate::sys::reaper::Reaper,
) -> bool {
    if child.signal(crate::identity::Signal::Kill).is_err() {
        reaper.resume();
        return false;
    }
    let Some(deadline) = Instant::now().checked_add(Duration::from_secs(2)) else {
        reaper.resume();
        return false;
    };
    loop {
        match child.observe() {
            Ok(Some(_)) => return true,
            Ok(None) => {}
            Err(_) => {
                reaper.resume();
                return false;
            }
        }
        if Instant::now() >= deadline {
            reaper.resume();
            return false;
        }
        std::thread::yield_now();
    }
}

#[cfg(any(test, feature = "fixture"))]
#[test]
fn process_crash_at_publication_boundaries_leaves_old_or_new_complete_bytes() {
    if std::env::var_os("PROVENANT_TEST_ATOMIC_ROOT").is_some() {
        atomic_write_crash_fixture();
        return;
    }

    for (phase, expected) in [
        ("write", &b"old complete receipt"[..]),
        ("file-sync", &b"old complete receipt"[..]),
        ("rename", &b"old complete receipt"[..]),
        ("directory-sync", &b"new complete receipt"[..]),
    ] {
        let temp = crate::fixture::short_tempdir("boundary.sock", |root| {
            tempfile::Builder::new().prefix(".tmp").tempdir_in(root)
        })
        .unwrap();
        let dir = Directory::open_anchor(temp.path()).unwrap();
        dir.atomic_write(
            OsStr::new("receipt.json"),
            ".receipt.",
            b"old complete receipt",
            PublishMode::Replace,
        )
        .unwrap();
        let socket = temp.path().join("boundary.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let current_exe = std::env::current_exe().unwrap();
        let argv = [
            current_exe.into_os_string(),
            "--exact".into(),
            crate::fixture::exact_test_path(
                module_path!(),
                "process_crash_at_publication_boundaries_leaves_old_or_new_complete_bytes",
            )
            .into(),
            "--nocapture".into(),
        ];
        let env = [
            ("PROVENANT_TEST_ATOMIC_ROOT".into(), temp.path().into()),
            (
                "PROVENANT_TEST_ATOMIC_SOCKET".into(),
                socket.into_os_string(),
            ),
            ("PROVENANT_TEST_ATOMIC_PHASE".into(), phase.into()),
        ];
        let reaper = crate::sys::reaper::Reaper::new_paused(1).unwrap();
        let permit = reaper.reserve().unwrap();
        let mut child = crate::sys::raw_exec::OwnedPid::spawn(
            permit,
            crate::sys::raw_exec::SpawnSpec {
                argv: &argv,
                env: Some(&env),
                cwd: temp.path(),
                input: false,
                secret_input: None,
                inherited_lease: None,
                inherited_profile: None,
                inherited_ports: None,
                process_group: false,
                capture_stdout: false,
                capture_stderr: false,
            },
        )
        .unwrap();
        let mut stream = crate::sys::fixture_accept(&listener, Duration::from_secs(5)).unwrap();
        assert_eq!(
            crate::sys::fixture_read_byte(&mut stream, Duration::from_secs(5)).unwrap(),
            b'R'
        );
        assert!(
            kill_fixture(&mut child, &reaper),
            "fixture did not stop after boundary kill"
        );
        assert_eq!(
            dir.read_bounded(OsStr::new("receipt.json"), 64).unwrap(),
            expected
        );
        // Pre-rename kills can leave one staging file; publication consumes it.
        let mut entries = names(&dir);
        entries.retain(|entry| entry != "boundary.sock" && entry != "receipt.json");
        assert_eq!(entries.len(), usize::from(phase != "directory-sync"));
        assert!(
            entries
                .iter()
                .all(|entry| entry.as_bytes().starts_with(b".receipt."))
        );
        let leftovers = entries;
        dir.atomic_write(
            OsStr::new("receipt.json"),
            ".receipt.",
            b"later complete receipt",
            PublishMode::Replace,
        )
        .unwrap();
        assert_eq!(
            dir.read_bounded(OsStr::new("receipt.json"), 64).unwrap(),
            b"later complete receipt"
        );
        let mut entries = names(&dir);
        entries.retain(|entry| entry != "boundary.sock" && entry != "receipt.json");
        assert_eq!(entries, leftovers);
    }
}

#[test]
fn concrete_atomic_write_preserves_requested_mode() {
    let temp = tempfile::tempdir().unwrap();
    let dir: &Directory = &Directory::open_anchor(temp.path()).unwrap();
    assert!(matches!(
        dir.atomic_write_with_permissions(
            OsStr::new("provenant"),
            ".provenant-staging.",
            b"binary bytes",
            0o755,
            PublishMode::NoReplace,
        )
        .unwrap(),
        Publication::Durable
    ));
    assert_eq!(
        dir.metadata_at(OsStr::new("provenant"), false)
            .unwrap()
            .mode
            & 0o777,
        0o755
    );
    let mut file = dir.open_read(OsStr::new("provenant")).unwrap();
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, b"binary bytes");
}

#[test]
fn concrete_read_link_uses_held_directory_and_rejects_noncomponents() {
    let temp = tempfile::tempdir().unwrap();
    let owner = Directory::open_anchor(temp.path()).unwrap();
    owner
        .symlink(Path::new("../target"), OsStr::new("managed-link"))
        .unwrap();
    let dir: &Directory = &owner;
    assert_eq!(
        dir.read_link(OsStr::new("managed-link")).unwrap(),
        PathBuf::from("../target")
    );
    assert!(matches!(
        dir.read_link(OsStr::new("../escape")),
        Err(FsError::InvalidComponent { .. })
    ));
}

#[test]
fn concrete_consumers_use_held_files() {
    fn read_file(file: &mut FileHandle) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        Ok(bytes)
    }
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    dir.atomic_write_with_permissions(
        OsStr::new("file"),
        ".test.",
        b"real",
        0o600,
        PublishMode::Replace,
    )
    .unwrap();
    assert_eq!(
        read_file(&mut dir.open_read(OsStr::new("file")).unwrap()).unwrap(),
        b"real"
    );
    assert_eq!(
        dir.entries().unwrap().collect::<Result<Vec<_>>>().unwrap(),
        [OsString::from("file")]
    );
}

#[test]
fn typed_error_predicates_and_io_conversion_preserve_errno_and_kind() {
    for code in [
        errno::ENOENT,
        errno::EEXIST,
        errno::ELOOP,
        errno::EXDEV,
        errno::ENOTDIR,
        errno::EINVAL,
        errno::ENOTSUP,
        errno::EOPNOTSUPP,
        errno::ENOSYS,
        errno::EACCES,
    ] {
        let error =
            error("operation", Path::new("nested/entry"))(io::Error::from_raw_os_error(code));
        assert_eq!(error.is_not_found(), code == errno::ENOENT);
        assert_eq!(error.is_exists(), code == errno::EEXIST);
        assert_eq!(error.is_symlink(), code == errno::ELOOP);
        assert_eq!(error.is_loop(), code == errno::ELOOP);
        assert_eq!(error.is_cross_device(), code == errno::EXDEV);
        assert_eq!(error.is_not_directory(), code == errno::ENOTDIR);
        assert_eq!(
            error.is_unsupported(),
            [
                errno::EINVAL,
                errno::ENOTSUP,
                errno::EOPNOTSUPP,
                errno::ENOSYS
            ]
            .contains(&code)
        );
        let converted: io::Error = error.into();
        assert_eq!(converted.raw_os_error(), Some(code));
        assert_eq!(converted.kind(), io::Error::from_raw_os_error(code).kind());
    }
    let custom =
        error("read", Path::new("entry"))(io::Error::new(io::ErrorKind::UnexpectedEof, "short"));
    let converted: io::Error = custom.into();
    assert_eq!(converted.raw_os_error(), None);
    assert_eq!(converted.kind(), io::ErrorKind::UnexpectedEof);
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    dir.create_new(OsStr::new("file")).unwrap();
    let error = dir.open_directory(OsStr::new("file")).unwrap_err();
    assert!(matches!(error, FsError::Io { .. }));
    assert!(error.is_not_directory());
    assert_eq!(error.raw_os_error(), Some(errno::ENOTDIR));
}

#[test]
fn verified_regular_reads_clear_nonblocking_status() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    dir.create_new(OsStr::new("file")).unwrap();
    let file = dir.open_read(OsStr::new("file")).unwrap();
    assert!(!os::tests::is_nonblocking(&file.file));
    let source = FileHandle::open_source(&temp.path().join("file")).unwrap();
    assert!(!os::tests::is_nonblocking(&source.file));
}

#[test]
fn rename_errors_retain_both_paths_and_errno() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let error = dir
        .replace(OsStr::new("missing"), &dir, OsStr::new("destination"))
        .unwrap_err();
    assert!(error.is_not_found());
    assert!(
        matches!(&error, FsError::Rename { from_path, to_path, .. } if from_path.ends_with("missing") && to_path.ends_with("destination"))
    );
    assert_eq!(io::Error::from(error).raw_os_error(), Some(errno::ENOENT));
}
#[test]
fn stable_lock_namespace_refuses_every_mutation_without_splitting_exclusion() {
    let temp = tempfile::tempdir().unwrap();
    let dir = Directory::open_anchor(temp.path()).unwrap();
    let clock = FixedClock(provenant_core::MonoTime::from_micros(1_000_000));
    let token = CancelToken::new();
    let name = OsStr::new("writer.lock");
    let guard = dir
        .lock(
            name,
            LockMode::Exclusive,
            one_second_budget(),
            &token,
            &clock,
        )
        .unwrap();
    let inode = dir.metadata_at(name, false).unwrap();
    dir.create_new(OsStr::new("replacement")).unwrap();
    for result in [
        dir.unlink(name),
        dir.replace(OsStr::new("replacement"), &dir, name),
        dir.replace(name, &dir, OsStr::new("other")),
        dir.rename_noreplace(name, &dir, OsStr::new("other")),
        dir.symlink(Path::new("replacement"), name),
    ] {
        assert!(matches!(result, Err(FsError::ReservedLockName { .. })));
    }
    assert!(matches!(
        dir.atomic_write(name, ".stage", b"new", PublishMode::Replace),
        Err(FsError::ReservedLockName { .. })
    ));
    assert!(matches!(
        dir.replace_link(name, Path::new("replacement")),
        Err(FsError::ReservedLockName { .. })
    ));
    for alias in ["writer.LOCK", "writer.locK"] {
        assert!(matches!(
            dir.unlink(OsStr::new(alias)),
            Err(FsError::ReservedLockName { .. })
        ));
        assert!(matches!(
            dir.replace(OsStr::new("replacement"), &dir, OsStr::new(alias)),
            Err(FsError::ReservedLockName { .. })
        ));
    }
    assert!(inode.same_identity(&dir.metadata_at(name, false).unwrap()));
    assert!(matches!(
        dir.lock(
            name,
            LockMode::Exclusive,
            one_second_budget(),
            &token,
            &clock
        ),
        Err(FsError::LockTimeout { .. })
    ));
    drop(guard);
    assert!(
        dir.lock(
            name,
            LockMode::Exclusive,
            one_second_budget(),
            &token,
            &clock
        )
        .is_ok()
    );
    assert!(matches!(
        dir.lock(
            OsStr::new("ambiguous"),
            LockMode::Exclusive,
            one_second_budget(),
            &token,
            &clock
        ),
        Err(FsError::InvalidLockName { .. })
    ));
}

#[test]
fn reanchor_rebinds_device_policy_without_reopening_the_directory() {
    let temp = tempfile::tempdir().unwrap();
    let original = temp.path().join("root");
    std::fs::create_dir(&original).unwrap();
    let directory = Directory::open_anchor(&original).unwrap();
    let identity = directory.metadata().unwrap();
    // Model a configured root reached across a mount from its original anchor.
    let directory = directory.with_device_for_test(identity.device.checked_add(1).unwrap());
    let clock = provenant_core::TestClock::new(
        provenant_core::WallTime::from_micros(0).unwrap(),
        provenant_core::MonoTime::from_micros(0),
    );
    let budget =
        provenant_core::WaitBudget::cli(provenant_core::MonoTime::from_micros(0), 1).unwrap();
    let cancel = provenant_core::CancelToken::new();
    assert!(matches!(
        directory.lock(
            OsStr::new("owner.lock"),
            LockMode::Exclusive,
            budget,
            &cancel,
            &clock
        ),
        Err(FsError::CrossDevice { .. })
    ));
    // Replace the pathname. Reanchoring must retain the validated inode,
    // rather than reopening the different directory now at that path.
    std::fs::rename(&original, temp.path().join("moved")).unwrap();
    std::fs::create_dir(&original).unwrap();
    let directory = directory.into_anchor().unwrap();
    assert!(directory.metadata().unwrap().same_identity(&identity));
    let guard = directory
        .lock(
            OsStr::new("owner.lock"),
            LockMode::Exclusive,
            budget,
            &cancel,
            &clock,
        )
        .unwrap();
    drop(guard);
    // Descendant lock checks still enforce the newly pinned device boundary.
    let directory = directory.with_device_for_test(identity.device.checked_add(1).unwrap());
    assert!(matches!(
        directory.lock(
            OsStr::new("owner.lock"),
            LockMode::Exclusive,
            budget,
            &cancel,
            &clock
        ),
        Err(FsError::CrossDevice { .. })
    ));
}

#[test]
fn a_handle_received_through_guardian_handoff_never_reanchors() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::open_anchor(temp.path()).unwrap();
    let handoff = Directory::from_handoff(root.handoff_file().try_clone().unwrap()).unwrap();
    assert!(matches!(
        handoff.into_anchor(),
        Err(FsError::Symlink { .. })
    ));
}

#[test]
fn a_handle_reached_through_a_followed_link_never_reanchors() {
    let temp = tempfile::tempdir().unwrap();
    let root = Directory::open_anchor(temp.path()).unwrap();
    root.mkdir(OsStr::new("directory"), 0o700).unwrap();
    root.symlink(Path::new("directory"), OsStr::new("dir-link"))
        .unwrap();
    let linked = root
        .open_directory_with_links(OsStr::new("dir-link"), true)
        .unwrap();
    let error = linked.into_anchor().unwrap_err();
    assert!(matches!(error, FsError::Symlink { .. }));
    assert_eq!(error.raw_os_error(), Some(errno::ELOOP));
    let descendant = root
        .open_directory_with_links(OsStr::new("dir-link"), true)
        .unwrap();
    descendant.mkdir(OsStr::new("child"), 0o700).unwrap();
    let child = descendant.open_directory(OsStr::new("child")).unwrap();
    assert!(matches!(child.into_anchor(), Err(FsError::Symlink { .. })));
    let direct = root.open_directory(OsStr::new("directory")).unwrap();
    direct.into_anchor().unwrap();
}

#[test]
fn root_binding_resolves_aliases_and_missing_suffix_without_creation() {
    use provenant_core::PathResolver;
    let temp = tempfile::tempdir().unwrap();
    let real = temp.path().join("real");
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, temp.path().join("alias")).unwrap();
    let missing = temp.path().join("alias/fresh/state");
    let expected = std::fs::canonicalize(&real).unwrap().join("fresh/state");
    assert_eq!(
        SystemPathResolver
            .resolve_existing_ancestor(&missing)
            .unwrap(),
        expected
    );
    assert!(!real.join("fresh").exists());
    std::fs::write(real.join("file"), b"not a directory").unwrap();
    assert!(
        SystemPathResolver
            .resolve_existing_ancestor(&real.join("file/state"))
            .is_err()
    );
}

#[test]
fn concrete_cross_directory_rename_preserves_open_inode_and_refuses_collision() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir(temp.path().join("source")).unwrap();
    std::fs::create_dir(temp.path().join("archive")).unwrap();
    std::fs::write(temp.path().join("source/file"), b"observed").unwrap();
    std::fs::write(temp.path().join("archive/occupied"), b"retained").unwrap();
    let source: Directory = Directory::open_anchor(&temp.path().join("source")).unwrap();
    let archive: Directory = Directory::open_anchor(&temp.path().join("archive")).unwrap();
    let mut writer = std::fs::OpenOptions::new()
        .append(true)
        .open(temp.path().join("source/file"))
        .unwrap();
    assert!(
        source
            .rename_noreplace(OsStr::new("file"), &archive, OsStr::new("occupied"))
            .is_err()
    );
    source
        .rename_noreplace(OsStr::new("file"), &archive, OsStr::new("saved"))
        .unwrap();
    writer.write_all(b" later").unwrap();
    assert_eq!(
        {
            let mut bytes = Vec::new();
            archive
                .open_read(OsStr::new("saved"))
                .unwrap()
                .read_to_end(&mut bytes)
                .unwrap();
            bytes
        },
        b"observed later"
    );
    assert_eq!(
        std::fs::read(temp.path().join("archive/occupied")).unwrap(),
        b"retained"
    );
    assert!(!temp.path().join("source/file").exists());
}

#[test]
fn foreign_lock_probe_reports_absent_held_and_acquired_without_creating() {
    let temp = tempfile::tempdir().unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    let name = OsStr::new(".cargo-lock");
    assert!(matches!(
        directory
            .try_flock_foreign(name, LockMode::Exclusive)
            .unwrap(),
        ForeignLock::Absent
    ));
    assert!(!temp.path().join(".cargo-lock").exists());
    std::fs::write(temp.path().join(".cargo-lock"), b"").unwrap();
    let guard = match directory
        .try_flock_foreign(name, LockMode::Exclusive)
        .unwrap()
    {
        ForeignLock::Acquired(guard) => guard,
        other => panic!("expected an idle lock, got {other:?}"),
    };
    assert!(matches!(
        directory
            .try_flock_foreign(name, LockMode::Exclusive)
            .unwrap(),
        ForeignLock::Held
    ));
    drop(guard);
    assert!(matches!(
        directory
            .try_flock_foreign(name, LockMode::Exclusive)
            .unwrap(),
        ForeignLock::Acquired(_)
    ));
}

#[test]
fn foreign_lock_probe_refuses_links_and_non_regular_files() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(temp.path().join("target"), b"").unwrap();
    std::os::unix::fs::symlink("target", temp.path().join("link")).unwrap();
    std::fs::create_dir(temp.path().join("directory")).unwrap();
    let directory = Directory::open_anchor(temp.path()).unwrap();
    for name in ["link", "directory"] {
        assert!(
            directory
                .try_flock_foreign(OsStr::new(name), LockMode::Exclusive)
                .is_err(),
            "{name}"
        );
    }
}
