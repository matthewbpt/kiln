mod support;

use kiln_git::repo::*;
use support::{git, init_repo};

#[tokio::test]
async fn a_folder_that_is_not_a_repository_has_no_refs() {
    let tmp = tempfile::tempdir().unwrap();
    let page = list_refs(tmp.path(), &ListRefs::default()).await.unwrap();
    assert_eq!(page, RefPage::default());
    assert!(!local_status(tmp.path()).await.unwrap().is_repo);
}

#[tokio::test]
async fn refs_list_the_current_branch_first_with_its_worktree_like_t3_does() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    git(&repo, &["branch", "feature/x"]);
    let page = list_refs(&repo, &ListRefs::default()).await.unwrap();
    // A real T3 server answers: main (current, worktreePath = the checkout, not default without a
    // remote) then feature/x; no remote, so no primary remote.
    assert!(page.is_repo && page.is_at_repository_root && !page.has_primary_remote);
    let names: Vec<_> = page.refs.iter().map(|r| r.name.as_str()).collect();
    assert_eq!(names, ["main", "feature/x"]);
    assert!(page.refs[0].current && !page.refs[0].is_default);
    assert_eq!(
        std::fs::canonicalize(page.refs[0].worktree_path.as_ref().unwrap()).unwrap(),
        std::fs::canonicalize(&repo).unwrap()
    );
    assert_eq!(page.refs[1].worktree_path, None);
    assert_eq!((page.next_cursor, page.total_count), (None, 2));
}

#[tokio::test]
async fn refs_filter_by_query_and_page() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    for name in ["x-1", "x-2", "b1"] {
        git(&repo, &["branch", name]);
    }
    let query = ListRefs {
        query: Some("X-".into()),
        limit: Some(1),
        ..ListRefs::default()
    };
    let first = list_refs(&repo, &query).await.unwrap();
    assert_eq!(
        (first.refs.len(), first.next_cursor, first.total_count),
        (1, Some(1), 2)
    );
    let second = list_refs(&repo, &ListRefs { cursor: 1, ..query })
        .await
        .unwrap();
    assert_eq!((second.refs.len(), second.next_cursor), (1, None));
}

#[tokio::test]
async fn remote_branches_and_the_remote_default_are_marked() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = init_repo(tmp.path());
    let clone = tmp.path().join("clone");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    let page = list_refs(&clone, &ListRefs::default()).await.unwrap();
    assert!(page.has_primary_remote);
    let main = page.refs.iter().find(|r| r.name == "main").unwrap();
    assert!(main.is_default && main.upstream_ref.as_deref() == Some("origin/main"));
    let remote = page.refs.iter().find(|r| r.name == "origin/main").unwrap();
    assert!(remote.is_remote && remote.is_default);
    assert_eq!(remote.remote_name.as_deref(), Some("origin"));
    assert!(page.refs.iter().all(|r| r.name != "origin/HEAD"));
}

#[tokio::test]
async fn create_switch_and_status_follow_the_working_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    assert_eq!(create_branch(&repo, "work", true).await.unwrap(), "work");
    assert_eq!(current_branch(&repo).await.as_deref(), Some("work"));
    assert_eq!(
        switch_branch(&repo, "main").await.unwrap().as_deref(),
        Some("main")
    );

    std::fs::write(repo.join("README.md"), "hello\nmore\n").unwrap();
    std::fs::write(repo.join("new.txt"), "a\nb\n").unwrap();
    let status = local_status(&repo).await.unwrap();
    assert_eq!(status.ref_name.as_deref(), Some("main"));
    assert!(status.is_default_ref);
    let files: Vec<_> = status
        .files
        .iter()
        .map(|f| (f.path.as_str(), f.insertions, f.deletions))
        .collect();
    assert_eq!(files, [("README.md", 1, 0), ("new.txt", 0, 0)]);
    assert_eq!((status.insertions, status.deletions), (1, 0));
}

#[tokio::test]
async fn switching_to_a_remote_branch_creates_a_tracking_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = init_repo(tmp.path());
    git(&upstream, &["branch", "topic"]);
    let clone = tmp.path().join("clone");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    assert_eq!(
        switch_branch(&clone, "origin/topic")
            .await
            .unwrap()
            .as_deref(),
        Some("topic")
    );
}

#[tokio::test]
async fn pull_reports_up_to_date_and_refuses_without_an_upstream() {
    let tmp = tempfile::tempdir().unwrap();
    let upstream = init_repo(tmp.path());
    let error = pull_current_branch(&upstream).await.unwrap_err();
    assert!(error.to_string().contains("no upstream"), "{error}");
    let clone = tmp.path().join("clone");
    git(
        tmp.path(),
        &[
            "clone",
            "-q",
            upstream.to_str().unwrap(),
            clone.to_str().unwrap(),
        ],
    );
    let pulled = pull_current_branch(&clone).await.unwrap();
    assert!(pulled.up_to_date);
    assert_eq!(pulled.upstream_ref.as_deref(), Some("origin/main"));
}

#[tokio::test]
async fn init_makes_a_repository_in_a_new_folder() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("fresh");
    init_repository(&folder).await.unwrap();
    assert!(repository_root(&folder).await.is_some());
}

#[tokio::test]
async fn status_paths_are_literal_even_with_accents_and_renames() {
    let tmp = tempfile::tempdir().unwrap();
    let repo = init_repo(tmp.path());
    std::fs::write(repo.join("café.txt"), "a\nb\n").unwrap();
    git(&repo, &["add", "café.txt"]);
    git(&repo, &["commit", "-q", "-m", "accent"]);
    std::fs::write(repo.join("café.txt"), "a\nb\nc\n").unwrap();
    git(&repo, &["mv", "README.md", "READ ME.md"]);
    let status = local_status(&repo).await.unwrap();
    let paths: Vec<_> = status.files.iter().map(|f| f.path.as_str()).collect();
    assert!(paths.contains(&"café.txt"), "{paths:?}");
    // A rename is a deletion and an addition, never `old => new`.
    assert!(
        paths.contains(&"README.md") && paths.contains(&"READ ME.md"),
        "{paths:?}"
    );
}
