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

//! A database on a pool of slots in memory, crashed at each write in turn:
//! opened again, it holds every row a statement that returned committed,
//! and the rows of the statement the crash fell in either all or none.

#![cfg(feature = "test-failpoints")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use stoolap::storage::fs::memory::{CrashMode, MemorySlots};
use stoolap::storage::fs::slots::{SlotFs, SlotMedium};
use stoolap::storage::fs::{self as sfs};
use stoolap::Database;

/// Mounts a pool over `medium` at `root` and opens the database there
fn open(root: &Path, medium: &Arc<MemorySlots>) -> stoolap::Result<Database> {
    let pool = SlotFs::open(root, Arc::clone(medium) as Arc<dyn SlotMedium>).unwrap();
    sfs::mount(root, Arc::new(pool));
    Database::open(&format!(
        "file://{}?sync_mode=full&checkpoint_on_close=off&checkpoint_interval=0",
        root.display()
    ))
}

/// The rows of `t` as a count and a sum that a changed row changes
fn state(db: &Database) -> (i64, i64) {
    let count: i64 = db.query_one("SELECT COUNT(*) FROM t", ()).unwrap();
    let sum: i64 = db
        .query_one("SELECT COALESCE(SUM(id * 1000003 + v), 0) FROM t", ())
        .unwrap();
    (count, sum)
}

/// A root no other test mounts
fn root(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("stoolap-slot-crash-{name}-{}", std::process::id()))
}

const WORKLOAD: &[&str] = &[
    "INSERT INTO t SELECT g.value, g.value * 2 FROM generate_series(1, 300) g",
    "PRAGMA CHECKPOINT",
    "UPDATE t SET v = v + 1 WHERE id % 3 = 0",
    "INSERT INTO t SELECT g.value, g.value FROM generate_series(301, 400) g",
    "PRAGMA CHECKPOINT",
    "DELETE FROM t WHERE id % 5 = 0",
    "PRAGMA CHECKPOINT",
];

/// The table's state after each prefix of the workload
fn states_by_step(root: &Path) -> Vec<(i64, i64)> {
    let medium = Arc::new(MemorySlots::new(64));
    let db = open(root, &medium).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", ())
        .unwrap();
    let mut states = vec![state(&db)];
    for sql in WORKLOAD {
        db.execute(sql, ()).unwrap();
        states.push(state(&db));
    }
    db.close().unwrap();
    states
}

fn sweep(name: &str, mode: CrashMode) {
    let root = root(name);
    let states = states_by_step(&root);
    let mut crash_at = 1;
    loop {
        let medium = Arc::new(MemorySlots::new(64));
        let db = open(&root, &medium).unwrap();
        db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", ())
            .unwrap();
        medium.crash_after(crash_at, mode);
        let done = WORKLOAD
            .iter()
            .take_while(|sql| db.execute(sql, ()).is_ok())
            .count();
        let _ = db.close();
        drop(db);
        if !medium.has_crashed() {
            assert_eq!(done, WORKLOAD.len());
            break;
        }

        let device = Arc::new(MemorySlots::from_image(medium.image()));
        let db = open(&root, &device)
            .unwrap_or_else(|e| panic!("crash at write {crash_at} ({mode:?}): reopen: {e}"));
        let got = state(&db);
        // A statement that returned is durable; the one the crash fell in
        // may have landed whole or not at all
        let allowed = &states[done..(done + 2).min(states.len())];
        assert!(
            allowed.contains(&got),
            "crash at write {crash_at} ({mode:?}) after {done} statements: \
             {got:?} is none of {allowed:?}"
        );
        // The reopened database takes writes and keeps them
        db.execute("INSERT INTO t VALUES (100000, 1)", ()).unwrap();
        db.close().unwrap();
        drop(db);
        let again = Arc::new(MemorySlots::from_image(device.image()));
        let db = open(&root, &again).unwrap();
        assert_eq!(
            state(&db).0,
            got.0 + 1,
            "crash at write {crash_at} ({mode:?})"
        );
        db.close().unwrap();
        crash_at += 1;
    }
    sfs::unmount(&root);
    assert!(crash_at > 10, "the workload wrote only {crash_at} times");
}

#[test]
fn a_crash_at_any_write_loses_no_committed_row() {
    sweep("lose", CrashMode::Lose);
}

#[test]
fn a_torn_write_at_any_point_loses_no_committed_row() {
    sweep("torn", CrashMode::Torn);
}

/// A pool with too few slots refuses the file that does not fit, and the
/// database keeps every row it committed
#[test]
fn a_full_pool_fails_the_statement_and_keeps_the_committed_rows() {
    let root = root("full");
    let medium = Arc::new(MemorySlots::new(64));
    let db = open(&root, &medium).unwrap();
    db.execute("CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)", ())
        .unwrap();
    db.execute(
        "INSERT INTO t SELECT g.value, g.value FROM generate_series(1, 100) g",
        (),
    )
    .unwrap();
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    let committed = state(&db);
    db.close().unwrap();
    drop(db);

    // The files there are now, and not one slot more
    let image = medium.image();
    let mut tight: Vec<Vec<u8>> = image
        .into_iter()
        .filter(|slot| slot.starts_with(b"STS1"))
        .collect();
    tight.push(Vec::new());
    let medium = Arc::new(MemorySlots::from_image(tight));
    let db = open(&root, &medium).unwrap();
    db.execute(
        "INSERT INTO t SELECT g.value, g.value FROM generate_series(101, 200) g",
        (),
    )
    .unwrap();
    let full = (0..4).find_map(|_| db.execute("PRAGMA CHECKPOINT", ()).err());
    let err = full.expect("a checkpoint needs more slots than there are");
    assert!(
        err.to_string().contains("capacity exhausted"),
        "the error names the cause: {err}"
    );
    let _ = db.close();
    drop(db);

    // Grown, the pool opens the database with every committed row
    let device = Arc::new(MemorySlots::from_image(medium.image()));
    device.add_slots(8);
    let db = open(&root, &device).unwrap();
    let got = state(&db);
    assert!(got.0 >= committed.0, "{got:?} lost rows of {committed:?}");
    assert_eq!(
        got.0, 200,
        "the WAL keeps the rows the checkpoint could not seal"
    );
    db.close().unwrap();
    sfs::unmount(&root);
}
