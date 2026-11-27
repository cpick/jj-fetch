//! The current thread's Core Foundation run loop, through which macOS delivers notifications.

#[cfg(target_os = "macos")]
use core_foundation::runloop::CFRunLoopSource;

/// Adds `source` to the current thread's run loop, so that `run` will deliver its notifications.
#[cfg(target_os = "macos")]
pub fn add(source: &CFRunLoopSource) {
    use core_foundation::runloop::{CFRunLoop, kCFRunLoopDefaultMode};

    // SAFETY: `kCFRunLoopDefaultMode` is an immutable constant.
    CFRunLoop::get_current().add_source(source, unsafe { kCFRunLoopDefaultMode });
}

/// Delivers the notifications of the sources added to the current thread's run loop, forever.
///
/// Between notifications, the thread sleeps without waking the CPU.
pub fn run() -> ! {
    loop {
        // Returns only if the run loop has nothing left to wait for.
        #[cfg(target_os = "macos")]
        core_foundation::runloop::CFRunLoop::run_current();
        #[cfg(not(target_os = "macos"))]
        std::thread::park();
    }
}
