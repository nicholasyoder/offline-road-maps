//! The light or dark look the desktop asks for.
//!
//! On Windows (and macOS) the window system reports it and egui passes it on
//! (`Context::system_theme`), including when it changes. winit 0.30 reports nothing on Linux,
//! so there it is read from the desktop's settings portal (`org.freedesktop.appearance`
//! `color-scheme`, which GNOME, KDE and others set), or GNOME's own setting where there is no
//! portal. Both are read with the tools a desktop with them already has (`gdbus`,
//! `gsettings`), so the app links no D-Bus library. They are run every few seconds, but only
//! while the theme setting follows the system and the app has the keyboard: a window left in
//! the background, or one with a theme of its own, starts no programs.

use eframe::egui;

/// The system's choice, kept up to date.
pub struct Watch {
    #[cfg(target_os = "linux")]
    shared: std::sync::Arc<linux::Shared>,
}

impl Watch {
    /// Starts watching; `ctx` is woken when the choice changes. Nothing is read until
    /// [`Self::follow`] says the setting needs it.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    pub fn start(ctx: &egui::Context) -> Self {
        #[cfg(target_os = "linux")]
        {
            let shared = std::sync::Arc::new(linux::Shared::default());
            let (watched, ctx) = (shared.clone(), ctx.clone());
            // A failed spawn leaves the choice unknown, which is light.
            let _ = std::thread::Builder::new()
                .name("system-theme".into())
                .spawn(move || {
                    let mut tool = 0;
                    let read = || {
                        let (now, used) = linux::read(tool);
                        tool = used;
                        (now, used != linux::NONE)
                    };
                    linux::watch(&watched, linux::POLL, read, || ctx.request_repaint());
                });
            Self { shared }
        }
        #[cfg(not(target_os = "linux"))]
        Self {}
    }

    /// Whether the theme setting follows the system (`wanted`), and whether one of the app's
    /// windows has the keyboard. Called each frame.
    #[cfg_attr(not(target_os = "linux"), allow(unused_variables))]
    pub fn follow(&self, wanted: bool, focused: bool) {
        #[cfg(target_os = "linux")]
        self.shared.follow(wanted, focused);
    }

    /// What the system asks for, if it says.
    pub fn get(&self, ctx: &egui::Context) -> Option<egui::Theme> {
        #[cfg(target_os = "linux")]
        if let Some(t) = linux::decode(self.shared.seen.load(std::sync::atomic::Ordering::Relaxed))
        {
            return Some(t);
        }
        ctx.system_theme()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::process::{Command, Stdio};
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::sync::{Condvar, Mutex, PoisonError};
    use std::time::Duration;

    use eframe::egui::Theme;

    pub const UNKNOWN: u8 = 0;
    const LIGHT: u8 = 1;
    const DARK: u8 = 2;
    pub const POLL: Duration = Duration::from_secs(3);

    pub fn decode(v: u8) -> Option<Theme> {
        match v {
            LIGHT => Some(Theme::Light),
            DARK => Some(Theme::Dark),
            _ => None,
        }
    }

    /// What the UI and the watching thread share.
    #[derive(Default)]
    pub struct Shared {
        /// The system's choice, as last read.
        pub seen: AtomicU8,
        asked: Mutex<Asked>,
        wake: Condvar,
    }

    #[derive(Clone, Copy, Default, PartialEq)]
    struct Asked {
        wanted: bool,
        focused: bool,
        /// To be read once whether or not the app has the keyboard: the setting was just
        /// chosen, or the keyboard just came back.
        now: bool,
    }

    impl Shared {
        pub fn follow(&self, wanted: bool, focused: bool) {
            let mut a = self.asked.lock().unwrap_or_else(PoisonError::into_inner);
            if (a.wanted, a.focused) == (wanted, focused) {
                return;
            }
            a.now = wanted && (a.now || !a.wanted || (focused && !a.focused));
            (a.wanted, a.focused) = (wanted, focused);
            self.wake.notify_one();
        }
    }

    /// Reads the choice with `read` (which says whether a tool answered) every `poll` while
    /// it is wanted, for ever; `changed` is called when it is another.
    pub fn watch(
        s: &Shared,
        poll: Duration,
        mut read: impl FnMut() -> (u8, bool),
        changed: impl Fn(),
    ) {
        loop {
            let asked = s.asked.lock().unwrap_or_else(PoisonError::into_inner);
            let idle = |a: &mut Asked| !(a.now || a.wanted && a.focused);
            let mut asked = s
                .wake
                .wait_while(asked, idle)
                .unwrap_or_else(PoisonError::into_inner);
            asked.now = false;
            drop(asked);
            let (now, answered) = read();
            if s.seen.swap(now, Ordering::Relaxed) != now {
                changed();
            }
            // No tool answers (none installed, or no session bus): look again now and then.
            let wait = if answered { poll } else { poll * 10 };
            let asked = s.asked.lock().unwrap_or_else(PoisonError::into_inner);
            drop(s.wake.wait_timeout_while(asked, wait, |a| !a.now));
        }
    }

    const PORTAL: u8 = 1;
    const GSETTINGS: u8 = 2;
    pub const NONE: u8 = 3;

    /// The choice, and the tool that gave it (tried first next time).
    pub fn read(first: u8) -> (u8, u8) {
        let order = if first == GSETTINGS {
            [GSETTINGS, PORTAL]
        } else {
            [PORTAL, GSETTINGS]
        };
        for tool in order {
            let out = match tool {
                PORTAL => run(
                    "gdbus",
                    &[
                        "call",
                        "--session",
                        "--dest",
                        "org.freedesktop.portal.Desktop",
                        "--object-path",
                        "/org/freedesktop/portal/desktop",
                        "--method",
                        "org.freedesktop.portal.Settings.Read",
                        "org.freedesktop.appearance",
                        "color-scheme",
                    ],
                )
                .map(|t| parse_portal(&t)),
                _ => run(
                    "gsettings",
                    &["get", "org.gnome.desktop.interface", "color-scheme"],
                )
                .map(|t| parse_gsettings(&t)),
            };
            // A tool that ran but has no preference (0, 'default') does not settle it.
            if let Some(v @ (LIGHT | DARK)) = out {
                return (v, tool);
            }
        }
        (UNKNOWN, NONE)
    }

    fn run(program: &str, args: &[&str]) -> Option<String> {
        let out = Command::new(program)
            .args(args)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
            .ok()?;
        out.status
            .success()
            .then(|| String::from_utf8_lossy(&out.stdout).into_owned())
    }

    /// `(<<uint32 1>>,)`: 1 is dark, 2 is light, 0 no preference.
    pub fn parse_portal(text: &str) -> u8 {
        let digit = text
            .split("uint32")
            .nth(1)
            .and_then(|t| t.trim_start().chars().next());
        match digit {
            Some('1') => DARK,
            Some('2') => LIGHT,
            _ => UNKNOWN,
        }
    }

    /// `'prefer-dark'`, `'prefer-light'` or `'default'`.
    pub fn parse_gsettings(text: &str) -> u8 {
        if text.contains("prefer-dark") {
            DARK
        } else if text.contains("prefer-light") {
            LIGHT
        } else {
            UNKNOWN
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn reads_what_the_tools_print() {
            assert_eq!(parse_portal("(<<uint32 1>>,)\n"), DARK);
            assert_eq!(parse_portal("(<<uint32 2>>,)\n"), LIGHT);
            assert_eq!(parse_portal("(<<uint32 0>>,)\n"), UNKNOWN);
            assert_eq!(parse_portal("garbage"), UNKNOWN);
            assert_eq!(parse_gsettings("'prefer-dark'\n"), DARK);
            assert_eq!(parse_gsettings("'prefer-light'\n"), LIGHT);
            assert_eq!(parse_gsettings("'default'\n"), UNKNOWN);
        }

        #[test]
        fn reads_only_while_it_is_wanted_and_the_app_has_the_keyboard() {
            use std::sync::Arc;
            use std::sync::atomic::AtomicUsize;
            let (s, reads) = (Arc::new(Shared::default()), Arc::new(AtomicUsize::new(0)));
            let (shared, count) = (s.clone(), reads.clone());
            // The thread ends with the tests.
            std::thread::spawn(move || {
                let read = || {
                    count.fetch_add(1, Ordering::SeqCst);
                    (DARK, true)
                };
                watch(&shared, Duration::from_millis(5), read, || {});
            });
            let reads = || reads.load(Ordering::SeqCst);
            let settle = || std::thread::sleep(Duration::from_millis(100));
            let until = |n: usize| {
                for _ in 0..2000 {
                    if reads() >= n {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                panic!("{} reads, not {n}", reads());
            };
            // A theme of its own: never.
            s.follow(false, true);
            settle();
            assert_eq!(reads(), 0);
            // Chosen in the background: once.
            s.follow(false, false);
            s.follow(true, false);
            until(1);
            settle();
            assert_eq!(reads(), 1);
            assert_eq!(s.seen.load(Ordering::Relaxed), DARK);
            // With the keyboard: again and again, until it goes.
            s.follow(true, true);
            until(5);
            s.follow(true, false);
            settle();
            let n = reads();
            settle();
            assert_eq!(reads(), n);
        }
    }
}
