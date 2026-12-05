//! The canister's funding, as the operator sees it in the log. A canister that runs out of cycles
//! is frozen and then deleted with every blob in it, so the balance is part of keeping blobs.
//!
//! The blob app only reads the balance. It never sends cycles: funding is the operator's, by hand.

use crate::backing::{BackingError, BackingStatus};
use crate::config::BackingKind;
use crate::state::AppState;

/// Logs the backing's status on the canister backing: the cycles balance, bytes held and blob
/// count, with a warning below the operator's cycles warning level. A failed status call is
/// logged and nothing else happens. Called at startup and after every sweep; it blocks, so call
/// it off the runtime's worker threads.
pub fn log_status(state: &AppState) {
    if state.config.backing != BackingKind::Canister {
        return;
    }
    for line in status_lines(&state.keeping.status(), state.config.cycles_warning_level) {
        eprintln!("{line}");
    }
}

fn status_lines(status: &Result<BackingStatus, BackingError>, warning_level: u128) -> Vec<String> {
    let status = match status {
        Ok(status) => status,
        Err(e) => {
            return vec![format!(
                "warning: the canister's status could not be read: {e}"
            )];
        }
    };
    let cycles = status.cycles.unwrap_or_default();
    let mut lines = vec![format!(
        "canister status: cycles balance {cycles}, bytes held {}, blob count {}",
        status.bytes_held, status.blob_count
    )];
    if cycles < warning_level {
        lines.push(format!(
            "warning: the canister's cycles balance {cycles} is below the warning level \
             {warning_level}: top it up, or it is frozen and then deleted with every blob in it"
        ));
    }
    lines
}
