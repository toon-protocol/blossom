//! Keeping: what the blob app keeps and for how long. It owns the blob bytes, the holdings, the
//! takedown set and the write lock, so "bytes and holdings change together" is enforced in one
//! place. Every operation takes the current time, read once per request by the caller.
//!
//! The bytes are reached only through a [`Backing`]; the disk backing is the default. The holdings
//! database is the working copy Keeping queries. Every write goes to the backing first, then to the
//! database, under the write lock.
//!
//! The operations block: routes call them from `spawn_blocking`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::acceptance::{self, Candidate, Policy, Standing};
use crate::backing::{Backing, BackingError, DiskBacking};
use crate::error::ApiError;
use crate::hash::BlobHash;
use crate::holdings::Holdings;
pub use crate::holdings::{BlobInfo, Reconciled, Recorded};
use crate::payment::Payment;
use crate::report::Report;

pub struct Keeping<B = DiskBacking> {
    backing: B,
    holdings: Holdings,
    /// The hashes the operator has taken down: refused by the acceptance check.
    taken_down: HashSet<BlobHash>,
    policy: Policy,
    retention_secs: u64,
    /// Held while bytes and holdings change together, so a sweep never deletes the bytes of an
    /// upload that is part-way recorded. A paid upload also runs its acceptance check under it, so
    /// two uploads at once cannot both fit under the storage cap and together exceed it.
    write_lock: Mutex<()>,
    /// Counts the times the write lock was taken to write, so a reconciliation can tell that the
    /// records it read may be stale.
    writes: AtomicU64,
}

impl Keeping {
    /// Keeping on the disk backing, with its bytes and holdings database in `storage_dir`.
    ///
    /// # Errors
    /// Fails if the storage directory or the holdings database cannot be opened.
    pub fn open(
        storage_dir: &Path,
        policy: Policy,
        retention_secs: u64,
        taken_down: HashSet<BlobHash>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        let backing = DiskBacking::open(storage_dir)?;
        Keeping::with_backing(storage_dir, backing, policy, retention_secs, taken_down)
    }
}

impl<B: Backing> Keeping<B> {
    /// Keeping on `backing`, with its holdings database in `storage_dir`.
    ///
    /// # Errors
    /// Fails if the storage directory or the holdings database cannot be opened.
    pub fn with_backing(
        storage_dir: &Path,
        backing: B,
        policy: Policy,
        retention_secs: u64,
        taken_down: HashSet<BlobHash>,
    ) -> Result<Self, Box<dyn std::error::Error>> {
        std::fs::create_dir_all(storage_dir)?;
        Ok(Self {
            backing,
            holdings: Holdings::open(&storage_dir.join("blossom.db"))?,
            taken_down,
            policy,
            retention_secs,
            write_lock: Mutex::new(()),
            writes: AtomicU64::new(0),
        })
    }

    /// What the backing holds now, and on the canister backing its cycles balance.
    ///
    /// # Errors
    /// Fails if the backing cannot be read.
    pub fn status(&self) -> Result<crate::backing::BackingStatus, BackingError> {
        self.backing.status()
    }

