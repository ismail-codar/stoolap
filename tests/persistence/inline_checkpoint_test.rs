// Copyright 2025 Stoolap Contributors
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Without the cleanup thread, as in a browser, the commit that takes a
//! table past its hot row limit seals it: the hot store stays bounded and
//! the WAL is cut behind the volumes.

use std::path::Path;

use stoolap::Database;
use tempfile::tempdir;

fn int(db: &Database, sql: &str) -> i64 {
    db.query_one(sql, ()).expect(sql)
}

fn hot_rows(db: &Database, table: &str) -> i64 {
    for row in db.query("PRAGMA MEMORY_STATS", ()).expect("memory stats") {
        let row = row.expect("row");
        let name: String = row.get(0).expect("table_name");
        if name == table {
            return row.get(1).expect("hot_rows");
        }
    }
    0
}

fn insert_batch(db: &Database, from: i64, count: i64) {
    let mut sql = String::from("INSERT INTO t VALUES ");
    for i in from..from + count {
        if i != from {
            sql.push(',');
        }
        sql.push_str(&format!("({i}, 'row number {i} with some text')"));
    }
    db.execute(&sql, ()).expect("insert");
}

fn wal_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir.join("wal"))
        .map(|entries| {
            entries
                .filter_map(|e| e.ok()?.metadata().ok())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

#[test]
fn commits_without_the_cleanup_thread_keep_the_hot_store_bounded() {
    let dir = tempdir().expect("tempdir");
    let dsn = format!(
        "file://{}?cleanup=off&checkpoint_interval=0&hot_max_rows=10000",
        dir.path().display()
    );
    let db = Database::open(&dsn).expect("open");
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", ())
        .expect("create");
    let mut peak = 0;
    for batch in 0..100 {
        insert_batch(&db, batch * 1000 + 1, 1000);
        peak = peak.max(hot_rows(&db, "t"));
    }
    assert!(peak <= 20_000, "the hot store reached {peak} rows");
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 100_000);
    // About 5 MB of rows went through the log; the seals cut it
    let wal = wal_bytes(dir.path());
    assert!(wal < 2_000_000, "the WAL holds {wal} bytes");
    db.close().expect("close");
    drop(db);

    let db = Database::open(&dsn).expect("reopen");
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 100_000);
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t WHERE id % 1000 = 7"), 100);
}

#[test]
fn an_inline_seal_leaves_an_open_transaction_whole() {
    let dir = tempdir().expect("tempdir");
    let dsn = format!(
        "file://{}?cleanup=off&checkpoint_interval=0&hot_max_rows=500",
        dir.path().display()
    );
    let db = Database::open(&dsn).expect("open");
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)", ())
        .expect("create");
    let mut tx = db.begin().expect("begin");
    for i in 1_000_001..=1_000_100 {
        tx.execute("INSERT INTO t VALUES ($1, 'pending')", (i,))
            .expect("insert in transaction");
    }
    // Other commits pass the limit and seal while the transaction is open
    for batch in 0..5 {
        insert_batch(&db, batch * 1000 + 1, 1000);
    }
    assert!(hot_rows(&db, "t") <= 1000);
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 5000);
    let seen: i64 = tx
        .query_one("SELECT COUNT(*) FROM t WHERE v = 'pending'", ())
        .expect("count in transaction");
    assert_eq!(seen, 100);
    tx.commit().expect("commit");
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 5100);
    db.close().expect("close");
    drop(db);

    let db = Database::open(&dsn).expect("reopen");
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 5100);
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t WHERE v = 'pending'"), 100);
}

/// On a pool of slots in memory, which a test can crash
#[cfg(feature = "test-failpoints")]
mod on_slots {
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use stoolap::storage::fs::memory::{CrashMode, MemorySlots};
    use stoolap::storage::fs::slots::{SlotFs, SlotMedium};
    use stoolap::storage::fs::{self as sfs};
    use stoolap::Database;

    use super::int;

    fn open(root: &Path, medium: &Arc<MemorySlots>, options: &str) -> stoolap::Result<Database> {
        let pool = SlotFs::open(root, Arc::clone(medium) as Arc<dyn SlotMedium>).unwrap();
        sfs::mount(root, Arc::new(pool));
        Database::open(&format!(
            "file://{}?cleanup=off&checkpoint_interval=0&checkpoint_on_close=off&{options}",
            root.display()
        ))
    }

