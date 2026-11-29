//! Commands clients send to `orchestration.dispatchCommand` decode and re-encode unchanged.
//!
//! `fixtures/commands.json` follows the builders in
//! `packages/client-runtime/src/operations/commands.ts`, the code the web and mobile apps send
//! commands through.

mod common;

use serde_json::{Value, json};
use t3_protocol::orchestration::Command;

#[test]
fn client_commands_round_trip() {
    let Value::Array(commands) = common::fixture("commands.json") else {
        panic!("expected an array");
    };
    for json in &commands {
        let command: Command = common::round_trip(json);
        assert_eq!(command.command_type(), json["type"]);
    }
}

#[test]
fn an_unknown_command_type_is_rejected() {
    let command = json!({ "type": "thread.teleport", "commandId": "c1", "threadId": "thread-1" });
    assert!(serde_json::from_value::<Command>(command).is_err());
}
