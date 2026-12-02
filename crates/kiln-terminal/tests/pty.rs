//! PTY seam: a real child process through portable-pty.

use std::time::{Duration, Instant};

use kiln_terminal::{OutputReceiver, Size, SpawnOptions, Terminal, TerminalEvent, Theme};

fn run_to_exit(opts: SpawnOptions) -> (Terminal, Vec<TerminalEvent>) {
    let (mut term, rx) = Terminal::spawn(opts).unwrap();
    let events = drain_until_exit(&mut term, &rx);
    (term, events)
}

fn drain_until_exit(term: &mut Terminal, rx: &OutputReceiver) -> Vec<TerminalEvent> {
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut events = Vec::new();
    while term.exit_status().is_none() {
        assert!(Instant::now() < deadline, "child did not exit");
        match rx.try_recv() {
            Ok(out) => events.extend(term.handle(out)),
            Err(async_channel::TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(5)),
            Err(e) => panic!("output channel: {e}"),
        }
    }
    events
}

fn sh(script: &str) -> SpawnOptions {
    let mut o = SpawnOptions::command("sh");
    o.args = vec!["-c".into(), script.into()];
    o.size = Size { cols: 40, rows: 5 };
    o.theme = Theme::default();
    o
}

fn row0(t: &mut Terminal) -> String {
    t.snapshot().rows[0]
        .cells
        .iter()
        .map(|c| c.text.as_str())
        .collect::<String>()
}

#[test]
fn spawned_command_output_reaches_snapshot_and_exit_is_reported() {
    let (mut t, events) = run_to_exit(sh("printf hi"));
    assert_eq!(row0(&mut t), "hi");
    let status = t.exit_status().unwrap();
    assert_eq!(status.code, 0);
    assert!(status.success());
    assert!(matches!(events.last(), Some(TerminalEvent::Exited(s)) if s.code == 0));
}

#[test]
fn spawn_applies_cwd_env_size_and_exit_code() {
    let mut o = sh("printf '%s|%s|%s' \"$(pwd -P)\" \"$FOO\" \"$(stty size)\"; exit 3");
    o.cwd = Some("/".into());
    o.env = vec![("FOO".into(), "bar".into())];
    let (mut t, _) = run_to_exit(o);
    assert_eq!(row0(&mut t).trim_end(), "/|bar|5 40");
    assert_eq!(t.exit_status().unwrap().code, 3);
}

#[test]
fn input_written_to_the_pty_reaches_the_program() {
    let (mut t, rx) = Terminal::spawn(sh("read l; printf \"got:%s\" \"$l\"")).unwrap();
    t.send_text("ab");
    t.paste("c");
    t.send_key(&kiln_terminal::KeyEvent {
        key: kiln_terminal::Key::Enter,
        mods: kiln_terminal::Modifiers::NONE,
        text: None,
        repeat: false,
    });
    drain_until_exit(&mut t, &rx);
    let text: String = t.snapshot().rows[1]
        .cells
        .iter()
        .map(|c| c.text.as_str())
        .collect();
    assert_eq!(text, "got:abc");
}
