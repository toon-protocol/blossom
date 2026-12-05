use std::collections::HashSet;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::acceptance::Policy;
use crate::config::Config;
use crate::keeping::Keeping;

/// Shared by both listeners.
pub struct AppState {
    pub config: Config,
    /// The blobs, holdings and takedowns the app keeps, behind one interface.
    pub keeping: Keeping,
    /// The origins a mirror may fetch from without the mirror guard.
    pub mirror_origins: HashSet<String>,
}

pub type SharedState = Arc<AppState>;

impl AppState {
    /// # Errors
    /// Fails if the storage directory or the holdings database cannot be opened.
    pub fn open(config: Config) -> Result<SharedState, Box<dyn std::error::Error>> {
        let mirror_origins = config.mirror_origins()?;
        let keeping = Keeping::open(
            &config.storage_dir,
            Policy::new(
                config.max_blob_bytes,
                config.allowed_content_types.as_deref(),
                config.storage_cap_bytes,
            ),
            config.retention_secs,
            config.taken_down()?,
        )?;
        Ok(Arc::new(Self {
            config,
            keeping,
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
