//! Whether the user is logged in at the console, with its screen unlocked, according to IOKit.

/// A login session, as listed in the IORegistry's `IOConsoleUsers`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    /// Whose session it is.
    pub uid: u32,
    /// Whether it's the session on the console, rather than one switched away from.
    pub on_console: bool,
    /// Whether logging in to it has finished.
    pub login_done: bool,
    /// Whether its screen is locked.
    pub screen_locked: bool,
}

/// Whether `uid` is logged in at the console, with its screen unlocked, according to `sessions`.
pub fn is_active(sessions: &[Session], uid: u32) -> bool {
    let _ = (sessions, uid);
    todo!()
}

/// Reads the sessions from the value of `IOConsoleUsers`, skipping any without a user.
#[cfg(target_os = "macos")]
fn sessions(console_users: &core_foundation::base::CFType) -> Result<Vec<Session>, String> {
    let _ = console_users;
    todo!()
}

/// Whether the current user is logged in at the console, with its screen unlocked.
#[cfg(target_os = "macos")]
pub fn current() -> Result<bool, String> {
    todo!()
}

/// Calls `on_change` with whether the current user is logged in at the console, with its screen
/// unlocked, now, and again, from the current thread's run loop, each time the console changes.
///
/// The console changes when users log in or out, switch between their sessions, or lock or unlock
/// their screens, but also for other reasons, so `on_change` may be told the same thing again.
/// Fails if it can't subscribe to IOKit's notifications.
#[cfg(target_os = "macos")]
pub fn subscribe(on_change: impl FnMut(Result<bool, String>) + 'static) -> Result<(), String> {
    let _ = on_change;
    todo!()
}

/// Calls `on_change` with whether the current user is logged in at the console, with its screen
/// unlocked, now, and again each time the console changes.
#[cfg(not(target_os = "macos"))]
pub fn subscribe(on_change: impl FnMut(Result<bool, String>) + 'static) -> Result<(), String> {
    let _ = on_change;
    Err("watching the console is only supported on macOS".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    const UID: u32 = 501;

    fn active(uid: u32) -> Session {
        Session {
            uid,
            on_console: true,
            login_done: true,
            screen_locked: false,
        }
    }

    #[test]
    fn is_active_when_logged_in_on_the_console_and_unlocked() {
        assert!(is_active(&[active(UID)], UID));
        assert!(is_active(&[active(502), active(UID)], UID));
    }

    #[test]
    fn is_not_active_when_not_logged_in() {
        assert!(!is_active(&[], UID));
        assert!(!is_active(&[active(502)], UID));
        let logging_in = Session {
            login_done: false,
            ..active(UID)
        };
        assert!(!is_active(&[logging_in], UID));
    }

    #[test]
    fn is_not_active_when_switched_away_from() {
        let switched_away = Session {
            on_console: false,
            ..active(UID)
        };
        assert!(!is_active(&[switched_away, active(502)], UID));
    }

    #[test]
    fn is_not_active_when_locked() {
        let locked = Session {
            screen_locked: true,
            ..active(UID)
        };
        assert!(!is_active(&[locked], UID));
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn reads_sessions_from_console_users() {
        use core_foundation::array::CFArray;
        use core_foundation::base::{CFType, TCFType};
        use core_foundation::boolean::CFBoolean;
        use core_foundation::dictionary::CFDictionary;
        use core_foundation::number::CFNumber;
        use core_foundation::string::CFString;

        fn session(pairs: &[(&'static str, CFType)]) -> CFType {
            let pairs: Vec<_> = pairs
                .iter()
                .map(|(key, value)| (CFString::from_static_string(key), value.clone()))
                .collect();
            CFDictionary::from_CFType_pairs(&pairs).as_CFType()
        }
        let yes = || CFBoolean::true_value().as_CFType();
        let no = || CFBoolean::false_value().as_CFType();
        let uid = |uid: i32| CFNumber::from(uid).as_CFType();

        let console_users = CFArray::from_CFTypes(&[
            // As it looks while logged in, with the screen locked.
            session(&[
                ("kCGSSessionUserIDKey", uid(501)),
                ("kCGSSessionOnConsoleKey", yes()),
                ("kCGSessionLoginDoneKey", yes()),
                ("CGSSessionScreenIsLocked", yes()),
                ("kCGSSessionUserNameKey", CFString::new("alice").as_CFType()),
            ]),
            // While unlocked, `CGSSessionScreenIsLocked` is absent.
            session(&[
                ("kCGSSessionUserIDKey", uid(502)),
                ("kCGSSessionOnConsoleKey", no()),
                ("kCGSessionLoginDoneKey", yes()),
            ]),
            // Without a user, as while logging in.
            session(&[("kCGSSessionOnConsoleKey", yes())]),
            // With values of the wrong types.
            session(&[
                ("kCGSSessionUserIDKey", uid(503)),
                ("kCGSSessionOnConsoleKey", uid(1)),
            ]),
        ]);

        assert_eq!(
            sessions(&console_users.as_CFType()),
            Ok(vec![
                Session {
                    uid: 501,
                    on_console: true,
                    login_done: true,
                    screen_locked: true,
                },
                Session {
                    uid: 502,
                    on_console: false,
                    login_done: true,
                    screen_locked: false,
                },
                Session {
                    uid: 503,
                    on_console: false,
                    login_done: false,
                    screen_locked: false,
                },
            ])
        );
        assert!(sessions(&yes()).is_err());
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn reads_the_current_console() {
        current().unwrap();
    }

    #[test]
    #[cfg(target_os = "macos")]
    fn subscribe_starts_with_the_current_console() {
        let (sender, receiver) = std::sync::mpsc::channel();
        // Never returns, so leave it running.
        std::thread::spawn(move || {
            subscribe(move |active| {
                let _ = sender.send(active);
            })
            .unwrap();
            crate::run_loop::run()
        });

        let first = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        assert_eq!(first, current());
    }
}
