//! Whether the user is logged in at the console, with its screen unlocked, according to IOKit.
//!
//! The kernel keeps the console's login sessions, as `loginwindow` reports them, in the
//! IORegistry's `IOConsoleUsers`, and notifies `IOConsoleSecurityInterest` subscribers when they
//! change. Unlike the notifications of the user's own login session, like
//! `com.apple.screenIsUnlocked`, these reach a launchd daemon outside that session, too.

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
    sessions.iter().any(|session| {
        session.uid == uid && session.on_console && session.login_done && !session.screen_locked
    })
}

/// Reads the sessions from the value of `IOConsoleUsers`, skipping any without a user.
#[cfg(target_os = "macos")]
fn sessions(console_users: &core_foundation::base::CFType) -> Result<Vec<Session>, String> {
    use core_foundation::array::CFArray;
    use core_foundation::base::{CFType, TCFType};
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;

    fn get(session: &CFDictionary, key: &'static str) -> Option<CFType> {
        let key = CFString::from_static_string(key);
        let value = session.find(key.as_CFTypeRef())?;
        // SAFETY: The values of a CFDictionary from IOKit are CF objects, borrowed from it.
        Some(unsafe { CFType::wrap_under_get_rule(*value) })
    }
    fn flag(session: &CFDictionary, key: &'static str) -> bool {
        get(session, key)
            .and_then(|value| value.downcast::<CFBoolean>())
            .is_some_and(bool::from)
    }

    let console_users = console_users
        .downcast::<CFArray>()
        .ok_or("IOConsoleUsers isn't an array")?;
    Ok(console_users
        .iter()
        .filter_map(|session| {
            // SAFETY: The elements of a CFArray from IOKit are CF objects, borrowed from it.
            let session = unsafe { CFType::wrap_under_get_rule(*session) };
            let session = session.downcast::<CFDictionary>()?;
            let uid = get(&session, "kCGSSessionUserIDKey")?
                .downcast::<CFNumber>()?
                .to_i64()?;
            Some(Session {
                uid: u32::try_from(uid).ok()?,
                on_console: flag(&session, "kCGSSessionOnConsoleKey"),
                login_done: flag(&session, "kCGSessionLoginDoneKey"),
                screen_locked: flag(&session, "CGSSessionScreenIsLocked"),
            })
        })
        .collect())
}

#[cfg(target_os = "macos")]
mod iokit {
    use std::ffi::{c_char, c_void};

    use core_foundation::base::{CFAllocatorRef, CFTypeRef};
    use core_foundation::dictionary::CFMutableDictionaryRef;
    use core_foundation::runloop::CFRunLoopSourceRef;
    use core_foundation::string::CFStringRef;

    pub type IoObject = u32;
    pub type KernReturn = i32;
    pub type NotificationPort = *mut c_void;
    pub type InterestCallback = extern "C" fn(
        refcon: *mut c_void,
        service: IoObject,
        message_type: u32,
        message_argument: *mut c_void,
    );

    /// `kIOMainPortDefault`.
    pub const MAIN_PORT_DEFAULT: u32 = 0;
    /// `kIOMessageConsoleSecurityChange`.
    pub const MESSAGE_CONSOLE_SECURITY_CHANGE: u32 = 0xe000_0128;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        pub fn IORegistryGetRootEntry(main_port: u32) -> IoObject;
        pub fn IORegistryEntryCreateCFProperty(
            entry: IoObject,
            key: CFStringRef,
            allocator: CFAllocatorRef,
            options: u32,
        ) -> CFTypeRef;
        pub fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
        pub fn IOServiceGetMatchingService(
            main_port: u32,
            matching: CFMutableDictionaryRef,
        ) -> IoObject;
        pub fn IONotificationPortCreate(main_port: u32) -> NotificationPort;
        pub fn IONotificationPortGetRunLoopSource(port: NotificationPort) -> CFRunLoopSourceRef;
        pub fn IOServiceAddInterestNotification(
            port: NotificationPort,
            service: IoObject,
            interest_type: *const c_char,
            callback: InterestCallback,
            refcon: *mut c_void,
            notification: *mut IoObject,
        ) -> KernReturn;
        pub fn IOObjectRelease(object: IoObject) -> KernReturn;
    }
}

