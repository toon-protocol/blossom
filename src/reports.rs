//! Kept BUD-09 reports, in SQLite: the `reports` table of the same database file as the holdings.

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use rusqlite::{Connection, params};

use crate::report::Report;

pub struct Reports {
    db: Mutex<Connection>,
}

impl Reports {
    /// Opens the database at `path`, creating the `reports` table if it is not there.
    ///
    /// # Errors
    /// Fails if the database cannot be opened or migrated.
    pub fn open(path: &Path) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.execute_batch(
            "CREATE TABLE IF NOT EXISTS reports (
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

    /// Keeps a verified report about a blob for the operator, one row per reported blob, all in
    /// one transaction. The same event reported twice is kept once.
    ///
    /// # Errors
    /// Fails on a database error.
    pub fn keep(&self, report: &Report, now: u64) -> rusqlite::Result<()> {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hash::BlobHash;

    const A: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    const B: &str = "fcde2b2edba56bf408601fb721fe9b5c338d10ee429ea04fae5511b68fbf8fb9";

    fn report(event_id: &str) -> Report {
        Report::for_test(event_id, &[(A, "spam"), (B, "")], "because")
    }

    /// Every row as (event, sha256, type, reporter, content, `received_at`, raw event).
    fn rows(path: &Path) -> Vec<(String, String, String, String, String, u64, String)> {
        let db = Connection::open(path).unwrap();
        let mut stmt = db
            .prepare(
                "SELECT event_id, sha256, report_type, reporter, content, received_at, event
                 FROM reports ORDER BY event_id, sha256",
            )
            .unwrap();
        stmt.query_map([], |r| {
            Ok((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    #[test]
    fn keeps_one_row_per_reported_blob() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blossom.db");
        Reports::open(&path)
            .unwrap()
            .keep(&report("e1"), 77)
            .unwrap();
        let rows = rows(&path);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].1, A);
        assert_eq!(rows[0].2, "spam");
        assert_eq!(rows[1].1, B);
        assert_eq!(rows[1].2, "");
        assert_eq!((rows[0].0.as_str(), rows[0].5), ("e1", 77));
        assert_eq!(rows[0].3, "reporter");
        assert_eq!(rows[0].4, "because");
        assert_eq!(rows[0].6, "raw e1");
    }

    #[test]
    fn keeping_the_same_event_twice_stores_its_rows_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blossom.db");
        let reports = Reports::open(&path).unwrap();
        reports.keep(&report("e1"), 1).unwrap();
        reports.keep(&report("e1"), 2).unwrap();
        let rows = rows(&path);
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|r| r.5 == 1));
    }

    #[test]
    fn a_kept_report_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blossom.db");
        let reports = Reports::open(&path).unwrap();
        reports.keep(&report("e1"), 1).unwrap();
        drop(reports);
        let reopened = Reports::open(&path).unwrap();
        assert_eq!(rows(&path).len(), 2);
        reopened.keep(&report("e1"), 9).unwrap();
        reopened.keep(&report("e2"), 9).unwrap();
        assert_eq!(rows(&path).len(), 4);
    }

    #[test]
    fn opens_a_database_the_holdings_wrote_with_its_reports_in_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blossom.db");
        // The schema as the build before this module wrote it, with a report already kept.
        Connection::open(&path)
            .unwrap()
            .execute_batch(&format!(
                "PRAGMA journal_mode = WAL;
                 CREATE TABLE reports (
                     event_id TEXT NOT NULL,
                     sha256 TEXT NOT NULL,
                     reporter TEXT NOT NULL,
                     report_type TEXT NOT NULL,
                     content TEXT NOT NULL,
                     received_at INTEGER NOT NULL,
                     event TEXT NOT NULL,
                     PRIMARY KEY (event_id, sha256)
                 );
                 INSERT INTO reports VALUES ('old', '{A}', 'r', 'spam', 'c', 3, 'raw');"
            ))
            .unwrap();
        let reports = Reports::open(&path).unwrap();
        reports.keep(&report("new"), 4).unwrap();
        let rows = rows(&path);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].0, "new");
        assert_eq!(rows[2].0, "old");
        // The same database opens as holdings too, as the app does.
        crate::holdings::Holdings::open(&path).unwrap();
        let _ = BlobHash::parse(A).unwrap();
    }
}
