//! Which caller of a ridden command may run the DLL's work (pure logic).
//!
//! The two ridden commands can be called from any thread: the title's own
//! script threads, but also a render or worker thread, or another mod's
//! thread. The DLL's work issues script commands that read the running
//! script thread from thread-local storage and fault on a thread without one,
//! so the work only runs where the title says a script is running now.

/// Whether the work may run on the calling thread.
///
/// `harness` is a test harness's own work (the Wine suite rides stand-in
/// handlers on a thread of its own, which never has a script). `script_now`
/// is what the title says about the calling thread: `Some(true)` a script
/// runs on it, `Some(false)` none does, `None` it cannot be asked (the
/// engine function was not found), in which case the work runs as it always
/// did.
pub fn may_run(harness: bool, script_now: Option<bool>) -> bool {
    harness || script_now.unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn work_runs_only_on_a_script_thread_in_the_title() {
        // Live title: a non-script thread (another mod, a render thread) never runs the work.
        assert!(!may_run(false, Some(false)));
        assert!(may_run(false, Some(true)));
        // Unknown build layout: behave as before rather than never ticking.
        assert!(may_run(false, None));
        // The Wine harness rides on its own thread and always runs.
        assert!(may_run(true, Some(false)));
        assert!(may_run(true, None));
    }
}
