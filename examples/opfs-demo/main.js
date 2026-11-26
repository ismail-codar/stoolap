// The page: asks for persistent storage, imports the prepared database into
// the origin private file system once, and runs the queries in the worker.
import { QUERIES } from './queries.js';

const $ = (selector) => document.querySelector(selector);
const statusEl = $('#status');
const sqlEl = $('#sql');
const queriesEl = $('#queries');
const resultEl = $('#result');
const statsEl = $('#stats');

const worker = new Worker('./worker.js', { type: 'module' });
const pending = new Map();
let nextId = 0;
const ready = new Promise((resolve) => {
  worker.addEventListener('message', ({ data }) => {
    if (data.ready) return resolve();
    const call = pending.get(data.id);
    if (!call) return;
    pending.delete(data.id);
    if ('error' in data) {
      const e = new Error(data.error);
      e.code = data.code;
      call.reject(e);
    } else {
      call.resolve(data.result);
    }
  });
});

async function call(op, args = [], transfer = []) {
  await ready;
  return new Promise((resolve, reject) => {
    const id = ++nextId;
    pending.set(id, { resolve, reject });
    worker.postMessage({ id, op, args }, transfer);
  });
}

const mb = (bytes) => `${(bytes / 1024 / 1024).toFixed(2)} MB`;

function escapeHtml(text) {
  return String(text ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
}

async function renderStats(extra = '') {
  const { usage = 0, quota = 0 } = (await navigator.storage.estimate?.()) ?? {};
  let source = '';
  try {
    const manifest = await (await fetch('./data/files.json')).json();
    source = `kaynak SQLite: ${mb(manifest.sourceBytes)}, Stoolap dosyalari: ${mb(manifest.totalBytes)}`;
  } catch {}
  statsEl.textContent = [`OPFS kullanimi: ${mb(usage)} / ${mb(quota)}`, source, extra].filter(Boolean).join(' | ');
}

function renderRows({ columns, rows, count, execMs }) {
  const head = columns.map((c) => `<th>${escapeHtml(c)}</th>`).join('');
  const body = rows.map((r) => `<tr>${r.map((v) => `<td>${escapeHtml(v)}</td>`).join('')}</tr>`).join('');
  resultEl.innerHTML = `<p>${count} satir, ${execMs.toFixed(1)} ms${count > rows.length ? ` (ilk ${rows.length} gosteriliyor)` : ''}</p>
<table><thead><tr>${head}</tr></thead><tbody>${body}</tbody></table>`;
}

async function importData() {
  statusEl.textContent = 'Dosyalar indiriliyor...';
  const manifest = await (await fetch('./data/files.json')).json();
  const files = [];
  for (const { path } of manifest.files) {
    const data = new Uint8Array(await (await fetch(`./data/db/${path}`)).arrayBuffer());
    files.push({ path, data });
  }
  statusEl.textContent = `${files.length} dosya OPFS'e yaziliyor ve dogrulaniyor...`;
  const { importMs } = await call('import', [files], files.map((f) => f.data.buffer));
  statusEl.textContent = `Ice aktarim tamam: ${importMs.toFixed(0)} ms`;
  await renderStats();
}

async function run() {
  statusEl.textContent = 'Calisiyor...';
  try {
    renderRows(await call('query', [sqlEl.value]));
    statusEl.textContent = 'Tamam';
  } catch (e) {
    resultEl.textContent = '';
    statusEl.textContent = `Hata${e.code ? ` (${e.code})` : ''}: ${e.message}`;
  }
}

queriesEl.innerHTML = QUERIES.map((q, i) => `<option value="${i}">${escapeHtml(q.label)}</option>`).join('');
queriesEl.addEventListener('change', () => (sqlEl.value = QUERIES[Number(queriesEl.value)].sql));
sqlEl.value = QUERIES[0].sql;

$('#run').addEventListener('click', run);
$('#import').addEventListener('click', () => importData().catch((e) => (statusEl.textContent = `Hata: ${e.message}`)));
$('#write').addEventListener('click', async () => {
  try {
    const count = await call('write');
    statusEl.textContent = `Ornek yazma tamam: demo_writes tablosunda ${count} satir`;
    await renderStats();
  } catch (e) {
    statusEl.textContent = `Hata: ${e.message}`;
  }
});
$('#reset').addEventListener('click', async () => {
  await call('reset');
  resultEl.textContent = '';
  statusEl.textContent = 'OPFS temizlendi; once ice aktarin.';
  await renderStats();
});

const persisted = await navigator.storage.persist?.();
$('#persist').textContent = persisted ? 'kalici depolama verildi' : 'kalici depolama verilmedi (tarayici yer acmak icin silebilir)';

try {
  const hasTables = await call('open');
  statusEl.textContent = hasTables ? 'Veritabani OPFS\'ten acildi.' : 'Veritabani bos; "Ice aktar" ile verileri yukleyin.';
} catch (e) {
  statusEl.textContent = `Acilamadi${e.code ? ` (${e.code})` : ''}: ${e.message}`;
}
await renderStats();
