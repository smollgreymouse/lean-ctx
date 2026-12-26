// SPDX-License-Identifier: Apache-2.0
use super::*;
use std::fs;
use std::process::Command;

fn git(cwd: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(args)
        .current_dir(cwd)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env(
            "GIT_CONFIG_GLOBAL",
            if cfg!(windows) { "NUL" } else { "/dev/null" },
        )
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_COMMON_DIR")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .expect("git must be available");
    assert!(
        output.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_string()
}

// Use the canonical root spelling even on Windows hosts whose TEMP environment
// uses an 8.3 alias (RUNNER~1), which differs from the long name returned by
// Win32 canonicalization and Git checkout discovery.
fn fixture_root(base: &Path, name: &str) -> std::path::PathBuf {
    let parent =
        crate::core::pathutil::canonicalize_raw(base).expect("canonical test fixture parent");
    // Keep one spelling after appending: on Windows `Path::join` would add
    // a backslash to the forward-slash path emitted by strip_verbatim.
    std::path::PathBuf::from(format!("{}/{name}", parent.display()))
}

#[test]
fn workspace_root_preflight_is_read_only_typed_and_rechecked_before_store_creation() {
    let fixture = tempfile::tempdir().expect("tempdir");
    let root = fixture_root(fixture.path(), "project");
    fs::create_dir(&root).unwrap();

    let canonical = crate::core::pathutil::canonicalize_raw(&root).unwrap();
    assert_eq!(
        validate_root_candidate(root.to_str().unwrap()).unwrap(),
        Some(canonical.to_string_lossy().into_owned())
    );
    let store = fixture.path().join("workspace.json");
    assert!(
        !store.exists(),
        "preflight must not create a Workspace store"
    );

    let missing = fixture_root(fixture.path(), "missing");
    assert_eq!(
        validate_root_candidate(missing.to_str().unwrap()).unwrap(),
        None
    );
    let home = crate::core::pathutil::canonicalize_raw(&dirs::home_dir().expect("home directory"))
        .unwrap();
    assert_eq!(
        validate_root_candidate(home.to_str().unwrap()).unwrap(),
        None
    );
    #[cfg(unix)]
    assert_eq!(validate_root_candidate("/").unwrap(), None);

    // A non-NotFound I/O error is not a policy verdict and cannot downgrade to
    // rootless. An embedded NUL deterministically exercises InvalidInput.
    assert!(validate_root_candidate("/invalid\0root").is_err());

    // The preflight is advisory only: creation must re-run the validator. If
    // the candidate disappears between the two calls, no store is written.
    fs::remove_dir(&root).unwrap();
    assert!(initialized_store(&store, canonical.to_str().unwrap()).is_err());
    assert!(!store.exists());
}

struct RepoFixture {
    tmp: tempfile::TempDir,
    main: std::path::PathBuf,
}

impl RepoFixture {
    fn new() -> Self {
        let tmp = tempfile::tempdir().expect("tempdir");
        let main = fixture_root(tmp.path(), "main");
        git(tmp.path(), &["init", main.to_str().unwrap()]);
        git(
            &main,
            &["config", "user.email", "workspace@example.invalid"],
        );
        git(&main, &["config", "user.name", "Workspace Test"]);
        fs::write(main.join("tracked.txt"), "main\n").unwrap();
        git(&main, &["add", "tracked.txt"]);
        git(&main, &["commit", "-m", "initial"]);
        git(&main, &["branch", "feature-a"]);
        Self { tmp, main }
    }

    fn linked(&self, name: &str) -> std::path::PathBuf {
        let path = fixture_root(self.tmp.path(), name);
        git(
            &self.main,
            &["worktree", "add", path.to_str().unwrap(), "feature-a"],
        );
        path
    }

    fn store(&self, name: &str) -> std::path::PathBuf {
        self.tmp.path().join(name)
    }
}

#[test]
fn main_workspace_json_remains_legacy_compatible_and_identity_lives_in_sidecar() {
    let fixture = RepoFixture::new();
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();

    let raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&store).unwrap()).unwrap();
    assert!(raw.get("checkout_bindings").is_none());
    assert_eq!(
        raw.as_object()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::BTreeSet<_>>(),
        ["additional", "id", "primary", "revision"]
            .into_iter()
            .map(str::to_string)
            .collect()
    );

    let meta = metadata_path(&store);
    assert!(meta.is_file());
    let resolved = load_resolved(&store).unwrap();
    assert!(
        resolved
            .checkout_bindings
            .contains_key(fixture.main.to_str().unwrap())
    );
}

