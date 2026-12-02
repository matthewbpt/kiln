//! Child process in a PTY (portable-pty), with I/O on plain `std` threads.
//!
//! - **reader thread**: blocking reads from the master, sends
//!   [`Output::Data`]; on EOF it reaps the child and sends [`Output::Exited`]
//!   last, so every byte the program wrote arrives before the exit.
//! - **writer thread**: drains a queue of input chunks into the master, so a
//!   program that stops reading (full PTY buffer) can't block the UI thread.
//!
//! Output goes through an `async_channel`, which can be awaited from any
//! executor (GPUI, tokio) or read with `recv_blocking`.

use std::{
    io::{Read, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use portable_pty::{ChildKiller, CommandBuilder, MasterPty, PtySize, native_pty_system};

use crate::{Error, Result, Size, Theme};

/// What to run in a new terminal.
#[derive(Clone, Debug)]
pub struct SpawnOptions {
    /// Program to execute (looked up on `PATH`).
    pub program: String,
    /// Arguments.
    pub args: Vec<String>,
    /// Working directory; `None` inherits ours.
    pub cwd: Option<PathBuf>,
    /// Extra environment, applied over our own environment and the
    /// `TERM`/`TERMINFO`/`COLORTERM` defaults.
    pub env: Vec<(String, String)>,
    /// Initial grid size.
    pub size: Size,
    /// Colors.
    pub theme: Theme,
}

impl SpawnOptions {
    /// Run `program` with no arguments, 80×24, default theme.
    pub fn command(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            env: Vec::new(),
            size: Size { cols: 80, rows: 24 },
            theme: Theme::default(),
        }
    }

    /// The user's login shell (`$SHELL -l`, falling back to `/bin/sh`).
    pub fn login_shell() -> Self {
        let mut o = Self::command(std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()));
        o.args.push("-l".into());
        o
    }
}

/// A message from the PTY threads. Pass each to [`crate::Terminal::handle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Bytes the program wrote.
    Data(Vec<u8>),
    /// The program exited; always the last message.
    Exited(ExitStatus),
}

/// Receives [`Output`] from a spawned terminal.
pub type OutputReceiver = async_channel::Receiver<Output>;

/// How the child exited.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    /// Exit code (1 when killed by a signal).
    pub code: u32,
    /// Signal name, when killed by one.
    pub signal: Option<String>,
}

impl ExitStatus {
    /// Exited with code 0.
    pub fn success(&self) -> bool {
        self.code == 0 && self.signal.is_none()
    }
}

pub(crate) struct Pty {
    master: Box<dyn MasterPty + Send>,
    input: mpsc::Sender<Vec<u8>>,
    killer: Box<dyn ChildKiller + Send + Sync>,
    /// Set once the child is reaped, so drop never signals a recycled pid.
    reaped: Arc<AtomicBool>,
}

impl std::fmt::Debug for Pty {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pty").finish_non_exhaustive()
    }
}

fn pty_err(e: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> Error {
    Error::Pty(e.into())
}

impl Pty {
    pub(crate) fn spawn(opts: &SpawnOptions) -> Result<(Self, OutputReceiver)> {
        let pair = native_pty_system()
            .openpty(pty_size(opts.size, None))
            .map_err(pty_err)?;

        let mut cmd = CommandBuilder::new(&opts.program);
        cmd.args(&opts.args);
        if let Some(cwd) = &opts.cwd {
            cmd.cwd(cwd);
        }
        // Advertise Ghostty's terminfo entry (written to a cache dir by
        // ghostty-vt); fall back to xterm-256color.
        match ghostty_vt::terminfo::dir() {
            Ok(dir) => {
                cmd.env("TERMINFO", dir);
                cmd.env("TERM", "xterm-ghostty");
            }
            Err(_) => cmd.env("TERM", "xterm-256color"),
        }
        cmd.env("COLORTERM", "truecolor");
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }

        let mut child = pair.slave.spawn_command(cmd).map_err(pty_err)?;
        // Drop our slave handle so the reader sees EOF once the child exits.
        drop(pair.slave);
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(pty_err)?;
        let mut writer = pair.master.take_writer().map_err(pty_err)?;

        let reaped = Arc::new(AtomicBool::new(false));
        let reaped_flag = reaped.clone();
        let (tx, rx) = async_channel::unbounded();
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        // Linux reports EIO on the master once the child is gone.
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send_blocking(Output::Data(buf[..n].to_vec())).is_err() {
                                break;
                            }
                        }
                    }
                }
                let status = match child.wait() {
                    Ok(s) => ExitStatus {
                        code: s.exit_code(),
                        signal: s.signal().map(str::to_owned),
                    },
                    Err(_) => ExitStatus {
                        code: 1,
                        signal: None,
                    },
                };
                reaped_flag.store(true, Ordering::SeqCst);
                let _ = tx.send_blocking(Output::Exited(status));
            })
            .map_err(pty_err)?;

        let (input, queue) = mpsc::channel::<Vec<u8>>();
        std::thread::Builder::new()
            .name("pty-writer".into())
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
            })
            .map_err(pty_err)?;

        Ok((
            Self {
                master: pair.master,
                input,
                killer,
                reaped,
            },
            rx,
        ))
    }

    pub(crate) fn write(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            let _ = self.input.send(bytes.to_vec());
        }
    }

    pub(crate) fn resize(&self, size: Size, cell_px: Option<(u32, u32)>) {
        let _ = self.master.resize(pty_size(size, cell_px));
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        if !self.reaped.load(Ordering::SeqCst) {
            let _ = self.killer.kill();
        }
    }
}

fn pty_size(size: Size, cell_px: Option<(u32, u32)>) -> PtySize {
    let (cw, ch) = cell_px.unwrap_or((0, 0));
    PtySize {
        rows: size.rows,
        cols: size.cols,
        pixel_width: u16::try_from(cw * u32::from(size.cols)).unwrap_or(u16::MAX),
        pixel_height: u16::try_from(ch * u32::from(size.rows)).unwrap_or(u16::MAX),
    }
}
