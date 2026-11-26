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

//! Prints where the bytes of a database's volume files go: by table, the
//! size of every section kind and of every column's blocks.
//!
//! ```text
//! cargo run --release --example volume_sizes -- <database directory>
//! ```

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use stoolap::storage::volume::io::{section_kind, volume_size_report, ColumnSize};

const MB: f64 = 1024.0 * 1024.0;

fn kind_name(kind: u32) -> String {
    match kind {
        section_kind::ROOT => "root".into(),
        section_kind::BLOCKS => "block table".into(),
        section_kind::COLUMNS => "columns".into(),
        section_kind::GROUPS => "groups".into(),
        section_kind::DICTIONARY => "dictionary".into(),
        section_kind::ROW_IDS => "row ids".into(),
        section_kind::ZONES => "zone maps".into(),
        section_kind::BLOOMS => "bloom filters".into(),
        section_kind::STATS => "statistics".into(),
        section_kind::LOCATOR => "locator".into(),
        other => format!("section {other}"),
    }
}

#[derive(Default)]
struct TableSizes {
    volumes: usize,
    rows: u64,
    file_len: u64,
    /// By section kind: stored and decoded bytes
    sections: BTreeMap<u32, (u64, u64)>,
    columns: Vec<ColumnSize>,
}

fn volume_files(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .filter_map(|e| e.ok())
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|ext| ext == "vol"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    files
}

fn main() {
    let Some(db_dir) = std::env::args().nth(1) else {
        eprintln!("usage: volume_sizes <database directory>");
        std::process::exit(2);
    };
    let volumes_dir = Path::new(&db_dir).join("volumes");
    let mut tables: Vec<PathBuf> = match std::fs::read_dir(&volumes_dir) {
        Ok(entries) => entries
            .filter_map(|e| e.ok())
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect(),
        Err(e) => {
            eprintln!("cannot read {}: {e}", volumes_dir.display());
            std::process::exit(1);
        }
    };
    tables.sort();

    let mut total = TableSizes::default();
    for table_dir in &tables {
        let mut sizes = TableSizes::default();
        for file in volume_files(table_dir) {
            let report = match volume_size_report(&file) {
                Ok(report) => report,
                Err(e) => {
                    eprintln!("skipped {}: {e}", file.display());
                    continue;
                }
            };
            sizes.volumes += 1;
            sizes.rows += report.rows;
            sizes.file_len += report.file_len;
            for s in &report.sections {
                let entry = sizes.sections.entry(s.kind).or_default();
                entry.0 += s.stored;
                entry.1 += s.decoded;
            }
            if sizes.columns.len() < report.columns.len() {
                sizes
                    .columns
                    .resize(report.columns.len(), ColumnSize::default());
            }
            for (sum, c) in sizes.columns.iter_mut().zip(&report.columns) {
                sum.stored += c.stored;
                sum.decoded += c.decoded;
                sum.blocks += c.blocks;
                sum.raw_blocks += c.raw_blocks;
                sum.packed_blocks += c.packed_blocks;
            }
        }
        if sizes.volumes == 0 {
            continue;
        }
        let name = table_dir
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        println!(
            "{name}: {} volumes, {} rows, {:.3} MB",
            sizes.volumes,
            sizes.rows,
            sizes.file_len as f64 / MB
        );
        let blocks: u64 = sizes.columns.iter().map(|c| c.stored).sum();
        println!("  {:<14} {:>10.3} MB", "column blocks", blocks as f64 / MB);
        for (kind, (stored, decoded)) in &sizes.sections {
            println!(
                "  {:<14} {:>10.3} MB  (decoded {:.3} MB)",
                kind_name(*kind),
                *stored as f64 / MB,
                *decoded as f64 / MB
            );
        }
        for (i, c) in sizes.columns.iter().enumerate() {
            println!(
                "    column {i:<3} {:>10.3} MB  (decoded {:.3} MB, {} blocks, {} raw, {} packed)",
                c.stored as f64 / MB,
                c.decoded as f64 / MB,
                c.blocks,
                c.raw_blocks,
                c.packed_blocks
            );
        }
        total.volumes += sizes.volumes;
        total.rows += sizes.rows;
        total.file_len += sizes.file_len;
        total.columns.extend(sizes.columns);
        for (kind, (stored, decoded)) in sizes.sections {
            let entry = total.sections.entry(kind).or_default();
            entry.0 += stored;
            entry.1 += decoded;
        }
    }

    println!(
        "total: {} volumes, {} rows, {:.3} MB",
        total.volumes,
        total.rows,
        total.file_len as f64 / MB
    );
    let blocks: u64 = total.columns.iter().map(|c| c.stored).sum();
    println!("  {:<14} {:>10.3} MB", "column blocks", blocks as f64 / MB);
    for (kind, (stored, _)) in &total.sections {
        println!(
            "  {:<14} {:>10.3} MB",
            kind_name(*kind),
            *stored as f64 / MB
        );
    }
}
