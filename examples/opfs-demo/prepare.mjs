// Builds the demo's database from an IFC SQLite file with the native CLI,
// and lists its files for the page to import.
//
//   node prepare.mjs <ifc-data.db> [--stoolap=<path to the stoolap binary>] [--no-indexes]
//
// Writes data/db/ (the database), data/dump.sql and data/files.json; the
// data/ directory stays out of the repository. With --no-indexes the
// tables get neither their primary keys nor their indexes, and the files
// are data/db-noidx/, data/dump-noidx.sql and data/files-noidx.json.
import { spawnSync } from 'node:child_process';
import { mkdirSync, readdirSync, rmSync, statSync, writeFileSync, createWriteStream } from 'node:fs';
import { dirname, join, relative, resolve, sep } from 'node:path';
import { fileURLToPath } from 'node:url';
import { DatabaseSync } from 'node:sqlite';

const here = dirname(fileURLToPath(import.meta.url));
const source = process.argv.slice(2).find((a) => !a.startsWith('--'));
const stoolapArg = process.argv.find((a) => a.startsWith('--stoolap='))?.slice('--stoolap='.length);
if (!source) {
  console.error('usage: node prepare.mjs <ifc-data.db> [--stoolap=<path>]');
  process.exit(1);
}
const indexes = !process.argv.includes('--no-indexes');
const suffix = indexes ? '' : '-noidx';
const exe = process.platform === 'win32' ? 'stoolap.exe' : 'stoolap';
const stoolap = stoolapArg ?? resolve(here, '../../target/release', exe);

const data = join(here, 'data');
const dbDir = join(data, `db${suffix}`);
rmSync(dbDir, { recursive: true, force: true });
mkdirSync(data, { recursive: true });

const TYPES = { INTEGER: 'INTEGER', INT: 'INTEGER', BIGINT: 'INTEGER', REAL: 'FLOAT', DOUBLE: 'FLOAT', FLOAT: 'FLOAT', TEXT: 'TEXT', BOOLEAN: 'BOOLEAN' };
const ident = (name) => `"${String(name).replaceAll('"', '""')}"`;
const literal = (v) => {
  if (v === null || v === undefined) return 'NULL';
  if (typeof v === 'number' || typeof v === 'bigint') return String(v);
  if (v instanceof Uint8Array) return 'NULL';
  return `'${String(v).replaceAll("'", "''")}'`;
};

const sqlite = new DatabaseSync(source, { readOnly: true });
const tables = sqlite
  .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' ORDER BY name")
  .all()
  .map((r) => r.name);

const dumpPath = join(data, `dump${suffix}.sql`);
const out = createWriteStream(dumpPath, { encoding: 'utf8' });
const write = (text) => new Promise((ok) => (out.write(text) ? ok() : out.once('drain', ok)));
const BATCH = 1000;

for (const table of tables) {
  const columns = sqlite.prepare(`PRAGMA table_info(${ident(table)})`).all();
  const pk = columns.filter((c) => c.pk > 0);
  const defs = columns.map((c) => {
    const type = TYPES[(c.type || 'TEXT').toUpperCase().replace(/\(.*$/, '')] ?? 'TEXT';
    const key = indexes && pk.length === 1 && c.pk === 1 && type === 'INTEGER' ? ' PRIMARY KEY' : '';
    return `${ident(c.name)} ${type}${key}`;
  });
  await write(`CREATE TABLE ${ident(table)} (${defs.join(', ')});\n`);
  let batch = [];
  for (const row of sqlite.prepare(`SELECT * FROM ${ident(table)}`).iterate()) {
    batch.push(`(${columns.map((c) => literal(row[c.name])).join(', ')})`);
    if (batch.length === BATCH) {
      await write(`INSERT INTO ${ident(table)} VALUES ${batch.join(', ')};\n`);
      batch = [];
    }
  }
  if (batch.length) await write(`INSERT INTO ${ident(table)} VALUES ${batch.join(', ')};\n`);
  // The SQLite file's own indexes, its UNIQUE constraints', and its primary
  // key's, except one over the table's integer key alone, which is the key
  const integerKey = pk.length === 1 && defs[columns.indexOf(pk[0])].endsWith(' PRIMARY KEY');
  for (const index of indexes ? sqlite.prepare(`PRAGMA index_list(${ident(table)})`).all() : []) {
    const names = sqlite.prepare(`PRAGMA index_info(${ident(index.name)})`).all().map((c) => c.name);
    if (integerKey && index.unique && names.length === 1 && names[0] === pk[0].name) continue;
    const cols = names.map(ident);
    const unique = index.unique ? 'UNIQUE ' : '';
    await write(`CREATE ${unique}INDEX ${ident(index.name)} ON ${ident(table)} (${cols.join(', ')});\n`);
  }
}
// The normalized schema keeps values apart; the queries read them through
// the properties view
if (!tables.includes('properties') && tables.includes('element_properties') && tables.includes('property_values')) {
  await write(
    'CREATE VIEW properties AS SELECT ep.element_id, pv.value, ep.field_id ' +
      'FROM element_properties ep LEFT JOIN property_values pv ON pv.id = ep.value_id;\n',
  );
}
await write('PRAGMA CHECKPOINT;\n');
await new Promise((ok) => out.end(ok));
sqlite.close();

const dsn = `file://${dbDir.split(sep).join('/')}?volume_codec=zstd`;
console.log(`${stoolap} --db ${dsn} -f ${dumpPath}`);
const run = spawnSync(stoolap, ['--db', dsn, '-q', '-f', dumpPath], { stdio: ['ignore', 'ignore', 'inherit'] });
if (run.status !== 0) {
  console.error(`stoolap exited with ${run.status ?? run.error}`);
  process.exit(2);
}

function walk(dir) {
  return readdirSync(dir, { withFileTypes: true }).flatMap((e) =>
    e.isDirectory() ? walk(join(dir, e.name)) : [join(dir, e.name)],
  );
}
const files = walk(dbDir)
  .map((file) => ({ path: relative(dbDir, file).split(sep).join('/'), size: statSync(file).size }))
  .filter((f) => f.path !== 'db.lock')
  .sort((a, b) => a.path.localeCompare(b.path));
const manifest = {
  sourceBytes: statSync(source).size,
  totalBytes: files.reduce((sum, f) => sum + f.size, 0),
  files,
};
writeFileSync(join(data, `files${suffix}.json`), JSON.stringify(manifest, null, 2));
console.log(`${files.length} files, ${(manifest.totalBytes / 1024 / 1024).toFixed(2)} MB (SQLite ${(manifest.sourceBytes / 1024 / 1024).toFixed(2)} MB)`);
