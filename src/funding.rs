//! The canister's funding, as the operator sees it in the log. A canister that runs out of cycles
//! is frozen and then deleted with every blob in it, so the balance is part of keeping blobs.
//!
//! The blob app only reads the balance. It never sends cycles: funding is the operator's, by hand.

use crate::backing::{BackingError, BackingStatus};
use crate::config::Config;
use crate::state::AppState;

/// What holding one GiB for one second costs on a 13-node application subnet, in cycles, as the
/// runbook measured it on 2026-12-04. An estimate: it moves with the network's prices, and the
/// days of runway worked out from it move with it.
pub const STORAGE_CYCLES_PER_GIB_SECOND: u128 = 317_500;

const GIB: u128 = 1 << 30;
const SECONDS_PER_DAY: u128 = 24 * 60 * 60;

/// When to warn about the balance.
#[derive(Clone, Copy, Debug)]
pub struct Warnings {
    /// The operator's fixed level, if set.
    pub level: Option<u128>,
    /// Warn below this many days of runway.
    pub days: u64,
}

impl Warnings {
    #[must_use]
    pub fn from_config(config: &Config) -> Self {
        Self {
            level: config.cycles_warning_level,
            days: config.cycles_warning_days,
        }
    }
}

/// Logs the backing's status after a sweep, on a backing paid for by a cycles balance: the
/// balance, bytes held, blob count and days of runway, with any warning. A failed status call is
/// logged and nothing else happens. It blocks, so call it off the runtime's worker threads.
pub fn log_status(state: &AppState) {
    if let Some(status) = state.keeping.funding_status() {
        log(&status, Warnings::from_config(&state.config));
    }
}

/// Logs `status`, as [`log_status`] does: nothing for a backing with no cycles balance.
pub fn log(status: &Result<BackingStatus, BackingError>, warnings: Warnings) {
    for line in status_lines(status, warnings) {
        eprintln!("{line}");
    }
}

/// About how many whole days `cycles` pays for holding `bytes`, at
/// [`STORAGE_CYCLES_PER_GIB_SECOND`]; `None` when nothing is held, so nothing is spent on it.
fn runway_days(cycles: u128, bytes: u64) -> Option<u128> {
    let per_day = u128::from(bytes) * STORAGE_CYCLES_PER_GIB_SECOND * SECONDS_PER_DAY;
    (per_day > 0).then(|| cycles.saturating_mul(GIB) / per_day)
}

fn status_lines(status: &Result<BackingStatus, BackingError>, warnings: Warnings) -> Vec<String> {
    let status = match status {
        Ok(status) => status,
        Err(e) => {
            return vec![format!(
                "warning: the canister's status could not be read: {e}"
            )];
        }
    };
    let Some(cycles) = status.cycles else {
        return Vec::new();
    };
    let runway = runway_days(cycles, status.bytes_held);
    let mut lines = vec![format!(
        "canister status: cycles balance {cycles}, bytes held {}, blob count {}, runway {}",
        status.bytes_held,
        status.blob_count,
        runway.map_or_else(
            || "unbounded (nothing held)".to_owned(),
            |days| format!("about {days} days")
        )
    )];
    if let Some(level) = warnings.level
        && cycles < level
    {
        lines.push(format!(
            "warning: the canister's cycles balance {cycles} is below the warning level \
             {level}: top it up, or it is frozen and then deleted with every blob in it"
        ));
    }
    if let Some(days) = runway
        && days < u128::from(warnings.days)
    {
        lines.push(format!(
            "warning: the canister's cycles balance {cycles} covers about {days} days of holding \
             the {} bytes held, under the {}-day warning: top it up, or it is frozen and then \
             deleted with every blob in it",
            status.bytes_held, warnings.days
        ));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One GiB held for one day costs 27,432,000,000 cycles at 317,500 cycles a GiB-second.
    const ONE_GIB_DAY: u128 = 27_432_000_000;

    #[allow(clippy::unnecessary_wraps)] // status_lines takes what a status call returns.
    fn held(cycles: u128, bytes: u64) -> Result<BackingStatus, BackingError> {
        Ok(BackingStatus {
            bytes_held: bytes,
            blob_count: 1,
            cycles: Some(cycles),
        })
    }

    const DEFAULTS: Warnings = Warnings {
        level: None,
        days: 120,
    };

    fn warnings(lines: &[String]) -> Vec<&String> {
        lines.iter().filter(|l| l.starts_with("warning:")).collect()
    }

    #[test]
    fn the_status_line_gives_the_days_of_runway_at_the_storage_rate() {
        let lines = status_lines(&held(130 * ONE_GIB_DAY, 1 << 30), DEFAULTS);
        assert_eq!(
            lines,
            [format!(
                "canister status: cycles balance {}, bytes held 1073741824, blob count 1, runway \
                 about 130 days",
                130 * ONE_GIB_DAY
            )]
        );
    }

    #[test]
    fn a_balance_covering_fewer_days_than_the_warning_days_warns_and_more_does_not() {
        let short = status_lines(&held(100 * ONE_GIB_DAY, 1 << 30), DEFAULTS);
        let warned = warnings(&short);
        assert_eq!(warned.len(), 1, "{short:?}");
        assert!(warned[0].contains("about 100 days") && warned[0].contains("120-day"));
        // Two GiB held halve the runway.
        assert_eq!(
            warnings(&status_lines(&held(200 * ONE_GIB_DAY, 2 << 30), DEFAULTS)).len(),
            1
        );
        assert!(warnings(&status_lines(&held(121 * ONE_GIB_DAY, 1 << 30), DEFAULTS)).is_empty());
    }

    #[test]
    fn with_nothing_held_the_runway_is_unbounded_and_only_a_set_level_warns() {
        let empty = status_lines(&held(1, 0), DEFAULTS);
        assert!(empty[0].ends_with("runway unbounded (nothing held)"));
        assert!(warnings(&empty).is_empty());
        let level = Warnings {
            level: Some(5),
            ..DEFAULTS
        };
        let below = status_lines(&held(4, 0), level);
        assert!(warnings(&below)[0].contains("below the warning level 5"));
        assert!(warnings(&status_lines(&held(5, 0), level)).is_empty());
    }

    #[test]
    fn a_backing_with_no_cycles_balance_logs_nothing() {
        let disk = Ok(BackingStatus {
            bytes_held: 10,
            blob_count: 1,
            cycles: None,
        });
        assert!(status_lines(&disk, DEFAULTS).is_empty());
    }
}
