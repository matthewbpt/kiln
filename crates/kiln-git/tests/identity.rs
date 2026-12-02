//! Literal expectations copied from t3code `packages/shared/src/git.test.ts`.
use kiln_git::identity::normalize_git_remote_url as n;

#[test]
fn normalizes_github_remotes_to_one_key() {
    assert_eq!(
        n("git@github.com:T3Tools/T3Code.git"),
        "github.com/t3tools/t3code"
    );
    assert_eq!(
        n("https://github.com/T3Tools/T3Code.git"),
        "github.com/t3tools/t3code"
    );
    assert_eq!(
        n("ssh://git@github.com/T3Tools/T3Code"),
        "github.com/t3tools/t3code"
    );
    assert_eq!(
        n("https://github.com/T3Tools/T3Code.git?view=compact"),
        "github.com/t3tools/t3code"
    );
    assert_eq!(
        n("https://github.com/T3Tools/T3Code.git#section"),
        "github.com/t3tools/t3code"
    );
    assert_eq!(
        n("https://code.example.test/team/%C3%84pp.git"),
        n("git@code.example.test:team/Äpp.git")
    );
    assert_eq!(
        n("ssh://git@code.example.test/owner/repo.git.git"),
        n("git@code.example.test:owner/repo.git.git")
    );
}

#[test]
fn matches_scp_checkout_paths_to_ssh_url_paths() {
    for (scp, ssh) in [
        ("/home/me/project/.git", "/home/me/project/.git"),
        ("/home/me/project/.git/", "/home/me/project/%2Egit"),
        ("/project/.git", "/project/.git"),
    ] {
        assert_eq!(
            n(&format!("git@forge.example:{scp}")),
            n(&format!("ssh://git@forge.example{ssh}")),
            "{scp}"
        );
    }
    assert_eq!(
        n("git@ssh.dev.azure.com:v3/Org/My%20Project/My%20Repo"),
        n("ssh://git@ssh.dev.azure.com/v3/Org/My%20Project/My%20Repo")
    );
}

#[test]
fn canonicalizes_ipv6_scp_remotes() {
    for remote in [
        "git@[2001:db8::1]:team/repo.git",
        "[2001:db8::1]:team/repo.git",
        "git@[2001:DB8:0::1]:team/repo.git",
    ] {
        assert_eq!(
            n(remote),
            n("ssh://git@[2001:db8::1]/team/repo.git"),
            "{remote}"
        );
    }
}

#[test]
fn keeps_nested_groups_and_drops_ports() {
    assert_eq!(
        n("git@gitlab.com:T3Tools/platform/T3Code.git"),
        "gitlab.com/t3tools/platform/t3code"
    );
    assert_eq!(
        n("https://gitlab.com/T3Tools/platform/T3Code.git"),
        "gitlab.com/t3tools/platform/t3code"
    );
    assert_eq!(
        n("https://gitlab.company.com:8443/team/project.git"),
        "gitlab.company.com/team/project"
    );
    assert_eq!(
        n("ssh://git@gitlab.company.com:2222/team/project.git"),
        "gitlab.company.com/team/project"
    );
}

#[test]
fn handles_scp_users_and_hosts() {
    assert_eq!(
        n("gitlab@gitlab.example.com:group/project.git"),
        "gitlab.example.com/group/project"
    );
    assert_eq!(
        n("deploy@bitbucket.org:workspace/repo.git"),
        "bitbucket.org/workspace/repo"
    );
    assert_eq!(
        n("code.example.test:team/repo.git"),
        "code.example.test/team/repo"
    );
    assert_eq!(
        n("git@code.example.test:/team/repo.git"),
        "code.example.test/team/repo"
    );
    assert_eq!(n("C:/repos/project"), "c:/repos/project");
    assert_eq!(n("git@x:team/project.git"), "x/team/project");
    assert_eq!(
        n("alice+ci@github.com:Owner/Repo.git"),
        "github.com/owner/repo"
    );
    assert_eq!(
        n("alice@corp.com@github.com:Owner/Repo.git"),
        "github.com/owner/repo"
    );
}

#[test]
fn escapes_spaces_like_the_url_form() {
    assert_eq!(
        n("git@forge.example:team/My Repo.git"),
        n("ssh://git@forge.example/team/My Repo.git")
    );
    assert_eq!(
        n("forge.example:team/My Repo.git"),
        "forge.example/team/my%20repo"
    );
}

#[test]
fn strips_credentials_from_unparseable_urls() {
    assert_eq!(
        n("https://deploy:s3cr3ttok@git.example.com/Repo.git"),
        "https://git.example.com/repo"
    );
    assert_eq!(
        n("https://alice@corp.com:s3cr3ttok@git.example.com/repo.git"),
        "https://git.example.com/repo"
    );
    assert_eq!(
        n("https://0123abcd@git.example.com/repo.git?key=0123abcd#x"),
        "https://git.example.com/repo"
    );
    assert_eq!(
        n("ftp://deploy:s3cr3ttok@git.example.com/team/repo.git"),
        "ftp://git.example.com/team/repo"
    );
    assert_eq!(
        n("ssh://git:s3cr3ttok@git.example.com:2222/repo.git"),
        "ssh://git@git.example.com:2222/repo"
    );
    assert_eq!(
        n("ssh://alice@corp.com:s3cr3ttok@git.example.com/repo.git"),
        "ssh://alice@corp.com@git.example.com/repo"
    );
    assert_eq!(
        n("ssh://git@git.example.com/repo.git"),
        "ssh://git@git.example.com/repo"
    );
    assert_eq!(
        n("https://git.example.com/repo.git"),
        "https://git.example.com/repo"
    );
    assert_eq!(
        n("https://git.example.com/repo@v2.git"),
        "https://git.example.com/repo@v2"
    );
    assert_eq!(n("/srv/git/Repo.git"), "/srv/git/repo");
}

