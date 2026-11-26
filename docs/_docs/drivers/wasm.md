---
layout: doc
title: WebAssembly (WASM)
category: Drivers
order: 10
icon: wasm
---

# WebAssembly (WASM)

Run Stoolap entirely in the browser or any WebAssembly runtime. The full SQL engine compiles to a single `.wasm` module with no server, no network requests, and no native dependencies.

**Try it now**: [Playground]({{ site.baseurl }}/playground)

## Quick Start

### Browser (ES Module)

Copy `stoolap.js`, `stoolap_bg.wasm`, and `stoolap.d.ts` to your static assets directory. `stoolap.js` and `stoolap_bg.wasm` must be served from the same path because the init function resolves the `.wasm` binary relative to `stoolap.js` via `import.meta.url`.

```html
<script type="module">
  // Import the WASM module and the init function
  const wasm = await import('./assets/wasm/stoolap.js');

  // Initialize the WASM binary (fetches and compiles stoolap_bg.wasm)
  await wasm.default();

  // Create a database instance
  const db = new wasm.StoolapDB();

  db.execute("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)");
  db.execute("INSERT INTO users VALUES (1, 'Alice')");

  const result = JSON.parse(db.execute("SELECT * FROM users"));
  console.log(result.columns); // ["id", "name"]
  console.log(result.rows);    // [[1, "Alice"]]
</script>
```

### Dynamic Import (Recommended for SPAs)

Load the WASM module lazily to avoid blocking page load:

```javascript
let db = null;

async function initDatabase() {
  const wasm = await import('/assets/wasm/stoolap.js');
  await wasm.default();
  db = new wasm.StoolapDB();
}

// Call once at startup
await initDatabase();

// Then use db.execute() anywhere
const result = JSON.parse(db.execute("SELECT 1 + 1 AS answer"));
console.log(result.rows[0][0]); // 2
```

## API Reference

### `StoolapDB` Class

```typescript
class StoolapDB {
  constructor();
  execute(sql: string): string;
  execute_batch(sql: string): string;
  version(): string;
  checkpoint(): void;
  flush(): void;
  close(): void;
  free(): void;

  // Origin private file system (dedicated worker only)
  static openOpfs(name: string, options?: OpfsOptions): Promise<StoolapDB>;
  static importFiles(name: string, files: { path: string; data: Uint8Array }[], options?: OpfsOptions): Promise<void>;
  static remove(name: string): Promise<void>;
  static persist(): Promise<boolean>;
  exportFiles(): { path: string; data: Uint8Array }[];
  freeSlots(): number | undefined;
  reserve(more: number): Promise<number | undefined>;
}

interface OpfsOptions {
  capacity?: number;           // slots, 1 to 65536 (default 64)
  sync?: "full" | "normal" | "none";  // default "normal"
  codec?: "lz4" | "zstd";      // codec of new volumes
  checkpointOnClose?: boolean; // default true
}
```

#### `new StoolapDB()`

Creates a new in-memory database instance. Each instance is fully independent. The WASM module must be initialized first by calling the default export.

```javascript
const wasm = await import('./stoolap.js');
await wasm.default();
const db = new wasm.StoolapDB();
```

#### `execute(sql: string): string`

Executes a single SQL statement and returns a JSON string. Transaction commands (`BEGIN`, `COMMIT`, `ROLLBACK`) are handled automatically.

```javascript
const result = JSON.parse(db.execute("SELECT * FROM users WHERE id = 1"));
```

#### `execute_batch(sql: string): string`

Executes multiple semicolon-separated SQL statements. Handles quoted strings and comments correctly. Returns the result of the last statement, or stops on the first error.

```javascript
db.execute_batch(`
  CREATE TABLE t (id INTEGER PRIMARY KEY, val TEXT);
  INSERT INTO t VALUES (1, 'hello');
  INSERT INTO t VALUES (2, 'world');
`);
```

#### `version(): string`

Returns the Stoolap version string.

```javascript
console.log(db.version()); // "0.5.0"
```

#### `free()`

Releases the WASM memory associated with this database instance. The instance must not be used after calling `free()`. Also available as `Symbol.dispose` for use with `using` declarations.

#### `checkpoint()`

Seals every committed row into volumes and cuts the log behind them. Not allowed inside a transaction.

#### `flush()`

Makes every commit that returned durable. With `sync: "normal"` (the default for a database in the origin private file system) a commit becomes durable only after `flush()`, a checkpoint or `close()`.

#### `close()`

