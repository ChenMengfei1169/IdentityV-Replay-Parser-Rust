//! Lowers the scheduling priority of background parsing threads so the GUI
//! event loop stays responsive even while dozens of replays are decoded.

/// Called once at the start of every long-running background thread.
/// GUI/main threads keep their normal priority and therefore preempt these
/// CPU-bound workers whenever the user interacts with a window.
pub fn lower_background_priority() {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentThread() -> isize;
            fn SetThreadPriority(thread: isize, priority: i32) -> i32;
        }
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        // SAFETY: kernel32's GetCurrentThread/SetThreadPriority take the
        // pseudo-handle of the calling thread and never invalidate memory.
        unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
        }
    }
}
