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

//! WASM bindings for Stoolap
//!
//! Provides a JavaScript-friendly API for running Stoolap in the browser.
//! Mirrors the CLI (`src/bin/stoolap.rs`) interface: transaction support,
//! proper SQL splitting, and the same query detection logic.
//!
//! Only available when compiled for `wasm32` targets.

use std::cell::RefCell;

use wasm_bindgen::prelude::*;

use crate::api::{Database, Transaction as ApiTransaction};
use crate::common::version::{GIT_COMMIT, VERSION};
use crate::core::types::DataType;
use crate::core::Value;

/// A Stoolap database instance for use from JavaScript.
///
/// Create with `new StoolapDB()`, then call `execute(sql)` to run queries.
/// Returns JSON strings for all results. Supports transactions via
/// `begin()`, `commit()`, and `rollback()`.
#[wasm_bindgen]
pub struct StoolapDB {
    db: Database,
    tx: RefCell<Option<ApiTransaction>>,
    /// The origin private file system directory the database lives in
    #[cfg(target_os = "unknown")]
    opfs: Option<opfs_db::OpfsDb>,
    closed: std::cell::Cell<bool>,
}

/// Sends a panic's message to the console, set once
fn set_panic_hook() {
    use std::sync::Once;
    static SET_HOOK: Once = Once::new();
    SET_HOOK.call_once(|| {
        std::panic::set_hook(Box::new(|info| {
            let msg = format!("stoolap panic: {}", info);
            web_sys::console::error_1(&msg.into());
        }));
    });
}

#[wasm_bindgen]
impl StoolapDB {
    /// Create a new in-memory Stoolap database.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Result<StoolapDB, JsValue> {
        set_panic_hook();
        let db = Database::open_in_memory()
            .map_err(|e| JsValue::from_str(&format!("Failed to open database: {}", e)))?;
        Ok(StoolapDB {
            db,
            tx: RefCell::new(None),
            #[cfg(target_os = "unknown")]
            opfs: None,
            closed: std::cell::Cell::new(false),
        })
    }

    /// Runs a checkpoint: every committed row sealed into volumes and the
    /// log cut behind them. Not inside a transaction
    pub fn checkpoint(&self) -> Result<(), JsValue> {
        self.usable()?;
        self.db
            .execute("PRAGMA CHECKPOINT", ())
            .map(|_| ())
            .map_err(|e| js_error(&e.to_string()))
    }

    /// Makes every commit that returned durable; with `sync: "normal"`,
    /// the default, a commit is durable only after this, a checkpoint or
    /// close
    pub fn flush(&self) -> Result<(), JsValue> {
        self.usable()?;
        self.db.flush().map_err(|e| js_error(&e.to_string()))
    }

    /// Closes the database: an open transaction is rolled back, and a
    /// database in the origin private file system is checkpointed and its
    /// directory let go, so another tab or worker can open it
    pub fn close(&self) -> Result<(), JsValue> {
        if self.closed.replace(true) {
            return Ok(());
        }
        if let Some(mut tx) = self.tx.borrow_mut().take() {
            let _ = tx.rollback();
        }
        let closed = self.db.close();
        #[cfg(target_os = "unknown")]
        if let Some(opfs) = &self.opfs {
            opfs.release();
        }
        closed.map_err(|e| js_error(&e.to_string()))
    }

    /// Return the Stoolap version string (e.g. "0.3.1-abc1234").
    pub fn version(&self) -> String {
        if GIT_COMMIT != "unknown" {
            let short = if GIT_COMMIT.len() > 7 {
                &GIT_COMMIT[..7]
            } else {
                GIT_COMMIT
            };
            format!("{}-{}", VERSION, short)
        } else {
            VERSION.to_string()
        }
    }

    /// Execute a SQL statement and return the result as a JSON string.
    ///
    /// Returns JSON with one of these shapes:
    /// - `{ "type": "rows", "columns": [...], "rows": [[...], ...], "count": N }`
    /// - `{ "type": "affected", "affected": N }`
    /// - `{ "type": "error", "message": "..." }`
    ///
    /// Transaction commands (BEGIN, COMMIT, ROLLBACK) are handled automatically.
    pub fn execute(&self, sql: &str) -> String {
        self.execute_inner(sql)
    }

    /// Execute multiple semicolon-separated SQL statements.
    /// Handles quotes and comments correctly (like the CLI).
    /// Returns the result of the last statement.
    pub fn execute_batch(&self, sql: &str) -> String {
        let mut last_result = String::from(r#"{"type":"affected","affected":0}"#);
        for stmt in split_sql_statements(sql) {
            let trimmed = stmt.trim();
            if trimmed.is_empty() {
                continue;
            }
            last_result = self.execute_inner(trimmed);
            if last_result.starts_with(r#"{"type":"error"#) {
                return last_result;
            }
        }
        last_result
    }
}