Closes the database. An open transaction is rolled back. A database in the origin private file system is checkpointed first (unless opened with `checkpointOnClose: false`) and its directory is released, so another tab or worker can open it. Calling `close()` again does nothing; any other call on a closed database fails with code `closed`.

### Response Format

`execute()` and `execute_batch()` return JSON strings with one of three shapes:

**Query result** (SELECT, SHOW, DESCRIBE, EXPLAIN, PRAGMA, VACUUM):

```json
{
  "type": "rows",
  "columns": ["id", "name", "email"],
  "rows": [[1, "Alice", "alice@example.com"], [2, "Bob", "bob@example.com"]],
  "count": 2
}
```

**Write result** (INSERT, UPDATE, DELETE, CREATE, DROP):

```json
{
  "type": "affected",
  "affected": 3
}
```

**Error**:

```json
{
  "type": "error",
  "message": "table 'users' does not exist"
}
```

### Value Types

| SQL Type | JSON Representation |
|----------|-------------------|
| NULL | `null` |
| BOOLEAN | `true` / `false` |
| INTEGER | number |
| FLOAT | number (`NaN`/`Infinity` become `null`) |
| TEXT | string |
| TIMESTAMP | ISO 8601 string (e.g., `"2024-01-15T10:30:00Z"`) |
| JSON | string (JSON text) |
| VECTOR | string (e.g., `"[0.1, 0.2, 0.3]"`) |

## Transactions

```javascript
db.execute("CREATE TABLE accounts (id INTEGER PRIMARY KEY, balance FLOAT)");
db.execute("INSERT INTO accounts VALUES (1, 1000.0)");
db.execute("INSERT INTO accounts VALUES (2, 500.0)");

db.execute("BEGIN");
db.execute("UPDATE accounts SET balance = balance - 100 WHERE id = 1");
db.execute("UPDATE accounts SET balance = balance + 100 WHERE id = 2");
db.execute("COMMIT");

// Or rollback on error
db.execute("BEGIN");
db.execute("UPDATE accounts SET balance = balance - 9999 WHERE id = 1");
db.execute("ROLLBACK");
```

Reads within a transaction see uncommitted changes. Writes are atomic on `COMMIT`.

## Persistent Databases (OPFS)

`new StoolapDB()` is in memory. To keep a database across page reloads, open it in the browser's origin private file system (OPFS) with `StoolapDB.openOpfs`. The same SQL engine runs on files in OPFS: a write-ahead log and immutable columnar volumes, as on a native build.

```javascript
// worker.js: a dedicated worker
const wasm = await import('./stoolap.js');
await wasm.default();

await wasm.StoolapDB.persist();   // ask the browser not to evict the origin's storage
const db = await wasm.StoolapDB.openOpfs('mydb', { codec: 'zstd' });

db.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)");
db.execute("INSERT INTO notes VALUES (1, 'kept across reloads')");
db.flush();      // the commit is durable
db.close();      // checkpoints and releases the directory
```

Requirements and limits:

- **Dedicated worker only.** A database holds a synchronous access handle (`FileSystemSyncAccessHandle`) on each of its files, which the browser grants to a dedicated worker alone. Opening from a context that lacks `FileSystemSyncAccessHandle`, such as the main thread, fails with code `unsupported`, as does a context without `navigator.storage` (a page that is not a secure context).
- **One tab at a time.** The access handles are exclusive. A second tab or worker that opens the same database fails with code `in_use` until the first calls `close()`.
- **Browsers** that implement `FileSystemSyncAccessHandle`: Chrome 102, Firefox 111 and Safari 16.4 or later.
- **Eviction.** Under storage pressure a browser may delete an origin's storage. Call `StoolapDB.persist()` (which wraps `navigator.storage.persist()`); it resolves to whether the browser granted persistent storage.
- **No threads.** There are no background threads, so a commit that pushes a table's hot rows past `hot_max_rows` or `hot_max_bytes` seals them on the committing thread, and nothing else runs maintenance. Call `checkpoint()` to seal on demand.

### Options

All three static methods that take `options` accept the same object. A bad value fails with code `invalid_option`.

| Option | Values | Default | Description |
|--------|--------|---------|-------------|
| `capacity` | integer, 1 to 65536 | 64 | Slots to start with. Each slot holds one file of the database |
| `sync` | `"full"`, `"normal"`, `"none"` | `"normal"` | WAL sync mode, as the `sync_mode` DSN option. With `"normal"` the log is synced at schema changes, checkpoints, `close()` and `flush()` |
| `codec` | `"lz4"`, `"zstd"` | `"lz4"` | Compression of new volumes. Volumes of either codec stay readable |
| `checkpointOnClose` | boolean | `true` | Whether `close()` seals the hot rows into volumes first |

