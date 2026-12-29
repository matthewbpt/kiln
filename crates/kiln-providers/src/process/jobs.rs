//! The jobs of an interactive shell.

use super::os::{self, Proc};

/// The processes that ran at one moment.
pub struct Processes(Vec<Proc>);

impl Processes {
    pub fn now() -> Processes {
        Processes(os::all())
    }

    /// The jobs of the shell `shell`, running or stopped, by the name of their program: its own
    /// children, each in a process group of its own, in its session. What the shell's startup
    /// files leave running is none of these: a helper such as gitstatusd has been let go of by the
    /// process that started it, and one with a terminal of its own has its own session.
    ///
    /// `foreground` is the process group in the foreground of the terminal, which is left out.
    pub fn jobs_of(&self, shell: u32, foreground: Option<u32>) -> Vec<String> {
        let shell = shell as i32;
        let foreground = foreground.map(|group| group as i32);
        let mut groups = Vec::new();
        let mut names = Vec::new();
        for process in &self.0 {
            let job = process.parent == shell
                && process.group != shell
                && Some(process.group) != foreground
                // SAFETY: a plain syscall, which fails when the process has ended meanwhile.
                && unsafe { libc::getsid(process.pid) } == shell;
            // A pipeline is one job.
            if job && !groups.contains(&process.group) {
                groups.push(process.group);
                names.push(name(process.pid));
            }
        }
        names
    }
}

fn name(pid: i32) -> String {
    let argument = || {
        let first = os::arguments(pid)?.into_iter().next()?;
        Some(String::from_utf8_lossy(&first).into_owned())
    };
    // Another user's program doesn't tell its path.
    let program = os::executable(pid).or_else(argument).unwrap_or_default();
    match program.rsplit('/').next() {
        Some(name) if !name.is_empty() => name.to_owned(),
        _ => "a background job".to_owned(),
    }
}
