//! PTY process management via `portable-pty`.
//!
//! The PTY reader is a blocking `std::io::Read`, so it runs on a dedicated OS
//! thread and forwards chunks over an `async_channel`. The GPUI side awaits the
//! channel from a foreground task (see `terminal_view.rs`), which is the
//! bridge between "any thread" I/O and GPUI's main-thread-only entities.

use std::io::{Read, Write};

use anyhow::{Context as _, Result};
use portable_pty::{CommandBuilder, MasterPty, PtySize, native_pty_system};

pub struct Pty {
    master: Box<dyn MasterPty + Send>,
    writer: Box<dyn Write + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
}

pub enum PtyOutput {
    Data(Vec<u8>),
    Exited,
}

impl Pty {
    /// Spawn `$SHELL` (login, interactive) in a new PTY of the given size.
    pub fn spawn(cols: u16, rows: u16) -> Result<(Self, async_channel::Receiver<PtyOutput>)> {
        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows,
                cols,
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("openpty")?;

        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into());
        let mut cmd = CommandBuilder::new(&shell);
        cmd.arg("-l");
        if let Ok(home) = std::env::var("HOME") {
            cmd.cwd(home);
        }
        // Advertise Ghostty's own terminfo entry. ghostty-vt ships the compiled
        // `xterm-ghostty` database and writes it to a cache dir on first use;
        // fall back to xterm-256color if that fails.
        match ghostty_vt::terminfo::dir() {
            Ok(dir) => {
                cmd.env("TERMINFO", dir);
                cmd.env("TERM", "xterm-ghostty");
            }
            Err(_) => cmd.env("TERM", "xterm-256color"),
        }
        cmd.env("COLORTERM", "truecolor");
        cmd.env("TERM_PROGRAM", "t3-rust-spike");

        let child = pair.slave.spawn_command(cmd).context("spawn shell")?;
        // Drop the slave so the reader sees EOF when the child exits.
        drop(pair.slave);

        let mut reader = pair.master.try_clone_reader().context("clone reader")?;
        let writer = pair.master.take_writer().context("take writer")?;

        let (tx, rx) = async_channel::unbounded();
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if tx.send_blocking(PtyOutput::Data(buf[..n].to_vec())).is_err() {
                                return;
                            }
                        }
                    }
                }
                let _ = tx.send_blocking(PtyOutput::Exited);
            })?;

        Ok((
            Self {
                master: pair.master,
                writer,
                child,
            },
            rx,
        ))
    }

    pub fn write(&mut self, bytes: &[u8]) {
        // Small, infrequent writes (keystrokes, query replies): writing inline
        // on the main thread is fine for the spike. A real client should hand
        // large pastes to a writer thread so a full PTY buffer can't block UI.
        let _ = self.writer.write_all(bytes);
        let _ = self.writer.flush();
    }

    pub fn resize(&self, cols: u16, rows: u16, px_w: u16, px_h: u16) {
        let _ = self.master.resize(PtySize {
            rows,
            cols,
            pixel_width: px_w,
            pixel_height: px_h,
        });
    }
}

impl Drop for Pty {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