impl Drop for StoolapDB {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

impl StoolapDB {
    /// An error once the database is closed
    fn usable(&self) -> Result<(), JsValue> {
        if self.closed.get() {
            return Err(coded_error("closed", "the database is closed"));
        }
        Ok(())
    }

    fn execute_inner(&self, sql: &str) -> String {
        if self.closed.get() {
            return error_json("the database is closed");
        }
        let trimmed = sql.trim();
        if trimmed.is_empty() {
            return r#"{"type":"affected","affected":0}"#.to_string();
        }

        let upper = trimmed.to_uppercase();
        let upper = upper.trim_end_matches(|c: char| c == ';' || c.is_whitespace());

        // Handle transaction commands (mirrors CLI's execute_query)
        if upper.starts_with("BEGIN") {
            return self.begin_transaction();
        } else if upper == "COMMIT" {
            return self.commit_transaction();
        } else if upper == "ROLLBACK" {
            return self.rollback_transaction();
        }

        // Check if it's a query that returns rows (mirrors CLI's detection logic)
        // Include statements with RETURNING clause (INSERT/UPDATE/DELETE RETURNING)
        let is_query = upper.starts_with("SELECT")
            || upper.starts_with("WITH")
            || upper.starts_with("SHOW")
            || upper.starts_with("DESCRIBE")
            || upper.starts_with("DESC ")
            || upper.starts_with("EXPLAIN")
            || upper.starts_with("VACUUM")
            || (upper.starts_with("PRAGMA") && !upper.contains('='))
            || upper.contains(" RETURNING ")
            || upper.ends_with(" RETURNING");

        if is_query {
            self.execute_read_query(trimmed)
        } else {
            self.execute_write_query(trimmed)
        }
    }

    fn begin_transaction(&self) -> String {
        let mut tx_ref = self.tx.borrow_mut();
        if tx_ref.is_some() {
            return error_json("already in a transaction");
        }
        match self.db.begin() {
            Ok(tx) => {
                *tx_ref = Some(tx);
                r#"{"type":"affected","affected":0}"#.to_string()
            }
            Err(e) => error_json(&e.to_string()),
        }
    }

    fn commit_transaction(&self) -> String {
        let mut tx_ref = self.tx.borrow_mut();
        match tx_ref.take() {
            Some(mut tx) => match tx.commit() {
                Ok(_) => r#"{"type":"affected","affected":0}"#.to_string(),
                Err(e) => error_json(&e.to_string()),
            },
            None => error_json("not in a transaction"),
        }
    }

    fn rollback_transaction(&self) -> String {
        let mut tx_ref = self.tx.borrow_mut();
        match tx_ref.take() {
            Some(mut tx) => match tx.rollback() {
                Ok(_) => r#"{"type":"affected","affected":0}"#.to_string(),
                Err(e) => error_json(&e.to_string()),
            },
            None => error_json("not in a transaction"),
        }
    }

