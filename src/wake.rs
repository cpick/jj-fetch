//! Noticing the computer wake from sleep, through IOKit's system power notifications.

/// Calls `on_wake`, from the current thread's run loop, each time the computer wakes from sleep.
///
/// Only full wakes are reported, not "dark wakes", like Power Nap's, that leave the display off.
/// A dark wake that becomes a full one, as when the lid is opened, is reported when it does.
/// Fails if it can't subscribe to IOKit's notifications.
#[cfg(target_os = "macos")]
pub fn subscribe(on_wake: impl FnMut() + 'static) -> Result<(), String> {
    let _ = on_wake;
    todo!()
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
