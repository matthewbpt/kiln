//! A terminal whose process runs on a server: how the attach stream's events become VT state.
//!
//! The server owns the PTY and its grid; this side only draws. Everything here is plain data in,
//! [`kiln_terminal::Terminal`] state out, so it is tested without a window.

use kiln_protocol::terminal::{
    TerminalAttachStreamEvent as Event, TerminalSessionSnapshot, TerminalSessionStatus,
};
use kiln_terminal::{ExitStatus, Output, Size, Terminal, TerminalEvent};

/// What the pane asks of the connection behind a remote terminal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCommand {
    /// Typed input or a pasted block, as the VT encoded it.
    Write(Vec<u8>),
    /// A renderer's answer to a query the program sent.
    Reply(Vec<u8>),
    /// This renderer's size, in cells.
    Resize { cols: u16, rows: u16 },
    /// Stop the shell and forget the terminal.
    Close,
}

/// What the connection behind a remote terminal tells its pane.
#[derive(Debug, Clone, PartialEq)]
pub enum RemoteEvent {
    /// The attach stream says so.
    Stream(Box<Event>),
    /// The server has no such terminal now. It is asked again until it has. Only for a thread's
    /// agent terminal, which a client cannot start.
    Missing,
}

/// The two ends a backend gives a remote terminal: what the server says, and what to tell it.
pub struct RemoteLink {
    pub events: async_channel::Receiver<RemoteEvent>,
    pub commands: async_channel::Sender<RemoteCommand>,
}

/// Feeds one stream event to `term`. Returns what the pane should react to (title, exit).
///
/// A snapshot (attach, reattach, restart) replaces what is on screen with the server's replay of
/// it; output after that is appended. The server's PTY grid is the grid drawn: it is carried by
/// snapshots and by activity events, and the pane only *requests* a size.
pub fn apply(term: &mut Terminal, event: &Event) -> Vec<TerminalEvent> {
    match event {
        Event::Snapshot { snapshot } | Event::Restarted { snapshot } => replay(term, snapshot),
        Event::Output { data, .. } => term.feed(data.as_bytes()),
        Event::Cleared {
            pending_control_sequence,
            ..
        } => {
            // Screen, scrollback, home; then the sequence the shell was in the middle of.
            let mut bytes = b"\x1b[H\x1b[2J\x1b[3J".to_vec();
            if let Some(pending) = pending_control_sequence {
                bytes.extend_from_slice(pending.as_bytes());
            }
            term.feed(&bytes)
        }
        Event::Activity { cols, rows, .. } => {
            if let (Some(cols), Some(rows)) = (cols, rows) {
                term.resize(
                    Size {
                        cols: *cols,
                        rows: *rows,
                    },
                    None,
                );
            }
            Vec::new()
        }
        Event::Exited {
            exit_code,
            exit_signal,
            ..
        } => exited(term, *exit_code, *exit_signal),
        // Closed from elsewhere (another client, the server): the terminal is over.
        Event::Closed { .. } => exited(term, Some(0), None),
        Event::Error { message, .. } => {
            term.feed(format!("\r\n\x1b[31m{message}\x1b[0m\r\n").as_bytes())
        }
    }
}

fn replay(term: &mut Terminal, snapshot: &TerminalSessionSnapshot) -> Vec<TerminalEvent> {
    // Full reset: a restart must not draw over what the old shell left.
    let mut events = term.feed(b"\x1bc");
    if let (Some(cols), Some(rows)) = (snapshot.cols, snapshot.rows) {
        term.resize(Size { cols, rows }, None);
    }
    events.extend(term.feed(snapshot.history.as_bytes()));
    match snapshot.status {
        TerminalSessionStatus::Exited => {
            events.extend(exited(term, snapshot.exit_code, snapshot.exit_signal))
        }
        TerminalSessionStatus::Error => events.extend(
            term.feed(
                format!(
                    "\r\n\x1b[31m{}\x1b[0m\r\n",
                    snapshot
                        .error
                        .as_deref()
                        .unwrap_or("The terminal failed to start")
                )
                .as_bytes(),
            ),
        ),
        TerminalSessionStatus::Starting | TerminalSessionStatus::Running => term.restarted(),
    }
    events
}

fn exited(term: &mut Terminal, code: Option<i32>, signal: Option<i32>) -> Vec<TerminalEvent> {
    let signal = signal
        .filter(|signal| *signal > 0)
        .map(|signal| format!("signal {signal}"));
    term.handle(Output::Exited(ExitStatus {
        code: if signal.is_some() {
            1
        } else {
            code.unwrap_or(0).max(0) as u32
        },
        signal,
    }))
}

#[cfg(test)]
mod tests {
    use kiln_terminal::Theme;

    use super::*;

    fn term() -> Terminal {
        Terminal::remote(Size { cols: 80, rows: 24 }, Theme::default())
            .unwrap()
            .0
    }

    fn screen(term: &mut Terminal) -> Vec<String> {
        term.snapshot()
            .rows
            .iter()
            .map(|row| {
                row.cells
                    .iter()
                    .map(|c| {
                        if c.text.is_empty() {
                            " "
                        } else {
                            c.text.as_str()
                        }
                    })
                    .collect::<String>()
                    .trim_end()
                    .to_owned()
            })
            .collect()
    }