    fn root(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("stoolap-inline-{name}-{}", std::process::id()))
    }

    fn insert(db: &Database, from: i64, count: i64) -> stoolap::Result<()> {
        db.execute(
            &format!(
                "INSERT INTO t SELECT g.value, g.value FROM generate_series({from}, {}) g",
                from + count - 1
            ),
            (),
        )
        .map(|_| ())
    }

    /// A crash at any write, inline seals among them, loses no row a
    /// statement returned for, with every commit synced
    #[test]
    fn a_crash_inside_an_inline_seal_loses_no_committed_row() {
        let root = root("crash");
        let options = "sync_mode=full&hot_max_rows=100";
        let mut crash_at = 1;
        loop {
            let medium = Arc::new(MemorySlots::new(64));
            let db = open(&root, &medium, options).unwrap();
            db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", ())
                .unwrap();
            medium.crash_after(crash_at, CrashMode::Lose);
            let done = (0..6)
                .take_while(|step| insert(&db, step * 60 + 1, 60).is_ok())
                .count() as i64;
            let _ = db.close();
            drop(db);
            if !medium.has_crashed() {
                break;
            }
            let device = Arc::new(MemorySlots::from_image(medium.image()));
            let db = open(&root, &device, options)
                .unwrap_or_else(|e| panic!("crash at write {crash_at}: reopen: {e}"));
            let count = int(&db, "SELECT COUNT(*) FROM t");
            assert!(
                count == done * 60 || count == (done + 1) * 60,
                "crash at write {crash_at} after {done} inserts: {count} rows"
            );
            db.close().unwrap();
            crash_at += 1;
        }
        sfs::unmount(&root);
        assert!(crash_at > 20, "the inserts wrote only {crash_at} times");
    }

    /// With `sync_mode=normal` a commit is durable once `flush` returns
    #[test]
    fn normal_sync_makes_commits_durable_at_flush() {
        let root = root("flush");
        let options = "sync_mode=normal";
        let medium = Arc::new(MemorySlots::new(64));
        let db = open(&root, &medium, options).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", ())
            .unwrap();
        insert(&db, 1, 10).unwrap();
        let before = medium.image();
        db.flush().unwrap();
        let after = medium.image();
        db.close().unwrap();
        drop(db);

        // A crash before the flush may lose the rows, and the database opens
        let device = Arc::new(MemorySlots::from_image(before));
        let db = open(&root, &device, options).unwrap();
        let count = int(&db, "SELECT COUNT(*) FROM t");
        assert!(count == 0 || count == 10, "{count} rows");
        db.close().unwrap();
        drop(db);

        let device = Arc::new(MemorySlots::from_image(after));
        let db = open(&root, &device, options).unwrap();
        assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 10);
        db.close().unwrap();
        sfs::unmount(&root);
    }

    /// An inline seal that finds the pool full leaves the commit standing;
    /// the next explicit checkpoint gives the error
    #[test]
    fn a_full_pool_during_an_inline_seal_fails_no_commit() {
        let root = root("full");
        let options = "sync_mode=full&hot_max_rows=50";
        let medium = Arc::new(MemorySlots::new(64));
        let db = open(&root, &medium, options).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", ())
            .unwrap();
        db.close().unwrap();
        drop(db);

        // The files there are, and one free slot
        let mut tight: Vec<Vec<u8>> = medium
            .image()
            .into_iter()
            .filter(|slot| slot.starts_with(b"STS1"))
            .collect();
        tight.push(Vec::new());
        let medium = Arc::new(MemorySlots::from_image(tight));
        let db = open(&root, &medium, options).unwrap();
        for step in 0..8 {
            insert(&db, step * 40 + 1, 40).expect("a commit stands when its seal fails");
        }
        assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 320);
        let err = db
            .execute("PRAGMA CHECKPOINT", ())
            .expect_err("the pool has no room for the volumes");
        assert!(
            err.to_string().contains("capacity exhausted"),
            "the error names the cause: {err}"
        );
        let _ = db.close();
        drop(db);

        let device = Arc::new(MemorySlots::from_image(medium.image()));
        device.add_slots(16);
        let db = open(&root, &device, options).unwrap();
        assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 320);
        db.close().unwrap();
        sfs::unmount(&root);
    }
}
