# Stoolap in the browser: an IFC database in OPFS

A page that imports a database the native CLI built from an IFC SQLite file
into the browser's origin private file system (OPFS) once, and then runs
SQL on it from a dedicated worker. After a reload the queries run without a
new import. The seven queries come from the `client-db` project's example
list.

## Build

From the repository root:

```sh
# The native CLI, which builds the database
cargo build --release --features zstd

# The browser build
cargo build --profile wasm --target wasm32-unknown-unknown --lib \
    --no-default-features --features wasm,zstd
wasm-bindgen --target web --remove-name-section --remove-producers-section \
    --out-dir examples/opfs-demo/pkg \
    target/wasm32-unknown-unknown/wasm/stoolap.wasm
wasm-opt -Oz examples/opfs-demo/pkg/stoolap_bg.wasm \
    -o examples/opfs-demo/pkg/stoolap_bg.wasm   # optional, from binaryen
```

`wasm-bindgen` must be the version `Cargo.lock` names:
`cargo install wasm-bindgen-cli --version <version> --locked`.

## Prepare the data

Node 22.5 or later reads the SQLite file with `node:sqlite`:

```sh
node examples/opfs-demo/prepare.mjs path/to/ifc-data.db
```

This writes `examples/opfs-demo/data/`: the database (`db/`), the SQL it was
loaded from (`dump.sql`) and the file list the page imports (`files.json`).
The directory is ignored by git. A database in the normalized layout
(`element_properties` and `property_values`) gets a `properties` view, so
the queries run on either layout.

## Run

Serve the directory over HTTP; OPFS needs a secure context, which
`localhost` is:

```sh
npx http-server examples/opfs-demo -p 8080 -c-1
```

Open <http://localhost:8080>, press "Ice aktar" once, then pick and run a
query. "Ornek yazma" adds one row and checkpoints; the count survives a
reload. "Sifirla" removes the database from OPFS.

A database is held by one tab at a time: a second tab gets the `in_use`
error until the first closes.