    fn execute_read_query(&self, query: &str) -> String {
        let mut tx_ref = self.tx.borrow_mut();
        let rows_result = if let Some(ref mut tx) = *tx_ref {
            match tx.query(query, ()) {
                Ok(r) => r,
                Err(e) => return error_json(&e.to_string()),
            }
        } else {
            drop(tx_ref);
            match self.db.query(query, ()) {
                Ok(r) => r,
                Err(e) => return error_json(&e.to_string()),
            }
        };

        let columns: Vec<String> = rows_result.columns().to_vec();
        let mut result_rows: Vec<Vec<serde_json::Value>> = Vec::new();

        for row_result in rows_result {
            match row_result {
                Ok(row) => {
                    let mut json_row = Vec::with_capacity(columns.len());
                    for i in 0..columns.len() {
                        json_row.push(match row.get_value(i) {
                            Some(v) => value_to_json(v),
                            None => serde_json::Value::Null,
                        });
                    }
                    result_rows.push(json_row);
                }
                Err(e) => return error_json(&e.to_string()),
            }
        }

        let row_count = result_rows.len();

        serde_json::json!({
            "type": "rows",
            "columns": columns,
            "rows": result_rows,
            "count": row_count
        })
        .to_string()
    }

    fn execute_write_query(&self, query: &str) -> String {
        let mut tx_ref = self.tx.borrow_mut();
        let rows_affected = if let Some(ref mut tx) = *tx_ref {
            match tx.execute(query, ()) {
                Ok(n) => n,
                Err(e) => return error_json(&e.to_string()),
            }
        } else {
            drop(tx_ref);
            match self.db.execute(query, ()) {
                Ok(n) => n,
                Err(e) => return error_json(&e.to_string()),
            }
        };

        serde_json::json!({
            "type": "affected",
            "affected": rows_affected
        })
        .to_string()
    }
}

fn error_json(msg: &str) -> String {
    serde_json::json!({
        "type": "error",
        "code": code_of(msg),
        "message": msg
    })
    .to_string()
}

/// The code JavaScript tells an error by, from what its message names
fn code_of(message: &str) -> &'static str {
    if message.contains("capacity exhausted") {
        "capacity_exhausted"
    } else if message.contains("storage quota") {
        "quota_exceeded"
    } else if message.contains("another tab or worker") {
        "in_use"
    } else if message.contains("this build leaves out")
        || message.contains("needs a dedicated worker")
        || message.contains("needs a secure context")
    {
        "unsupported"
    } else if message.contains("the database is closed") {
        "closed"
    } else {
        "error"
    }
}

/// A JavaScript `Error` with a `code` property
fn coded_error(code: &str, message: &str) -> JsValue {
    let error = js_sys::Error::new(message);
    let _ = js_sys::Reflect::set(&error, &"code".into(), &code.into());
    error.into()
}

/// A JavaScript `Error` with the code its message names
fn js_error(message: &str) -> JsValue {
    coded_error(code_of(message), message)
}

/// Convert a Value to serde_json::Value (mirrors CLI's value_to_json)
fn value_to_json(val: &Value) -> serde_json::Value {
    match val {
        Value::Null(_) => serde_json::Value::Null,
        Value::Boolean(b) => serde_json::json!(b),
        Value::Integer(i) => serde_json::json!(i),
        Value::Float(f) => {
            // serde_json::json!(f) panics on NaN/Infinity — handle gracefully
            if f.is_finite() {
                serde_json::json!(f)
            } else {
                serde_json::Value::Null
            }
        }
        Value::Text(s) => serde_json::json!(s.as_str()),
        Value::Timestamp(ts) => {
            serde_json::json!(ts.format("%Y-%m-%dT%H:%M:%SZ").to_string())
        }
        Value::Extension(data) if data.first() == Some(&(DataType::Json as u8)) => {
            serde_json::json!(std::str::from_utf8(&data[1..]).unwrap_or(""))
        }
        Value::Extension(data) if data.first() == Some(&(DataType::Vector as u8)) => {
            serde_json::json!(crate::core::value::format_vector_bytes(&data[1..]))
        }
        Value::Extension(_) => serde_json::Value::Null,
    }
}

