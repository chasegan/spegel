use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

/// Install a Ctrl-C handler that requests a graceful stop. Long-running loops
/// poll [`stopped`] between batches so they can commit partial progress and
/// exit cleanly instead of losing work to a hard kill.
pub fn install() {
    let _ = ctrlc::set_handler(|| {
        // A second Ctrl-C after a stop was already requested exits immediately.
        if STOP.swap(true, Ordering::SeqCst) {
            std::process::exit(130);
        }
        eprintln!("\nStopping after the current batch… (Ctrl-C again to force quit)");
    });
}

/// Whether a graceful stop has been requested.
pub fn stopped() -> bool {
    STOP.load(Ordering::Relaxed)
}
