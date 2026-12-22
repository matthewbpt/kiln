use std::sync::Arc;

use chrono::Utc;

use super::*;
use crate::model::{ConnectionState, Environment, ItemId, LinkedRead, TranscriptItem, Update};

const HERE: &str = "t-sidebar";
const THERE: &str = "t-relay";

fn state() -> AppState {
    let mut s = AppState::default();
    s.apply(Update::Snapshot(crate::demo::demo_snapshot(Utc::now())));
    s.select(&ThreadId::new(HERE));
    load(&mut s, HERE, vec![reply("m-here", "Use a **mutex** here.")]);
    s
}

fn reply(id: &str, markdown: &str) -> TranscriptItem {
    item(
        id,
        ItemKind::AssistantMessage {
            markdown: markdown.into(),
            streaming: false,
        },
    )
}

fn item(id: &str, kind: ItemKind) -> TranscriptItem {
    TranscriptItem {
        turn: Default::default(),
        id: ItemId::new(id),
        created_at: Utc::now(),
        kind,
    }
}

fn load(s: &mut AppState, thread: &str, items: Vec<TranscriptItem>) {
    s.apply(Update::TranscriptLoaded {
        thread_id: ThreadId::new(thread),
        items: items.into_iter().map(Arc::new).collect(),
    });
}

fn environment(s: &AppState, thread: &str) -> String {
    s.environment_of(&ThreadId::new(thread))
        .unwrap()
        .id
        .as_str()
        .to_owned()
}

fn citation(environment: &str, thread: &str, message: &str) -> AssistantCitation {
    AssistantCitation {
        environment_id: environment.into(),
        thread_id: thread.into(),
        message_id: message.into(),
        text: "a mutex".into(),
        comment: None,
        start: 4,
        end: 11,
        prefix: "Use ".into(),
        suffix: " here.".into(),
    }
}

#[test]
fn citing_names_the_response_and_where_the_words_are_in_it() {
    let s = state();
    let made = s
        .cite(&ItemId::new("m-here"), "Use a mutex here.\n", 4..11)
        .unwrap();
    assert_eq!(made, citation(&environment(&s, HERE), HERE, "m-here"));
}

#[test]
fn a_plan_is_cited_without_the_heading_the_app_adds() {
    let mut s = state();
    let plan = ItemKind::ProposedPlan {
        markdown: "**Proposed plan**\n\nUse a mutex here.".into(),
        streaming: false,
    };
    load(&mut s, HERE, vec![item("plan", plan)]);
    let rendered = "Proposed plan\nUse a mutex here.\n";
    let made = s.cite(&ItemId::new("plan"), rendered, 18..25).unwrap();
    assert_eq!((made.text.as_str(), made.start), ("a mutex", 4));
    assert_eq!(made.prefix, "Use ");
}

#[test]
fn only_responses_of_a_thread_with_a_composer_can_be_cited() {
    let mut s = state();
    let user = ItemKind::UserMessage {
        text: "Use a mutex".into(),
        attachments: vec![],
        context: vec![],
    };
    load(
        &mut s,
        HERE,
        vec![item("m-user", user), reply("m-here", "x")],
    );
    assert!(
        s.cite(&ItemId::new("m-user"), "Use a mutex", 0..3)
            .is_none()
    );
    assert!(
        s.cite(&ItemId::new("m-gone"), "Use a mutex", 0..3)
            .is_none()
    );
    assert!(s.can_cite());
    let project = s.selected_thread().unwrap().project_id.clone();
    s.start_draft(crate::model::draft::DraftTarget::Project(project));
    assert!(!s.can_cite());
}

#[test]
fn a_quote_opens_its_response_in_another_thread_once_it_has_loaded() {
    let mut s = state();
    let quote = citation(&environment(&s, THERE), THERE, "m-late");
    s.open_citation(&quote);
    assert_eq!(s.selected(), Some(&ThreadId::new(THERE)));
    // What was held of the thread does not have it; the read under way may.
    assert_eq!(s.step_citation(), CitationStep::Wait);
    assert_eq!(s.citation_notice(), None);
    load(&mut s, THERE, vec![reply("m-1", "a"), reply("m-late", "b")]);
    assert_eq!(
        s.step_citation(),
        CitationStep::Show {
            item: 1,
            citation: quote
        }
    );
    assert_eq!(s.step_citation(), CitationStep::Wait, "shown once");
}

#[test]
fn a_response_already_held_is_shown_at_once_and_again_after_its_thread_is_read() {
    let mut s = state();
    let quote = citation(&environment(&s, THERE), THERE, "m-1");
    load(&mut s, THERE, vec![reply("m-1", "a")]);
    s.open_citation(&quote);
    let show = CitationStep::Show {
        item: 0,
        citation: quote,
    };
    assert_eq!(s.step_citation(), show);
    assert_eq!(s.step_citation(), CitationStep::Wait);
    // Opening the thread reads it again, which starts its list over at the end.
    load(&mut s, THERE, vec![reply("m-0", "z"), reply("m-1", "a")]);
    assert!(matches!(
        s.step_citation(),
        CitationStep::Show { item: 1, .. }
    ));
    load(&mut s, THERE, vec![reply("m-1", "a")]);
    assert_eq!(s.step_citation(), CitationStep::Wait);
}