#[test]
fn stale_sidecar_from_legacy_writer_fails_closed_until_reconciled() {
    let fixture = RepoFixture::new();
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();
    let before = load_resolved(&store).unwrap();
    let before_binding = before
        .checkout_bindings
        .get(fixture.main.to_str().unwrap())
        .unwrap()
        .clone();

    // Simulate an old binary that knows only the legacy JSON: it bumps the
    // Workspace revision while leaving the sidecar untouched.
    let mut legacy = load(&store).unwrap();
    legacy.revision = 2;
    fs::write(&store, serde_json::to_vec(&legacy).unwrap()).unwrap();

    let error = load_resolved(&store).expect_err("metadata fence mismatch must fail closed");
    assert!(error.contains("metadata/store fence mismatch"), "{error}");

    reconcile_metadata(&store).unwrap();
    let after = load_resolved(&store).unwrap();
    assert_eq!(after.configured.revision, 2);
    assert_eq!(
        after.checkout_bindings.get(fixture.main.to_str().unwrap()),
        Some(&before_binding),
        "reconcile must preserve established checkout identity"
    );
}

#[test]
fn unsupported_metadata_schema_fails_closed_until_reconciled() {
    let fixture = RepoFixture::new();
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();

    let meta = metadata_path(&store);
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta).unwrap()).unwrap();
    raw["schema_version"] = serde_json::json!(1);
    raw["versions"][0]["checkout_bindings"][fixture.main.to_str().unwrap()]["checkout_generation"] =
        serde_json::json!("unix:1:2");
    fs::write(&meta, serde_json::to_vec(&raw).unwrap()).unwrap();

    let error = load_resolved(&store).expect_err("old metadata schema must fail closed");
    assert!(
        error.contains("unsupported Workspace metadata schema 1"),
        "{error}"
    );

    reconcile_metadata(&store).unwrap();

    let migrated_raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta).unwrap()).unwrap();
    assert_eq!(
        migrated_raw["schema_version"],
        serde_json::json!(WORKSPACE_METADATA_SCHEMA_VERSION)
    );

    let migrated = load_resolved(&store).unwrap();
    assert_eq!(migrated.primary.state, WorkspaceRootState::Active);
    assert_eq!(
        migrated
            .checkout_bindings
            .get(fixture.main.to_str().unwrap()),
        binding_for_root(fixture.main.to_str().unwrap()).as_ref(),
        "reconcile must rebuild old-schema bindings from the live registered checkout"
    );
}

#[test]
fn reconcile_refuses_unknown_future_metadata_schema() {
    let fixture = RepoFixture::new();
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();

    let meta = metadata_path(&store);
    let mut raw: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&meta).unwrap()).unwrap();
    raw["schema_version"] = serde_json::json!(WORKSPACE_METADATA_SCHEMA_VERSION + 1);
    fs::write(&meta, serde_json::to_vec(&raw).unwrap()).unwrap();

    let error = reconcile_metadata(&store).expect_err("future schema must fail closed");
    assert!(
        error.contains("unsupported Workspace metadata schema 3"),
        "{error}"
    );
}

#[test]
fn reconcile_does_not_hide_corrupt_metadata() {
    let fixture = RepoFixture::new();
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();
    fs::write(metadata_path(&store), b"{not-json").unwrap();

    let error = reconcile_metadata(&store).expect_err("corrupt metadata must remain fatal");
    assert!(
        error.contains("invalid Workspace metadata journal"),
        "{error}"
    );
}

#[cfg(unix)]
#[test]
fn checkout_generation_uses_main_and_linked_stable_markers() {
    use std::os::unix::fs::MetadataExt;

    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked-generation");

    for root in [&fixture.main, &linked] {
        let binding = binding_for_root(root.to_str().unwrap()).expect("Git checkout binding");
        let git_dir = Path::new(&binding.git_dir);
        let marker = if git_dir.join("commondir").is_file() {
            git_dir.join("commondir")
        } else {
            git_dir.join("description")
        };
        let metadata = fs::metadata(&marker).unwrap();
        let expected = format!(
            "unix:{}:{}:{}:{}",
            metadata.dev(),
            metadata.ino(),
            metadata.ctime(),
            metadata.ctime_nsec()
        );
        assert_eq!(
            binding.checkout_generation.as_deref(),
            Some(expected.as_str())
        );
    }
}

