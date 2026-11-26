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

//! The bytes a sealed table takes on disk, by part: a table shaped like an
//! entity-attribute-value store (few distinct keys, repeating text, an
//! ascending id) must stay within a budget for its bloom filters, its
//! dictionaries and its column blocks, so a change that makes volumes
//! larger is seen where it lands.

use std::path::Path;

use stoolap::storage::volume::io::{section_kind, volume_size_report, SizeReport};
use stoolap::Database;

const ROWS: u64 = 200_000;

/// Seals `ROWS` rows of the table into `dir` and reports every volume
fn sealed(dir: &Path) -> Vec<SizeReport> {
    let db = Database::open(&format!(
        "file://{}?target_volume_rows=65536&compact_threshold=100",
        dir.display()
    ))
    .unwrap();
    db.execute(
        "CREATE TABLE props (id INTEGER PRIMARY KEY, element_id INTEGER NOT NULL, \
         field_id INTEGER NOT NULL, value TEXT, checked BOOLEAN NOT NULL, \
         weight FLOAT, noted TIMESTAMP NOT NULL)",
        (),
    )
    .unwrap();
    db.execute(
        &format!(
            "INSERT INTO props SELECT g.value, g.value / 23, (g.value * 7) % 180, \
             CASE WHEN g.value % 11 = 0 THEN NULL \
                  ELSE 'value ' || ((g.value * 31) % 4000) END, \
             g.value % 3 = 0, (g.value % 1000) / 8.0, \
             TIMESTAMP '2024-01-01 00:00:00' + ((g.value / 50) * INTERVAL '1 minute') \
             FROM generate_series(1, {ROWS}) g"
        ),
        (),
    )
    .unwrap();
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();

    let mut files: Vec<_> = std::fs::read_dir(dir.join("volumes").join("props"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "vol"))
        .collect();
    files.sort();
    files
        .iter()
        .map(|file| volume_size_report(file).unwrap())
        .collect()
}

fn section(reports: &[SizeReport], kind: u32) -> u64 {
    reports.iter().map(|r| r.section_stored(kind)).sum()
}

#[test]
fn a_sealed_table_stays_within_its_size_budget_by_part() {
    let dir = tempfile::tempdir().unwrap();
    let reports = sealed(dir.path());
    assert_eq!(reports.iter().map(|r| r.rows).sum::<u64>(), ROWS);

    let blooms = section(&reports, section_kind::BLOOMS);
    let dictionary = section(&reports, section_kind::DICTIONARY);
    let blocks: u64 = reports.iter().map(|r| r.blocks_stored()).sum();
    let files: u64 = reports.iter().map(|r| r.file_len).sum();
    let found = format!("blooms {blooms}, dictionary {dictionary}, blocks {blocks}, files {files}");

    assert!(blooms <= BLOOM_BUDGET, "{found}");
    assert!(dictionary <= DICTIONARY_BUDGET, "{found}");
    assert!(blocks <= BLOCK_BUDGET, "{found}");
    // The parts account for the files: what is left is the tables, the
    // zone maps, the row ids and the statistics
    assert!(
        files - blooms - dictionary - blocks <= REST_BUDGET,
        "{found}"
    );
}

#[test]
fn the_same_rows_seal_to_the_same_sizes() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first, second) = (sealed(a.path()), sealed(b.path()));
    assert_eq!(first, second);
}

/// The budgets, in bytes, a little above what the table takes today
const BLOOM_BUDGET: u64 = 36_000;
const DICTIONARY_BUDGET: u64 = 126_000;
const BLOCK_BUDGET: u64 = 1_290_000;
const REST_BUDGET: u64 = 8_000;
