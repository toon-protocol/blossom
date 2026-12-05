use blossom::backing::canister::CanisterBacking;
use blossom::config::{Config, Task};
use blossom::state::AppState;
use blossom::{public, sweep, upload};
use clap::Parser;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::parse();
    if let Some(Task::CopyToCanister) = config.command {
        return copy_to_canister(config).await;
    }
    let write_listener = TcpListener::bind(config.write_addr).await?;
    let public_listener = TcpListener::bind(config.public_addr).await?;

    // Startup may wait on the backing, which blocks: off the runtime's workers. The ports are
    // announced only once it is done, so nothing reaches a half-started app.
    let state = tokio::task::spawn_blocking(move || {
        let state = AppState::open(config).map_err(|e| e.to_string())?;
        state
            .keeping
            .take_down(blossom::state::now())
            .map_err(|e| e.to_string())?;
        // The backing's records win over the database: a fresh server rebuilds from them.
        state
            .keeping
            .reconcile(blossom::state::now())
            .map_err(|e| format!("the holdings could not be checked against the backing: {e}"))?;
        blossom::funding::log_status(&state);
        Ok::<_, String>(state)
    })
    .await??;
    println!("write port listening on {}", write_listener.local_addr()?);
    println!("public port listening on {}", public_listener.local_addr()?);
    let sweeper = sweep::run(
        state.clone(),
        std::time::Duration::from_secs(state.config.sweep_interval_secs),
    );
    let write = axum::serve(write_listener, upload::router(state.clone()));
    let public = axum::serve(public_listener, public::router(state));
    tokio::select! {
        result = write => result?,
        result = public => result?,
        () = sweeper => {}
        _ = tokio::signal::ctrl_c() => {}
    }
    Ok(())
}

/// How long the copy command waits for the canister to confirm one blob. It is not a paid write,
/// so no packet deadline bounds it; a write that still times out is reported and retried by the
/// next run.
const COPY_WRITE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(60);

/// Runs the copy command: the disk deployment in the storage directory into the canister.
async fn copy_to_canister(config: Config) -> Result<(), Box<dyn std::error::Error>> {
    let report = tokio::task::spawn_blocking(move || {
        let mut settings = config.canister()?.ok_or(
            "copy-to-canister copies into the canister: set TOON_BLOB_BACKING=canister and its \
             settings",
        )?;
        settings.write_deadline = settings.write_deadline.max(COPY_WRITE_DEADLINE);
        let canister = CanisterBacking::connect(&settings, tokio::runtime::Handle::current())?;
        eprintln!(
            "copying {} into canister {} as {}",
            config.storage_dir.display(),
            settings.canister_id,
            canister.client().caller()?
        );
        blossom::copy::copy_to(
            &config.storage_dir,
            &config.taken_down()?,
            &canister,
            blossom::state::now(),
        )
        .map_err(|e| e.to_string())
    })
    .await??;
    for hash in &report.copied {
        println!("copied {hash}");
    }
    for hash in &report.skipped {
        println!("skipped {hash}");
    }
    for (hash, reason) in &report.failed {
        eprintln!("failed {hash}: {reason}");
    }
    println!("{report}");
    if report.failed.is_empty() {
        Ok(())
    } else {
        Err(format!("{} blob(s) failed to copy", report.failed.len()).into())
    }
}
