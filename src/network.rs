//! Whether there's a network connection, according to the Network framework's path monitor.

/// Calls `on_change` with whether there's a network connection now, and again each time that (or
/// anything else about the connection) changes, from a thread of its own.
///
/// Fails if it can't create a path monitor.
#[cfg(target_os = "macos")]
pub fn subscribe(on_change: impl Fn(bool) + Send + 'static) -> Result<(), String> {
    let _ = on_change;
    todo!()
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