A database name is 1 to 128 characters: letters, digits, `-`, `_` and `.`, not starting with `.`. Otherwise `openOpfs` fails with `invalid_name`.

### Methods

| Method | Description |
|--------|-------------|
| `StoolapDB.openOpfs(name, options?)` | Opens the database `name`, creating it when the name holds none |
| `StoolapDB.importFiles(name, files, options?)` | Writes `files`, an array of `{ path, data }` with `data` a `Uint8Array`, as the new database `name`, then opens it to check every volume and decode every row before marking the import whole. Fails with `exists` if the name already holds a database; a failed import leaves the name empty |
| `StoolapDB.remove(name)` | Removes the database and every file of it. Fails with `in_use` while the database is open |
| `StoolapDB.persist()` | Asks the browser to keep the origin's storage under storage pressure; resolves to a boolean |
| `db.exportFiles()` | Checkpoints, then returns the database's files as the array `importFiles` takes. Fails with `in_transaction` inside a transaction |
| `db.freeSlots()` | Free slots in the pool, each one file the database can still create; `undefined` for an in-memory database |
| `db.reserve(more)` | Adds `more` slots and resolves to the free slots after. Call it between statements when `freeSlots()` runs low |
| `db.checkpoint()`, `db.flush()`, `db.close()` | See above |

`openOpfs` keeps at least 32 slots free, adding slots when it opens a database that has fewer. A write that needs a file when no slot is free fails with `capacity_exhausted`; `reserve()` before that point.

### Moving a Database In and Out

`exportFiles()` and `importFiles()` use the file layout of a native database directory (`wal/`, `volumes/<table>/`), so a database built by the native CLI can be imported into the browser. A volume compressed with zstd needs a build with the `zstd` feature to be read; without it the import fails with `unsupported`.

### Errors

The functions in this section throw an `Error` with a `code` property:

| Code | Meaning |
|------|---------|
| `in_use` | Another tab or worker holds the database, or the database is open and cannot be removed |
| `capacity_exhausted` | The pool has no free slot; call `reserve()` |
| `quota_exceeded` | The browser's storage quota for the origin is exhausted |
| `incomplete_import` | The name holds an import that did not finish; call `remove()` |
| `missing_files` | An imported volume file is missing or unreadable |
| `invalid_import` | An import entry has a bad path or data, or a volume or row fails its check |
| `unsupported` | Not a dedicated worker, no `navigator.storage`, or a zstd volume read by a build without the `zstd` feature |
| `exists` | `importFiles` found a database under that name |
| `invalid_name` | The name does not follow the rules above |
| `invalid_option` | An option has a bad value |
| `closed` | The database was closed |
| `in_transaction` | `exportFiles` was called inside a transaction |

Any other failure has the code `error`.

