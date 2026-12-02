//! Reading a T3 data folder: the catalog, whole threads, and leaving the install untouched.

mod support;

use kiln_protocol::ids::ThreadId;
use kiln_server::import::local::{LocalInstall, locate};
use support::import::{create_project, finished_thread, project_shell, t3_install};
use support::{Harness, init_repo};

#[tokio::test]
async fn a_t3_data_folder_is_listed_and_its_threads_read_whole() {
    let source = finished_thread().await;
    // Project metadata as the source server reported it.
    let source_server = Harness::start().await;
    let repo = init_repo();
    let mut rpc = source_server.rpc().await;
    create_project(&mut rpc, "project-1", repo.path()).await;
    let project = project_shell(&mut rpc, "project-1").await;

    let install = t3_install(&project, std::slice::from_ref(&source));
    let before = std::fs::metadata(install.path().join("statev2.sqlite"))
        .unwrap()
        .modified()
        .unwrap();

    // The base directory that holds `userdata` works as well as `userdata` itself.
    let base = tempfile::tempdir().unwrap();
    std::fs::rename(install.path(), base.path().join("userdata")).unwrap();
    assert!(locate(base.path()).unwrap().ends_with("userdata"));

    let opened = LocalInstall::open(base.path()).unwrap();
    let catalog = opened.catalog().unwrap();
    assert_eq!(catalog.source_id, "env-from-install");
    assert_eq!(catalog.projects.len(), 1);
    let threads = &catalog.projects[0].threads;
    assert_eq!(threads.len(), 1);
    assert_eq!(threads[0].title, "Greeting");
    assert!(!threads[0].is_child && !threads[0].archived);

    let id = ThreadId::new(source["thread"]["id"].as_str().unwrap());
    let read = serde_json::to_value(opened.thread(&id).unwrap()).unwrap();
    for key in ["thread", "runs", "messages", "turnItems", "providerThreads"] {
        assert_eq!(read[key], source[key], "{key}");
    }
    assert!(opened.thread(&ThreadId::new("nope")).is_err());

    let after = std::fs::metadata(base.path().join("userdata/statev2.sqlite"))
        .unwrap()
        .modified()
        .unwrap();
    assert_eq!(before, after, "the install's database is only copied");
}

#[test]
fn a_folder_without_a_database_is_not_an_install() {
    let empty = tempfile::tempdir().unwrap();
    assert!(LocalInstall::open(empty.path()).is_err());
}
