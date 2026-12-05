use blossom::config::Config;
use blossom::state::AppState;
use blossom::{public, sweep, upload};
use clap::Parser;
use tokio::net::TcpListener;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let config = Config::parse();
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
