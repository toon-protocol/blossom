//! Blob metadata, holdings and kept reports, in SQLite.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, OptionalExtension, params};

use crate::backing::HoldingRecord;
use crate::hash::BlobHash;
use crate::keeping::PaidBlob;
use crate::payment::Payment;
use crate::report::Report;

/// What the blob app knows about a blob that has at least one live holding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BlobInfo {
    pub size: u64,
    pub content_type: String,
    pub uploaded: u64,
    /// The latest expiry across the blob's live holdings: when its bytes may go.
    pub sunset: u64,
}

/// What a paid upload recorded: the blob as first recorded (a later upload of the same bytes keeps
/// the first `uploaded` and type while any holding on it is live), the expiry of this owner's
/// holding, and the blob's sunset.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recorded {
    /// Whether this call recorded the blob afresh: no `blobs` row existed for it, or none of its
    /// holdings was live.
    pub created: bool,
    pub content_type: String,
    pub uploaded: u64,
    pub expires_at: u64,
    /// The latest expiry across the blob's live holdings, this one included.
    pub sunset: u64,
}

/// A paid upload's holding, worked out before anything is written, so the backing can keep it
/// first and the database can record exactly the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Planned {
    /// Whether the blob is recorded afresh: none of its holdings is live.
    pub created: bool,
    pub record: HoldingRecord,
}

/// A holding's facts as the database keeps them: expiry, the blob's size, type and upload time,
/// then payer, amount and chain.
type Facts = (u64, u64, String, u64, String, String, String);

/// How [`Holdings::reconcile`] changed the holdings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reconciled {
    pub added: usize,
    pub dropped: usize,
    pub corrected: usize,
}

pub struct Holdings {
    db: Mutex<Connection>,
}