    /// The write lock, for a write: counted when released, so a reconciliation that read the
    /// records while it was held sees the count change.
    fn writing(&self) -> Writing<'_> {
        Writing {
            _lock: self.locked(),
            writes: &self.writes,
        }
    }

    fn locked(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Checks the holdings database against the backing's records, and the backing wins:
    /// holdings the database lacks are added, holdings the backing has no record of are ended
    /// (their blobs collected), and ones that differ are corrected. A record expired at `now` is
    /// skipped, as is any record on a taken-down blob; a blob the backing keeps with only such
    /// records is removed from it. Run at startup, where it rebuilds a missing database in full,
    /// and with every sweep, where it picks up a write that landed in the backing after its
    /// deadline.
    ///
    /// The records are read without the write lock, which a large listing would hold for long.
    /// If anything was written meanwhile they may be stale, and nothing is changed: `Ok(None)`,
    /// for the next pass to retry. A backing that keeps no records (disk) changes nothing either.
    ///
    /// # Errors
    /// Fails if the records cannot be read, or on a database or backing error.
    pub fn reconcile(&self, now: u64) -> Result<Option<Reconciled>, Box<dyn std::error::Error>> {
        let writes = self.writes.load(Ordering::SeqCst);
        let Some(records) = self.backing.records()? else {
            return Ok(None);
        };
        let _writing = self.locked();
        if self.writes.load(Ordering::SeqCst) != writes {
            return Ok(None);
        }
        let mut dead = HashSet::new();
        let mut live = Vec::with_capacity(records.len());
        for (hash, record) in records {
            if record.expires_at <= now || self.taken_down.contains(&hash) {
                dead.insert(hash);
            } else {
                live.push((hash, record));
            }
        }
        for (hash, _) in &live {
            dead.remove(hash);
        }
        let reconciled = self.holdings.reconcile(&live)?;
        // Nothing else will ever end the records of a blob the database does not know.
        for hash in &dead {
            self.backing.remove(hash)?;
        }
        self.collect_unheld(now)?;
        if reconciled != Reconciled::default() {
            eprintln!(
                "holdings checked against the backing: {} added, {} dropped, {} corrected",
                reconciled.added, reconciled.dropped, reconciled.corrected
            );
        }
        Ok(Some(reconciled))
    }

    /// The acceptance check on `candidate` against what is kept at `now`, changing nothing: the
    /// free preflight, and the media route's early refusal.
    ///
    /// # Errors
    /// The refusal the paid write would give.
    pub fn preflight(&self, candidate: &Candidate, now: u64) -> Result<(), ApiError> {
        let already_kept = match &candidate.hash {
            Some(hash) => self
                .holdings
                .live_blob(hash, now)
                .map_err(ApiError::internal)?
                .is_some(),
            None => false,
        };
        let kept_bytes = self.holdings.kept_bytes(now).map_err(ApiError::internal)?;
        acceptance::check(
            &self.policy,
            candidate,
            &Standing {
                taken_down: candidate
                    .hash
                    .as_ref()
                    .is_some_and(|h| self.taken_down.contains(h)),
                already_kept,
                kept_bytes,
            },
        )
    }

    /// Accepts a paid blob: the acceptance check, the bytes, and the owner's holding (new, or
    /// extended by the retention rule), together under the write lock.
    ///
    /// # Errors
    /// An acceptance refusal, or an internal error with nothing recorded.
    pub fn accept(
        &self,
        hash: &BlobHash,
        content_type: &str,
        bytes: &[u8],
        owner: &str,
        payment: &Payment,
        now: u64,
    ) -> Result<Recorded, ApiError> {
        let size = bytes.len() as u64;
        let candidate = Candidate {
            size,
            content_type: content_type.to_owned(),
            hash: Some(hash.clone()),
        };
        let _writing = self.writing();
        self.preflight(&candidate, now)?;
        let planned = self
            .holdings
            .plan(
                hash,
                size,
                content_type,
                owner,
                payment,
                now,
                self.retention_secs,
            )
            .map_err(ApiError::internal)?;
        let kept = if planned.created {
            self.backing.keep(hash, bytes, &planned.record)
        } else {
            // The bytes are already kept: only the holding changes, unless the backing lost them.
            match self.backing.set_record(hash, &planned.record) {
                Err(BackingError::NotFound(_)) => self.backing.keep(hash, bytes, &planned.record),
                other => other,
            }
        };
        kept.map_err(|e| match e {
            // Nothing is recorded, so the payer is not charged for a blob that may not be kept.
            BackingError::Unavailable(detail) => {
                eprintln!("a paid write was not confirmed in time: {detail}");
                ApiError::NotKeptInTime
            }
            e => ApiError::internal(e),
        })?;
        self.holdings.record_plan(hash, &planned, now).map_err(|e| {
            // Bytes no holding is on would never be swept, so a new blob's bytes go too.
            if planned.created
                && let Err(e) = self.backing.remove(hash)
            {
                eprintln!("removing the bytes of an unrecorded upload failed: {e}");
            }
            ApiError::internal(e)
        })
    }

    /// Ends only `owner`'s holding on the blob; the bytes go when it was the last.
    ///
    /// # Errors
    /// [`ApiError::NotFound`] when no one holds the blob, [`ApiError::Forbidden`] when others do
    /// and `owner` does not.
    pub fn end_holding(&self, hash: &BlobHash, owner: &str, now: u64) -> Result<(), ApiError> {
        let _writing = self.writing();
        self.backing
            .end_holding(hash, owner)
            .map_err(unavailable_or_internal)?;
        if !self
            .holdings
            .end_holding(hash, owner, now)
            .map_err(ApiError::internal)?
        {
            // A blob no one holds is not here to delete; one held only by others is not yours.
            if self
                .holdings
                .live_blob(hash, now)
                .map_err(ApiError::internal)?
                .is_none()
            {
                return Err(ApiError::NotFound);
            }
            return Err(ApiError::Forbidden(
                "you hold nothing on this blob, so you cannot delete it".into(),
            ));
        }
        // The holding is ended and reads already 404, so a failed collection is the sweep's to
        // retry, not a failed delete.
        if let Err(e) = self.collect_unheld(now) {
            eprintln!("collecting unheld blobs after a delete failed: {e}");
        }
        Ok(())
    }

    /// Takes down every blob on the takedown list and logs the list in force. Blobs never held are
    /// no-ops, so the list may name hashes this server has not seen. Run at startup.
    ///
    /// # Errors
    /// Fails on a database or file error, which should stop startup: a listed blob must not stay up.
    pub fn take_down(&self, now: u64) -> Result<(), Box<dyn std::error::Error>> {
        let mut listed: Vec<&str> = self.taken_down.iter().map(BlobHash::as_str).collect();
        listed.sort_unstable();
        eprintln!(
            "takedown list in force ({}): {}",
            listed.len(),
            listed.join(",")
        );
        let _writing = self.writing();
        for hash in &self.taken_down {
            // Bytes with no row (a part-finished upload) go too.
            self.backing.remove(hash)?;
            let ended = self.holdings.end_all_holdings(hash)?;
            if ended > 0 {
                eprintln!("takedown ended {ended} holding(s) on {hash}");
            }
        }
        self.collect_unheld(now)?;
        Ok(())
    }

    /// Ends the holdings expired at `now` and deletes the bytes of every blob left unheld.
    /// Returns how many blobs were deleted.
    ///
    /// # Errors
    /// Fails on a database or file error; the next pass retries what was missed.
    pub fn sweep(&self, now: u64) -> Result<usize, Box<dyn std::error::Error>> {
        let _writing = self.writing();
        self.collect_unheld(now)
    }

    /// The caller holds the write lock.
    fn collect_unheld(&self, now: u64) -> Result<usize, Box<dyn std::error::Error>> {
        let unheld = self.holdings.sweep(now)?;
        for hash in &unheld {
            self.backing.remove(hash)?;
            self.holdings.forget(hash)?;
        }
        Ok(unheld.len())
    }

    /// A blob read: the blob's facts and bytes, if any holding on it is live at `now`.
    ///
    /// # Errors
    /// [`ApiError::NotFound`] for a blob no live holding is on (the backing is not asked), or
    /// whose bytes are gone; [`ApiError::Unavailable`] when the backing does not answer in time;
    /// [`ApiError::BadGateway`] when the bytes it gives do not hash to the name.
    pub fn read(&self, hash: &BlobHash, now: u64) -> Result<(BlobInfo, Vec<u8>), ApiError> {
        let info = self
            .holdings
            .live_blob(hash, now)
            .map_err(ApiError::internal)?
            .ok_or(ApiError::NotFound)?;
        let bytes = self.backing.fetch(hash).map_err(|e| match e {
            BackingError::NotFound(_) => ApiError::NotFound,
            e => unavailable_or_internal(e),
        })?;
        // A backing may answer from one copy that nobody checked: serve only the named bytes.
        if BlobHash::of(&bytes) != *hash {
            eprintln!(
                "the backing gave bytes for {hash} that hash to {}",
                BlobHash::of(&bytes)
            );
            return Err(ApiError::BadGateway(
                "the blob could not be read intact".into(),
            ));
        }
        Ok((info, bytes))
    }

    /// The blobs `owner` holds live at `now`, newest first, paged by `cursor` and `limit`.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn list(
        &self,
        owner: &str,
        now: u64,
        cursor: Option<&BlobHash>,
        limit: Option<u32>,
    ) -> Result<Vec<(BlobHash, BlobInfo)>, ApiError> {
        self.holdings
            .list(owner, now, cursor, limit)
            .map_err(ApiError::internal)
    }

    /// Keeps a verified report for the operator; it changes nothing else.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn keep_report(&self, report: &Report, now: u64) -> Result<(), ApiError> {
        self.holdings
            .keep_report(report, now)
            .map_err(ApiError::internal)
    }
}

