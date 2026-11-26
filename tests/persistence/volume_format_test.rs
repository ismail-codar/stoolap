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

use stoolap::Database;

#[test]
fn test_keys_up_to_the_largest_integer_survive_a_checkpoint_and_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = format!("file://{}", dir.path().join("largest_key").display());
    let db = Database::open(&dsn).unwrap();
    db.execute("CREATE TABLE one (id INTEGER PRIMARY KEY, v INTEGER)", ())
        .unwrap();
    db.execute("CREATE TABLE run (id INTEGER PRIMARY KEY, v INTEGER)", ())
        .unwrap();
    db.execute("INSERT INTO one VALUES ($1, 1)", (i64::MAX,))
        .unwrap();
    for id in [i64::MAX - 2, i64::MAX - 1, i64::MAX] {
        db.execute("INSERT INTO run VALUES ($1, 1)", (id,)).unwrap();
    }
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    for table in ["one", "run"] {
        let volumes = std::fs::read_dir(dir.path().join("largest_key/volumes").join(table))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|x| x == "vol")
            })
            .count();
        assert_eq!(volumes, 1, "{table} was not sealed");
    }

    let db = Database::open(&dsn).unwrap();
    for (table, rows) in [("one", 1), ("run", 3)] {
        let ids: Vec<i64> = db
            .query(&format!("SELECT id FROM {table} ORDER BY id"), ())
            .unwrap()
            .map(|row| row.unwrap().get(0).unwrap())
            .collect();
        assert_eq!(ids.len(), rows, "{table}: {ids:?}");
        assert_eq!(ids.last(), Some(&i64::MAX), "{table}");
    }
}

/// Table t with rows `from..=to`: an ascending key, an integer and a text
/// column with NULLs among their values, a timestamp and a float
fn fill(db: &Database, from: i64, to: i64) {
    db.execute(
        "CREATE TABLE IF NOT EXISTS t (id INTEGER PRIMARY KEY, k INTEGER, name TEXT, \
         at TIMESTAMP, f FLOAT)",
        (),
    )
    .unwrap();
    db.execute(
        &format!(
            "INSERT INTO t SELECT g.value, \
             CASE WHEN g.value % 7 = 0 THEN NULL ELSE g.value * 3 - 5000 END, \
             CASE WHEN g.value % 5 = 0 THEN NULL ELSE 'n' || (g.value % 300) END, \
             TIMESTAMP '2024-01-01 00:00:00' + (g.value * INTERVAL '1 minute'), \
             g.value / 4.0 FROM generate_series({from}, {to}) g"
        ),
        (),
    )
    .unwrap();
}

/// What t answers to statements that read every column, by row, by group
/// and through a filter
fn answers(db: &Database) -> Vec<String> {
    [
        "SELECT COUNT(*), SUM(k), COUNT(k), COUNT(name), COUNT(DISTINCT name), SUM(f) FROM t",
        "SELECT id, k, name, at, f FROM t WHERE id % 97 = 3 ORDER BY id",
        "SELECT name, COUNT(*), MIN(k), MAX(at) FROM t GROUP BY name ORDER BY name",
        "SELECT id FROM t WHERE k = 1300 OR name = 'n17' ORDER BY id LIMIT 50",
        "SELECT MIN(at), MAX(at), MIN(k), MAX(k) FROM t WHERE id > 1000",
    ]
    .iter()
    .flat_map(|sql| {
        let rows = db.query(sql, ()).unwrap();
        let columns = rows.columns().len();
        rows.map(move |row| {
            let row = row.unwrap();
            let cells: Vec<String> = (0..columns)
                .map(|i| format!("{:?}", row.get::<stoolap::core::Value>(i).unwrap()))
                .collect();
            cells.join("|")
        })
        .collect::<Vec<_>>()
    })
    .collect()
}

fn volume_files(db_dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let mut files: Vec<_> = std::fs::read_dir(db_dir.join("volumes").join("t"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "vol"))
        .collect();
    files.sort();
    files
}