impl Holdings {
    /// # Errors
    /// Fails if the database cannot be opened or migrated.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        Self::init(Connection::open(path)?)
    }

    /// Opens the database at `path` only to read it: nothing is created, migrated or written.
    ///
    /// # Errors
    /// Fails if there is no database at `path` or it cannot be read.
    pub fn open_read_only(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open_with_flags(
            path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        Ok(Self { db: Mutex::new(db) })
    }

    fn init(db: Connection) -> rusqlite::Result<Self> {
        db.execute_batch(
            "PRAGMA journal_mode = WAL;
             CREATE TABLE IF NOT EXISTS blobs (
                 sha256 TEXT PRIMARY KEY,
                 size INTEGER NOT NULL,
                 content_type TEXT NOT NULL,
                 uploaded INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS holdings (
                 sha256 TEXT NOT NULL REFERENCES blobs(sha256),
                 owner TEXT NOT NULL,
                 expires_at INTEGER NOT NULL,
                 payer TEXT NOT NULL,
                 amount TEXT NOT NULL,
                 chain TEXT NOT NULL,
                 PRIMARY KEY (sha256, owner)
             );
             CREATE TABLE IF NOT EXISTS reports (
                 event_id TEXT NOT NULL,
                 sha256 TEXT NOT NULL,
                 reporter TEXT NOT NULL,
                 report_type TEXT NOT NULL,
                 content TEXT NOT NULL,
                 received_at INTEGER NOT NULL,
                 event TEXT NOT NULL,
                 PRIMARY KEY (event_id, sha256)
             );",
        )?;
        Ok(Self { db: Mutex::new(db) })
    }

    fn db(&self) -> MutexGuard<'_, Connection> {
        self.db.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Keeps a verified report about a blob for the operator. It touches no holding and no blob
    /// row: a report is only read, never acted on. The same event reported twice is kept once.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn keep_report(&self, report: &Report, now: u64) -> rusqlite::Result<()> {
        let mut db = self.db();
        let tx = db.transaction()?;
        for (hash, report_type) in report.blobs() {
            tx.execute(
                "INSERT OR IGNORE INTO reports
                     (event_id, sha256, reporter, report_type, content, received_at, event)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    report.event_id(),
                    hash.as_str(),
                    report.reporter(),
                    report_type,
                    report.content(),
                    now,
                    report.raw()
                ],
            )?;
        }
        tx.commit()
    }

    /// Plans a paid upload as the owner's holding on the blob, changing nothing. The holding's
    /// expiry becomes `max(now, current expiry) + retention`. A blob with no live holding left is
    /// planned afresh, as if the sweep had already run, with this upload's type and `now` as its
    /// upload time; otherwise it keeps the type and upload time it was first recorded with.
    ///
    /// The plan holds while nothing else writes, so plan and record under one write lock.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn plan(&self, blob: &PaidBlob, now: u64, retention: u64) -> rusqlite::Result<Planned> {
        let (hash, owner) = (&blob.hash, blob.owner.as_str());
        let live = self.live_blob(hash, now)?;
        let current: Option<u64> = self
            .db()
            .query_row(
                "SELECT expires_at FROM holdings WHERE sha256 = ?1 AND owner = ?2",
                params![hash.as_str(), owner],
                |row| row.get(0),
            )
            .optional()?;
        let created = live.is_none();
        let (content_type, uploaded) = live.map_or((blob.content_type.clone(), now), |b| {
            (b.content_type, b.uploaded)
        });
        Ok(Planned {
            created,
            record: HoldingRecord {
                owner: owner.to_owned(),
                expires_at: current.map_or(now, |c| c.max(now)) + retention,
                size: blob.size(),
                content_type,
                uploaded,
                payment: blob.payment.clone(),
            },
        })
    }

    /// Records a planned holding. A blob planned afresh replaces whatever row its expired
    /// holdings left. The payer, amount and chain are kept in their own columns, apart from the
    /// owner.
    ///
    /// # Errors
    /// Fails on a database error; nothing is recorded then.
    pub fn record_plan(
        &self,
        hash: &BlobHash,
        planned: &Planned,
        now: u64,
    ) -> rusqlite::Result<Recorded> {
        let record = &planned.record;
        let mut db = self.db();
        let tx = db.transaction()?;
        tx.execute(
            "INSERT INTO blobs (sha256, size, content_type, uploaded) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (sha256) DO UPDATE SET
                 size = excluded.size, content_type = excluded.content_type,
                 uploaded = excluded.uploaded
             WHERE NOT EXISTS (
                 SELECT 1 FROM holdings WHERE sha256 = excluded.sha256 AND expires_at > ?5
             )",
            params![
                hash.as_str(),
                record.size,
                record.content_type,
                record.uploaded,
                now
            ],
        )?;
        tx.execute(
            "INSERT INTO holdings (sha256, owner, expires_at, payer, amount, chain)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT (sha256, owner) DO UPDATE SET
                 expires_at = excluded.expires_at, payer = excluded.payer,
                 amount = excluded.amount, chain = excluded.chain",
            params![
                hash.as_str(),
                record.owner,
                record.expires_at,
                record.payment.payer(),
                record.payment.amount().to_string(),
                record.payment.chain()
            ],
        )?;
        let sunset: u64 = tx.query_row(
            "SELECT MAX(expires_at) FROM holdings WHERE sha256 = ?1",
            params![hash.as_str()],
            |row| row.get(0),
        )?;
        tx.commit()?;
        Ok(Recorded {
            created: planned.created,
            content_type: record.content_type.clone(),
            uploaded: record.uploaded,
            expires_at: record.expires_at,
            sunset,
        })
    }

    /// Makes the holdings exactly `records`, each a live holding, but for the blobs in `leave`,
    /// whose holdings stay as they are: holdings missing are added, holdings not among them are
    /// ended, and ones that differ are corrected, with each blob's size, type and upload time
    /// taken from its records. Blobs left with no holding are for the collection the caller runs
    /// next. `records` names no blob in `leave`.
    ///
    /// # Errors
    /// Fails on a database error; nothing is changed then.
    pub fn reconcile(
        &self,
        records: &[(BlobHash, HoldingRecord)],
        leave: &HashSet<BlobHash>,
    ) -> rusqlite::Result<Reconciled> {
        let mut db = self.db();
        let tx = db.transaction()?;
        let mut held: HashMap<(String, String), Facts> = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT h.sha256, h.owner, h.expires_at, b.size, b.content_type, b.uploaded,
                        h.payer, h.amount, h.chain
                 FROM holdings h JOIN blobs b ON b.sha256 = h.sha256",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    (row.get(0)?, row.get(1)?),
                    (
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                        row.get(7)?,
                        row.get(8)?,
                    ),
                ))
            })?;
            for row in rows {
                let (key, value): ((String, String), Facts) = row?;
                if BlobHash::parse(&key.0).is_some_and(|hash| leave.contains(&hash)) {
                    continue;
                }
                held.insert(key, value);
            }
        }
        let mut reconciled = Reconciled::default();
        for (hash, record) in records {
            let wanted = (
                record.expires_at,
                record.size,
                record.content_type.clone(),
                record.uploaded,
                record.payment.payer().to_owned(),
                record.payment.amount().to_string(),
                record.payment.chain().to_owned(),
            );
            match held.remove(&(hash.as_str().to_owned(), record.owner.clone())) {
                None => reconciled.added += 1,
                Some(current) if current != wanted => reconciled.corrected += 1,
                Some(_) => continue,
            }
            tx.execute(
                "INSERT INTO blobs (sha256, size, content_type, uploaded) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT (sha256) DO UPDATE SET
                     size = excluded.size, content_type = excluded.content_type,
                     uploaded = excluded.uploaded",
                params![
                    hash.as_str(),
                    record.size,
                    record.content_type,
                    record.uploaded
                ],
            )?;
            tx.execute(
                "INSERT INTO holdings (sha256, owner, expires_at, payer, amount, chain)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT (sha256, owner) DO UPDATE SET
                     expires_at = excluded.expires_at, payer = excluded.payer,
                     amount = excluded.amount, chain = excluded.chain",
                params![
                    hash.as_str(),
                    record.owner,
                    record.expires_at,
                    record.payment.payer(),
                    record.payment.amount().to_string(),
                    record.payment.chain()
                ],
            )?;
        }
        for (sha256, owner) in held.keys() {
            tx.execute(
                "DELETE FROM holdings WHERE sha256 = ?1 AND owner = ?2",
                params![sha256, owner],
            )?;
            reconciled.dropped += 1;
        }
        tx.commit()?;
        Ok(reconciled)
    }

    /// Ends the owner's live holding on the blob; true if there was one to end. Other owners'
    /// holdings are untouched. The bytes of a blob left with no holding are removed by the sweep
    /// pass the caller runs next.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn end_holding(&self, hash: &BlobHash, owner: &str, now: u64) -> rusqlite::Result<bool> {
        let ended = self.db().execute(
            "DELETE FROM holdings WHERE sha256 = ?1 AND owner = ?2 AND expires_at > ?3",
            params![hash.as_str(), owner, now],
        )?;
        Ok(ended > 0)
    }

    /// The blobs the owner holds live at `now`, newest upload first, at most `limit` of them.
    /// With a `cursor`, the page starts just after that blob in this order (BUD-12); a cursor
    /// naming a blob this server no longer knows gives an empty page.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn list(
        &self,
        owner: &str,
        now: u64,
        cursor: Option<&BlobHash>,
        limit: Option<u32>,
    ) -> rusqlite::Result<Vec<(BlobHash, BlobInfo)>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT b.sha256, b.size, b.content_type, b.uploaded,
                    (SELECT MAX(expires_at) FROM holdings WHERE sha256 = b.sha256 AND expires_at > ?2)
             FROM blobs b JOIN holdings h ON h.sha256 = b.sha256
             WHERE h.owner = ?1 AND h.expires_at > ?2
               AND (?3 IS NULL OR EXISTS (
                   SELECT 1 FROM blobs c WHERE c.sha256 = ?3
                   AND (b.uploaded < c.uploaded OR (b.uploaded = c.uploaded AND b.sha256 > c.sha256))
               ))
             ORDER BY b.uploaded DESC, b.sha256
             LIMIT ?4",
        )?;
        let cursor = cursor.map(BlobHash::as_str);
        let limit = limit.map_or(-1, i64::from);
        let rows = stmt.query_map(params![owner, now, cursor, limit], |row| {
            Ok((
                row.get::<_, String>(0)?,
                BlobInfo {
                    size: row.get(1)?,
                    content_type: row.get(2)?,
                    uploaded: row.get(3)?,
                    sunset: row.get(4)?,
                },
            ))
        })?;
        let mut blobs = Vec::new();
        for row in rows {
            let (hash, info) = row?;
            if let Some(hash) = BlobHash::parse(&hash) {
                blobs.push((hash, info));
            }
        }
        Ok(blobs)
    }

    /// Ends the holdings that expired at or before `now` and returns every blob left with none, so
    /// their bytes can be deleted and then the blobs forgotten. A blob stays listed until it is
    /// forgotten, so a pass that fails part-way is finished by the next.
    ///
    /// # Errors
    /// Fails on a database error; nothing is ended then.
    pub fn sweep(&self, now: u64) -> rusqlite::Result<Vec<BlobHash>> {
        let db = self.db();
        db.execute("DELETE FROM holdings WHERE expires_at <= ?1", params![now])?;
        let mut stmt = db.prepare(
            "SELECT sha256 FROM blobs WHERE sha256 NOT IN (SELECT sha256 FROM holdings)",
        )?;
        let unheld: Vec<String> = stmt
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(unheld.iter().filter_map(|h| BlobHash::parse(h)).collect())
    }

    /// The holdings expired at `now` on blobs another holding still keeps live, as (blob, owner).
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn expired_on_kept_blobs(&self, now: u64) -> rusqlite::Result<Vec<(BlobHash, String)>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT h.sha256, h.owner FROM holdings h
             WHERE h.expires_at <= ?1 AND EXISTS (
                 SELECT 1 FROM holdings l WHERE l.sha256 = h.sha256 AND l.expires_at > ?1
             )
             ORDER BY h.sha256, h.owner",
        )?;
        let rows = stmt.query_map(params![now], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut expired = Vec::new();
        for row in rows {
            let (hash, owner) = row?;
            if let Some(hash) = BlobHash::parse(&hash) {
                expired.push((hash, owner));
            }
        }
        Ok(expired)
    }

    /// Ends every owner's holding on the blob, live or not; returns how many were ended. The bytes
    /// are removed by the collection the caller runs next.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn end_all_holdings(&self, hash: &BlobHash) -> rusqlite::Result<usize> {
        self.db().execute(
            "DELETE FROM holdings WHERE sha256 = ?1",
            params![hash.as_str()],
        )
    }

    /// Forgets the blob if no holding is left on it; call once its bytes are deleted.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn forget(&self, hash: &BlobHash) -> rusqlite::Result<()> {
        self.db().execute(
            "DELETE FROM blobs WHERE sha256 = ?1
             AND sha256 NOT IN (SELECT sha256 FROM holdings)",
            params![hash.as_str()],
        )?;
        Ok(())
    }

    /// The bytes kept at `now`: the size of every blob with a live holding, each counted once.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn kept_bytes(&self, now: u64) -> rusqlite::Result<u64> {
        self.db().query_row(
            "SELECT COALESCE(SUM(size), 0) FROM blobs
             WHERE sha256 IN (SELECT sha256 FROM holdings WHERE expires_at > ?1)",
            params![now],
            |row| row.get(0),
        )
    }

    /// Every holding live at `now`, as the record a backing keeps for it, grouped by blob.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn live_records(&self, now: u64) -> rusqlite::Result<Vec<(BlobHash, HoldingRecord)>> {
        let db = self.db();
        let mut stmt = db.prepare(
            "SELECT b.sha256, h.owner, h.expires_at, b.size, b.content_type, b.uploaded,
                    h.payer, h.amount, h.chain
             FROM blobs b JOIN holdings h ON h.sha256 = b.sha256
             WHERE h.expires_at > ?1
             ORDER BY b.sha256, h.owner",
        )?;
        let rows = stmt.query_map(params![now], |row| {
            let amount: String = row.get(7)?;
            let amount = amount.parse::<u128>().map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, e.into())
            })?;
            Ok((
                row.get::<_, String>(0)?,
                HoldingRecord {
                    owner: row.get(1)?,
                    expires_at: row.get(2)?,
                    size: row.get(3)?,
                    content_type: row.get(4)?,
                    uploaded: row.get(5)?,
                    payment: Payment::new(row.get(6)?, amount, row.get(8)?),
                },
            ))
        })?;
        let mut records = Vec::new();
        for row in rows {
            let (hash, record) = row?;
            if let Some(hash) = BlobHash::parse(&hash) {
                records.push((hash, record));
            }
        }
        Ok(records)
    }

    /// The blob, if any holding on it is still live at `now`.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn live_blob(&self, hash: &BlobHash, now: u64) -> rusqlite::Result<Option<BlobInfo>> {
        self.db()
            .query_row(
                "SELECT b.size, b.content_type, b.uploaded, MAX(h.expires_at)
             FROM blobs b JOIN holdings h ON h.sha256 = b.sha256
             WHERE b.sha256 = ?1 AND h.expires_at > ?2
             GROUP BY b.sha256",
                params![hash.as_str(), now],
                |row| {
                    Ok(BlobInfo {
                        size: row.get(0)?,
                        content_type: row.get(1)?,
                        uploaded: row.get(2)?,
                        sunset: row.get(3)?,
                    })
                },
            )
            .optional()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Plans and records a one-byte blob, as Keeping does under its write lock.
    trait Record {
        fn record(
            &self,
            hash: &BlobHash,
            content_type: &str,
            owner: &str,
            now: u64,
            retention: u64,
        ) -> rusqlite::Result<Recorded>;
    }

    impl Record for Holdings {
        fn record(
            &self,
            hash: &BlobHash,
            content_type: &str,
            owner: &str,
            now: u64,
            retention: u64,
        ) -> rusqlite::Result<Recorded> {
            let blob = PaidBlob {
                hash: hash.clone(),
                bytes: axum::body::Bytes::from_static(b"x"),
                content_type: content_type.into(),
                owner: owner.into(),
                payment: Payment::example(),
            };
            let planned = self.plan(&blob, now, retention)?;
            self.record_plan(hash, &planned, now)
        }
    }

    #[test]
    fn reupload_extends_from_the_later_of_now_and_expiry() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let hash = BlobHash::of(b"x");
        assert_eq!(
            h.record(&hash, "text/plain", "o", 100, 50)
                .unwrap()
                .expires_at,
            150
        );
        assert_eq!(
            h.record(&hash, "text/plain", "o", 120, 50)
                .unwrap()
                .expires_at,
            200
        );
        assert_eq!(
            h.record(&hash, "text/plain", "o", 500, 50)
                .unwrap()
                .expires_at,
            550
        );
    }

    #[test]
    fn holdings_of_two_owners_are_separate_and_sunset_is_the_latest() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let hash = BlobHash::of(b"x");
        h.record(&hash, "text/plain", "a", 100, 50).unwrap();
        h.record(&hash, "text/plain", "b", 200, 50).unwrap();
        assert_eq!(h.live_blob(&hash, 160).unwrap().unwrap().sunset, 250);
        assert!(h.live_blob(&hash, 250).unwrap().is_none());
    }

    #[test]
    fn sweep_ends_expired_holdings_and_returns_only_unheld_blobs() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let (x, y) = (BlobHash::of(b"x"), BlobHash::of(b"y"));
        h.record(&x, "text/plain", "a", 100, 50).unwrap();
        h.record(&x, "text/plain", "b", 200, 50).unwrap();
        h.record(&y, "text/plain", "a", 100, 50).unwrap();
        assert_eq!(h.sweep(160).unwrap(), vec![y.clone()]);
        // Until forgotten, an unheld blob is listed again, so a failed delete is retried.
        assert_eq!(h.sweep(160).unwrap(), vec![y.clone()]);
        h.forget(&y).unwrap();
        assert!(h.sweep(160).unwrap().is_empty());
        assert!(h.live_blob(&x, 160).unwrap().is_some());
        assert_eq!(h.sweep(250).unwrap(), vec![x]);
    }

    #[test]
    fn ending_a_holding_leaves_other_owners_and_list_shows_only_live_ones() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let hash = BlobHash::of(b"x");
        h.record(&hash, "text/plain", "a", 100, 50).unwrap();
        h.record(&hash, "text/plain", "b", 100, 100).unwrap();
        assert_eq!(h.list("a", 120, None, None).unwrap().len(), 1);
        assert!(!h.end_holding(&hash, "c", 120).unwrap());
        assert!(h.end_holding(&hash, "a", 120).unwrap());
        assert!(!h.end_holding(&hash, "a", 120).unwrap());
        assert!(h.list("a", 120, None, None).unwrap().is_empty());
        assert_eq!(h.live_blob(&hash, 120).unwrap().unwrap().sunset, 200);
        assert_eq!(h.list("b", 120, None, None).unwrap()[0].1.sunset, 200);
        assert!(h.list("b", 200, None, None).unwrap().is_empty());
    }

    #[test]
    fn ending_all_holdings_ends_every_owners_and_leaves_other_blobs() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let (x, y) = (BlobHash::of(b"x"), BlobHash::of(b"y"));
        for owner in ["a", "b"] {
            h.record(&x, "text/plain", owner, 100, 50).unwrap();
        }
        h.record(&y, "text/plain", "a", 100, 50).unwrap();
        assert_eq!(h.end_all_holdings(&x).unwrap(), 2);
        assert!(h.live_blob(&x, 120).unwrap().is_none());
        assert_eq!(h.list("a", 120, None, None).unwrap().len(), 1);
        assert!(h.list("b", 120, None, None).unwrap().is_empty());
        assert_eq!(h.sweep(120).unwrap(), vec![x]);
        assert!(h.live_blob(&y, 120).unwrap().is_some());
    }

    #[test]
    fn list_pages_by_limit_and_starts_after_the_cursor() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let blobs = [b"x", b"y", b"z"].map(|b| BlobHash::of(b));
        for (at, hash) in (100..).zip(&blobs) {
            h.record(hash, "text/plain", "a", at, 50).unwrap();
        }
        let page = |cursor: Option<&BlobHash>, limit| -> Vec<BlobHash> {
            h.list("a", 120, cursor, limit)
                .unwrap()
                .into_iter()
                .map(|(hash, _)| hash)
                .collect()
        };
        let newest_first: Vec<BlobHash> = blobs.iter().rev().cloned().collect();
        assert_eq!(page(None, None), newest_first);
        assert_eq!(page(None, Some(1)), newest_first[..1]);
        assert_eq!(page(Some(&newest_first[0]), Some(1)), newest_first[1..2]);
        assert_eq!(page(Some(&newest_first[1]), None), newest_first[2..]);
        assert!(page(Some(&newest_first[2]), None).is_empty());
        assert!(page(Some(&BlobHash::of(b"unknown")), None).is_empty());
    }

    #[test]
    fn sunset_is_the_latest_live_expiry_and_an_expired_blob_is_recorded_afresh() {
        let h = Holdings::init(Connection::open_in_memory().unwrap()).unwrap();
        let hash = BlobHash::of(b"x");
        h.record(&hash, "text/plain", "a", 100, 50).unwrap();
        h.record(&hash, "text/plain", "a", 100, 50).unwrap();
        let b = h.record(&hash, "image/png", "b", 120, 50).unwrap();
        assert_eq!((b.expires_at, b.sunset), (170, 200));
        assert_eq!((b.content_type.as_str(), b.uploaded), ("text/plain", 100));

        let again = h.record(&hash, "image/png", "a", 300, 50).unwrap();
        assert_eq!((again.expires_at, again.sunset), (350, 350));
        assert_eq!(
            (again.content_type.as_str(), again.uploaded),
            ("image/png", 300)
        );
    }
}
