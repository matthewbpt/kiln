//! A raw PTY child: bytes in, bytes out, no terminal emulation (T3's `NodePtyAdapter`).
//!
//! Output and the exit arrive on one channel, with the exit last. Reads and writes run on plain
//! threads so a program that stops reading cannot block the server.

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use kiln_providers::process::{Supervisor, Watched};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};
use tokio::sync::mpsc::UnboundedReceiver;

/// Longer than a supervisor takes to end a program.
const SUPERVISED_END: Duration = Duration::from_secs(6);

/// What to run.
#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    /// The complete environment: nothing is inherited.
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PtyEvent {
    Data(Vec<u8>),
    /// The child exited. `signal` is 0 when it was not killed by one.
    Exit {
        code: i32,
        signal: i32,
    },
}

pub struct Pty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    input: mpsc::Sender<Vec<u8>>,
    pid: u32,
    reaped: Arc<AtomicBool>,
    /// Set for a provider's program: its supervisor ends it, with its whole tree.
    watched: Option<Watched>,
}

impl std::fmt::Debug for Pty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pty").field("pid", &self.pid).finish()
    }
}

fn io_error(error: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> std::io::Error {
    std::io::Error::other(error)
}

impl Pty {
    pub fn spawn(spec: &SpawnSpec) -> std::io::Result<(Pty, UnboundedReceiver<PtyEvent>)> {
        Pty::spawn_reading_after(spec, Duration::ZERO)
    }

    /// [`Pty::spawn`], where reading starts late, as on a busy machine.
    fn spawn_reading_after(
        spec: &SpawnSpec,
        delay: Duration,
    ) -> std::io::Result<(Pty, UnboundedReceiver<PtyEvent>)> {
        let pair = native_pty_system()
            .openpty(size(spec.cols, spec.rows))
            .map_err(io_error)?;
        let mut command = CommandBuilder::new(&spec.program);
        command.args(&spec.args);
        command.cwd(&spec.cwd);
        command.env_clear();
        for (key, value) in &spec.env {
            command.env(key, value);
        }
        let mut child = pair.slave.spawn_command(command).map_err(io_error)?;
        let slave = pair.slave;
        let pid = child
            .process_id()
            .ok_or_else(|| io_error("the child has no process id"))?;
        let mut reader = pair.master.try_clone_reader().map_err(io_error)?;
        let mut writer = pair.master.take_writer().map_err(io_error)?;

        let (events, receiver) = tokio::sync::mpsc::unbounded_channel();
        let reaped = Arc::new(AtomicBool::new(false));
        let drained = Arc::new(AtomicBool::new(false));

        let data = events.clone();
        let reader_done = drained.clone();
        std::thread::Builder::new()
            .name("terminal-reader".into())
            .spawn(move || {
                std::thread::sleep(delay);
                let mut buffer = vec![0u8; 64 * 1024];
                // Linux reports EIO on the master once the child is gone.
                while let Ok(read) = reader.read(&mut buffer) {
                    if read == 0 {
                        break;
                    }
                    // Read on when nobody listens: on macOS a program cannot exit before its
                    // output has been read.
                    let _ = data.send(PtyEvent::Data(buffer[..read].to_vec()));
                }
                reader_done.store(true, Ordering::SeqCst);
            })?;

        let exited = reaped.clone();
        std::thread::Builder::new()
            .name("terminal-waiter".into())
            .spawn(move || {
                let status = child.wait();
                // Held until now because macOS throws away what is unread shortly after the last
                // holder closes the PTY; while we hold it, the child's exit waits for the reader.
                // Without our copy the reader sees EOF.
                drop(slave);
                exited.store(true, Ordering::SeqCst);
                // Output the child wrote last is still in the PTY: give the reader a moment to
                // drain it (a background job may hold the PTY open for ever).
                for _ in 0..50 {
                    if drained.load(Ordering::SeqCst) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                let (code, signal) = match status {
                    Ok(status) => match status.signal() {
                        Some(name) => (0, signal_number(name)),
                        None => (status.exit_code() as i32, 0),
                    },
                    Err(_) => (1, 0),
                };
                let _ = events.send(PtyEvent::Exit { code, signal });
            })?;

        let (input, queue) = mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("terminal-writer".into())
            .spawn(move || {
                while let Ok(chunk) = queue.recv() {
                    if writer
                        .write_all(&chunk)
                        .and_then(|()| writer.flush())
                        .is_err()
                    {
                        break;
                    }
                }
            })?;

        Ok((
            Pty {
                master: Mutex::new(pair.master),
                input,
                pid,
                reaped,
                watched: None,
            },
            receiver,
        ))
    }

    /// [`Pty::spawn`], looked after and recorded by `processes` like a provider's process.
    pub fn spawn_supervised(
        spec: &SpawnSpec,
        processes: &Supervisor,
    ) -> std::io::Result<(Pty, UnboundedReceiver<PtyEvent>)> {
        let ((mut pty, events), watched) =
            processes.watch(OsStr::new(&spec.program), &spec.args, || {
                let spawned = Pty::spawn(spec)?;
                let pid = spawned.0.pid;
                Ok((spawned, pid))
            })?;
        pty.watched = Some(watched);
        Ok((pty, events))
    }

    pub fn pid(&self) -> u32 {
        self.pid
    }

    pub fn write(&self, bytes: Vec<u8>) {
        if !bytes.is_empty() {
            let _ = self.input.send(bytes);
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) -> std::io::Result<()> {
        self.master
            .lock()
            .unwrap()
            .resize(size(cols, rows))
            .map_err(io_error)
    }

    /// The process group in the foreground of the PTY: the shell itself, or a command it runs.
    pub fn foreground_group(&self) -> Option<u32> {
        let group = self.master.lock().unwrap().process_group_leader()?;
        u32::try_from(group).ok().filter(|group| *group > 0)
    }

    pub fn is_reaped(&self) -> bool {
        self.reaped.load(Ordering::SeqCst)
    }

    fn signal_group(&self, signal: i32) {
        if !self.is_reaped() {
            // The shell leads its own session and process group, so this reaches its jobs too.
            // SAFETY: kill(2) with a pid this struct spawned and has not reaped.
            unsafe { libc::kill(-(self.pid as i32), signal) };
        }
    }

    /// Starts to end the program and returns; its exit arrives as usual.
    pub fn end(&self) {
        match &self.watched {
            Some(watched) => watched.end(),
            None => {
                self.signal_group(libc::SIGHUP);
                self.signal_group(libc::SIGCONT);
            }
        }
    }

    /// Hangs the process group up now and kills it if it is still there after `grace`. A
    /// supervised program is ended by its supervisor, on that one's terms.
    pub fn terminate(self, grace: Duration) {
        self.end();
        let grace = match self.watched {
            Some(_) => SUPERVISED_END,
            None => grace,
        };
        if self.is_reaped() {
            return;
        }
        // The master stays open (inside `self`) until the child is gone.
        tokio::spawn(async move {
            let deadline = tokio::time::Instant::now() + grace;
            while !self.is_reaped() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            self.signal_group(libc::SIGKILL);
        });
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        // Dropping `watched` ends a supervised one.
        if self.watched.is_none() {
            self.signal_group(libc::SIGKILL);
        }
    }
}

fn size(cols: u16, rows: u16) -> PtySize {
    PtySize {
        rows,
        cols,
        pixel_width: 0,
        pixel_height: 0,
    }
}

/// portable-pty reports a signal by its `strsignal` text; T3 reports its number.
fn signal_number(name: &str) -> i32 {
    (1..32)
        .find(|signal| {
            // SAFETY: strsignal returns a static (or thread-local) NUL-terminated string.
            let text = unsafe { libc::strsignal(*signal) };
            !text.is_null()
                && unsafe { std::ffi::CStr::from_ptr(text) }
                    .to_str()
                    .is_ok_and(|text| text == name)
        })
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(script: &str) -> SpawnSpec {
        SpawnSpec {
            program: "/bin/sh".into(),
            args: vec!["-c".into(), script.into()],
            cwd: std::env::temp_dir(),
            env: vec![("TERM".into(), "xterm-256color".into())],
            cols: 80,
            rows: 24,
        }
    }

    async fn collect(mut events: UnboundedReceiver<PtyEvent>) -> (String, PtyEvent) {
        let mut output = Vec::new();
        loop {
            let event = tokio::time::timeout(Duration::from_secs(10), events.recv())
                .await
                .expect("pty event")
                .expect("channel open");
            match event {
                PtyEvent::Data(bytes) => output.extend(bytes),
                exit => return (String::from_utf8_lossy(&output).into_owned(), exit),
            }
        }
    }

    #[tokio::test]
    async fn output_precedes_the_exit_code() {
        let (_pty, events) = Pty::spawn(&spec("printf hi; exit 3")).unwrap();
        let (output, exit) = collect(events).await;
        assert_eq!(output, "hi");
        assert_eq!(exit, PtyEvent::Exit { code: 3, signal: 0 });
    }

    /// macOS throws away what is still unread 0.6s after the last holder of a PTY closed it.
    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn a_late_reader_still_gets_the_last_output() {
        let direct = SpawnSpec {
            program: "/usr/bin/printf".into(),
            args: vec!["hi".into()],
            ..spec("")
        };
        let (_pty, events) =
            Pty::spawn_reading_after(&direct, Duration::from_millis(1500)).unwrap();
        let (output, exit) = collect(events).await;
        assert_eq!(output, "hi");
        assert_eq!(exit, PtyEvent::Exit { code: 0, signal: 0 });
    }

    #[tokio::test]
    async fn input_and_resize_reach_the_child() {
        let (pty, events) = Pty::spawn(&spec("read line; stty size; echo got:$line")).unwrap();
        pty.resize(100, 30).unwrap();
        pty.write(b"hello\n".to_vec());
        let (output, exit) = collect(events).await;
        assert!(output.contains("30 100"), "{output:?}");
        assert!(output.contains("got:hello"), "{output:?}");
        assert_eq!(exit, PtyEvent::Exit { code: 0, signal: 0 });
    }

    #[tokio::test]
    async fn terminate_hangs_up_the_whole_process_group() {
        let (pty, events) = Pty::spawn(&spec("sleep 60 & wait")).unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
        pty.terminate(Duration::from_secs(1));
        let (_, exit) = collect(events).await;
        assert!(matches!(exit, PtyEvent::Exit { .. }));
    }
}
