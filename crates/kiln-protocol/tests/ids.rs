//! Deterministic id derivations, checked against ids the TypeScript server wrote to a real
//! `statev2.sqlite` (`packages/provider-core/src/server/IdAllocator.ts`).

use kiln_protocol::ids::{
    self, CommandId, MessageId, ProviderDriverKind, ProviderInstanceId, RunId, RuntimeRequestId,
    ThreadId,
};

fn claude() -> ProviderDriverKind {
    ProviderDriverKind::from("claudeAgent")
}

#[test]
fn run_id_joins_thread_and_ordinal() {
    let thread = ThreadId::from("47a8e1da-a0bc-4610-b9ad-de92c7e898fd");
    assert_eq!(
        ids::run(&thread, 2).as_str(),
        "run:thread:47a8e1da-a0bc-4610-b9ad-de92c7e898fd:ordinal:2"
    );
}

#[test]
fn nested_ids_are_uri_component_encoded() {
    let run = RunId::from("run:thread:7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd:ordinal:1");
    assert_eq!(
        ids::root_node(&run).as_str(),
        "node:run:run%3Athread%3A7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd%3Aordinal%3A1:root"
    );
    let run = RunId::from("run:thread:021b53f0-315d-4ce3-9b23-d056604a8bbc:ordinal:2");
    assert_eq!(
        ids::run_attempt(&run, 1).as_str(),
        "run-attempt:run:run%3Athread%3A021b53f0-315d-4ce3-9b23-d056604a8bbc%3Aordinal%3A2:attempt:1"
    );
}

#[test]
fn user_turn_item_is_derived_from_the_client_message_id() {
    let message = MessageId::from("fc05f073-dd45-47a0-833c-c18059679f44");
    assert_eq!(
        ids::user_turn_item(&message).as_str(),
        "turn-item:message:fc05f073-dd45-47a0-833c-c18059679f44"
    );
}

#[test]
fn provider_thread_placeholder_encodes_its_pending_native_id() {
    let id = ids::provider_thread(
        &claude(),
        None,
        "pending:run:thread:021b53f0-315d-4ce3-9b23-d056604a8bbc:ordinal:1",
    );
    assert_eq!(
        id.as_str(),
        "provider-thread:provider:claudeAgent:native-thread:pending%3Arun%3Athread%3A021b53f0-315d-4ce3-9b23-d056604a8bbc%3Aordinal%3A1"
    );
    let instance = ProviderInstanceId::from("claudeWork");
    assert_eq!(
        ids::provider_thread(&claude(), Some(&instance), "abc").as_str(),
        "provider-thread:provider:claudeAgent:provider-instance:claudeWork:native-thread:abc"
    );
}

#[test]
fn approval_node_double_encodes_a_deeply_nested_request_id() {
    // A runtime request id already contains an encoded provider turn id, which contains an
    // encoded run attempt id: each level of nesting adds one round of encoding.
    let request = RuntimeRequestId::from(
        "runtime-request:provider:claudeAgent:provider-turn:provider-turn%3Aprovider%3AclaudeAgent%3Anative-turn%3Aturn%253Arun-attempt%253Arun%253Arun%25253Athread%25253A7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd%25253Aordinal%25253A14%253Aattempt%253A1:native-request:toolu_0168uNQAMj7dbo1DCZ6HxMTb:c7ee6601-b332-4329-bc47-51e6f7b70897",
    );
    assert_eq!(
        ids::approval_node(&request).as_str(),
        "node:runtime-request:runtime-request%3Aprovider%3AclaudeAgent%3Aprovider-turn%3Aprovider-turn%253Aprovider%253AclaudeAgent%253Anative-turn%253Aturn%25253Arun-attempt%25253Arun%25253Arun%2525253Athread%2525253A7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd%2525253Aordinal%2525253A14%25253Aattempt%25253A1%3Anative-request%3Atoolu_0168uNQAMj7dbo1DCZ6HxMTb%3Ac7ee6601-b332-4329-bc47-51e6f7b70897"
    );
}

#[test]
fn encoding_leaves_unreserved_marks_alone_like_encode_uri_component() {
    assert_eq!(
        ids::encode_part("a-b_c.d!e~f*g'h(i)j k/l?m&n=o+p#q@r"),
        "a-b_c.d!e~f*g'h(i)j%20k%2Fl%3Fm%26n%3Do%2Bp%23q%40r"
    );
    assert_eq!(ids::encode_part("é✓"), "%C3%A9%E2%9C%93");
}