#[test]
fn legacy_store_without_sidecar_can_be_identity_migrated_in_place() {
    let fixture = RepoFixture::new();
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();
    fs::remove_file(metadata_path(&store)).unwrap();

    let legacy = load_resolved(&store).unwrap();
    assert!(legacy.checkout_bindings.is_empty());
    assert_eq!(legacy.primary.state, WorkspaceRootState::Active);

    reconcile_metadata(&store).unwrap();
    let migrated = load_resolved(&store).unwrap();
    assert!(
        migrated
            .checkout_bindings
            .contains_key(fixture.main.to_str().unwrap())
    );
    assert_eq!(migrated.configured.revision, 1);
}

#[test]
fn missing_additional_root_is_degraded_not_store_corruption() {
    let tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(tmp.path(), "primary");
    let additional = fixture_root(tmp.path(), "additional");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&additional).unwrap();
    let store = tmp.path().join("workspace.json");

    initialized_store(&store, primary.to_str().unwrap()).unwrap();
    let added = mutate(&store, 1, additional.to_str().unwrap(), true).unwrap();
    assert_eq!(added.revision, 2);
    fs::remove_dir_all(&additional).unwrap();

    let configured = load(&store).expect("persisted configuration must remain readable");
    assert_eq!(configured.additional, vec![additional.to_string_lossy()]);

    let resolved = load_resolved(&store).unwrap();
    assert_eq!(resolved.primary.state, WorkspaceRootState::Active);
    assert_eq!(resolved.additional.len(), 1);
    assert_eq!(resolved.additional[0].state, WorkspaceRootState::Missing);
    assert!(resolved.active_additional().is_empty());
}

#[test]
fn missing_additional_root_can_be_removed_after_external_delete() {
    let tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(tmp.path(), "primary");
    let additional = fixture_root(tmp.path(), "additional");
    fs::create_dir(&primary).unwrap();
    fs::create_dir(&additional).unwrap();
    let store = tmp.path().join("workspace.json");

    initialized_store(&store, primary.to_str().unwrap()).unwrap();
    mutate(&store, 1, additional.to_str().unwrap(), true).unwrap();
    fs::remove_dir_all(&additional).unwrap();

    let removed = mutate(&store, 2, additional.to_str().unwrap(), false).unwrap();
    assert_eq!(removed.revision, 3);
    assert!(removed.additional.is_empty());
    let resolved = load_resolved(&store).unwrap();
    assert!(
        !resolved
            .checkout_bindings
            .contains_key(additional.to_str().unwrap())
    );
}

#[test]
fn missing_legacy_additional_git_worktree_does_not_block_independent_git_addition() {
    let tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(tmp.path(), "primary");
    fs::create_dir(&primary).unwrap();
    let store = tmp.path().join("workspace.json");
    initialized_store(&store, primary.to_str().unwrap()).unwrap();

    // Reproduce a pre-checkout-binding Workspace entry: an older writer
    // persisted a linked Git worktree path in the legacy JSON without a
    // sidecar identity record.
    let stale_repo = RepoFixture::new();
    let stale = stale_repo.linked("stale-linked");
    let stale_text = stale.to_string_lossy().into_owned();
    let mut legacy = load(&store).unwrap();
    legacy.revision = 2;
    legacy.additional = vec![stale_text.clone()];
    fs::write(&store, serde_json::to_vec(&legacy).unwrap()).unwrap();
    let _ = fs::remove_file(metadata_path(&store));
    git(
        &stale_repo.main,
        &["worktree", "remove", stale.to_str().unwrap()],
    );

    let candidate = RepoFixture::new();
    let candidate_text = candidate.main.to_string_lossy().into_owned();
    let added = mutate(&store, 2, candidate.main.to_str().unwrap(), true)
        .expect("missing legacy worktree must not block an unrelated Git root");
    assert_eq!(added.revision, 3);
    assert!(added.additional.contains(&candidate_text));
    assert!(added.additional.contains(&stale_text));

    let resolved = load_resolved(&store).unwrap();
    assert!(resolved.additional.iter().any(|status| {
        status.configured == stale_text
            && status.state == WorkspaceRootState::Missing
            && status.active.is_none()
    }));
    assert!(resolved.additional.iter().any(|status| {
        status.configured == candidate_text
            && status.state == WorkspaceRootState::Active
            && status.active.as_deref() == Some(candidate.main.as_path())
    }));

    let view = admin_view(&store).unwrap();
    assert!(view.additional_statuses.iter().any(|status| {
        status.configured == stale_text && status.state == WorkspaceRootState::Missing
    }));
}