    fn snapshot(history: &str) -> TerminalSessionSnapshot {
        TerminalSessionSnapshot {
            thread_id: "t".into(),
            terminal_id: "term-1".into(),
            cwd: "/".into(),
            worktree_path: None,
            status: TerminalSessionStatus::Running,
            pid: Some(1),
            supports_conditional_writes: Some(true),
            history: history.into(),
            history_sequence_state: None,
            exit_code: None,
            exit_signal: None,
            label: "Terminal 1".into(),
            updated_at: String::new(),
            sequence: Some(1),
            cols: Some(40),
            rows: Some(6),
            error: None,
        }
    }

    fn output(data: &str) -> Event {
        Event::Output {
            thread_id: "t".into(),
            terminal_id: "term-1".into(),
            sequence: Some(2),
            data: data.into(),
        }
    }

    #[test]
    fn a_snapshot_replays_history_and_sets_the_servers_grid_then_output_follows() {
        let mut term = term();
        apply(
            &mut term,
            &Event::Snapshot {
                snapshot: snapshot("$ ls\r\nfile-a\r\n$ "),
            },
        );
        assert_eq!((term.size().cols, term.size().rows), (40, 6));
        apply(&mut term, &output("echo \x1b[1mhi\x1b[0m\r\nhi\r\n"));
        let rows = screen(&mut term);
        assert_eq!(&rows[..4], ["$ ls", "file-a", "$ echo hi", "hi"]);
    }

    #[test]
    fn a_second_snapshot_replaces_the_screen() {
        let mut term = term();
        apply(
            &mut term,
            &Event::Snapshot {
                snapshot: snapshot("old\r\n"),
            },
        );
        apply(
            &mut term,
            &Event::Snapshot {
                snapshot: snapshot("new\r\n"),
            },
        );
        let rows = screen(&mut term);
        assert_eq!(rows[0], "new");
        assert!(rows[1..].iter().all(String::is_empty), "{rows:?}");
    }

    #[test]
    fn activity_resizes_and_clear_empties_the_screen() {
        let mut term = term();
        apply(
            &mut term,
            &Event::Snapshot {
                snapshot: snapshot("one\r\ntwo\r\n"),
            },
        );
        apply(
            &mut term,
            &Event::Activity {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                sequence: Some(3),
                has_running_subprocess: false,
                label: "Terminal 1".into(),
                cols: Some(100),
                rows: Some(30),
            },
        );
        assert_eq!((term.size().cols, term.size().rows), (100, 30));
        apply(
            &mut term,
            &Event::Cleared {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                sequence: Some(4),
                pending_control_sequence: None,
            },
        );
        assert!(screen(&mut term).iter().all(String::is_empty));
    }

    #[test]
    fn exit_and_close_end_the_terminal() {
        let mut term = term();
        let events = apply(
            &mut term,
            &Event::Exited {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                sequence: Some(5),
                exit_code: Some(3),
                exit_signal: Some(0),
            },
        );
        assert_eq!(
            events,
            vec![TerminalEvent::Exited(ExitStatus {
                code: 3,
                signal: None
            })]
        );
        assert_eq!(term.exit_status().map(|s| s.code), Some(3));

        let mut closed = self::term();
        let events = apply(
            &mut closed,
            &Event::Closed {
                thread_id: "t".into(),
                terminal_id: "term-1".into(),
                sequence: None,
            },
        );
        assert!(matches!(&events[..], [TerminalEvent::Exited(status)] if status.success()));
    }

    #[test]
    fn a_snapshot_of_an_exited_terminal_shows_its_output_and_its_end() {
        let mut term = term();
        let mut dead = snapshot("bye\r\n");
        dead.status = TerminalSessionStatus::Exited;
        dead.exit_code = Some(2);
        let events = apply(&mut term, &Event::Snapshot { snapshot: dead });
        assert!(
            events
                .iter()
                .any(|e| matches!(e, TerminalEvent::Exited(s) if s.code == 2))
        );
        assert_eq!(screen(&mut term)[0], "bye");
    }

    #[test]
    fn a_terminal_started_again_takes_input_again() {
        let (mut term, input) =
            Terminal::remote(Size { cols: 80, rows: 24 }, Theme::default()).unwrap();
        let mut dead = snapshot("bye\r\n");
        dead.status = TerminalSessionStatus::Exited;
        apply(&mut term, &Event::Snapshot { snapshot: dead });
        term.write(b"lost");
        assert!(input.try_recv().is_err());
        apply(
            &mut term,
            &Event::Restarted {
                snapshot: snapshot("again\r\n"),
            },
        );
        assert_eq!(term.exit_status(), None);
        term.write(b"kept");
        assert!(matches!(input.try_recv(), Ok(kiln_terminal::Input::Typed(b)) if b == b"kept"));
    }

    #[test]
    fn titles_from_replayed_output_reach_the_pane() {
        let mut term = term();
        let events = apply(&mut term, &output("\x1b]2;vim\x07"));
        assert_eq!(events, vec![TerminalEvent::TitleChanged("vim".into())]);
    }
}
