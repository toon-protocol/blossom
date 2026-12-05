//! The backing: where the blob app keeps blob bytes, under Keeping. Keeping reaches bytes only
//! through [`Backing`]; nothing above Keeping knows which backing is in use.
//!
//! Keeping decides everything (acceptance, retention, expiry, takedown) and keeps its holdings
//! database as the working copy it queries. A backing only does what it is told. The disk backing
//! keeps bytes in files and no records: its database is the only record of holdings.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

pub mod canister;
pub mod record;

use crate::hash::BlobHash;
use crate::payment::Payment;

/// One holding as a backing keeps it: what is needed to rebuild the holding, keyed by its owner.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HoldingRecord {
    pub owner: String,
    pub expires_at: u64,
    pub size: u64,
    pub content_type: String,
    /// When the blob was first recorded: the order blobs are listed in.
    pub uploaded: u64,
    pub payment: Payment,
}

/// What a backing holds now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackingStatus {
    pub bytes_held: u64,
    pub blob_count: u64,
    /// The cycles balance paying for what is held, on a backing that has one: the canister.
    pub cycles: Option<u128>,
}

#[derive(Debug, thiserror::Error)]
pub enum BackingError {
    #[error("no bytes are kept for {0}")]
    NotFound(BlobHash),
    /// The backing did not answer, or not in time: a passing failure, never "not found".
    #[error("{0}")]
    Unavailable(String),
    #[error(transparent)]
    Failed(Box<dyn std::error::Error + Send + Sync>),
}

impl From<io::Error> for BackingError {
    fn from(e: io::Error) -> Self {
        Self::Failed(Box::new(e))
    }
}

/// Where blob bytes are kept. Every call blocks; Keeping calls them under its write lock, so a
/// backing need not order writes itself.
pub trait Backing: Send + Sync {
    /// Keeps the bytes, named by `hash`, with `record` as a holding on them. Keeping the same
    /// bytes again does not store them twice. A paid write gives `until`, the end of its
    /// [`Backing::write_deadline`]; with `None` the backing bounds the call itself.
    ///
    /// # Errors
    /// Nothing is kept when this fails; [`BackingError::Unavailable`] when it is not confirmed by
    /// `until`.
    fn keep(
        &self,
        hash: &BlobHash,
        bytes: &[u8],
        record: &HoldingRecord,
        until: Option<Instant>,
    ) -> Result<(), BackingError>;

    /// Sets `record` on a blob already kept, replacing that owner's record if there is one;
    /// `until` as for [`Backing::keep`].
    ///
    /// # Errors
    /// The record is unchanged when this fails.
    fn set_record(
        &self,
        hash: &BlobHash,
        record: &HoldingRecord,
        until: Option<Instant>,
    ) -> Result<(), BackingError>;

    /// Ends `owner`'s holding on the blob. A backing that keeps records drops the bytes with the
    /// last one.
    ///
    /// # Errors
    /// The holding is not ended when this fails.
    fn end_holding(&self, hash: &BlobHash, owner: &str) -> Result<(), BackingError>;

    /// Removes the blob's bytes and every record on it: a takedown, or a blob Keeping finds
    /// unheld. A blob not kept is not an error.
    ///
    /// # Errors
    /// Fails if the bytes may still be kept.
    fn remove(&self, hash: &BlobHash) -> Result<(), BackingError>;

    /// The blob's bytes.
    ///
    /// # Errors
    /// [`BackingError::NotFound`] when no bytes are kept under `hash`.
    fn fetch(&self, hash: &BlobHash) -> Result<Vec<u8>, BackingError>;

    /// Every holding record the backing keeps, or `None` for a backing that keeps no records,
    /// whose holdings database is then the only record.
    ///
    /// # Errors
    /// Fails if the records cannot be read.
    fn records(&self) -> Result<Option<Vec<(BlobHash, HoldingRecord)>>, BackingError>;

    /// What the backing holds now.
    ///
    /// # Errors
    /// Fails if the backing cannot be read.
    fn status(&self) -> Result<BackingStatus, BackingError>;

    /// Whether a cycles balance pays for what the backing holds, so its status is worth reading
    /// and logging on every sweep. A disk backing's is not, and reading it walks every file.
    fn is_funded(&self) -> bool {
        false
    }

    /// How long a paid write may take in all, from the moment Keeping takes it, waiting for the
    /// write lock included; `None` when nothing bounds it.
    fn write_deadline(&self) -> Option<Duration> {
        None
    }
}

impl<B: Backing + ?Sized> Backing for Box<B> {
    fn keep(
        &self,
        hash: &BlobHash,
        bytes: &[u8],
        record: &HoldingRecord,
        until: Option<Instant>,
    ) -> Result<(), BackingError> {
        (**self).keep(hash, bytes, record, until)
    }