#[test]
fn legacy_store_grants_each_registered_root_independent_authority() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("legacy-linked");
    let value = StoredWorkspace {
        id: uuid::Uuid::new_v4().to_string(),
        revision: 1,
        primary: fixture
            .main
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        additional: vec![
            linked
                .canonicalize()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
        ],
    };

    let resolved = resolve(value);
    assert_eq!(resolved.primary.state, WorkspaceRootState::Active);
    // A registered worktree of the same repository is authority on its own:
    // shared repository identity neither suppresses nor spreads it.
    assert_eq!(resolved.additional[0].state, WorkspaceRootState::Active);
    assert_eq!(
        resolved
            .active_additional()
            .iter()
            .map(|path| path.canonicalize().unwrap())
            .collect::<Vec<_>>(),
        vec![linked.canonicalize().unwrap()]
    );
}

#[test]
fn legacy_two_additional_sibling_worktrees_are_both_active() {
    let primary_tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(primary_tmp.path(), "primary");
    fs::create_dir(&primary).unwrap();

    let fixture = RepoFixture::new();
    git(&fixture.main, &["branch", "feature-b"]);
    let first = fixture.linked("legacy-first");
    let second = fixture_root(fixture.tmp.path(), "legacy-second");
    git(
        &fixture.main,
        &["worktree", "add", second.to_str().unwrap(), "feature-b"],
    );
    let mut additional = vec![
        first.canonicalize().unwrap().to_string_lossy().into_owned(),
        second
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
    ];
    additional.sort();
    let value = StoredWorkspace {
        id: uuid::Uuid::new_v4().to_string(),
        revision: 1,
        primary: primary
            .canonicalize()
            .unwrap()
            .to_string_lossy()
            .into_owned(),
        additional: additional.clone(),
    };

    let resolved = resolve(value);
    assert_eq!(
        resolved.primary.state,
        WorkspaceRootState::Active,
        "unrelated primary stays active"
    );
    assert!(
        resolved
            .additional
            .iter()
            .all(|status| status.state == WorkspaceRootState::Active)
    );
    let mut active = resolved
        .active_additional()
        .iter()
        .map(|path| path.canonicalize().unwrap().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    active.sort();
    assert_eq!(active, additional);
}

#[test]
fn sibling_worktree_of_primary_repository_registers_independently() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked");
    let store = fixture.store("workspace.json");
    initialized_store(&store, fixture.main.to_str().unwrap()).unwrap();

    let state = mutate(&store, 1, linked.to_str().unwrap(), true)
        .expect("a second worktree of one repository may register as its own root");
    assert_eq!(state.revision, 2);
    assert_eq!(state.additional, vec![linked.to_string_lossy()]);

    let resolved = load_resolved(&store).unwrap();
    assert_eq!(resolved.additional[0].state, WorkspaceRootState::Active);
    assert_eq!(resolved.active_additional(), vec![linked.as_path()]);

    // An unregistered sibling of the registered worktree stays inaccessible:
    // registration is per-path and never spreads through repository identity.
    git(&fixture.main, &["branch", "feature-c"]);
    let unregistered = fixture_root(fixture.tmp.path(), "unregistered");
    git(
        &fixture.main,
        &[
            "worktree",
            "add",
            unregistered.to_str().unwrap(),
            "feature-c",
        ],
    );
    let after_sibling = load_resolved(&store).unwrap();
    assert_eq!(after_sibling.configured.additional.len(), 1);
    assert_eq!(after_sibling.active_additional(), vec![linked.as_path()]);
}