#[test]
fn provider_item_ids_share_one_scheme() {
    let native = "msg_011ChUAHJrhT52T18jUP4KHE:text:0";
    assert_eq!(
        ids::turn_item_from_provider_item(&claude(), native).as_str(),
        "turn-item:provider:claudeAgent:native-item:msg_011ChUAHJrhT52T18jUP4KHE%3Atext%3A0"
    );
    assert_eq!(
        ids::node_from_provider_item(&claude(), native).as_str(),
        "node:provider:claudeAgent:native-item:msg_011ChUAHJrhT52T18jUP4KHE%3Atext%3A0"
    );
    assert_eq!(
        ids::message_from_provider_item(&claude(), native).as_str(),
        "message:provider:claudeAgent:native-item:msg_011ChUAHJrhT52T18jUP4KHE%3Atext%3A0"
    );
}

#[test]
fn checkpoint_ids_nest_their_scope() {
    let thread = ThreadId::from("2dd0e1c2-2e13-4c4e-9da2-81e6e61a98f3");
    let scope = ids::checkpoint_scope(&thread, "root");
    assert_eq!(
        scope.as_str(),
        "checkpoint-scope:thread:2dd0e1c2-2e13-4c4e-9da2-81e6e61a98f3:name:root"
    );
    assert_eq!(
        ids::checkpoint(&scope, "0").as_str(),
        "checkpoint:scope:checkpoint-scope%3Athread%3A2dd0e1c2-2e13-4c4e-9da2-81e6e61a98f3%3Aname%3Aroot:name:0"
    );
}

#[test]
fn delegated_task_ids_derive_from_the_requesting_command() {
    let command = CommandId::from(
        "command:mcp:0cef18cf-e979-41bc-b7de-de2289195d68:delegate-task:1556c0a8-4ab5-4a1e-a69d-87410c776cef",
    );
    let encoded = "command%3Amcp%3A0cef18cf-e979-41bc-b7de-de2289195d68%3Adelegate-task%3A1556c0a8-4ab5-4a1e-a69d-87410c776cef";
    assert_eq!(
        ids::delegated_task_thread(&command).as_str(),
        format!("thread:delegated-task:{encoded}")
    );
    assert_eq!(
        ids::delegated_task_node(&command).as_str(),
        format!("node:delegated-task:{encoded}")
    );
    assert_eq!(
        ids::delegated_task_message(&command).as_str(),
        format!("message:delegated-task:{encoded}")
    );
    assert_eq!(
        ids::delegated_task_turn_item(&command).as_str(),
        format!("turn-item:delegated-task:{encoded}")
    );
}

#[test]
fn a_provider_instance_shares_one_session() {
    let instance = ProviderInstanceId::from("codex");
    assert_eq!(
        ids::shared_provider_session(&instance).as_str(),
        "provider-session:provider-instance:codex:shared"
    );
}

#[test]
fn a_native_subagent_thread_maps_to_an_app_thread() {
    // Claude's native subagent ids nest the parent's provider thread id.
    let native = "provider-thread:provider:claudeAgent:native-thread:pending%3Arun%3Athread%3A35bed2b5-5a61-4fc0-9b02-7fff2942fe0a%3Aordinal%3A1:ab14e8153b756e342";
    assert_eq!(
        ids::thread_from_provider_thread(&claude(), None, native).as_str(),
        "thread:provider:claudeAgent:native-thread:provider-thread%3Aprovider%3AclaudeAgent%3Anative-thread%3Apending%253Arun%253Athread%253A35bed2b5-5a61-4fc0-9b02-7fff2942fe0a%253Aordinal%253A1%3Aab14e8153b756e342"
    );
}

/// `deriveSubagentThread` (`IdAllocator.ts`): the legacy id hashed to a short one. The vector is
/// T3's own function run on this input.
#[test]
fn a_claude_subagent_thread_id_is_the_hashed_legacy_id() {
    let native = "provider-thread:provider:claudeAgent:native-thread:pending%3Arun%3Athread%3A35bed2b5-5a61-4fc0-9b02-7fff2942fe0a%3Aordinal%3A1:ab14e8153b756e342";
    assert_eq!(
        ids::subagent_thread(&claude(), native).as_str(),
        "thread:subagent:add636937efecf79"
    );
}

#[test]
fn run_signal_turn_item_nests_the_run_id() {
    let run = RunId::from("run:thread:7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd:ordinal:1");
    assert_eq!(
        ids::run_signal_turn_item(&run, "interrupt-request").as_str(),
        "turn-item:run:run%3Athread%3A7f5228cc-4e29-4983-b4e6-fb4d7b5e85dd%3Aordinal%3A1:signal:interrupt-request"
    );
}

#[test]
fn codex_subagent_thread_uses_the_child_native_thread_id() {
    assert_eq!(
        ids::subagent_thread(&"codex".into(), "01a0d5ff-5f36-77f1-afa9-cc3dd93018dc",).as_str(),
        "thread:subagent:c7e538cd63191064",
    );
}