    fn set_record(
        &self,
        hash: &BlobHash,
        record: &HoldingRecord,
        until: Option<Instant>,
    ) -> Result<(), BackingError> {
        (**self).set_record(hash, record, until)
    }

    fn end_holding(&self, hash: &BlobHash, owner: &str) -> Result<(), BackingError> {
        (**self).end_holding(hash, owner)
    }

    fn remove(&self, hash: &BlobHash) -> Result<(), BackingError> {
        (**self).remove(hash)
    }

    fn fetch(&self, hash: &BlobHash) -> Result<Vec<u8>, BackingError> {
        (**self).fetch(hash)
    }

    fn records(&self) -> Result<Option<Vec<(BlobHash, HoldingRecord)>>, BackingError> {
        (**self).records()
    }

    fn status(&self) -> Result<BackingStatus, BackingError> {
        (**self).status()
    }

    fn is_funded(&self) -> bool {
        (**self).is_funded()
    }

    fn write_deadline(&self) -> Option<Duration> {
        (**self).write_deadline()
    }
}

/// Blob bytes in files under the storage directory. The holdings database is the only record of
/// holdings, so record calls change nothing here, and bytes go when Keeping removes a blob it
/// finds unheld.
#[derive(Clone, Debug)]
pub struct DiskBacking {
    files: crate::blob_files::BlobFiles,
}

impl DiskBacking {
    /// # Errors
    /// Fails if the directories cannot be created.
    pub fn open(storage_dir: &Path) -> io::Result<Self> {
        Ok(Self {
            files: crate::blob_files::BlobFiles::open(storage_dir)?,
        })
    }

    /// Where the blob's bytes are, or would be, on disk.
    #[cfg(test)]
    pub(crate) fn path(&self, hash: &BlobHash) -> std::path::PathBuf {
        self.files.path(hash)
    }
}

impl Backing for DiskBacking {
    fn keep(
        &self,
        hash: &BlobHash,
        bytes: &[u8],
        _record: &HoldingRecord,
        _until: Option<Instant>,
    ) -> Result<(), BackingError> {
        self.files
            .put(hash, bytes)
            .map_err(|e| BackingError::Failed(Box::new(e)))
    }

    fn set_record(
        &self,
        _hash: &BlobHash,
        _record: &HoldingRecord,
        _until: Option<Instant>,
    ) -> Result<(), BackingError> {
        Ok(())
    }

    fn end_holding(&self, _hash: &BlobHash, _owner: &str) -> Result<(), BackingError> {
        Ok(())
    }

    fn remove(&self, hash: &BlobHash) -> Result<(), BackingError> {
        Ok(self.files.remove(hash)?)
    }

    fn fetch(&self, hash: &BlobHash) -> Result<Vec<u8>, BackingError> {
        self.files.get(hash).map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => BackingError::NotFound(hash.clone()),
            _ => e.into(),
        })
    }

    fn records(&self) -> Result<Option<Vec<(BlobHash, HoldingRecord)>>, BackingError> {
        Ok(None)
    }

    fn status(&self) -> Result<BackingStatus, BackingError> {
        Ok(self.files.status()?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> HoldingRecord {
        HoldingRecord {
            owner: "aa".into(),
            expires_at: 100,
            size: 5,
            content_type: "text/plain".into(),
            uploaded: 0,
            payment: Payment::example(),
        }
    }

    #[test]
    fn the_disk_backing_reports_the_bytes_and_blobs_it_holds() {
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskBacking::open(dir.path()).unwrap();
        for bytes in [&b"hello"[..], b"hi", b"hello"] {
            disk.keep(&BlobHash::of(bytes), bytes, &record(), None)
                .unwrap();
        }
        assert_eq!(
            disk.status().unwrap(),
            BackingStatus {
                bytes_held: 7,
                blob_count: 2,
                cycles: None,
            }
        );
        disk.remove(&BlobHash::of(b"hi")).unwrap();
        assert_eq!(disk.status().unwrap().blob_count, 1);
    }

    #[test]
    fn the_disk_backing_keeps_no_records_and_a_removed_blob_is_not_found() {
        let dir = tempfile::tempdir().unwrap();
        let disk = DiskBacking::open(dir.path()).unwrap();
        let hash = BlobHash::of(b"hello");
        disk.keep(&hash, b"hello", &record(), None).unwrap();
        assert!(disk.records().unwrap().is_none());
        assert_eq!(disk.fetch(&hash).unwrap(), b"hello");
        disk.remove(&hash).unwrap();
        disk.remove(&hash).unwrap();
        assert!(matches!(disk.fetch(&hash), Err(BackingError::NotFound(_))));
    }
}