#[test]
fn sibling_worktrees_register_as_independent_roots_and_revoke_separately() {
    let primary_tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(primary_tmp.path(), "primary");
    fs::create_dir(&primary).unwrap();

    let fixture = RepoFixture::new();
    git(&fixture.main, &["branch", "feature-b"]);
    let first = fixture.linked("first");
    let second = fixture_root(fixture.tmp.path(), "second");
    git(
        &fixture.main,
        &["worktree", "add", second.to_str().unwrap(), "feature-b"],
    );

    let store = primary_tmp.path().join("workspace.json");
    initialized_store(&store, primary.to_str().unwrap()).unwrap();
    let first_state = mutate(&store, 1, first.to_str().unwrap(), true).unwrap();
    assert_eq!(first_state.revision, 2);

    let first_resolved = load_resolved(&store).unwrap();
    let first_fingerprint = first_resolved.authority_fingerprint.clone();

    let second_state = mutate(&store, 2, second.to_str().unwrap(), true)
        .expect("each checkout slot of one local repository registers independently");
    assert_eq!(second_state.revision, 3);
    let mut expected = vec![first.to_string_lossy(), second.to_string_lossy()];
    expected.sort();
    assert_eq!(second_state.additional, expected);

    // The fingerprint represents the registered root set: registering the
    // second root changed it, and revoking one root must change it again
    // without touching the other.
    let both = load_resolved(&store).unwrap();
    assert_ne!(
        first_fingerprint, both.authority_fingerprint,
        "registering the second checkout must change the authority fingerprint"
    );
    let one_removed = mutate(&store, 3, second.to_str().unwrap(), false).unwrap();
    assert_eq!(one_removed.additional, vec![first.to_string_lossy()]);
    assert_eq!(one_removed.revision, 4);
    let after_removal = load_resolved(&store).unwrap();
    assert_ne!(
        both.authority_fingerprint, after_removal.authority_fingerprint,
        "revoking one root must change the authority fingerprint"
    );
    assert_eq!(after_removal.active_additional(), vec![first.as_path()]);
}

#[test]
fn adding_current_path_of_moved_additional_rebinds_instead_of_duplicating() {
    let primary_tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(primary_tmp.path(), "primary");
    fs::create_dir(&primary).unwrap();

    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked-rebind");
    let moved = fixture_root(fixture.tmp.path(), "moved-rebind");
    let store = primary_tmp.path().join("workspace-rebind.json");
    initialized_store(&store, primary.to_str().unwrap()).unwrap();
    mutate(&store, 1, linked.to_str().unwrap(), true).unwrap();

    git(
        &fixture.main,
        &[
            "worktree",
            "move",
            linked.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );

    let rebound = mutate(&store, 2, moved.to_str().unwrap(), true).unwrap();
    assert_eq!(rebound.revision, 3);
    assert_eq!(rebound.additional, vec![moved.to_string_lossy()]);
    let rebound_resolved = load_resolved(&store).unwrap();
    assert!(
        !rebound_resolved
            .checkout_bindings
            .contains_key(linked.to_str().unwrap())
    );
    assert!(
        rebound_resolved
            .checkout_bindings
            .contains_key(moved.to_str().unwrap())
    );
}

#[test]
fn linked_primary_follows_git_worktree_move_by_checkout_identity() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked");
    let moved = fixture_root(fixture.tmp.path(), "moved");
    let store = fixture.store("workspace.json");
    initialized_store(&store, linked.to_str().unwrap()).unwrap();

    let before = load_resolved(&store).unwrap();
    assert_eq!(before.primary.state, WorkspaceRootState::Active);
    assert!(
        before
            .checkout_bindings
            .contains_key(linked.to_str().unwrap())
    );

    git(
        &fixture.main,
        &[
            "worktree",
            "move",
            linked.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );

    let after = load_resolved(&store).unwrap();
    assert_eq!(after.configured.primary, linked.to_string_lossy());
    assert_eq!(after.primary.state, WorkspaceRootState::Moved);
    assert_eq!(after.active_primary(), Some(moved.as_path()));
    assert_ne!(before.authority_fingerprint, after.authority_fingerprint);
}

#[test]
fn removed_linked_primary_is_missing_but_store_stays_readable() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked");
    let store = fixture.store("workspace.json");
    initialized_store(&store, linked.to_str().unwrap()).unwrap();

    git(
        &fixture.main,
        &["worktree", "remove", linked.to_str().unwrap()],
    );

    let configured = load(&store).expect("deleted primary worktree must not corrupt store");
    assert_eq!(configured.primary, linked.to_string_lossy());
    let resolved = load_resolved(&store).unwrap();
    assert_eq!(resolved.primary.state, WorkspaceRootState::Missing);
    assert!(resolved.active_primary().is_none());
}

