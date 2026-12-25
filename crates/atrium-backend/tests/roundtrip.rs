//! P0 acceptance: prove the whole engine path end to end on a local backend.
//!
//! init → backup → snapshots → ls → read → restore → forget+prune.
//! Real nodes, placement and replication come in P1/P2; this test only guards
//! the captive boundary around `rustic_core`.

use std::fs;

use atrium_backend::{BackupSpec, KeepPolicy, Repo};

fn write(path: &std::path::Path, contents: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, contents).unwrap();
}

#[test]
fn round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("repo");
    let source = tmp.path().join("Atrium");

    write(&source.join("documents/notes.txt"), "hello atrium");
    write(&source.join("documents/plan.md"), "# plan\n");
    write(&source.join("photos/readme.txt"), "not really a photo");

    // init
    let repo = Repo::init(&repo_path, "correct horse battery staple").unwrap();
    assert!(repo_path.join("config").is_file(), "restic config written");
    assert!(repo_path.join("keys").is_dir(), "repository key written");

    // backup
    let mut spec = BackupSpec::root(&source, "client-a");
    spec.label = "atrium-root".into();
    spec.tags = vec!["atrium".into(), "root:default".into()];
    let snap = repo.backup(&spec).unwrap();
    assert_eq!(snap.files, 3, "three files snapshotted");
    assert!(snap.bytes > 0);
    assert_eq!(snap.paths, vec!["/".to_string()]);
    assert!(snap.tags.contains(&"atrium".to_string()));

    // a second, unchanged backup should add (almost) nothing: dedup works
    let second = repo.backup(&spec).unwrap();
    assert_ne!(second.id, snap.id);
    assert!(
        second.added_bytes <= snap.added_bytes / 4,
        "dedup: second backup added {} vs first {}",
        second.added_bytes,
        snap.added_bytes
    );

    // snapshots
    let snaps = repo.snapshots().unwrap();
    assert_eq!(snaps.len(), 2);
    assert_eq!(snaps[0].id, second.id, "newest first");

    // ls
    let entries = repo.ls("latest").unwrap();
    let paths: Vec<&str> = entries.iter().map(|e| e.path.as_str()).collect();
    assert!(paths.contains(&"documents"), "{paths:?}");
    assert!(paths.contains(&"documents/notes.txt"), "{paths:?}");
    assert!(entries
        .iter()
        .any(|e| e.path == "documents/notes.txt" && e.kind == "file" && e.size == 12));

    // read one file
    let bytes = repo.read("latest:documents/notes.txt").unwrap();
    assert_eq!(bytes, b"hello atrium");

    // partial restore of one file: for a file node the target *is* the file
    let restored_file = tmp.path().join("notes.txt");
    repo.restore("latest:documents/notes.txt", &restored_file)
        .unwrap();
    assert_eq!(fs::read_to_string(&restored_file).unwrap(), "hello atrium");

    // full restore
    let full = tmp.path().join("full");
    let report = repo.restore("latest", &full).unwrap();
    assert_eq!(report.files, 3);
    assert_eq!(
        fs::read_to_string(full.join("documents/plan.md")).unwrap(),
        "# plan\n"
    );

    // forget + prune keeps the newest snapshot, removes the first, and the
    // repository stays usable afterwards
    let report = repo
        .forget_and_prune(&KeepPolicy {
            last: Some(1),
            ..KeepPolicy::default()
        })
        .unwrap();
    assert_eq!(report.removed, vec![snap.id.clone()]);
    assert_eq!(repo.snapshots().unwrap().len(), 1);
    assert_eq!(
        repo.read("latest:documents/notes.txt").unwrap(),
        b"hello atrium"
    );
}

#[test]
fn wrong_password_is_refused() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("repo");
    Repo::init(&repo_path, "right").unwrap();
    assert!(Repo::open(&repo_path, "wrong").is_err());
    assert!(Repo::open(&repo_path, "right").is_ok());
}

#[test]
fn backup_survives_a_reopen() {
    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("repo");
    let source = tmp.path().join("Atrium");
    write(&source.join("a.txt"), "a");

    {
        let repo = Repo::init(&repo_path, "pw").unwrap();
        repo.backup(&BackupSpec::root(&source, "client-a")).unwrap();
    }

    // Restart the process (drop the handle) and read the data back.
    let repo = Repo::open(&repo_path, "pw").unwrap();
    assert_eq!(repo.snapshots().unwrap().len(), 1);
    assert_eq!(repo.read("latest:a.txt").unwrap(), b"a");
}

#[test]
fn portal_upload_accumulates_replaces_and_validates() {
    use atrium_backend::{UploadError, PORTAL_HOST, PORTAL_LABEL};

    let tmp = tempfile::tempdir().unwrap();
    let repo_path = tmp.path().join("repo");
    let repo = Repo::init(&repo_path, "pw").unwrap();

    let first = repo
        .upload_portal_file("documents/notes.txt", b"draft")
        .unwrap();
    assert!(!first.replaced);
    assert_eq!(first.snapshot.host, PORTAL_HOST);
    assert_eq!(first.snapshot.label, PORTAL_LABEL);
    assert_eq!(repo.logical_read("documents/notes.txt").unwrap(), b"draft");

    // A later portal upload keeps earlier portal-only files in the tree.
    let second = repo
        .upload_portal_file("cloud/readme.md", b"hello")
        .unwrap();
    assert!(!second.replaced);
    assert_eq!(repo.logical_read("documents/notes.txt").unwrap(), b"draft");
    assert_eq!(repo.logical_read("cloud/readme.md").unwrap(), b"hello");

    // Same path replaces the previous version in the logical view.
    let third = repo
        .upload_portal_file("documents/notes.txt", b"final")
        .unwrap();
    assert!(third.replaced);
    assert_eq!(repo.logical_read("documents/notes.txt").unwrap(), b"final");
    assert_eq!(repo.logical_read("cloud/readme.md").unwrap(), b"hello");

    // A folder at the path, or a file as a parent, is a conflict.
    assert!(matches!(
        repo.upload_portal_file("cloud", b"x"),
        Err(UploadError::Conflict(_))
    ));
    assert!(matches!(
        repo.upload_portal_file("cloud/readme.md/child.txt", b"x"),
        Err(UploadError::Conflict(_))
    ));

    // Path traversal / absolute / malformed paths never reach the staging dir.
    for bad in [
        "",
        "/absolute.txt",
        "../escape.txt",
        "a/../b.txt",
        "a//b.txt",
        "a/",
        "a\\b.txt",
        "C:evil.txt",
        "a/\0b.txt",
    ] {
        assert!(
            matches!(
                repo.upload_portal_file(bad, b"x"),
                Err(UploadError::InvalidPath(_))
            ),
            "expected invalid upload path: {bad:?}"
        );
    }
}