/// The reader version a volume file's header asks for, and how many of its
/// blocks are packed
fn reader_and_packed_blocks(path: &std::path::Path) -> (u32, u32) {
    let bytes = std::fs::read(path).unwrap();
    assert_eq!(&bytes[..4], b"STV5");
    let reader = u32::from_le_bytes(bytes[8..12].try_into().unwrap());
    let report = stoolap::storage::volume::io::volume_size_report(path).unwrap();
    (reader, report.columns.iter().map(|c| c.packed_blocks).sum())
}

/// The answers of the same rows held in memory, never sealed
fn expected(to: i64) -> Vec<String> {
    // A database of its own: tests in one process share a named one
    static CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let db = Database::open(&format!("memory://volume_format_{to}_{call}")).unwrap();
    fill(&db, 1, to);
    answers(&db)
}

#[test]
fn test_a_sealed_table_packs_its_blocks_and_answers_as_before() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("packed");
    let dsn = format!("file://{}", db_dir.display());
    let db = Database::open(&dsn).unwrap();
    fill(&db, 1, 150_000);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    let files = volume_files(&db_dir);
    assert!(!files.is_empty(), "t was not sealed");
    for file in &files {
        let (reader, packed) = reader_and_packed_blocks(file);
        assert_eq!(reader, 2, "{file:?} asks for the reader of packed blocks");
        assert!(packed > 0, "{file:?} has no packed block");
    }
    let db = Database::open(&dsn).unwrap();
    assert_eq!(answers(&db), expected(150_000));
}

#[test]
fn test_plain_encoding_writes_the_files_an_older_build_reads() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("plain");
    let dsn = format!("file://{}?volume_encoding=plain", db_dir.display());
    let db = Database::open(&dsn).unwrap();
    fill(&db, 1, 70_000);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    let files = volume_files(&db_dir);
    assert!(!files.is_empty(), "t was not sealed");
    for file in &files {
        assert_eq!(reader_and_packed_blocks(file), (1, 0), "{file:?}");
    }
    let db = Database::open(&dsn).unwrap();
    assert_eq!(answers(&db), expected(70_000));
}

#[test]
fn test_plain_and_packed_volumes_of_one_table_answer_together() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("mixed");
    // Volumes of the target size, so the second seal leaves the first be
    let sized = "target_volume_rows=65536&compact_threshold=100";
    let plain = format!("file://{}?volume_encoding=plain&{sized}", db_dir.display());
    let db = Database::open(&plain).unwrap();
    fill(&db, 1, 65_536);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    let packed = format!("file://{}?{sized}", db_dir.display());
    let db = Database::open(&packed).unwrap();
    fill(&db, 65_537, 131_072);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    let readers: Vec<u32> = volume_files(&db_dir)
        .iter()
        .map(|file| reader_and_packed_blocks(file).0)
        .collect();
    assert_eq!(readers, [1, 2]);
    let db = Database::open(&packed).unwrap();
    assert_eq!(answers(&db), expected(131_072));
    db.close().unwrap();
    drop(db);
    // Merged into volumes of the open's own layout, the rows are the same
    let merging = format!("file://{}?compact_threshold=2", db_dir.display());
    let db = Database::open(&merging).unwrap();
    fill(&db, 131_073, 131_200);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    assert_eq!(answers(&db), expected(131_200));
}

/// The codecs of a volume file's blocks, one of each it has, in order
#[cfg(feature = "zstd")]
fn block_codecs(path: &std::path::Path) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap()) as usize;
    // The footer places the section table, whose second entry is the
    // block table: 40-byte entries, the codec at byte 32 of each
    let table = u64_at(bytes.len() - 32);
    let (at, stored) = (u64_at(table + 8 + 40 + 8), u64_at(table + 8 + 40 + 16));
    let mut codecs: Vec<u8> = bytes[at..at + stored]
        .chunks_exact(40)
        .map(|entry| entry[32])
        .collect();
    codecs.sort_unstable();
    codecs.dedup();
    codecs
}