/// Whether the current user is logged in at the console, with its screen unlocked.
#[cfg(target_os = "macos")]
pub fn current() -> Result<bool, String> {
    use core_foundation::base::{CFType, TCFType, kCFAllocatorDefault};
    use core_foundation::string::CFString;

    // SAFETY: Takes no pointers, and returns an object (or null) that we release below.
    let root = unsafe { iokit::IORegistryGetRootEntry(iokit::MAIN_PORT_DEFAULT) };
    if root == 0 {
        return Err("IORegistryGetRootEntry failed".to_owned());
    }
    let key = CFString::from_static_string("IOConsoleUsers");
    // SAFETY: `root` and `key` are valid, and the result is a new reference (or null), which
    // `CFType` releases.
    let console_users = unsafe {
        let console_users = iokit::IORegistryEntryCreateCFProperty(
            root,
            key.as_concrete_TypeRef(),
            kCFAllocatorDefault,
            0,
        );
        iokit::IOObjectRelease(root);
        console_users
    };
    if console_users.is_null() {
        // Until `loginwindow` first reports the console's sessions, there are none.
        return Ok(false);
    }
    // SAFETY: `console_users` is a non-null reference that we own.
    let console_users = unsafe { CFType::wrap_under_create_rule(console_users) };
    // SAFETY: Takes no arguments and can't fail.
    let uid = unsafe { libc::getuid() };
    Ok(is_active(&sessions(&console_users)?, uid))
}

/// Calls `on_change` with whether the current user is logged in at the console, with its screen
/// unlocked, now, and again, from the current thread's run loop, each time the console changes.
///
/// The console changes when users log in or out, switch between their sessions, or lock or unlock
/// their screens, but also for other reasons, so `on_change` may be told the same thing again.
/// Fails if it can't subscribe to IOKit's notifications.
#[cfg(target_os = "macos")]
pub fn subscribe(on_change: impl FnMut(Result<bool, String>) + 'static) -> Result<(), String> {
    use std::ffi::c_void;

    use core_foundation::base::TCFType;
    use core_foundation::runloop::CFRunLoopSource;

    use crate::run_loop;

    type OnChange = Box<dyn FnMut(Result<bool, String>)>;

    extern "C" fn changed(
        context: *mut c_void,
        _service: iokit::IoObject,
        message_type: u32,
        _message_argument: *mut c_void,
    ) {
        if message_type == iokit::MESSAGE_CONSOLE_SECURITY_CHANGE {
            // SAFETY: `context` is the leaked `OnChange` below, and this runs on the thread that
            // created it, from its run loop, so nothing else is using it.
            let on_change = unsafe { &mut *context.cast::<OnChange>() };
            on_change(current());
        }
    }

    // The kernel notifies the root of the IOService plane, the platform expert device.
    // SAFETY: The name is a C string, and the matching dictionary it returns is consumed by
    // `IOServiceGetMatchingService`, whose result (or null) we release below.
    let platform = unsafe {
        iokit::IOServiceGetMatchingService(
            iokit::MAIN_PORT_DEFAULT,
            iokit::IOServiceMatching(c"IOPlatformExpertDevice".as_ptr()),
        )
    };
    if platform == 0 {
        return Err("couldn't find the IOPlatformExpertDevice".to_owned());
    }
    // SAFETY: Takes no pointers. Returns a port (or null) that's leaked, as the notifications
    // never stop.
    let port = unsafe { iokit::IONotificationPortCreate(iokit::MAIN_PORT_DEFAULT) };
    if port.is_null() {
        // SAFETY: `platform` is an object that we own.
        unsafe { iokit::IOObjectRelease(platform) };
        return Err("IONotificationPortCreate failed".to_owned());
    }
    // Leaked, as the notifications never stop.
    let context: *mut OnChange = Box::into_raw(Box::new(Box::new(on_change)));
    let mut notification = 0;
    // SAFETY: `port` and `platform` are valid, the interest type is a C string, `changed` handles
    // `context`, which lives forever, and `notification` is written to. The notification object
    // is leaked, as the notifications never stop.
    let result = unsafe {
        let result = iokit::IOServiceAddInterestNotification(
            port,
            platform,
            c"IOConsoleSecurityInterest".as_ptr(),
            changed,
            context.cast(),
            &mut notification,
        );
        iokit::IOObjectRelease(platform);
        result
    };
    if result != 0 {
        return Err(format!(
            "IOServiceAddInterestNotification failed: {result:#x}"
        ));
    }
    // SAFETY: `port` is valid, and owns the source it returns, which `CFRunLoopSource` retains.
    let source = unsafe {
        CFRunLoopSource::wrap_under_get_rule(iokit::IONotificationPortGetRunLoopSource(port))
    };
    run_loop::add(&source);

    // Having subscribed, any later change will be reported, too.
    // SAFETY: As in `changed`, nothing else is using `context` yet.
    unsafe { (*context)(current()) };
    Ok(())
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
