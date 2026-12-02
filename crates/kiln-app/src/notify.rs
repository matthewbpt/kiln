//! Delivery of desktop notifications and alert sounds: the platform seam under
//! [`crate::model::notifications`], which decides *what* to tell the user.
//!
//! - Linux: the freedesktop notifications spec over D-Bus (`notify-rust`); a click on the
//!   notification calls back, so the app can focus itself and open the thread. Sounds go through
//!   `canberra-gtk-play`, when installed.
//! - macOS: `osascript` (`display notification`) and `afplay`. Notifications from `osascript`
//!   cannot report a click; `UNUserNotificationCenter` can, but needs a signed app bundle.
//! - Tests: [`FakeDelivery`] records what would have been shown.

use std::cell::RefCell;
use std::rc::Rc;

use crate::model::notifications::Sound;

/// A system notification: T3 shows the reason as the title and the thread's title as the body.
/// Sound is a separate setting, played through [`Delivery::play`], so a notification carries none.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desktop {
    pub title: String,
    pub body: String,
}

/// Called when the user clicks the notification (from any thread).
pub type Clicked = Box<dyn FnOnce() + Send>;

pub trait Delivery {
    /// Shows `notification`; `clicked` runs if the user clicks it and the platform can tell.
    fn show(&self, notification: Desktop, clicked: Clicked);
    /// Plays an alert sound.
    fn play(&self, sound: Sound);
}

/// Delivers nothing (the default until a platform delivery is installed).
pub struct NullDelivery;

impl Delivery for NullDelivery {
    fn show(&self, _: Desktop, _: Clicked) {}
    fn play(&self, _: Sound) {}
}

/// Records what it was asked to show and play, and lets a test click what it showed.
#[derive(Default)]
pub struct FakeDelivery {
    shown: RefCell<Vec<Desktop>>,
    clicks: RefCell<Vec<Option<Clicked>>>,
    played: RefCell<Vec<Sound>>,
}

impl FakeDelivery {
    pub fn new() -> Rc<Self> {
        Rc::new(Self::default())
    }

    pub fn shown(&self) -> Vec<Desktop> {
        self.shown.borrow().clone()
    }

    pub fn played(&self) -> Vec<Sound> {
        self.played.borrow().clone()
    }

    /// Clicks the notification shown at `index`, once.
    pub fn click(&self, index: usize) {
        let clicked = self
            .clicks
            .borrow_mut()
            .get_mut(index)
            .and_then(Option::take);
        if let Some(clicked) = clicked {
            clicked();
        }
    }
}

impl Delivery for FakeDelivery {
    fn show(&self, notification: Desktop, clicked: Clicked) {
        self.shown.borrow_mut().push(notification);
        self.clicks.borrow_mut().push(Some(clicked));
    }

    fn play(&self, sound: Sound) {
        self.played.borrow_mut().push(sound);
    }
}

/// The delivery for this OS.
pub fn platform() -> Rc<dyn Delivery> {
    #[cfg(target_os = "macos")]
    return Rc::new(mac::Osascript);
    #[cfg(target_os = "linux")]
    return Rc::new(linux::Freedesktop);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return Rc::new(NullDelivery);
}

/// Runs a helper program without waiting for it or failing the app if it is missing.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn spawn_quiet(command: &mut std::process::Command) {
    use std::process::Stdio;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match child {
        // Reap it off-thread so it does not linger as a zombie.
        Ok(mut child) => {
            std::thread::spawn(move || {
                let _ = child.wait();
            });
        }
        Err(error) => tracing::debug!("notification helper not started: {error}"),
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use std::process::Command;

    use super::{Clicked, Delivery, Desktop, Sound, spawn_quiet};

    pub struct Osascript;

    /// The AppleScript that shows a notification. Title and body are passed as arguments, never
    /// spliced into the script, so any text is safe.
    pub(super) fn script() -> [&'static str; 6] {
        [
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
        ]
    }

    pub(super) fn sound_file(sound: Sound) -> &'static str {
        match sound {
            Sound::Completion => "/System/Library/Sounds/Glass.aiff",
            Sound::Input => "/System/Library/Sounds/Ping.aiff",
        }
    }

    impl Delivery for Osascript {
        fn show(&self, notification: Desktop, _clicked: Clicked) {
            spawn_quiet(
                Command::new("osascript")
                    .args(script())
                    .arg("--")
                    .arg(&notification.title)
                    .arg(&notification.body),
            );
        }

        fn play(&self, sound: Sound) {
            spawn_quiet(Command::new("afplay").arg(sound_file(sound)));
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::Command;

    use super::{Clicked, Delivery, Desktop, Sound, spawn_quiet};

    pub struct Freedesktop;

    impl Delivery for Freedesktop {
        fn show(&self, notification: Desktop, clicked: Clicked) {
            // `show` and the wait for the user's action both block: keep them off the UI thread.
            std::thread::spawn(move || {
                let shown = notify_rust::Notification::new()
                    .appname("Kiln")
                    .summary(&notification.title)
                    .body(&notification.body)
                    .action("default", "Open thread")
                    .show();
                match shown {
                    // "__closed" is the notification going away; anything else is the user.
                    Ok(handle) => handle.wait_for_action(|action| {
                        if action != "__closed" {
                            clicked();
                        }
                    }),
                    Err(error) => tracing::debug!("showing a notification: {error}"),
                }
            });
        }

        fn play(&self, sound: Sound) {
            let id = match sound {
                Sound::Completion => "complete",
                Sound::Input => "message-new-instant",
            };
            spawn_quiet(Command::new("canberra-gtk-play").args(["-i", id]));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;

    #[test]
    fn the_fake_records_what_it_shows_and_plays_and_clicks_once() {
        let fake = FakeDelivery::new();
        let hit = Arc::new(AtomicBool::new(false));
        let flag = hit.clone();
        fake.show(
            Desktop {
                title: "Approval needed".into(),
                body: "Fix the build".into(),
            },
            Box::new(move || flag.store(true, Ordering::SeqCst)),
        );
        fake.play(Sound::Input);
        assert_eq!(fake.shown()[0].body, "Fix the build");
        assert_eq!(fake.played(), [Sound::Input]);
        assert!(!hit.load(Ordering::SeqCst));
        fake.click(0);
        assert!(hit.load(Ordering::SeqCst));
        hit.store(false, Ordering::SeqCst);
        fake.click(0);
        assert!(
            !hit.load(Ordering::SeqCst),
            "a notification is clicked once"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_mac_script_takes_text_as_arguments_and_each_sound_has_a_file() {
        let script = mac::script().join(" ");
        assert!(script.contains("item 1 of argv") && script.contains("item 2 of argv"));
        for sound in [Sound::Completion, Sound::Input] {
            assert!(std::path::Path::new(mac::sound_file(sound)).exists());
        }
    }
}