/// Split SQL statements by semicolons, handling quotes and comments.
/// Mirrors the CLI's `split_sql_statements()` function.
fn split_sql_statements(input: &str) -> Vec<String> {
    let mut statements = Vec::new();
    let mut current_statement = String::new();

    let mut in_single_quotes = false;
    let mut in_double_quotes = false;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    let chars: Vec<char> = input.chars().collect();
    let mut i = 0;

    while i < chars.len() {
        let char = chars[i];

        // Handle end of line comment
        if in_line_comment {
            if char == '\n' {
                in_line_comment = false;
                current_statement.push(char);
            }
            i += 1;
            continue;
        }

        // Handle start of line comment
        if !in_single_quotes
            && !in_double_quotes
            && !in_block_comment
            && char == '-'
            && i + 1 < chars.len()
            && chars[i + 1] == '-'
        {
            let after_second_dash = if i + 2 < chars.len() {
                chars[i + 2]
            } else {
                '\0'
            };
            if after_second_dash == '\0'
                || after_second_dash == ' '
                || after_second_dash == '\t'
                || after_second_dash == '\n'
                || after_second_dash == '\r'
            {
                in_line_comment = true;
                i += 2;
                continue;
            }
        }

        // Handle end of block comment
        if in_block_comment {
            if char == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                in_block_comment = false;
                i += 2;
                continue;
            }
            i += 1;
            continue;
        }

        // Handle start of block comment
        if !in_single_quotes
            && !in_double_quotes
            && char == '/'
            && i + 1 < chars.len()
            && chars[i + 1] == '*'
        {
            in_block_comment = true;
            i += 2;
            continue;
        }

        // Handle quotes
        if !in_block_comment && !in_line_comment {
            if char == '\'' && (i == 0 || chars[i - 1] != '\\') {
                in_single_quotes = !in_single_quotes;
            } else if char == '"' && (i == 0 || chars[i - 1] != '\\') {
                in_double_quotes = !in_double_quotes;
            }
        }

        // Semicolon outside of quotes and comments is a statement delimiter
        if char == ';'
            && !in_single_quotes
            && !in_double_quotes
            && !in_block_comment
            && !in_line_comment
        {
            statements.push(current_statement.clone());
            current_statement.clear();
        } else {
            current_statement.push(char);
        }

        i += 1;
    }

    // Add any remaining statement
    if !current_statement.is_empty() {
        statements.push(current_statement);
    }

    statements
}

/// A database in the browser's origin private file system: one directory
/// of slot files a [`SlotFs`](crate::storage::fs::slots::SlotFs) keeps the
/// database's files in
#[cfg(target_os = "unknown")]
mod opfs_db {
    use std::io::Write;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use js_sys::{Array, Object, Reflect, Uint8Array};
    use wasm_bindgen::prelude::*;
    use wasm_bindgen::JsCast;

    use super::{coded_error, js_error, set_panic_hook, StoolapDB};
    use crate::api::Database;
    use crate::storage::fs::opfs::{self, OpfsSlots};
    use crate::storage::fs::slots::{SlotFs, SlotMedium};
    use crate::storage::fs::{self as sfs, Backend};

    /// The file whose presence says a directory holds a whole database:
    /// written when a database is created, and last by an import
    const COMPLETE: &str = ".complete";
    /// The free slots a database keeps at least, topped up when it opens
    const SPARE_SLOTS: usize = 32;
    /// Slots a database starts with when the options name none
    const DEFAULT_CAPACITY: usize = 64;

    /// The directory a database lives in, with its pool mounted
    pub(super) struct OpfsDb {
        root: PathBuf,
        medium: Arc<OpfsSlots>,
        pool: Arc<SlotFs>,
    }

    impl OpfsDb {
        /// Unmounts the pool and gives up every handle on the directory
        pub(super) fn release(&self) {
            sfs::unmount(&self.root);
            self.medium.close();
        }
    }

    struct Options {
        capacity: usize,
        sync: String,
        codec: Option<String>,
        checkpoint_on_close: bool,
    }

