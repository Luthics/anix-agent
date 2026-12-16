use super::*;

#[test]
fn cold_subagent_filter_protects_active_items_and_collect_git_diff_handles_binary_untracked() {
    let base_item = |updated_at: &str| SessionListItem {
        id: "s-child".into(),
        title: "Subagent".into(),
        cwd: "/Users/me/.local/share/anix/worktrees/sub-abcd1234".into(),
        is_current_project: false,
        created_at: "2026-01-01T00:00:00Z".into(),
        updated_at: updated_at.into(),
        model: None,
        provider: None,
        acp_profile: Some("codex".into()),
        acp_session_id: None,
        import_source: None,
        parent_session_id: Some("s-root".into()),
        parent_node: None,
        delegated_by: Some("codex".into()),
        workspace_mode: Some("worktree".into()),
        policy: Some(ApprovalPolicy::Plan),
        worktree_branch: None,
        worktree_repo_root: None,
        turn_count: 1,
        is_open: false,
        is_busy: false,
        has_unread: false,
        has_pending_approval: false,
        has_pending_elicitation: false,
        last_preview: None,
        active_activity: None,
    };
    let cutoff = workbench_proto::parse_rfc3339_unix("2026-06-01T00:00:00Z").unwrap() as u64;
    // Old idle subagent -> cold.
    assert!(is_cold_subagent_item(
        &base_item("2026-05-01T00:00:00Z"),
        cutoff
    ));
    // Recent idle subagent -> hot.
    assert!(!is_cold_subagent_item(
        &base_item("2026-06-02T00:00:00Z"),
        cutoff
    ));
    // Any active/unread/open/pending flag protects even old subagents from cold hiding.
    for mutate in [
        |it: &mut SessionListItem| it.is_open = true,
        |it: &mut SessionListItem| it.is_busy = true,
        |it: &mut SessionListItem| it.has_unread = true,
        |it: &mut SessionListItem| it.has_pending_approval = true,
        |it: &mut SessionListItem| it.has_pending_elicitation = true,
    ] {
        let mut it = base_item("2026-01-01T00:00:00Z");
        mutate(&mut it);
        assert!(!is_cold_subagent_item(&it, cutoff));
    }

    // Root non-subagent chat is never classified as cold subagent.
    let mut root = base_item("2026-01-01T00:00:00Z");
    root.parent_session_id = None;
    root.delegated_by = None;
    root.cwd = "/Users/me/proj".into();
    assert!(!is_cold_subagent_item(&root, cutoff));

    // Fuzzy file scoring ranks exact filename match > subsequence > non-match.
    assert!(
        fuzzy_file_score("src/main.rs", "main.rs").unwrap()
            > fuzzy_file_score("src/domain_runner.rs", "main.rs").unwrap()
    );
    assert!(fuzzy_file_score("src/lib.rs", "zzz").is_none());

    // `collect_git_diff` on a real offline temp git repo with modified, untracked text & binary.
    let dir = std::env::temp_dir().join(format!("ax-eng-diff-{}", Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let git = |args: &[&str]| {
        let st = Command::new("git")
            .current_dir(&dir)
            .args(args)
            .status()
            .unwrap();
        assert!(st.success(), "git {args:?}");
    };
    git(&["init", "--quiet"]);
    git(&["config", "user.email", "test@example.com"]);
    git(&["config", "user.name", "Test"]);
    std::fs::write(dir.join("tracked.rs"), "fn a() {}\n").unwrap();
    git(&["add", "."]);
    git(&["commit", "-m", "init", "--quiet"]);

    std::fs::write(dir.join("tracked.rs"), "fn a() {}\nfn b() {}\n").unwrap();
    std::fs::write(dir.join("new.txt"), "line1\nline2\n").unwrap();
    std::fs::write(dir.join("bin.dat"), b"\x00\x01\x02\x03").unwrap();

    let diff = collect_git_diff(&dir);
    assert!(diff.is_git_repo);
    assert!(diff.branch.is_some());
    let tracked = diff.files.iter().find(|f| f.path == "tracked.rs").unwrap();
    assert_eq!(tracked.additions, 1);
    let untracked = diff.files.iter().find(|f| f.path == "new.txt").unwrap();
    assert_eq!(untracked.status, "??");
    assert_eq!(untracked.additions, 2);
    let bin = diff.files.iter().find(|f| f.path == "bin.dat").unwrap();
    assert!(bin.diff.contains("Binary file"));

    let _ = std::fs::remove_dir_all(&dir);
}