#[cfg(feature = "zstd")]
#[test]
fn test_a_table_sealed_with_zstd_answers_as_before_and_is_smaller() {
    let dir = tempfile::tempdir().unwrap();
    let sizes: Vec<u64> = ["lz4", "zstd"]
        .iter()
        .map(|codec| {
            let db_dir = dir.path().join(codec);
            let dsn = format!("file://{}?volume_codec={codec}", db_dir.display());
            let db = Database::open(&dsn).unwrap();
            fill(&db, 1, 150_000);
            db.execute("PRAGMA CHECKPOINT", ()).unwrap();
            db.close().unwrap();
            drop(db);
            let files = volume_files(&db_dir);
            assert!(!files.is_empty(), "t was not sealed");
            for file in &files {
                assert_eq!(reader_and_packed_blocks(file).0, 2, "{file:?}");
                let zstd = block_codecs(file).contains(&2);
                assert_eq!(zstd, *codec == "zstd", "{file:?}");
            }
            let db = Database::open(&dsn).unwrap();
            assert_eq!(answers(&db), expected(150_000));
            files
                .iter()
                .map(|f| std::fs::metadata(f).unwrap().len())
                .sum()
        })
        .collect();
    assert!(
        sizes[1] < sizes[0],
        "zstd {} against LZ4 {}",
        sizes[1],
        sizes[0]
    );
}

#[cfg(feature = "zstd")]
#[test]
fn test_lz4_and_zstd_volumes_of_one_table_answer_together() {
    let dir = tempfile::tempdir().unwrap();
    let db_dir = dir.path().join("codecs");
    // Volumes of the target size, so the second seal leaves the first be
    let sized = "target_volume_rows=65536&compact_threshold=100";
    let lz4 = format!("file://{}?{sized}", db_dir.display());
    let db = Database::open(&lz4).unwrap();
    fill(&db, 1, 65_536);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    let zstd = format!("file://{}?volume_codec=zstd&{sized}", db_dir.display());
    let db = Database::open(&zstd).unwrap();
    fill(&db, 65_537, 131_072);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.close().unwrap();
    drop(db);
    let codecs: Vec<bool> = volume_files(&db_dir)
        .iter()
        .map(|file| block_codecs(file).contains(&2))
        .collect();
    assert_eq!(codecs, [false, true]);
    // An open that writes LZ4 reads both
    let db = Database::open(&lz4).unwrap();
    assert_eq!(answers(&db), expected(131_072));
    db.close().unwrap();
    drop(db);
    // Merged, the rows are in volumes of the open's own codec
    let merging = format!(
        "file://{}?volume_codec=zstd&compact_threshold=2",
        db_dir.display()
    );
    let db = Database::open(&merging).unwrap();
    fill(&db, 131_073, 131_200);
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    db.execute("PRAGMA CHECKPOINT", ()).unwrap();
    assert_eq!(answers(&db), expected(131_200));
    db.close().unwrap();
    drop(db);
    for file in volume_files(&db_dir) {
        assert!(block_codecs(&file).contains(&2), "{file:?}");
    }
}

#[cfg(not(feature = "zstd"))]
#[test]
fn test_zstd_is_refused_at_the_open_by_a_build_without_it() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = format!("file://{}?volume_codec=zstd", dir.path().display());
    let error = match Database::open(&dsn) {
        Ok(_) => panic!("opened to write zstd without the feature"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("zstd"), "{error}");
}

#[test]
fn test_an_unknown_volume_codec_is_refused_at_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = format!("file://{}?volume_codec=brotli", dir.path().display());
    let error = match Database::open(&dsn) {
        Ok(_) => panic!("opened with an unknown volume_codec"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("volume_codec"), "{error}");
}

#[test]
fn test_an_unknown_volume_encoding_is_refused_at_the_open() {
    let dir = tempfile::tempdir().unwrap();
    let dsn = format!("file://{}?volume_encoding=wide", dir.path().display());
    let error = match Database::open(&dsn) {
        Ok(_) => panic!("opened with an unknown volume_encoding"),
        Err(error) => error.to_string(),
    };
    assert!(error.contains("volume_encoding"), "{error}");
}
