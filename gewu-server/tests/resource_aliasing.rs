#![cfg(target_os = "linux")]
//! Hard-linked data stays opt-in and still pinned: the host must say the
//! connection aliases bytes, and any later change is still rejected.
use gewu_server::workflows::resources::SelectedLeaf;

#[test]
fn hard_links_require_an_explicit_host_opt_in_and_stay_stamp_pinned() {
    let root = tempfile::tempdir().unwrap();
    let source = root.path().join("payload.bin");
    std::fs::write(&source, b"PINNED_BYTES").unwrap();
    let alias = root.path().join("alias.bin");
    std::fs::hard_link(&source, &alias).unwrap();

    let strict = SelectedLeaf::capture("payload.bin".into(), source.clone(), "payload");
    assert!(
        strict.unwrap_err().to_string().contains("RESOURCE_ALIAS"),
        "unregistered aliasing must stay refused"
    );

    let leaf =
        SelectedLeaf::capture_with("payload.bin".into(), source.clone(), "payload", true).unwrap();
    let handle = std::fs::File::open(&source).unwrap();
    leaf.verify_handle(&handle).unwrap();

    // Writing through the alias changes the shared inode: the pin must notice.
    std::fs::write(&alias, b"CHANGED_BYTES").unwrap();
    assert!(
        leaf.verify_handle(&handle).is_err(),
        "a modified alias must not satisfy the captured stamp"
    );
}
