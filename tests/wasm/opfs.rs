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

//! A database in the origin private file system, from JavaScript's side:
//! opened, written, closed and opened again; imported from files a native
//! build wrote, exported, and refused when it is in use or incomplete.

use std::sync::Arc;

use js_sys::{Array, Object, Reflect, Uint8Array};
use stoolap::storage::fs::opfs::OpfsSlots;
use stoolap::storage::fs::slots::{SlotFs, SlotMedium};
use stoolap::storage::fs::{self as sfs};
use stoolap::wasm::StoolapDB;
use wasm_bindgen::JsValue;
use wasm_bindgen_futures::JsFuture;
use wasm_bindgen_test::*;

wasm_bindgen_test_configure!(run_in_dedicated_worker);

/// The files of tests/fixtures/opfs/small, which generate.sql describes
const FIXTURE: &[(&str, &[u8])] = include!("../fixtures/opfs/small.files");

fn options(pairs: &[(&str, JsValue)]) -> JsValue {
    let object = Object::new();
    for (key, value) in pairs {
        Reflect::set(&object, &(*key).into(), value).unwrap();
    }
    object.into()
}

fn none() -> JsValue {
    JsValue::UNDEFINED
}

fn code(error: &JsValue) -> String {
    Reflect::get(error, &"code".into())
        .ok()
        .and_then(|c| c.as_string())
        .unwrap_or_else(|| format!("no code: {error:?}"))
}