#[test]
fn a_response_on_a_machine_that_is_offline_says_so_unless_it_is_held() {
    let mut s = state();
    let here = environment(&s, THERE);
    let offline = Environment {
        connection: ConnectionState::Disconnected,
        ..s.environment_of(&ThreadId::new(THERE)).unwrap().clone()
    };
    s.apply(Update::EnvironmentUpserted(offline));
    s.open_citation(&citation(&here, THERE, "m-late"));
    s.step_citation();
    assert_eq!(
        s.citation_notice().unwrap().title,
        "Could not load the cited response"
    );
}

#[test]
fn a_missing_response_or_thread_leaves_the_saved_quote() {
    let mut s = state();
    let here = environment(&s, HERE);
    for quote in [
        citation(&here, HERE, "m-gone"),
        citation(&here, "t-gone", "m-here"),
    ] {
        s.open_citation(&quote);
        assert_eq!(s.step_citation(), CitationStep::Wait);
        let notice = s.citation_notice().unwrap();
        assert_eq!(notice.title, "The cited response is unavailable");
        assert_eq!(notice.quote, "a mutex");
        assert_eq!(s.selected(), Some(&ThreadId::new(HERE)));
        s.dismiss_citation_notice();
        assert_eq!(s.citation_notice(), None);
    }
}

#[test]
fn going_elsewhere_ends_the_search_for_a_response() {
    let mut s = state();
    s.open_citation(&citation(&environment(&s, THERE), THERE, "m-late"));
    s.select(&ThreadId::new(HERE));
    assert_eq!(s.step_citation(), CitationStep::Wait);
    load(&mut s, THERE, vec![reply("m-late", "b")]);
    s.select(&ThreadId::new(THERE));
    assert_eq!(s.step_citation(), CitationStep::Wait);
}

fn read(history: LinkedHistory, more_history: bool) -> LinkedRead {
    LinkedRead {
        live: true,
        loaded: true,
        history,
        more_history,
        ..LinkedRead::default()
    }
}

/// Opens a quote of a thread only a linked environment has.
fn open_linked(s: &mut AppState) -> (ThreadId, AssistantCitation) {
    let quote = citation("env-far", "t-far", "m-old");
    s.open_citation(&quote);
    let id = s.selected().unwrap().clone();
    assert!(s.is_linked(&id));
    assert_eq!(s.step_citation(), CitationStep::Wait, "nothing read yet");
    (id, quote)
}

fn tell(s: &mut AppState, id: &ThreadId, read: LinkedRead) {
    s.apply(Update::LinkedRead {
        thread_id: id.clone(),
        read,
    });
}

#[test]
fn earlier_turns_are_loaded_a_page_at_a_time_until_the_response_is_there() {
    let mut s = state();
    let (id, quote) = open_linked(&mut s);
    let ask = CitationStep::Load(Command::LoadEarlierLinked { id: id.clone() });
    load(&mut s, id.as_str(), vec![reply("m-9", "new")]);
    tell(&mut s, &id, read(LinkedHistory::Idle, true));
    assert_eq!(s.step_citation(), ask);
    assert_eq!(s.step_citation(), CitationStep::Wait, "asked once per page");
    tell(&mut s, &id, read(LinkedHistory::Loading, true));
    assert_eq!(s.step_citation(), CitationStep::Wait);
    load(
        &mut s,
        id.as_str(),
        vec![reply("m-5", "x"), reply("m-9", "new")],
    );
    assert_eq!(s.step_citation(), CitationStep::Wait);
    tell(&mut s, &id, read(LinkedHistory::Idle, true));
    assert_eq!(s.step_citation(), ask);
    load(
        &mut s,
        id.as_str(),
        vec![reply("m-old", "x"), reply("m-5", "x")],
    );
    assert_eq!(
        s.step_citation(),
        CitationStep::Show {
            item: 0,
            citation: quote
        }
    );
}

#[test]
fn a_response_that_history_does_not_have_or_cannot_load_is_reported() {
    let mut s = state();
    let (id, _) = open_linked(&mut s);
    tell(&mut s, &id, read(LinkedHistory::Idle, false));
    s.step_citation();
    assert_eq!(
        s.citation_notice().unwrap().title,
        "The cited response is unavailable"
    );

    let mut s = state();
    let (id, _) = open_linked(&mut s);
    tell(&mut s, &id, read(LinkedHistory::Idle, true));
    assert!(matches!(s.step_citation(), CitationStep::Load(_)));
    tell(&mut s, &id, read(LinkedHistory::Failed, true));
    s.step_citation();
    assert_eq!(
        s.citation_notice().unwrap().title,
        "Could not load the cited response"
    );
}