#[test]
fn parses_encoded_git_suffix_and_dot_git_dirs() {
    use kiln_git::identity::{RemoteRepository, parse_git_remote_repository as p};
    let expect = |host: &str, path: &str| {
        Some(RemoteRepository {
            host: host.into(),
            path: path.into(),
        })
    };
    assert_eq!(
        p("ssh://git@gitlab.com/team/repo%2Egit"),
        expect("gitlab.com", "team/repo")
    );
    assert_eq!(
        p("ssh://me@myserver/home/me/project/.git"),
        expect("myserver", "home/me/project")
    );
    assert_eq!(
        p("ssh://me@myserver/home/me/project/%2Egit/"),
        expect("myserver", "home/me/project")
    );
}

mod support;
use kiln_git::identity::{RepositoryOrigin, resolve_repository_identity};
use support::git;

#[tokio::test]
async fn resolves_identity_from_origin() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]);
    git(
        cwd,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:T3Tools/t3code.git",
        ],
    );

    let identity = resolve_repository_identity(cwd).await.expect("identity");
    assert_eq!(identity.canonical_key, "github.com/t3tools/t3code");
    assert_eq!(
        support::realpath(identity.root_path.as_deref().unwrap().as_ref()),
        support::realpath(cwd)
    );
    assert_eq!(identity.display_name.as_deref(), Some("T3Tools/t3code"));
    assert_eq!(identity.provider.as_deref(), Some("github"));
    assert_eq!(identity.owner.as_deref(), Some("T3Tools"));
    assert_eq!(identity.name.as_deref(), Some("t3code"));
    assert_eq!(identity.locator.remote_name, "origin");
    assert!(
        resolve_repository_identity(&cwd.join(".git"))
            .await
            .is_none()
    );
}

#[tokio::test]
async fn userless_ssh_remote_identifies_host() {
    let dir = tempfile::tempdir().unwrap();
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
        &["remote", "add", "origin", "github.com:T3Tools/t3code.git"],
    );
    let identity = resolve_repository_identity(dir.path()).await.unwrap();
    assert_eq!(identity.canonical_key, "github.com/t3tools/t3code");
    assert_eq!(identity.provider.as_deref(), Some("github"));
    assert_eq!(identity.display_name.as_deref(), Some("T3Tools/t3code"));
}

#[tokio::test]
async fn upstream_wins_and_fork_is_reported_as_origin() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]);
    git(
        cwd,
        &[
            "remote",
            "add",
            "origin",
            "git@github.com:julius/t3code-fork.git",
        ],
    );
    git(
        cwd,
        &[
            "remote",
            "add",
            "upstream",
            "git@github.com:T3Tools/t3code.git",
        ],
    );

    let identity = resolve_repository_identity(cwd).await.unwrap();
    assert_eq!(identity.canonical_key, "github.com/t3tools/t3code");
    assert_eq!(identity.display_name.as_deref(), Some("T3Tools/t3code"));
    assert_eq!(
        identity.origin,
        Some(RepositoryOrigin {
            canonical_key: "github.com/julius/t3code-fork".into(),
            remote_url: Some("git@github.com:julius/t3code-fork.git".into()),
            display_name: Some("julius/t3code-fork".into()),
        })
    );

    git(cwd, &["config", "remote.origin.gh-resolved", "base"]);
    let identity = resolve_repository_identity(cwd).await.unwrap();
    assert_eq!(identity.canonical_key, "github.com/julius/t3code-fork");
    assert_eq!(identity.locator.remote_name, "origin");
}

#[tokio::test]
async fn follows_owner_repo_mark_to_the_remote_fetching_it() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path();
    git(cwd, &["init", "-q"]);
    git(
        cwd,
        &[
            "remote",
            "add",
            "fork",
            "https://github.com/julius/t3code-fork.git",
        ],
    );
    git(
        cwd,
        &[
            "remote",
            "add",
            "main",
            "https://github.com/T3Tools/t3code.git",
        ],
    );
    git(
        cwd,
        &[
            "remote",
            "add",
            "upstream",
            "https://github.com/other/t3code.git",
        ],
    );
    git(
        cwd,
        &["config", "remote.fork.gh-resolved", "t3tools/t3code"],
    );
    let identity = resolve_repository_identity(cwd).await.unwrap();
    assert_eq!(identity.canonical_key, "github.com/t3tools/t3code");
    assert_eq!(identity.locator.remote_name, "main");
    assert_eq!(
        identity.locator.remote_url,
        "https://github.com/T3Tools/t3code.git"
    );
}

#[tokio::test]
async fn local_remotes_and_non_repos_have_no_identity() {
    let dir = tempfile::tempdir().unwrap();
    assert!(resolve_repository_identity(dir.path()).await.is_none());
    git(dir.path(), &["init", "-q"]);
    git(
        dir.path(),
        &["remote", "add", "origin", "/srv/git/other.git"],
    );
    assert!(resolve_repository_identity(dir.path()).await.is_none());
}
