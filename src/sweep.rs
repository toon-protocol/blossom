//! The sweep timer: Keeping checks its holdings against the backing's records, ends expired
//! holdings and deletes the bytes of unheld blobs, then the canister backing's status is logged.

use std::time::Duration;

use crate::state::{SharedState, now};

/// Sweeps every `interval` for as long as the process runs.
pub async fn run(state: SharedState, interval: Duration) {
    let mut ticker = tokio::time::interval(interval);
    ticker.tick().await;
    loop {
        ticker.tick().await;
        let pass = state.clone();
        match tokio::task::spawn_blocking(move || {
            // A write that landed in the backing after its deadline is picked up here.
            if let Err(e) = pass.keeping.reconcile(now()) {
                eprintln!("checking the holdings against the backing failed: {e}");
            }
            let swept = pass.keeping.sweep(now()).map_err(|e| e.to_string());
            crate::funding::log_status(&pass);
            swept
        })
        .await
        {
            Ok(Ok(0)) => {}
            Ok(Ok(n)) => eprintln!("sweep deleted {n} unheld blob(s)"),
            Ok(Err(e)) => eprintln!("sweep failed: {e}"),
            Err(e) => eprintln!("sweep failed: {e}"),
        }
    }
}