#[test]
fn same_repository_recreated_worktree_slot_cannot_resurrect_old_authority() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked-generation");
    let store = fixture.store("workspace-generation.json");
    initialized_store(&store, linked.to_str().unwrap()).unwrap();

    let before = load_resolved(&store).unwrap();
    let before_binding = before
        .checkout_bindings
        .get(linked.to_str().unwrap())
        .expect("Git primary must persist checkout binding")
        .clone();

    git(
        &fixture.main,
        &["worktree", "remove", linked.to_str().unwrap()],
    );
    git(
        &fixture.main,
        &["worktree", "add", linked.to_str().unwrap(), "feature-a"],
    );

    let recreated = crate::core::git_checkout::discover_checkout(&linked)
        .unwrap()
        .unwrap();
    assert_eq!(recreated.checkout_key, before_binding.checkout_key);
    assert_ne!(
        recreated.checkout_generation, before_binding.checkout_generation,
        "new worktree generation must differ even when Git reuses the admin path"
    );

    reconcile_metadata(&store).unwrap();
    let resolved = load_resolved(&store).unwrap();
    assert_eq!(resolved.primary.state, WorkspaceRootState::IdentityMismatch);
    assert!(resolved.active_primary().is_none());
}

#[test]
fn foreign_checkout_reusing_old_worktree_path_cannot_resurrect_authority() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked");
    let store = fixture.store("workspace.json");
    initialized_store(&store, linked.to_str().unwrap()).unwrap();

    git(
        &fixture.main,
        &["worktree", "remove", linked.to_str().unwrap()],
    );
    git(fixture.tmp.path(), &["init", linked.to_str().unwrap()]);

    let resolved = load_resolved(&store).unwrap();
    assert_eq!(resolved.primary.state, WorkspaceRootState::IdentityMismatch);
    assert!(resolved.active_primary().is_none());
}

#[test]
fn removing_moved_additional_by_current_path_uses_checkout_identity() {
    let primary_tmp = tempfile::tempdir().unwrap();
    let primary = fixture_root(primary_tmp.path(), "primary");
    fs::create_dir(&primary).unwrap();

    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked");
    let moved = fixture_root(fixture.tmp.path(), "moved");
    let store = primary_tmp.path().join("workspace.json");
    initialized_store(&store, primary.to_str().unwrap()).unwrap();
    let added = mutate(&store, 1, linked.to_str().unwrap(), true).unwrap();
    assert_eq!(added.revision, 2);

    git(
        &fixture.main,
        &[
            "worktree",
            "move",
            linked.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );

    let resolved = load_resolved(&store).unwrap();
    assert_eq!(resolved.additional[0].state, WorkspaceRootState::Moved);
    assert_eq!(resolved.active_additional(), vec![moved.clone()]);

    let removed = mutate(&store, 2, moved.to_str().unwrap(), false).unwrap();
    assert_eq!(removed.revision, 3);
    assert!(removed.additional.is_empty());
    let removed_resolved = load_resolved(&store).unwrap();
    assert!(
        !removed_resolved
            .checkout_bindings
            .contains_key(linked.to_str().unwrap())
    );
}

#[cfg(unix)]
#[test]
fn two_revision_metadata_journal_survives_store_rename_boundary() {
    let fixture = RepoFixture::new();
    let linked = fixture.linked("linked-journal");
    let store = fixture.store("workspace-journal.json");
    initialized_store(&store, linked.to_str().unwrap()).unwrap();

    let before = load_resolved(&store).unwrap();
    let old_value = before.configured.clone();
    let old_metadata = metadata_for(&old_value, before.checkout_bindings.clone());

    let mut new_value = old_value.clone();
    new_value.revision += 1;
    let new_metadata = metadata_for(&new_value, before.checkout_bindings.clone());

    let anchor = StoreAnchor::open(&store).unwrap();
    let lock = anchor.open_lock().unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    atomic_save_metadata_records(&anchor, &[old_metadata.clone(), new_metadata.clone()]).unwrap();
    FileExt::unlock(&lock).unwrap();

    let still_old = load_resolved(&store).unwrap();
    assert_eq!(still_old.configured.revision, old_value.revision);
    assert_eq!(still_old.primary.state, WorkspaceRootState::Active);
    assert_eq!(
        still_old.checkout_bindings.get(linked.to_str().unwrap()),
        old_metadata.checkout_bindings.get(linked.to_str().unwrap())
    );

    let anchor = StoreAnchor::open(&store).unwrap();
    let lock = anchor.open_lock().unwrap();
    FileExt::lock_exclusive(&lock).unwrap();
    atomic_save(&anchor, &new_value).unwrap();
    FileExt::unlock(&lock).unwrap();

    let after_rename = load_resolved(&store).unwrap();
    assert_eq!(after_rename.configured.revision, new_value.revision);
    assert_eq!(after_rename.primary.state, WorkspaceRootState::Active);
    assert_eq!(
        after_rename.checkout_bindings.get(linked.to_str().unwrap()),
        new_metadata.checkout_bindings.get(linked.to_str().unwrap())
    );
}