fn run(db: &StoolapDB, sql: &str) {
    let result = db.execute(sql);
    assert!(!result.contains(r#""type":"error""#), "{sql}: {result}");
}

/// The one integer a query returns
fn int(db: &StoolapDB, sql: &str) -> i64 {
    let result: serde_json::Value = serde_json::from_str(&db.execute(sql)).unwrap();
    result["rows"][0][0]
        .as_i64()
        .unwrap_or_else(|| panic!("{sql}: {result}"))
}

async fn fresh(name: &str) {
    // A panic's whole stack in the report
    let error = Reflect::get(&js_sys::global(), &"Error".into()).unwrap();
    Reflect::set(&error, &"stackTraceLimit".into(), &100.into()).unwrap();
    StoolapDB::remove(name.to_owned()).await.unwrap();
}

async fn open(name: &str) -> StoolapDB {
    StoolapDB::open_opfs(name.to_owned(), none())
        .await
        .unwrap_or_else(|e| panic!("open {name}: {e:?}"))
}

fn files(entries: &[(&str, &[u8])]) -> Array {
    let array = Array::new();
    for (path, data) in entries {
        let entry = Object::new();
        Reflect::set(&entry, &"path".into(), &(*path).into()).unwrap();
        Reflect::set(&entry, &"data".into(), &Uint8Array::from(*data)).unwrap();
        array.push(&entry);
    }
    array
}

#[wasm_bindgen_test]
async fn rows_written_and_checkpointed_are_there_after_reopening() {
    fresh("rows").await;
    let db = open("rows").await;
    run(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT)");
    run(
        &db,
        "INSERT INTO t SELECT g.value, 'value ' || g.value FROM generate_series(1, 1000) g",
    );
    db.checkpoint().unwrap();
    db.close().unwrap();
    drop(db);

    let db = open("rows").await;
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 1000);
    assert_eq!(int(&db, "SELECT id FROM t WHERE v = 'value 777'"), 777);
    db.close().unwrap();
}

#[wasm_bindgen_test]
async fn rows_only_the_log_holds_are_there_after_reopening() {
    fresh("wal").await;
    let keep_log = || options(&[("checkpointOnClose", false.into()), ("sync", "full".into())]);
    let db = StoolapDB::open_opfs("wal".into(), keep_log())
        .await
        .unwrap();
    run(&db, "CREATE TABLE t (id INTEGER PRIMARY KEY, v INTEGER)");
    run(
        &db,
        "INSERT INTO t SELECT g.value, g.value FROM generate_series(1, 300) g",
    );
    db.close().unwrap();
    drop(db);

    let db = StoolapDB::open_opfs("wal".into(), keep_log())
        .await
        .unwrap();
    assert_eq!(int(&db, "SELECT COUNT(*) FROM t"), 300);
    assert_eq!(int(&db, "SELECT SUM(v) FROM t"), 45_150);
    db.close().unwrap();
}

#[wasm_bindgen_test]
async fn a_database_a_native_build_wrote_imports_and_answers_alike() {
    fresh("native").await;
    StoolapDB::import_files("native".into(), files(FIXTURE), none())
        .await
        .unwrap_or_else(|e| panic!("import: {e:?}"));
    let db = open("native").await;
    assert_eq!(int(&db, "SELECT COUNT(*) FROM elements"), 5000);
    assert_eq!(int(&db, "SELECT COUNT(*) FROM properties"), 15_000);
    assert_eq!(
        int(
            &db,
            "SELECT COUNT(*) FROM elements WHERE ifc_class = 'IfcWall'"
        ),
        1000
    );
    assert_eq!(
        int(&db, "SELECT COUNT(*) FROM properties WHERE value = 'REI60'"),
        3750
    );
    assert_eq!(
        int(
            &db,
            "SELECT COUNT(*) FROM elements e JOIN properties p ON p.element_id = e.id \
             WHERE e.storey = 3 AND p.name = 'FireRating'"
        ),
        417
    );
    // It takes writes like any other
    run(
        &db,
        "INSERT INTO elements VALUES (5001, 'guid-5001', 'IfcWall', 1, NULL)",
    );
    db.checkpoint().unwrap();
    db.close().unwrap();
    drop(db);
    let db = open("native").await;
    assert_eq!(int(&db, "SELECT COUNT(*) FROM elements"), 5001);
    db.close().unwrap();
}

#[wasm_bindgen_test]
async fn an_import_with_a_cut_volume_is_refused_and_leaves_the_name_empty() {
    fresh("cut").await;
    let mut cut: Vec<(&str, Vec<u8>)> = FIXTURE.iter().map(|(p, d)| (*p, d.to_vec())).collect();
    let volume = cut
        .iter_mut()
        .filter(|(path, _)| path.ends_with(".vol"))
        .max_by_key(|(_, data)| data.len())
        .expect("the fixture has a volume");
    volume.1.truncate(volume.1.len() / 2);
    let entries: Vec<(&str, &[u8])> = cut.iter().map(|(p, d)| (*p, &d[..])).collect();
    let error = StoolapDB::import_files("cut".into(), files(&entries), none())
        .await
        .expect_err("a cut volume is refused");
    assert!(
        ["invalid_import", "missing_files"].contains(&code(&error).as_str()),
        "{error:?}"
    );
    // Nothing of the import is left: the whole fixture imports under the name
    StoolapDB::import_files("cut".into(), files(FIXTURE), none())
        .await
        .unwrap();
    StoolapDB::remove("cut".into()).await.unwrap();
}

#[wasm_bindgen_test]
async fn an_import_that_did_not_finish_does_not_open_until_removed() {
    fresh("partial").await;
    // What an import leaves when the tab closes halfway: files, no mark
    let medium = Arc::new(OpfsSlots::open("partial", 8).await.unwrap());
    let root = std::path::PathBuf::from("/partial-import");
    let pool = SlotFs::open(&root, Arc::clone(&medium) as Arc<dyn SlotMedium>).unwrap();
    sfs::mount(&root, Arc::new(pool));
    let (path, data) = FIXTURE[0];
    let file = root.join(path);
    sfs::create_dir_all(file.parent().unwrap()).unwrap();
    sfs::write(&file, data).unwrap();
    sfs::unmount(&root);
    medium.close();

    let error = StoolapDB::open_opfs("partial".into(), none())
        .await
        .err()
        .expect("an unfinished import does not open");
    assert_eq!(code(&error), "incomplete_import");
    StoolapDB::remove("partial".into()).await.unwrap();
    let db = open("partial").await;
    run(&db, "CREATE TABLE t (id INTEGER)");
    db.close().unwrap();
}

#[wasm_bindgen_test]
async fn an_export_imports_as_a_database_that_answers_alike() {
    fresh("source").await;
    fresh("copy").await;
    let db = open("source").await;
    run(
        &db,
        "CREATE TABLE t (id INTEGER PRIMARY KEY, k TEXT, v FLOAT)",
    );
    run(
        &db,
        "INSERT INTO t SELECT g.value, 'k' || (g.value % 7), g.value / 4.0 \
         FROM generate_series(1, 2000) g",
    );
    let exported = db.export_files().unwrap();
    let query = "SELECT k, COUNT(*), SUM(v) FROM t GROUP BY k ORDER BY k";
    let expected = db.execute(query);
    db.close().unwrap();
    drop(db);

    StoolapDB::import_files("copy".into(), exported, none())
        .await
        .unwrap();
    let copy = open("copy").await;
    assert_eq!(copy.execute(query), expected);
    copy.close().unwrap();
}

#[wasm_bindgen_test]
async fn a_database_open_elsewhere_is_in_use() {
    fresh("busy").await;
    let db = open("busy").await;
    let error = StoolapDB::open_opfs("busy".into(), none())
        .await
        .err()
        .expect("a second open is refused");
    assert_eq!(code(&error), "in_use");
    let error = StoolapDB::remove("busy".into())
        .await
        .expect_err("an open database is not removed");
    assert_eq!(code(&error), "in_use");
    db.close().unwrap();
    // Closed, it opens again
    open("busy").await.close().unwrap();
}

#[wasm_bindgen_test]
async fn reserve_adds_slots_a_full_pool_needs() {
    fresh("slots").await;
    let db = StoolapDB::open_opfs("slots".into(), options(&[("capacity", 4.into())]))
        .await
        .unwrap();
    let free = db.free_slots().unwrap();
    let after = JsFuture::from(db.reserve(16)).await.unwrap();
    assert_eq!(after.as_f64().unwrap() as u32, free + 16);
    db.close().unwrap();
}

#[wasm_bindgen_test]
async fn importing_over_a_database_is_refused() {
    fresh("taken").await;
    open("taken").await.close().unwrap();
    let error = StoolapDB::import_files("taken".into(), files(FIXTURE), none())
        .await
        .expect_err("a name with a database is not imported over");
    assert_eq!(code(&error), "exists");
}

/// A build without zstd tells a zstd database apart at import
#[cfg(not(feature = "zstd"))]
#[wasm_bindgen_test]
async fn a_build_without_zstd_refuses_a_zstd_database_at_import() {
    fresh("nozstd").await;
    let error = StoolapDB::import_files("nozstd".into(), files(FIXTURE), none())
        .await
        .expect_err("zstd blocks cannot be read");
    assert_eq!(code(&error), "unsupported");
}

#[wasm_bindgen_test]
async fn opening_rejects_a_name_with_a_path_in_it() {
    let error = StoolapDB::open_opfs("../x".into(), none())
        .await
        .err()
        .expect("a path is not a name");
    assert_eq!(code(&error), "invalid_name");
}