See [`examples/opfs-demo/`](https://github.com/stoolap/stoolap/tree/main/examples/opfs-demo) for a complete page that imports a database prepared by the native CLI into OPFS and queries it from a worker.

## What Works in WASM

The WASM build includes the full SQL engine:

- All SQL features: joins, subqueries, CTEs (including recursive), window functions, aggregations (ROLLUP, CUBE, GROUPING SETS), DISTINCT ON, set operations
- All data types: INTEGER, FLOAT, TEXT, BOOLEAN, TIMESTAMP, JSON, VECTOR
- All 131+ built-in functions (string, math, date/time, JSON, hash, vector, aggregate, window)
- MVCC transactions with snapshot isolation
- Query plans shown by EXPLAIN/EXPLAIN ANALYZE
- All index types: B-tree, Hash, Bitmap, multi-column, HNSW
- Semantic query caching
- AS OF time-travel queries

## WASM Limitations

| Feature | Status | Notes |
|---------|--------|-------|
| File persistence | `openOpfs` only | `new StoolapDB()` is in memory and loses its data on page reload; a database opened with `openOpfs` persists in the origin private file system (see above) |
| Background threads | Not available | No parallel query execution; no periodic checkpoint or cleanup. Hot rows past `hot_max_rows` or `hot_max_bytes` are sealed on the committing thread |
| Cleanup | Manual only | Use `VACUUM` for maintenance |
| Checkpoint / WAL | `openOpfs` only | Call `checkpoint()` to seal on demand; not used by in-memory databases |

Since the background cleanup thread is unavailable in WASM, run `VACUUM` periodically in long-running sessions to reclaim memory from deleted rows:

```javascript
// After bulk deletes or updates, reclaim space
const result = JSON.parse(db.execute("VACUUM"));
console.log(result.columns); // ["deleted_rows_cleaned", "old_versions_cleaned", "transactions_cleaned"]
console.log(result.rows[0]); // [42, 15, 3]
```

## Building from Source

### Prerequisites

- [Rust](https://rustup.rs/) (stable)
- [wasm-pack](https://rustwasm.github.io/wasm-pack/installer/)

### Build

```bash
wasm-pack build --target web --out-dir pkg -- --no-default-features --features wasm
```

The `--no-default-features --features wasm` flags disable native-only features (the CLI, parallel execution) and enable the WASM bindings. Add `zstd` (`--features wasm,zstd`) to read and write zstd-compressed volumes. For a smaller module, build with the `wasm` cargo profile (`wasm-pack build --profile wasm ...`).

This produces:

| File | Description |
|------|-------------|
| `stoolap_bg.wasm` | Binary WASM module (~4 MB, ~1 MB with gzip/brotli) |
| `stoolap.js` | JavaScript bindings (ES module) |
| `stoolap.d.ts` | TypeScript type definitions |
| `package.json` | npm package metadata |

### Serving

Copy the output files to your web server or static assets directory. Both `stoolap.js` and `stoolap_bg.wasm` must be served from the same path:

```
your-app/
  assets/
    wasm/
      stoolap.js
      stoolap_bg.wasm
      stoolap.d.ts
```

### Build Targets

| Target | Use case |
|--------|----------|
| `--target web` | Direct `<script type="module">` or dynamic `import()` |
| `--target bundler` | Vite, Webpack, Rollup (bundler must support WASM) |
| `--target nodejs` | Node.js (the native driver is recommended instead) |

## Examples

### Create a Searchable Table

```javascript
const wasm = await import('/assets/wasm/stoolap.js');
await wasm.default();
const db = new wasm.StoolapDB();

db.execute_batch(`
  CREATE TABLE products (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    category TEXT,
    price FLOAT
  );
  CREATE INDEX idx_category ON products(category);
  INSERT INTO products VALUES (1, 'Laptop', 'Electronics', 999.99);
  INSERT INTO products VALUES (2, 'Mouse', 'Electronics', 29.99);
  INSERT INTO products VALUES (3, 'Desk', 'Furniture', 249.99);
`);

const result = JSON.parse(db.execute(
  "SELECT name, price FROM products WHERE category = 'Electronics' ORDER BY price"
));
// result.rows = [["Mouse", 29.99], ["Laptop", 999.99]]
```

### Analytics Query

```javascript
const result = JSON.parse(db.execute(`
  SELECT
    category,
    COUNT(*) AS cnt,
    ROUND(AVG(price), 2) AS avg_price
  FROM products
  GROUP BY category
  ORDER BY avg_price DESC
`));
console.table(result.rows);
```

### Vector Search in the Browser

```javascript
db.execute("CREATE TABLE docs (id INTEGER PRIMARY KEY, title TEXT, emb VECTOR(3))");
db.execute("CREATE INDEX idx_emb ON docs(emb) USING HNSW");

db.execute("INSERT INTO docs VALUES (1, 'Rust programming', '[1.0, 0.0, 0.0]')");
db.execute("INSERT INTO docs VALUES (2, 'Web development', '[0.0, 1.0, 0.0]')");
db.execute("INSERT INTO docs VALUES (3, 'Database internals', '[0.7, 0.0, 0.7]')");

const result = JSON.parse(db.execute(`
  SELECT title, VEC_DISTANCE_L2(emb, '[1.0, 0.0, 0.0]') AS dist
  FROM docs
  ORDER BY dist
  LIMIT 2
`));
// Nearest to [1,0,0]: "Rust programming" (0.0), "Database internals" (0.58)
```

### Helper Wrapper

For convenience, wrap the JSON parsing:

```javascript
function query(db, sql) {
  const result = JSON.parse(db.execute(sql));
  if (result.type === 'error') throw new Error(result.message);
  return result;
}

function exec(db, sql) {
  const result = JSON.parse(db.execute(sql));
  if (result.type === 'error') throw new Error(result.message);
  return result.affected ?? result.count;
}

// Usage
const { columns, rows } = query(db, "SELECT * FROM users");
exec(db, "DELETE FROM users WHERE id = 99");
```
