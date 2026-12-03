//! Whether there's a network connection, according to the Network framework's path monitor.

/// Calls `on_change` with whether there's a network connection now, and again each time that (or
/// anything else about the connection) changes, from a thread of its own.
///
/// Fails if it can't create a path monitor.
#[cfg(target_os = "macos")]
pub fn subscribe(on_change: impl Fn(bool) + Send + 'static) -> Result<(), String> {
    use std::ffi::{c_char, c_int, c_void};
    use std::ptr;

    use block2::{Block, RcBlock};

    type Monitor = *mut c_void;
    type Path = *mut c_void;
    type Queue = *mut c_void;

    // The `nw_path_status_t` constants that mean that connecting may work.
    /// There's a usable route.
    const SATISFIED: c_int = 1;
    /// Connecting will bring up a usable route, like an on-demand VPN's.
    const SATISFIABLE: c_int = 3;

    #[link(name = "Network", kind = "framework")]
    unsafe extern "C" {
        fn nw_path_monitor_create() -> Monitor;
        fn nw_path_monitor_set_queue(monitor: Monitor, queue: Queue);
        /// Copies `handler`, which is called with the current path once started, and then each
        /// time it changes.
        fn nw_path_monitor_set_update_handler(monitor: Monitor, handler: &Block<dyn Fn(Path)>);
        fn nw_path_monitor_start(monitor: Monitor);
        fn nw_path_get_status(path: Path) -> c_int;
    }

    // From libSystem, which is always linked.
    unsafe extern "C" {
        fn dispatch_queue_create(label: *const c_char, attributes: *const c_void) -> Queue;
    }

    // SAFETY: Takes no arguments, and returns a new monitor (or null) that's leaked, as the
    // notifications never stop.
    let monitor = unsafe { nw_path_monitor_create() };
    if monitor.is_null() {
        return Err("nw_path_monitor_create failed".to_owned());
    }
    let handler = RcBlock::new(move |path: Path| {
        // SAFETY: `path` is valid for the duration of the call.
        let status = unsafe { nw_path_get_status(path) };
        on_change(matches!(status, SATISFIED | SATISFIABLE));
    });
    // SAFETY: `monitor` is valid, and the label is a C string. The handler owns all it uses, which
    // is `Send`, and the queue (leaked, too) is serial, so it's never called concurrently.
    unsafe {
        let queue = dispatch_queue_create(c"jj-fetch.network".as_ptr(), ptr::null());
        nw_path_monitor_set_queue(monitor, queue);
        nw_path_monitor_set_update_handler(monitor, &handler);
        nw_path_monitor_start(monitor);
    }
    Ok(())
}

/// Calls `on_change` with whether there's a network connection now, and again each time it
/// changes.
#[cfg(not(target_os = "macos"))]
pub fn subscribe(on_change: impl Fn(bool) + Send + 'static) -> Result<(), String> {
    let _ = on_change;
    Err("watching the network is only supported on macOS".to_owned())
}

#[cfg(test)]
mod tests {
    #[test]
    #[cfg(target_os = "macos")]
    fn subscribe_starts_with_the_current_connection() {
        let (sender, receiver) = std::sync::mpsc::channel();

        super::subscribe(move |online| {
            let _ = sender.send(online);
        })
        .unwrap();

        // Whether there's a connection depends on where the test runs.
        receiver
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
    }
}
