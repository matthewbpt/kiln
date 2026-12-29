//! Effect RPC frames against the literal fixtures in `docs/reference/fixtures/ws`.

use kiln_protocol::rpc::{
    Cause, ClientMessage, Exit, RequestId, ServerMessage, decode_client_frame, encode_frame,
};
use serde_json::{Value, json};

fn fixture(name: &str) -> Value {
    let path = format!(
        "{}/../../docs/reference/fixtures/ws/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

#[test]
fn every_mobile_session_frame_round_trips() {
    let session = fixture("mobile-session.json");
    for entry in session.as_array().unwrap() {
        let frame = &entry["frame"];
        let text = serde_json::to_string(frame).unwrap();
        let reencoded: Value = match entry["dir"].as_str().unwrap() {
            "c2s" => {
                let messages = decode_client_frame(&text).unwrap();
                assert_eq!(messages.len(), 1);
                serde_json::from_str(&encode_frame(&messages[0])).unwrap()
            }
            "s2c" => {
                let message: ServerMessage = serde_json::from_str(&text).unwrap();
                serde_json::from_str(&encode_frame(&message)).unwrap()
            }
            other => panic!("unexpected dir {other}"),
        };
        assert_eq!(&reencoded, frame, "{}", entry["note"]);
    }
}

#[test]
fn exit_encodings_round_trip() {
    let encodings = fixture("exit-encodings.json");
    for (name, frame) in encodings.as_object().unwrap() {
        let message: ServerMessage = serde_json::from_value(frame.clone()).unwrap();
        let reencoded: Value = serde_json::from_str(&encode_frame(&message)).unwrap();
        assert_eq!(&reencoded, frame, "{name}");
    }
}

#[test]
fn builds_the_exact_unknown_method_exit() {
    let encodings = fixture("exit-encodings.json");
    let exit = ServerMessage::Exit {
        request_id: RequestId::from(11),
        exit: Exit::die(json!("Unknown request tag: no.such.method")),
    };
    assert_eq!(
        serde_json::to_value(&exit).unwrap(),
        encodings["defect_unknown_method"]
    );
}

#[test]
fn request_ids_keep_their_json_type() {
    let messages = decode_client_frame(
        r#"[{"_tag":"Ack","requestId":"abc"},{"_tag":"Interrupt","requestId":3}]"#,
    )
    .unwrap();
    assert_eq!(
        messages,
        vec![
            ClientMessage::Ack {
                request_id: RequestId::String("abc".into())
            },
            ClientMessage::Interrupt {
                request_id: RequestId::from(3)
            },
        ]
    );
    let exit = ServerMessage::Exit {
        request_id: RequestId::String("abc".into()),
        exit: Exit::Failure {
            cause: vec![Cause::Interrupt { fiber_id: None }],
        },
    };
    assert_eq!(
        encode_frame(&exit),
        r#"{"_tag":"Exit","requestId":"abc","exit":{"_tag":"Failure","cause":[{"_tag":"Interrupt","fiberId":null}]}}"#
    );
}

#[test]
fn undecodable_frames_become_connection_defects() {
    assert_eq!(
        decode_client_frame(r#"{"_tag":"Bogus"}"#)
            .unwrap_err()
            .defect(),
        json!("Unknown request tag: Bogus")
    );
    let not_json = decode_client_frame("{nope").unwrap_err().defect();
    assert_eq!(not_json["name"], "SyntaxError");
    assert!(not_json["message"].is_string());
}

mod frame_parts {
    use kiln_protocol::rpc::{FRAME_PART_BYTES, FramePartJoiner, split_frame};

    fn join(parts: &[String]) -> String {
        let mut joiner = FramePartJoiner::default();
        let mut whole = None;
        for (i, part) in parts.iter().enumerate() {
            let out = joiner.push(part);
            assert_eq!(out.is_some(), i == parts.len() - 1);
            whole = out;
        }
        whole.unwrap()
    }

    #[test]
    fn small_frames_are_sent_whole() {
        let frame = r#"{"_tag":"Pong"}"#;
        assert_eq!(split_frame(frame, FRAME_PART_BYTES), vec![frame.to_owned()]);
        // Exactly one part's worth of bytes plus the prefix would overflow, but the TS shortcut
        // (UTF-16 length × 3 fits) still sends it whole.
        let fits = "a".repeat(FRAME_PART_BYTES / 3);
        assert_eq!(split_frame(&fits, FRAME_PART_BYTES).len(), 1);
    }

    #[test]
    fn large_frames_split_into_prefixed_parts_that_rejoin() {
        let frame = format!(r#"{{"_tag":"Chunk","values":["{}"]}}"#, "x".repeat(130_000));
        let parts = split_frame(&frame, FRAME_PART_BYTES);
        assert_eq!(parts.len(), 3);
        for part in &parts[..2] {
            assert!(part.starts_with('\u{1e}'));
            assert_eq!(part.len(), FRAME_PART_BYTES);
        }
        assert!(!parts[2].starts_with('\u{1e}'));
        assert_eq!(join(&parts), frame);
    }

    #[test]
    fn never_splits_inside_a_character() {
        // 4-byte UTF-8 characters (UTF-16 surrogate pairs in TS).
        let frame = "🦀".repeat(30_000);
        let parts = split_frame(&frame, FRAME_PART_BYTES);
        assert!(parts.len() > 1);
        for part in &parts {
            assert!(part.len() <= FRAME_PART_BYTES);
        }
        // 1 prefix byte + 12287 crabs = 49149 bytes: the next crab would exceed 49152.
        assert_eq!(parts[0].len(), 1 + 12_287 * 4);
        assert_eq!(join(&parts), frame);
    }

    /// Part sizes from running T3's `splitSocketFrame` (`socketFrameParts.ts`) on the same frames.
    #[test]
    fn parts_end_where_t3_ends_them() {
        let cases: [(&str, usize, usize, &[usize]); 11] = [
            ("aé€🦀", 6, 16, &[14, 14, 16, 16, 4]),
            ("aé€🦀", 5000, 49152, &[49152, 849]),
            ("🦀€", 4, 11, &[8, 8, 8, 7]),
            ("a", 21, 21, &[21, 1]),
            ("a", 20, 21, &[20]),
            ("é", 10, 21, &[20]),
            ("é", 11, 21, &[21, 2]),
            ("€", 7, 21, &[21]),
            ("€", 8, 21, &[19, 6]),
            ("a", 49151, 49152, &[49151]),
            ("a", 49152, 49152, &[49152, 1]),
        ];
        for (unit, times, part_bytes, expected) in cases {
            let frame = unit.repeat(times);
            let parts = split_frame(&frame, part_bytes);
            let sizes: Vec<usize> = parts.iter().map(String::len).collect();
            assert_eq!(sizes, expected, "{unit} x {times} in {part_bytes}");
            assert_eq!(join(&parts), frame);
        }
    }
}
