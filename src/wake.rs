//! Noticing the computer wake from sleep, through IOKit's system power notifications.

/// Calls `on_wake`, from the current thread's run loop, each time the computer wakes from sleep.
///
/// Only full wakes are reported, not "dark wakes", like Power Nap's, that leave the display off.
/// A dark wake that becomes a full one, as when the lid is opened, is reported when it does.
/// Fails if it can't subscribe to IOKit's notifications.
#[cfg(target_os = "macos")]
pub fn subscribe(on_wake: impl FnMut() + 'static) -> Result<(), String> {
    use std::ffi::c_void;
    use std::ptr;

    use core_foundation::base::TCFType;
    use core_foundation::runloop::{CFRunLoopSource, CFRunLoopSourceRef};

    use crate::run_loop;

    type IoObject = u32;
    type NotificationPort = *mut c_void;
    type InterestCallback = extern "C" fn(
        refcon: *mut c_void,
        service: IoObject,
        message_type: u32,
        message_argument: *mut c_void,
    );

    // The `kIOMessage...` constants: `iokit_common_msg(...)`.
    const CAN_SYSTEM_SLEEP: u32 = 0xe000_0270;
    const SYSTEM_WILL_SLEEP: u32 = 0xe000_0280;
    const SYSTEM_HAS_POWERED_ON: u32 = 0xe000_0300;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        /// Notifies of sleeping and waking. Unlike the root power domain's other clients, those
        /// registered with this "legacy" API aren't told about dark wakes: they're told that the
        /// system has powered on only once it has the display, too.
        fn IORegisterForSystemPower(
            refcon: *mut c_void,
            port: *mut NotificationPort,
            callback: InterestCallback,
            notifier: *mut IoObject,
        ) -> IoObject;
        fn IONotificationPortGetRunLoopSource(port: NotificationPort) -> CFRunLoopSourceRef;
        fn IOAllowPowerChange(root_domain: IoObject, notification_id: isize) -> i32;
    }

    struct Context {
        /// The connection to the root power domain, through which to allow sleeping.
        root_domain: IoObject,
        on_wake: Box<dyn FnMut()>,
    }

    extern "C" fn changed(
        context: *mut c_void,
        _service: IoObject,
        message_type: u32,
        message_argument: *mut c_void,
    ) {
        // SAFETY: `context` is the leaked `Context` below, and this runs on the thread that
        // created it, from its run loop, so nothing else is using it.
        let context = unsafe { &mut *context.cast::<Context>() };
        match message_type {
            // Sleep waits (for up to 30 seconds) for every client to allow it.
            CAN_SYSTEM_SLEEP | SYSTEM_WILL_SLEEP => {
                // SAFETY: `root_domain` is the connection that delivered the message, and the
                // argument identifies it.
                unsafe { IOAllowPowerChange(context.root_domain, message_argument as isize) };
            }
            SYSTEM_HAS_POWERED_ON => (context.on_wake)(),
            _ => {}
        }
    }

    // Leaked, as the notifications never stop.
    let context = Box::into_raw(Box::new(Context {
        root_domain: 0,
        on_wake: Box::new(on_wake),
    }));
    let mut port = ptr::null_mut();
    let mut notifier = 0;
    // SAFETY: `changed` handles `context`, which lives forever, and `port` and `notifier` are
    // written to. The connection, port, and notifier are leaked, as the notifications never stop.
    let root_domain =
        unsafe { IORegisterForSystemPower(context.cast(), &mut port, changed, &mut notifier) };
    if root_domain == 0 {
        return Err("IORegisterForSystemPower failed".to_owned());
    }
    // SAFETY: Nothing else is using `context` until the run loop delivers a message.
    unsafe { (*context).root_domain = root_domain };
    // SAFETY: `port` is valid, and owns the source it returns, which `CFRunLoopSource` retains.
    let source =
        unsafe { CFRunLoopSource::wrap_under_get_rule(IONotificationPortGetRunLoopSource(port)) };
    run_loop::add(&source);
    Ok(())
}

/// Calls `on_wake` each time the computer wakes from sleep.
#[cfg(not(target_os = "macos"))]
pub fn subscribe(on_wake: impl FnMut() + 'static) -> Result<(), String> {
    let _ = on_wake;
    Err("watching for wakes from sleep is only supported on macOS".to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "macos")]
    fn subscribes() {
        let (sender, receiver) = std::sync::mpsc::channel();
        // Never returns, so leave it running.
        std::thread::spawn(move || {
            let _ = sender.send(super::subscribe(|| {}));
            crate::run_loop::run()
        });

        let subscribed = receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();

        assert_eq!(subscribed, Ok(()));
    }
}
