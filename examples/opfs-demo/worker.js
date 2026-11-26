// The dedicated worker that holds the database: a synchronous access handle
// on the origin private file system is a worker's alone.
// Request: { id, op, args } -> reply: { id, result } or { id, error, code }
import init, { StoolapDB } from './pkg/stoolap.js';

const NAME = 'ifc';
const LOW_SLOTS = 32;
const MAX_ROWS = 200;

let db = null;

await init();

/// Grows the file pool between calls, which a statement cannot do itself
async function topUp() {
  const free = db?.freeSlots();
  if (free !== undefined && free < LOW_SLOTS) await db.reserve(64);
}

function close() {
  if (db) {
    db.close();
    db.free();
    db = null;
  }
}

function result(json) {
  const r = JSON.parse(json);
  if (r.type === 'error') {
    const e = new Error(r.message);
    e.code = r.code;
    throw e;
  }
  return r;
}

const ops = {
  /// Opens the database; false when it holds no tables yet
  async open() {
    if (!db) db = await StoolapDB.openOpfs(NAME, { sync: 'normal' });
    const tables = result(db.execute('SHOW TABLES'));
    return tables.count > 0;
  },

  /// files: [{ path, data: Uint8Array }]
  async import(files) {
    close();
    await StoolapDB.remove(NAME);
    const t0 = performance.now();
    await StoolapDB.importFiles(NAME, files, {});
    const importMs = performance.now() - t0;
    db = await StoolapDB.openOpfs(NAME, { sync: 'normal' });
    return { importMs };
  },

  async query(sql) {
    const t0 = performance.now();
    const r = result(db.execute(sql));
    const execMs = performance.now() - t0;
    await topUp();
    if (r.type !== 'rows') return { columns: ['affected'], rows: [[r.affected]], count: 1, execMs };
    return { columns: r.columns, rows: r.rows.slice(0, MAX_ROWS), count: r.count, execMs };
  },

  /// Adds one row, checkpoints, and gives the table's row count
  async write() {
    result(db.execute(
      'CREATE TABLE IF NOT EXISTS demo_writes (id INTEGER PRIMARY KEY AUTO_INCREMENT, at TIMESTAMP)',
    ));
    result(db.execute('INSERT INTO demo_writes (at) VALUES (NOW())'));
    db.checkpoint();
    await topUp();
    return result(db.execute('SELECT COUNT(*) FROM demo_writes')).rows[0][0];
  },

  async reset() {
    close();
    await StoolapDB.remove(NAME);
  },
};

self.onmessage = async ({ data: { id, op, args } }) => {
  try {
    const value = await ops[op](...(args ?? []));
    self.postMessage({ id, result: value });
  } catch (e) {
    self.postMessage({ id, error: e?.message ?? String(e), code: e?.code });
  }
};

self.postMessage({ ready: true });
