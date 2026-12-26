//! What a Terminal thread's row says of its first message.

mod common;

use kiln_store::{Commit, TerminalThread};

/// With one commit for both, a crash can't lose the message: it is either still to be given to the
/// CLI, or in the thread.
#[test]
fn the_commit_that_records_the_first_message_takes_it_off_the_list() {
    let t = common::open();
    let (thread_id, mut events) = common::thread_with_messages(1, 10);
    let message = events.pop().unwrap();
    let terminal_thread = Some(TerminalThread {
        thread_id: thread_id.clone(),
        native_session_id: Some("session-1".into()),
        first_message: Some("hello".into()),
    });
    t.store
        .commit(Commit {
            events,
            terminal_thread,
            ..Default::default()
        })
        .unwrap();
    let waiting = || t.store.terminal_thread(&thread_id).unwrap().unwrap();
    assert_eq!(waiting().first_message.as_deref(), Some("hello"));

    let mut message = common::json(&message);
    message["payload"]["role"] = "user".into();
    let message = kiln_store::NewEvent::Thread(serde_json::from_value(message).unwrap());
    t.store.write_events(vec![message]).unwrap();
    assert_eq!(waiting().first_message, None);
}