/// The write lock held for a write; counts the write when released.
struct Writing<'a> {
    _lock: std::sync::MutexGuard<'a, ()>,
    writes: &'a AtomicU64,
}

impl Drop for Writing<'_> {
    fn drop(&mut self) {
        // Counted while the lock is still held: fields drop after this.
        self.writes.fetch_add(1, Ordering::SeqCst);
    }
}

fn unavailable_or_internal(e: BackingError) -> ApiError {
    match e {
        BackingError::Unavailable(detail) => {
            eprintln!("the backing is unavailable: {detail}");
            ApiError::Unavailable
        }
        e => ApiError::internal(e),
    }
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderMap;

    use super::*;
    use crate::backing::HoldingRecord;

    const RETENTION: u64 = 100;
    const OWNER: &str = "aa";
    const OTHER: &str = "bb";

    fn payment() -> Payment {
        let mut headers = HeaderMap::new();
        headers.insert("x-toon-payer", "payer".parse().unwrap());
        headers.insert("x-toon-amount", "1".parse().unwrap());
        headers.insert("x-toon-chain", "evm:31337".parse().unwrap());
        Payment::from_headers(&headers).unwrap()
    }

    fn policy(cap: u64) -> Policy {
        Policy::new(1000, None, Some(cap))
    }

    fn open(dir: &Path, cap: u64, taken_down: &[&BlobHash]) -> Keeping {
        let taken_down = taken_down.iter().map(|h| (*h).clone()).collect();
        Keeping::open(dir, policy(cap), RETENTION, taken_down).unwrap()
    }

    fn keep(keeping: &Keeping, owner: &str, bytes: &[u8], now: u64) -> Result<Recorded, ApiError> {
        keeping.accept(
            &BlobHash::of(bytes),
            "text/plain",
            bytes,
            owner,
            &payment(),
            now,
        )
    }

    fn live(keeping: &Keeping, bytes: &[u8], now: u64) -> bool {
        keeping.read(&BlobHash::of(bytes), now).is_ok()
    }

    fn on_disk(keeping: &Keeping, bytes: &[u8]) -> bool {
        keeping.backing.path(&BlobHash::of(bytes)).exists()
    }

    #[test]
    fn on_the_disk_backing_reconciling_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        keep(&keeping, OWNER, b"hello", 1000).unwrap();
        assert_eq!(keeping.reconcile(1001).unwrap(), None);
        assert!(live(&keeping, b"hello", 1001));
        assert_eq!(keeping.list(OWNER, 1001, None, None).unwrap().len(), 1);
    }

    /// The disk backing, claiming to keep no records, that stops in `records` until let go.
    struct EmptyWhenRead {
        disk: DiskBacking,
        entered: std::sync::Barrier,
        let_go: std::sync::Barrier,
    }

    impl Backing for EmptyWhenRead {
        fn keep(&self, h: &BlobHash, b: &[u8], r: &HoldingRecord) -> Result<(), BackingError> {
            self.disk.keep(h, b, r)
        }
        fn set_record(&self, h: &BlobHash, r: &HoldingRecord) -> Result<(), BackingError> {
            self.disk.set_record(h, r)
        }
        fn end_holding(&self, h: &BlobHash, owner: &str) -> Result<(), BackingError> {
            self.disk.end_holding(h, owner)
        }
        fn remove(&self, h: &BlobHash) -> Result<(), BackingError> {
            self.disk.remove(h)
        }
        fn fetch(&self, h: &BlobHash) -> Result<Vec<u8>, BackingError> {
            self.disk.fetch(h)
        }
        fn records(&self) -> Result<Option<Vec<(BlobHash, HoldingRecord)>>, BackingError> {
            self.entered.wait();
            self.let_go.wait();
            Ok(Some(Vec::new()))
        }
        fn status(&self) -> Result<crate::backing::BackingStatus, BackingError> {
            self.disk.status()
        }
    }

    #[test]
    fn records_read_while_a_write_happened_change_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let backing = EmptyWhenRead {
            disk: DiskBacking::open(dir.path()).unwrap(),
            entered: std::sync::Barrier::new(2),
            let_go: std::sync::Barrier::new(2),
        };
        let keeping =
            Keeping::with_backing(dir.path(), backing, policy(1000), RETENTION, HashSet::new())
                .unwrap();
        let hash = BlobHash::of(b"hello");
        std::thread::scope(|scope| {
            let reconciling = scope.spawn(|| keeping.reconcile(1000).unwrap());
            keeping.backing.entered.wait();
            keeping
                .accept(&hash, "text/plain", b"hello", OWNER, &payment(), 1000)
                .unwrap();
            keeping.backing.let_go.wait();
            // The records were read before the upload: they would wrongly drop it.
            assert_eq!(reconciling.join().unwrap(), None);
        });
        assert!(keeping.read(&hash, 1001).is_ok());
    }

    #[test]
    fn a_kept_blob_reads_back_until_its_holding_expires() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        let recorded = keep(&keeping, OWNER, b"hello", 1000).unwrap();
        assert!(recorded.created);
        assert_eq!(recorded.sunset, 1000 + RETENTION);
        let (info, bytes) = keeping
            .read(&BlobHash::of(b"hello"), 1000 + RETENTION - 1)
            .unwrap();
        assert_eq!((info.size, bytes.as_slice()), (5, &b"hello"[..]));
        assert!(!live(&keeping, b"hello", 1000 + RETENTION));
    }

    #[test]
    fn the_sweep_deletes_the_bytes_of_an_expired_blob_and_only_then() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        keep(&keeping, OWNER, b"hello", 1000).unwrap();
        assert_eq!(keeping.sweep(1000 + RETENTION - 1).unwrap(), 0);
        assert!(on_disk(&keeping, b"hello"));
        assert_eq!(keeping.sweep(1000 + RETENTION).unwrap(), 1);
        assert!(!on_disk(&keeping, b"hello"));
        // Kept afresh after the sweep.
        assert!(keep(&keeping, OWNER, b"hello", 2000).unwrap().created);
        assert!(live(&keeping, b"hello", 2000));
    }

    #[test]
    fn a_blob_outlives_its_first_holding_while_another_is_live() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        keep(&keeping, OWNER, b"hello", 1000).unwrap();
        let second = keep(&keeping, OTHER, b"hello", 1050).unwrap();
        assert!(!second.created);
        assert_eq!(second.sunset, 1050 + RETENTION);
        keeping.sweep(1000 + RETENTION).unwrap();
        assert!(on_disk(&keeping, b"hello"));
        assert!(live(&keeping, b"hello", 1000 + RETENTION));
        keeping.sweep(1050 + RETENTION).unwrap();
        assert!(!on_disk(&keeping, b"hello"));
    }

    #[test]
    fn the_bytes_go_when_the_last_holding_is_ended() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        let hash = BlobHash::of(b"hello");
        keep(&keeping, OWNER, b"hello", 1000).unwrap();
        keep(&keeping, OTHER, b"hello", 1000).unwrap();

        keeping.end_holding(&hash, OWNER, 1001).unwrap();
        assert!(on_disk(&keeping, b"hello"));
        assert!(live(&keeping, b"hello", 1001));
        assert!(matches!(
            keeping.end_holding(&hash, OWNER, 1001),
            Err(ApiError::Forbidden(_))
        ));

        keeping.end_holding(&hash, OTHER, 1002).unwrap();
        assert!(!on_disk(&keeping, b"hello"));
        assert!(!live(&keeping, b"hello", 1002));
        assert!(matches!(
            keeping.end_holding(&hash, OTHER, 1002),
            Err(ApiError::NotFound)
        ));
    }

    #[test]
    fn a_taken_down_blob_is_gone_after_a_restart_and_refused_from_then_on() {
        let dir = tempfile::tempdir().unwrap();
        let hash = BlobHash::of(b"hello");
        {
            let keeping = open(dir.path(), 1000, &[]);
            keep(&keeping, OWNER, b"hello", 1000).unwrap();
            keep(&keeping, OTHER, b"hello", 1000).unwrap();
            keep(&keeping, OWNER, b"kept", 1000).unwrap();
        }
        let keeping = open(dir.path(), 1000, &[&hash]);
        keeping.take_down(1001).unwrap();
        assert!(!live(&keeping, b"hello", 1001));
        assert!(!on_disk(&keeping, b"hello"));
        assert_eq!(keeping.list(OWNER, 1001, None, None).unwrap().len(), 1);
        assert!(live(&keeping, b"kept", 1001));
        assert!(matches!(
            keep(&keeping, OWNER, b"hello", 1002),
            Err(ApiError::TakenDown)
        ));
        let candidate = Candidate {
            size: 5,
            content_type: "text/plain".into(),
            hash: Some(hash),
        };
        assert!(matches!(
            keeping.preflight(&candidate, 1002),
            Err(ApiError::TakenDown)
        ));
    }

    #[test]
    fn a_takedown_removes_bytes_that_have_no_holding() {
        let dir = tempfile::tempdir().unwrap();
        let hash = BlobHash::of(b"orphan");
        let keeping = open(dir.path(), 1000, &[&hash]);
        std::fs::create_dir_all(keeping.backing.path(&hash).parent().unwrap()).unwrap();
        std::fs::write(keeping.backing.path(&hash), b"orphan").unwrap();
        keeping.take_down(1000).unwrap();
        assert!(!on_disk(&keeping, b"orphan"));
    }

    #[test]
    fn bytes_that_do_not_hash_to_the_name_are_never_served() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        keep(&keeping, OWNER, b"hello", 1000).unwrap();
        std::fs::write(keeping.backing.path(&BlobHash::of(b"hello")), b"jello").unwrap();
        assert!(matches!(
            keeping.read(&BlobHash::of(b"hello"), 1001),
            Err(ApiError::BadGateway(_))
        ));
    }

    #[test]
    fn holdings_and_bytes_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        keep(&open(dir.path(), 1000, &[]), OWNER, b"hello", 1000).unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        assert!(live(&keeping, b"hello", 1001));
        assert!(!live(&keeping, b"hello", 1000 + RETENTION));
    }

    #[test]
    fn the_storage_cap_counts_live_bytes_and_expired_ones_free_room() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 8, &[]);
        keep(&keeping, OWNER, b"12345", 1000).unwrap();
        assert!(matches!(
            keep(&keeping, OWNER, b"6789", 1000),
            Err(ApiError::StorageFull)
        ));
        assert!(!on_disk(&keeping, b"6789"));
        // The expired blob no longer counts.
        keep(&keeping, OWNER, b"6789", 1000 + RETENTION).unwrap();
    }

    #[test]
    fn an_existing_blob_is_never_refused_for_space_and_its_holding_is_extended() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 5, &[]);
        keep(&keeping, OWNER, b"12345", 1000).unwrap();
        let again = keep(&keeping, OWNER, b"12345", 1050).unwrap();
        assert!(!again.created);
        assert_eq!(again.sunset, 1000 + RETENTION + RETENTION);
        keep(&keeping, OTHER, b"12345", 1050).unwrap();
    }

    #[test]
    fn with_no_cap_set_nothing_is_accepted() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = Keeping::open(
            dir.path(),
            Policy::new(1000, None, None),
            RETENTION,
            HashSet::new(),
        )
        .unwrap();
        assert!(matches!(
            keep(&keeping, OWNER, b"hello", 1000),
            Err(ApiError::StorageFull)
        ));
    }

    #[test]
    fn a_refused_blob_leaves_no_bytes_and_no_holding() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = Keeping::open(
            dir.path(),
            Policy::new(1000, Some(&["image/png".to_owned()]), Some(1000)),
            RETENTION,
            HashSet::new(),
        )
        .unwrap();
        assert!(matches!(
            keep(&keeping, OWNER, b"hello", 1000),
            Err(ApiError::UnsupportedType(_))
        ));
        assert!(!on_disk(&keeping, b"hello"));
        assert!(keeping.list(OWNER, 1000, None, None).unwrap().is_empty());
    }

    #[test]
    fn the_list_holds_only_live_blobs() {
        let dir = tempfile::tempdir().unwrap();
        let keeping = open(dir.path(), 1000, &[]);
        keep(&keeping, OWNER, b"old", 1000).unwrap();
        keep(&keeping, OWNER, b"new", 1060).unwrap();
        let listed = |now| keeping.list(OWNER, now, None, None).unwrap().len();
        assert_eq!(listed(1060), 2);
        assert_eq!(listed(1000 + RETENTION), 1);
        assert_eq!(listed(1060 + RETENTION), 0);
    }
}
