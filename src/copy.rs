//! The copy command: moves a disk deployment into a backing that keeps records (the canister).
//!
//! It reads the disk backing and its holdings database and writes every live blob with its
//! holding records to the target. It only reads the disk: no file is deleted and the database is
//! opened read-only. Expired holdings and taken-down blobs are left behind. What the target
//! already keeps, record for record, is skipped, so an interrupted copy is resumed by running it
//! again. Each blob's bytes are checked against its hash before they are sent.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use crate::backing::{Backing, BackingError, DiskBacking, HoldingRecord};
use crate::hash::BlobHash;
use crate::holdings::Holdings;

/// What one copy did, blob by blob.
#[derive(Debug, Default)]
pub struct CopyReport {
    /// Blobs that had at least one holding sent.
    pub copied: Vec<BlobHash>,
    /// Blobs the target already kept with every live holding.
    pub skipped: Vec<BlobHash>,
    /// Blobs not copied, or not wholly, and why.
    pub failed: Vec<(BlobHash, String)>,
}

impl std::fmt::Display for CopyReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "copied {} blob(s), skipped {}, failed {}",
            self.copied.len(),
            self.skipped.len(),
            self.failed.len()
        )
    }
}

/// Copies every blob live at `now` in the disk deployment in `storage_dir`, except those in
/// `taken_down`, with its live holdings, into `target`.
///
/// # Errors
/// Fails before copying anything if the disk deployment cannot be read, or the target keeps no
/// records or cannot list them. A blob that fails is reported, not an error.
pub fn copy_to<S: std::hash::BuildHasher>(
    storage_dir: &Path,
    taken_down: &HashSet<BlobHash, S>,
    target: &dyn Backing,
    now: u64,
) -> Result<CopyReport, Box<dyn std::error::Error>> {
    let database = storage_dir.join("blossom.db");
    if !database.is_file() {
        return Err(format!("there is no holdings database at {}", database.display()).into());
    }
    let holdings = Holdings::open_read_only(&database)?;
    let disk = DiskBacking::open(storage_dir)?;
    // Listed blob by blob, so one blob's holdings are next to each other.
    let mut live: Vec<(BlobHash, Vec<HoldingRecord>)> = Vec::new();
    for (hash, record) in holdings.live_records(now)? {
        match live.last_mut() {
            Some((last, records)) if *last == hash => records.push(record),
            _ => live.push((hash, vec![record])),
        }
    }
    let mut kept: HashMap<BlobHash, Vec<HoldingRecord>> = HashMap::new();
    for (hash, record) in target
        .records()?
        .ok_or("the target keeps no holding records to copy into")?
    {
        kept.entry(hash).or_default().push(record);
    }

    let mut report = CopyReport::default();
    for (hash, records) in live {
        if taken_down.contains(&hash) {
            continue;
        }
        let already = kept.get(&hash).map_or(&[][..], Vec::as_slice);
        let missing: Vec<&HoldingRecord> =
            records.iter().filter(|r| !already.contains(r)).collect();
        if missing.is_empty() {
            report.skipped.push(hash);
            continue;
        }
        match copy_blob(&disk, target, &hash, !already.is_empty(), &missing) {
            Ok(()) => report.copied.push(hash),
            Err(reason) => report.failed.push((hash, reason)),
        }
    }
    Ok(report)
}

/// Sends `missing` for one blob: the bytes with the first record unless the target holds them
/// already, then each other record alone.
fn copy_blob(
    disk: &DiskBacking,
    target: &dyn Backing,
    hash: &BlobHash,
    bytes_kept: bool,
    missing: &[&HoldingRecord],
) -> Result<(), String> {
    let mut bytes_sent = bytes_kept;
    for record in missing {
        if bytes_sent {
            match target.set_record(hash, record, None) {
                // The target lost the bytes since it listed its records: send them.
                Err(BackingError::NotFound(_)) => {}
                other => {
                    other.map_err(|e| e.to_string())?;
                    continue;
                }
            }
        }
        let bytes = disk.fetch(hash).map_err(|e| e.to_string())?;
        let actual = BlobHash::of(&bytes);
        if actual != *hash {
            return Err(format!("the bytes on disk hash to {actual}"));
        }
        target
            .keep(hash, &bytes, record, None)
            .map_err(|e| e.to_string())?;
        bytes_sent = true;
    }
    Ok(())
}