    fn options(js: &JsValue) -> Result<Options, JsValue> {
        let get = |key: &str| -> Option<JsValue> {
            if !js.is_object() {
                return None;
            }
            Reflect::get(js, &key.into())
                .ok()
                .filter(|v| !v.is_undefined() && !v.is_null())
        };
        let capacity = match get("capacity") {
            None => DEFAULT_CAPACITY,
            Some(v) => match v.as_f64() {
                Some(n) if (1.0..=65_536.0).contains(&n) => n as usize,
                _ => {
                    return Err(coded_error(
                        "invalid_option",
                        "capacity is a slot count from 1 to 65536",
                    ));
                }
            },
        };
        let sync = match get("sync").map(|v| v.as_string()) {
            None => "normal".to_owned(),
            Some(Some(s)) if matches!(s.as_str(), "full" | "normal" | "none") => s,
            Some(_) => {
                return Err(coded_error(
                    "invalid_option",
                    "sync is \"full\", \"normal\" or \"none\"",
                ));
            }
        };
        let codec = match get("codec").map(|v| v.as_string()) {
            None => None,
            Some(Some(s)) if matches!(s.as_str(), "lz4" | "zstd") => Some(s),
            Some(_) => {
                return Err(coded_error(
                    "invalid_option",
                    "codec is \"lz4\" or \"zstd\"",
                ));
            }
        };
        let checkpoint_on_close = match get("checkpointOnClose") {
            None => true,
            Some(v) => v.as_bool().ok_or_else(|| {
                coded_error("invalid_option", "checkpointOnClose is true or false")
            })?,
        };
        Ok(Options {
            capacity,
            sync,
            codec,
            checkpoint_on_close,
        })
    }

    /// Letters, digits, `-`, `_` and `.`, not starting with `.`
    fn check_name(name: &str) -> Result<(), JsValue> {
        let ok = !name.is_empty()
            && name.len() <= 128
            && !name.starts_with('.')
            && name
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'));
        if ok {
            Ok(())
        } else {
            Err(coded_error(
                "invalid_name",
                &format!(
                    "{name:?} is not a database name: letters, digits, '-', '_' and '.', not first"
                ),
            ))
        }
    }

    fn root_of(name: &str) -> PathBuf {
        PathBuf::from("/opfs").join(name)
    }

    fn dsn(root: &Path, options: &Options) -> String {
        let mut dsn = format!("file://{}?sync_mode={}", root.display(), options.sync);
        if let Some(codec) = &options.codec {
            dsn.push_str("&volume_codec=");
            dsn.push_str(codec);
        }
        if !options.checkpoint_on_close {
            dsn.push_str("&checkpoint_on_close=off");
        }
        dsn
    }

    fn in_use(name: &str) -> JsValue {
        coded_error(
            "in_use",
            &format!("database {name} is open in another tab or worker"),
        )
    }

    fn io_error(e: std::io::Error) -> JsValue {
        js_error(&e.to_string())
    }

