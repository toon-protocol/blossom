use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::acceptance::Policy;
use crate::backing::canister::CanisterBacking;
use crate::backing::{Backing, DiskBacking};
use crate::config::Config;
use crate::keeping::Keeping;
use crate::reports::Reports;

/// Shared by both listeners.
pub struct AppState {
    pub config: Config,
    /// The blobs, holdings and takedowns the app keeps, behind one interface.
    pub keeping: Keeping<Box<dyn Backing>>,
    /// The BUD-09 reports kept for the operator, in the holdings' database file.
    pub reports: Reports,
    /// The origins a mirror may fetch from without the mirror guard.
    pub mirror_origins: HashSet<String>,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    /// Opens the backing the settings choose. It may block on the runtime, so call it off the
    /// runtime's worker threads (from `spawn_blocking`).
    ///
    /// # Errors
    /// Fails on a setting that is wrong or missing, or if the storage directory, the holdings
    /// database or the backing cannot be opened.
    pub fn open(config: Config) -> Result<SharedState, Box<dyn std::error::Error>> {
        let mirror_origins = config.mirror_origins()?;
        let backing: Box<dyn Backing> = match config.canister()? {
            None => Box::new(DiskBacking::open(&config.storage_dir)?),
            Some(settings) => {
                let (backing, status) =
                    CanisterBacking::connect(&settings, tokio::runtime::Handle::current())?;
                eprintln!(
                    "keeping blobs in canister {} as {}",
                    settings.canister_id,
                    backing.client().caller()?
                );
                // The status the startup check read, logged as every sweep logs its own.
                crate::funding::log(&Ok(status), crate::funding::Warnings::from_config(&config));
                Box::new(backing)
            }
        };
        let keeping = Keeping::with_backing(
            &config.storage_dir,
            backing,
            Policy::new(
                config.max_blob_bytes,
                config.allowed_content_types.as_deref(),
                config.storage_cap_bytes,
            ),
            config.retention_secs,
            config.taken_down()?,
        )?;
        let reports = Reports::open(&config.storage_dir.join("blossom.db"))?;
        Ok(Arc::new(Self {
            config,
            keeping,
            reports,
            mirror_origins,
        }))
    }
}

/// Unix seconds now.
#[must_use]
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}