    /// Writes `bytes` to a new file at `path` and syncs it
    fn write_durable(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            sfs::create_dir_all(parent)?;
        }
        let mut file = sfs::File::create(path)?;
        file.write_all(bytes)?;
        file.sync_all()
    }

    /// Opens the directory `name` with at least `capacity` slots and
    /// `SPARE_SLOTS` free ones, and mounts its pool
    async fn mount(name: &str, capacity: usize) -> Result<OpfsDb, JsValue> {
        let root = root_of(name);
        if sfs::is_mounted(&root) {
            return Err(in_use(name));
        }
        let medium = Arc::new(OpfsSlots::open(name, capacity).await.map_err(io_error)?);
        let pool = match SlotFs::open(&root, Arc::clone(&medium) as Arc<dyn SlotMedium>) {
            Ok(pool) => Arc::new(pool),
            Err(e) => {
                medium.close();
                return Err(io_error(e));
            }
        };
        let free = pool.free_slots();
        if free < SPARE_SLOTS {
            if let Err(e) = medium.grow(SPARE_SLOTS - free).await {
                medium.close();
                return Err(io_error(e));
            }
            pool.grown();
        }
        sfs::mount(&root, Arc::clone(&pool) as Arc<dyn Backend>);
        Ok(OpfsDb { root, medium, pool })
    }

    /// Opens the database an import left and checks it whole: every volume
    /// read and checked, and every row of every table decoded
    fn validate(dsn: &str) -> Result<(), JsValue> {
        use crate::storage::volume::io::VolumeCheck;
        let unsupported = |message: &str, otherwise: &'static str| {
            if message.contains("this build leaves out") {
                "unsupported"
            } else {
                otherwise
            }
        };
        let db = Database::open(dsn).map_err(|e| js_error(&e.to_string()))?;
        let checked = (|| {
            for (table, segment, check) in db.engine().verify_volumes() {
                let (code, why) = match check {
                    VolumeCheck::Verified { .. } => continue,
                    VolumeCheck::Unreadable(why) => ("missing_files", why),
                    VolumeCheck::Damaged(why) | VolumeCheck::Failed(why) => ("invalid_import", why),
                };
                return Err(coded_error(
                    unsupported(&why, code),
                    &format!("table {table}, volume {segment}: {why}"),
                ));
            }
            let tables: Vec<String> = db
                .query("SHOW TABLES", ())
                .and_then(|rows| {
                    rows.map(|row| row.and_then(|r| r.get::<String>(0)))
                        .collect()
                })
                .map_err(|e| js_error(&e.to_string()))?;
            for table in tables {
                let sql = format!("SELECT * FROM \"{}\"", table.replace('"', "\"\""));
                let rows = db.query(&sql, ()).map_err(|e| js_error(&e.to_string()))?;
                for row in rows {
                    row.map_err(|e| {
                        let message = format!("table {table}: {e}");
                        coded_error(unsupported(&message, "invalid_import"), &message)
                    })?;
                }
            }
            Ok(())
        })();
        let closed = db.close();
        checked?;
        closed.map_err(|e| js_error(&e.to_string()))
    }

    /// One `{ path, data }` entry of an import
    fn entry(value: JsValue) -> Result<(String, Vec<u8>), JsValue> {
        let path = Reflect::get(&value, &"path".into())
            .ok()
            .and_then(|p| p.as_string())
            .ok_or_else(|| coded_error("invalid_import", "an entry without a string path"))?;
        let relative = !path.is_empty()
            && path != COMPLETE
            && !path.contains('\\')
            && path
                .split('/')
                .all(|p| !p.is_empty() && p != "." && p != "..");
        if !relative {
            return Err(coded_error(
                "invalid_import",
                &format!("{path:?} is not a relative path inside the database"),
            ));
        }
        let data = Reflect::get(&value, &"data".into())
            .ok()
            .and_then(|d| d.dyn_into::<Uint8Array>().ok())
            .ok_or_else(|| {
                coded_error(
                    "invalid_import",
                    &format!("{path}: data is not a Uint8Array"),
                )
            })?;
        Ok((path, data.to_vec()))
    }

    #[wasm_bindgen]
    impl StoolapDB {
        /// Opens the database `name` in the origin private file system,
        /// creating it when the name holds none. Runs in a dedicated
        /// worker only. Options: `capacity`, the slots, each one file, to
        /// start with (64); `sync`, `"full"`, `"normal"` (the default) or
        /// `"none"`; `codec` for new volumes, `"lz4"` or `"zstd"`;
        /// `checkpointOnClose`, whether `close` seals the hot rows into
        /// volumes first (true)
        #[wasm_bindgen(js_name = openOpfs)]
        pub async fn open_opfs(name: String, options: JsValue) -> Result<StoolapDB, JsValue> {
            set_panic_hook();
            check_name(&name)?;
            let options = self::options(&options)?;
            let opfs = mount(&name, options.capacity).await?;
            let names = opfs.pool.names();
            if names.is_empty() {
                if let Err(e) = write_durable(&opfs.root.join(COMPLETE), b"") {
                    opfs.release();
                    return Err(io_error(e));
                }
            } else if !names.iter().any(|n| n == COMPLETE) {
                opfs.release();
                return Err(coded_error(
                    "incomplete_import",
                    &format!("database {name} holds an import that did not finish; remove it"),
                ));
            }
            let db = match Database::open(&dsn(&opfs.root, &options)) {
                Ok(db) => db,
                Err(e) => {
                    opfs.release();
                    return Err(js_error(&e.to_string()));
                }
            };
            Ok(StoolapDB {
                db,
                tx: Default::default(),
                opfs: Some(opfs),
                closed: Default::default(),
            })
        }

        /// Writes `files`, an array of `{ path, data }` with `data` a
        /// `Uint8Array`, as the new database `name`, and checks every
        /// volume and row before it marks the import whole. A name that
        /// holds a database is refused; a failed import leaves the name
        /// empty
        #[wasm_bindgen(js_name = importFiles)]
        pub async fn import_files(
            name: String,
            files: Array,
            options: JsValue,
        ) -> Result<(), JsValue> {
            set_panic_hook();
            check_name(&name)?;
            let options = self::options(&options)?;
            let entries = files.iter().map(entry).collect::<Result<Vec<_>, _>>()?;
            let capacity = options.capacity.max(entries.len() + SPARE_SLOTS);
            let opfs = mount(&name, capacity).await?;
            if !opfs.pool.names().is_empty() {
                opfs.release();
                return Err(coded_error(
                    "exists",
                    &format!("database {name} already exists"),
                ));
            }
            let imported = (|| {
                for (path, data) in &entries {
                    write_durable(&opfs.root.join(path), data).map_err(io_error)?;
                }
                validate(&dsn(&opfs.root, &options))?;
                write_durable(&opfs.root.join(COMPLETE), b"").map_err(io_error)
            })();
            opfs.release();
            if let Err(e) = imported {
                let _ = opfs::remove(&name).await;
                return Err(e);
            }
            Ok(())
        }

        /// Removes the database `name` with every file of it; one that is
        /// open gives `in_use`
        pub async fn remove(name: String) -> Result<(), JsValue> {
            check_name(&name)?;
            if sfs::is_mounted(&root_of(&name)) {
                return Err(in_use(&name));
            }
            opfs::remove(&name).await.map_err(io_error)
        }

        /// Asks the browser to keep the origin's storage under storage
        /// pressure; resolves to whether it will
        pub async fn persist() -> Result<bool, JsValue> {
            opfs::persist().await.map_err(io_error)
        }

        /// The database's files after a checkpoint, as the array of
        /// `{ path, data }` that `importFiles` takes
        #[wasm_bindgen(js_name = exportFiles)]
        pub fn export_files(&self) -> Result<Array, JsValue> {
            let opfs = self.opfs_db()?;
            if self.tx.borrow().is_some() {
                return Err(coded_error(
                    "in_transaction",
                    "commit or roll back before an export",
                ));
            }
            self.checkpoint()?;
            let files = Array::new();
            for name in opfs.pool.names() {
                if name == COMPLETE || name == "db.lock" {
                    continue;
                }
                let data = sfs::read(opfs.root.join(&name)).map_err(io_error)?;
                let entry = Object::new();
                Reflect::set(&entry, &"path".into(), &name.into())?;
                Reflect::set(&entry, &"data".into(), &Uint8Array::from(&data[..]))?;
                files.push(&entry);
            }
            Ok(files)
        }

        /// The pool's free slots, each one file the database can create;
        /// undefined for a database in memory
        #[wasm_bindgen(js_name = freeSlots)]
        pub fn free_slots(&self) -> Option<u32> {
            self.opfs.as_ref().map(|o| o.pool.free_slots() as u32)
        }

        /// Adds `more` slots to the pool and resolves to the free slots
        /// after; call it between statements when `freeSlots()` runs low
        pub fn reserve(&self, more: u32) -> js_sys::Promise {
            let parts = self
                .opfs
                .as_ref()
                .map(|o| (Arc::clone(&o.medium), Arc::clone(&o.pool)));
            wasm_bindgen_futures::future_to_promise(async move {
                let Some((medium, pool)) = parts else {
                    return Ok(JsValue::UNDEFINED);
                };
                medium.grow(more as usize).await.map_err(io_error)?;
                pool.grown();
                Ok(JsValue::from(pool.free_slots() as u32))
            })
        }
    }

    impl StoolapDB {
        fn opfs_db(&self) -> Result<&OpfsDb, JsValue> {
            self.usable()?;
            self.opfs
                .as_ref()
                .ok_or_else(|| coded_error("unsupported", "the database is in memory"))
        }
    }
}
