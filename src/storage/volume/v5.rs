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

//! The V5 volume file: a header, the column blocks, then sections that a
//! fixed footer locates through a section table. Every section and every
//! block carries its own CRC-32C; an open reads the footer, the table and
//! the sections, and a block is checked each time it is read.

use std::io::{self, Write};

use super::format::V5Section;
use super::writer::FileIdentity;

pub(crate) const V5_MAGIC: [u8; 4] = *b"STV5";
/// The format this writer produces
const FORMAT_VERSION: u32 = 1;
/// The newest `min_reader_version` this reader understands
const READER_VERSION: u32 = 2;
/// The reader a file of plain blocks, raw or LZ4, asks for
const PLAIN_READER: u32 = 1;
/// The reader a file with a packed block asks for
const PACKED_READER: u32 = 2;
/// Where the header keeps the reader version the file asks for
pub(crate) const HEADER_READER_AT: u64 = 8;
/// Magic, format version, min reader version, reserved
pub(crate) const HEADER_LEN: u64 = 16;
/// Section table offset and length, its CRC, footer version, the CRC of
/// those 24 bytes, magic
const FOOTER_LEN: u64 = 32;
const FOOTER_VERSION: u32 = 1;
/// Section entries: kind, flags, offset, stored and decoded length,
/// codec, encoding, reserved, CRC
const SECTION_ENTRY: usize = 40;
/// Block entries: offset, stored and decoded length, column, group,
/// codec, reserved, CRC
const BLOCK_ENTRY: usize = 40;
const ROOT_LEN: usize = 64;

/// A section a reader must understand to read the volume
const REQUIRED: u32 = 1;
const SECTION_ROOT: u32 = 1;
const SECTION_BLOCKS: u32 = 2;

pub(crate) const CODEC_RAW: u8 = 0;
pub(crate) const CODEC_LZ4: u8 = 1;
/// One zstd frame; read and written by a build with the `zstd` feature
pub(crate) const CODEC_ZSTD: u8 = 2;
/// LZ4 never expands more than this, so a larger decoded length is a lie
const LZ4_MAX_RATIO: u64 = 255;
/// zstd stores 128 KiB of one repeated byte in four, and nothing in fewer
/// bytes for what they decode to, so a larger decoded length is a lie
const ZSTD_MAX_RATIO: u64 = 1 << 15;

/// What a build without the `zstd` feature answers to a zstd volume
#[cfg(not(feature = "zstd"))]
const NO_ZSTD: &str = "compressed with zstd, which this build leaves out (feature `zstd`)";

/// The libzstd level a native build writes at: on IFC data it stores a
/// fifth less than level 3, and level 19 a further tenth at half the speed
#[cfg(all(feature = "zstd", not(target_arch = "wasm32")))]
const ZSTD_LEVEL: i32 = 9;

/// `bytes` as one zstd frame
#[cfg(all(feature = "zstd", not(target_arch = "wasm32")))]
pub(crate) fn zstd_compress(bytes: &[u8]) -> io::Result<Vec<u8>> {
    zstd::bulk::compress(bytes, ZSTD_LEVEL)
}

/// `bytes` as one zstd frame; ruzstd's encoder has its fastest level only
#[cfg(all(feature = "zstd", target_arch = "wasm32"))]
pub(crate) fn zstd_compress(bytes: &[u8]) -> io::Result<Vec<u8>> {
    use ruzstd::encoding::{compress_to_vec, CompressionLevel};
    Ok(compress_to_vec(bytes, CompressionLevel::Fastest))
}

#[cfg(not(feature = "zstd"))]
pub(crate) fn zstd_compress(_bytes: &[u8]) -> io::Result<Vec<u8>> {
    Err(io::Error::new(io::ErrorKind::Unsupported, NO_ZSTD))
}

/// Decodes the zstd frame `stored` into `out`, which is as long as the
/// file says the frame decodes to; a frame of any other length is refused,
/// one that decodes to more before the rest of it is read
#[cfg(feature = "zstd")]
pub(crate) fn zstd_decompress(stored: &[u8], out: &mut [u8]) -> io::Result<()> {
    use ruzstd::decoding::FrameDecoder;
    thread_local! {
        static DECODER: std::cell::RefCell<FrameDecoder> =
            std::cell::RefCell::new(FrameDecoder::new());
    }
    let n = DECODER
        .with(|d| d.borrow_mut().decode_all(stored, out))
        .map_err(|e| invalid(format!("zstd: {e}")))?;
    if n != out.len() {
        return Err(invalid("zstd decoded length"));
    }
    Ok(())
}

#[cfg(not(feature = "zstd"))]
pub(crate) fn zstd_decompress(_stored: &[u8], _out: &mut [u8]) -> io::Result<()> {
    Err(io::Error::new(io::ErrorKind::Unsupported, NO_ZSTD))
}

/// Refuses a zstd section or block where this build cannot read one
fn readable_codec(codec: u8, what: &str) -> io::Result<()> {
    #[cfg(not(feature = "zstd"))]
    if codec == CODEC_ZSTD {
        return Err(invalid(format!("{what} is {NO_ZSTD}")));
    }
    let _ = (codec, what);
    Ok(())
}

const CHECKSUM_CRC32C: u8 = 1;
const LITTLE_ENDIAN: u8 = 1;
/// Blocks laid out group by group; informational, offsets are explicit
const PLACEMENT_GROUP_MAJOR: u8 = 0;

/// The checksum of every V5 section and block
#[inline]
pub(crate) fn checksum(bytes: &[u8]) -> u32 {
    crc32c::crc32c(bytes)
}

pub(crate) fn header() -> [u8; HEADER_LEN as usize] {
    let mut h = [0u8; HEADER_LEN as usize];
    h[0..4].copy_from_slice(&V5_MAGIC);
    h[4..8].copy_from_slice(&FORMAT_VERSION.to_le_bytes());
    h[8..12].copy_from_slice(&PLAIN_READER.to_le_bytes());
    h
}

/// The reader version a file of `blocks` asks for: the oldest that reads
/// every one of them, and its sections where `newer_sections` says a
/// reader of plain blocks would not
pub(crate) fn reader_for(blocks: &[BlockEntry], newer_sections: bool) -> u32 {
    let plain = |b: &BlockEntry| {
        b.encoding == super::format::ENCODING_PLAIN && matches!(b.codec, CODEC_RAW | CODEC_LZ4)
    };
    if !newer_sections && blocks.iter().all(plain) {
        PLAIN_READER
    } else {
        PACKED_READER
    }
}

/// One block as written: where, how long stored and decoded, its codec
/// and its CRC
#[derive(Clone, Copy)]
pub(crate) struct BlockEntry {
    offset: u64,
    stored: u64,
    decoded: u64,
    col: u32,
    group: u32,
    codec: u8,
    encoding: u8,
    crc: u32,
}

impl BlockEntry {
    /// The entry of `stored`, `decoded` bytes long once `codec` is undone,
    /// which `encoding` lays out
    pub(crate) fn new(
        offset: u64,
        stored: &[u8],
        decoded: usize,
        col: usize,
        group: usize,
        (codec, encoding): (u8, u8),
    ) -> io::Result<Self> {
        let narrow = |v: usize| {
            u32::try_from(v).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "V5 block index exceeds u32")
            })
        };
        Ok(Self {
            offset,
            stored: stored.len() as u64,
            decoded: decoded as u64,
            col: narrow(col)?,
            group: narrow(group)?,
            codec,
            encoding,
            crc: checksum(stored),
        })
    }

    pub(crate) fn crc(&self) -> u32 {
        self.crc
    }
}

/// The volume's shape and identity the root records
pub(crate) struct Root {
    pub cols: u32,
    pub groups: u32,
    pub group_rows: u32,
    pub rows: u64,
    pub volume_id: u64,
    /// Random per file, so a file can be told from another with the same
    /// id and length
    pub nonce: u64,
}

/// A section written raw: (kind, encoding, offset, length)
pub(crate) type RawSection = (u32, u8, u64, u64);

/// Writes the sections, the section table and the footer after the
/// blocks, which end at `pos`; returns the identity of the file written
/// and where the sections stored raw lie in it, and the reader version
/// the file asks for. A section to compress is written with zstd when
/// `zstd` and that comes out shorter than LZ4, with LZ4 otherwise
pub(crate) fn write_tail<W: Write>(
    out: &mut W,
    mut pos: u64,
    root: &Root,
    meta: Vec<V5Section>,
    blocks: &[BlockEntry],
    zstd: bool,
) -> io::Result<(FileIdentity, Vec<RawSection>, u32)> {
    let newer_sections = zstd || meta.iter().any(super::format::needs_packed_reader);
    let reader = reader_for(blocks, newer_sections);
    let mut root_bytes = Vec::with_capacity(ROOT_LEN);
    root_bytes.extend_from_slice(&(ROOT_LEN as u32).to_le_bytes());
    root_bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    root_bytes.extend_from_slice(&reader.to_le_bytes());
    root_bytes.extend_from_slice(&root.cols.to_le_bytes());
    root_bytes.extend_from_slice(&root.groups.to_le_bytes());
    root_bytes.extend_from_slice(&root.group_rows.to_le_bytes());
    root_bytes.extend_from_slice(&root.rows.to_le_bytes());
    root_bytes.extend_from_slice(&[PLACEMENT_GROUP_MAJOR, CHECKSUM_CRC32C, LITTLE_ENDIAN, 0]);
    root_bytes.extend_from_slice(&(BLOCK_ENTRY as u32).to_le_bytes());
    root_bytes.extend_from_slice(&root.volume_id.to_le_bytes());
    root_bytes.extend_from_slice(&root.nonce.to_le_bytes());
    root_bytes.resize(ROOT_LEN, 0);

    let mut table = Vec::with_capacity(blocks.len() * BLOCK_ENTRY);
    for b in blocks {
        table.extend_from_slice(&b.offset.to_le_bytes());
        table.extend_from_slice(&b.stored.to_le_bytes());
        table.extend_from_slice(&b.decoded.to_le_bytes());
        table.extend_from_slice(&b.col.to_le_bytes());
        table.extend_from_slice(&b.group.to_le_bytes());
        table.extend_from_slice(&[b.codec, b.encoding, 0, 0]);
        table.extend_from_slice(&b.crc.to_le_bytes());
    }

    let mut all = Vec::with_capacity(meta.len() + 2);
    all.push(V5Section {
        kind: SECTION_ROOT,
        required: true,
        encoding: 1,
        compress: false,
        bytes: root_bytes,
    });
    all.push(V5Section {
        kind: SECTION_BLOCKS,
        required: true,
        encoding: 1,
        compress: false,
        bytes: table,
    });
    all.extend(meta);

    let mut sections = Vec::with_capacity(8 + all.len() * SECTION_ENTRY);
    sections.extend_from_slice(&(all.len() as u32).to_le_bytes());
    sections.extend_from_slice(&(SECTION_ENTRY as u32).to_le_bytes());
    let mut raw = Vec::with_capacity(all.len());
    for s in &all {
        let packed: (Vec<u8>, u8);
        let (stored, codec): (&[u8], u8) = if s.compress {
            // zstd where asked and shorter than LZ4, LZ4 otherwise
            let lz4 = lz4_flex::block::compress(&s.bytes);
            packed = match zstd {
                true => match zstd_compress(&s.bytes)? {
                    z if z.len() < lz4.len() => (z, CODEC_ZSTD),
                    _ => (lz4, CODEC_LZ4),
                },
                false => (lz4, CODEC_LZ4),
            };
            if packed.0.len() < s.bytes.len() {
                (&packed.0, packed.1)
            } else {
                (&s.bytes, CODEC_RAW)
            }
        } else {
            (&s.bytes, CODEC_RAW)
        };
        out.write_all(stored)?;
        sections.extend_from_slice(&s.kind.to_le_bytes());
        let flags = if s.required { REQUIRED } else { 0 };
        sections.extend_from_slice(&flags.to_le_bytes());
        sections.extend_from_slice(&pos.to_le_bytes());
        sections.extend_from_slice(&(stored.len() as u64).to_le_bytes());
        sections.extend_from_slice(&(s.bytes.len() as u64).to_le_bytes());
        sections.extend_from_slice(&[codec, s.encoding, 0, 0]);
        sections.extend_from_slice(&checksum(stored).to_le_bytes());
        if codec == CODEC_RAW {
            raw.push((s.kind, s.encoding, pos, stored.len() as u64));
        }
        pos += stored.len() as u64;
    }
    out.write_all(&sections)?;

    let table_crc = checksum(&sections);
    let mut footer = [0u8; FOOTER_LEN as usize];
    footer[0..8].copy_from_slice(&pos.to_le_bytes());
    footer[8..16].copy_from_slice(&(sections.len() as u64).to_le_bytes());
    footer[16..20].copy_from_slice(&table_crc.to_le_bytes());
    footer[20..24].copy_from_slice(&FOOTER_VERSION.to_le_bytes());
    let footer_crc = checksum(&footer[0..24]);
    footer[24..28].copy_from_slice(&footer_crc.to_le_bytes());
    footer[28..32].copy_from_slice(&V5_MAGIC);
    out.write_all(&footer)?;
    let identity = FileIdentity {
        len: pos + sections.len() as u64 + FOOTER_LEN,
        nonce: root.nonce,
        table_crc,
    };
    Ok((identity, raw, reader))
}

/// What an open reads of a V5 volume besides the blocks
pub(crate) struct Opened {
    pub root: Root,
    /// The metadata sections this reader knows: (kind, encoding, bytes)
    pub meta: Vec<(u32, u8, Vec<u8>)>,
    /// The sections left in the file: (kind, encoding, offset, length,
    /// CRC-32C), each stored raw
    pub deferred: Vec<(u32, u8, u64, u64, u32)>,
    /// The unknown optional sections the open skipped: (kind, offset,
    /// stored length, CRC-32C); none in a file this writer wrote
    pub skipped: Vec<(u32, u64, u64, u32)>,
    /// The block table, its entry size and where the sections begin
    blocks: Vec<u8>,
    block_entry: usize,
    sections_start: u64,
    pub identity: FileIdentity,
}

/// Every block's place, by column, by group
pub(crate) struct Places {
    pub offsets: Vec<Vec<u64>>,
    pub stored: Vec<Vec<usize>>,
    pub decoded: Vec<Vec<usize>>,
    pub crcs: Vec<Vec<u32>>,
    /// Each block's codec and encoding
    pub kinds: Vec<Vec<(u8, u8)>>,
}

fn invalid(msg: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("V5: {}", msg.into()))
}

fn u32_at(b: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut v = [0u8; 8];
    v.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(v)
}

/// A length read from the file as an in-memory size, refused past `limit`
/// before anything is allocated for it
fn bounded(len: u64, limit: u64, what: &str) -> io::Result<usize> {
    if len > limit {
        return Err(invalid(format!("{what} length exceeds its bound")));
    }
    usize::try_from(len).map_err(|_| invalid(format!("{what} length exceeds the address space")))
}

/// Reads the footer, the section table and the sections `known` names
/// (besides the root and the block table) of the file `read_at` reads by
/// position, `len` bytes long; the `deferred` ones' places only, their
/// readers checking what they read
pub(crate) fn open(
    len: u64,
    known: &[u32],
    deferred: &[u32],
    read_at: &dyn Fn(&mut [u8], u64) -> io::Result<()>,
) -> io::Result<Opened> {
    if len < HEADER_LEN + FOOTER_LEN {
        return Err(invalid("file too small"));
    }
    let mut header = [0u8; HEADER_LEN as usize];
    read_at(&mut header, 0)?;
    if header[0..4] != V5_MAGIC {
        return Err(invalid("bad magic"));
    }
    if u32_at(&header, 8) > READER_VERSION {
        return Err(invalid("written for a newer reader"));
    }
    let mut footer = [0u8; FOOTER_LEN as usize];
    read_at(&mut footer, len - FOOTER_LEN)?;
    if footer[28..32] != V5_MAGIC
        || checksum(&footer[0..24]) != u32_at(&footer, 24)
        || u32_at(&footer, 20) != FOOTER_VERSION
    {
        return Err(invalid("bad footer"));
    }
    let tail_end = len - FOOTER_LEN;
    let (table_at, table_len) = (u64_at(&footer, 0), u64_at(&footer, 8));
    if table_at < HEADER_LEN || table_at.checked_add(table_len).is_none_or(|e| e > tail_end) {
        return Err(invalid("section table outside the file"));
    }
    let mut table = vec![0u8; bounded(table_len, tail_end, "section table")?];
    read_at(&mut table, table_at)?;
    if checksum(&table) != u32_at(&footer, 16) || table.len() < 8 {
        return Err(invalid("section table CRC mismatch"));
    }
    let (count, entry) = (u32_at(&table, 0) as usize, u32_at(&table, 4) as usize);
    if entry < SECTION_ENTRY
        || count
            .checked_mul(entry)
            .and_then(|n| n.checked_add(8))
            .is_none_or(|n| n != table.len())
    {
        return Err(invalid("section table size"));
    }
    let mut root = None;
    let mut blocks = None;
    let mut meta: Vec<(u32, u8, Vec<u8>)> = Vec::with_capacity(count);
    let mut left = Vec::new();
    let mut skipped = Vec::new();
    let mut seen = Vec::with_capacity(count);
    let mut sections_start = table_at;
    for i in 0..count {
        let e = &table[8 + i * entry..8 + (i + 1) * entry];
        let (kind, flags, at, stored, decoded) = (
            u32_at(e, 0),
            u32_at(e, 4),
            u64_at(e, 8),
            u64_at(e, 16),
            u64_at(e, 24),
        );
        let (codec, encoding, crc) = (e[32], e[33], u32_at(e, 36));
        if seen.contains(&kind) {
            return Err(invalid(format!("section {kind} appears twice")));
        }
        seen.push(kind);
        if at < HEADER_LEN || at.checked_add(stored).is_none_or(|end| end > table_at) {
            return Err(invalid("section outside the file"));
        }
        sections_start = sections_start.min(at);
        readable_codec(codec, &format!("section {kind}"))?;
        if deferred.contains(&kind) {
            if codec != CODEC_RAW || stored != decoded {
                return Err(invalid(format!("section {kind} is not stored raw")));
            }
            left.push((kind, encoding, at, stored, crc));
            continue;
        }
        let wanted = kind == SECTION_ROOT || kind == SECTION_BLOCKS || known.contains(&kind);
        if !wanted {
            if flags & REQUIRED != 0 {
                return Err(invalid(format!("unknown required section {kind}")));
            }
            skipped.push((kind, at, stored, crc));
            continue;
        }
        let mut bytes = vec![0u8; bounded(stored, table_at, "section")?];
        read_at(&mut bytes, at)?;
        if checksum(&bytes) != crc {
            return Err(invalid(format!("section {kind} CRC mismatch")));
        }
        let bytes = match codec {
            CODEC_RAW if stored == decoded => bytes,
            CODEC_LZ4 => {
                let limit = stored.saturating_mul(LZ4_MAX_RATIO).saturating_add(16);
                let decoded = bounded(decoded, limit, "decoded section")?;
                let out = lz4_flex::block::decompress(&bytes, decoded)
                    .map_err(|e| invalid(format!("section {kind}: {e}")))?;
                if out.len() != decoded {
                    return Err(invalid(format!("section {kind} decoded length")));
                }
                out
            }
            CODEC_ZSTD => {
                let limit = stored.saturating_mul(ZSTD_MAX_RATIO);
                let mut out = vec![0u8; bounded(decoded, limit, "decoded section")?];
                zstd_decompress(&bytes, &mut out)
                    .map_err(|e| invalid(format!("section {kind}: {e}")))?;
                out
            }
            _ => return Err(invalid(format!("section {kind} codec {codec}"))),
        };
        match kind {
            SECTION_ROOT => root = Some((encoding, bytes)),
            SECTION_BLOCKS => blocks = Some((encoding, bytes)),
            _ => meta.push((kind, encoding, bytes)),
        }
    }
    let ((root_encoding, root), (block_encoding, blocks)) = match (root, blocks) {
        (Some(r), Some(b)) => (r, b),
        _ => return Err(invalid("a required section is missing")),
    };
    if root_encoding != 1 {
        return Err(invalid("root encoding"));
    }
    if root.len() < ROOT_LEN || u32_at(&root, 0) as usize != root.len() {
        return Err(invalid("root length"));
    }
    if u32_at(&root, 8) > READER_VERSION {
        return Err(invalid("written for a newer reader"));
    }
    if root[33] != CHECKSUM_CRC32C || root[34] != LITTLE_ENDIAN {
        return Err(invalid(
            "root names a checksum or byte order this reader lacks",
        ));
    }
    let block_entry = u32_at(&root, 36) as usize;
    let root = Root {
        cols: u32_at(&root, 12),
        groups: u32_at(&root, 16),
        group_rows: u32_at(&root, 20),
        rows: u64_at(&root, 24),
        volume_id: u64_at(&root, 40),
        nonce: u64_at(&root, 48),
    };
    if block_encoding != 1 || block_entry < BLOCK_ENTRY {
        return Err(invalid("block table encoding"));
    }
    // One entry per column per group, checked without sizing anything
    if (root.cols as usize)
        .checked_mul(root.groups as usize)
        .and_then(|n| n.checked_mul(block_entry))
        .is_none_or(|n| n != blocks.len())
    {
        return Err(invalid("block table size"));
    }
    let identity = FileIdentity {
        len,
        nonce: root.nonce,
        table_crc: u32_at(&footer, 16),
    };
    Ok(Opened {
        root,
        meta,
        deferred: left,
        skipped,
        blocks,
        block_entry,
        sections_start,
        identity,
    })
}

impl Opened {
    /// The blocks' places, for the column and group counts the metadata
    /// gives; refused unless the root and the block table agree with them
    pub(crate) fn places(&self, cols: usize, groups: usize) -> io::Result<Places> {
        if cols != self.root.cols as usize || groups != self.root.groups as usize {
            return Err(invalid("block table size"));
        }
        let mut offsets = vec![vec![u64::MAX; groups]; cols];
        let mut stored = vec![vec![0usize; groups]; cols];
        let mut decoded = vec![vec![0usize; groups]; cols];
        let mut crcs = vec![vec![0u32; groups]; cols];
        let mut kinds = vec![vec![(CODEC_RAW, super::format::ENCODING_PLAIN); groups]; cols];
        let sections_start = self.sections_start;
        for e in self.blocks.chunks_exact(self.block_entry) {
            let (at, len, dec) = (u64_at(e, 0), u64_at(e, 8), u64_at(e, 16));
            let (col, group) = (u32_at(e, 24) as usize, u32_at(e, 28) as usize);
            if col >= cols || group >= groups || offsets[col][group] != u64::MAX {
                return Err(invalid("block table names a block twice or out of range"));
            }
            if at < HEADER_LEN || at.checked_add(len).is_none_or(|end| end > sections_start) {
                return Err(invalid("block outside the block area"));
            }
            let (codec, encoding) = (e[32], e[33]);
            readable_codec(codec, "a block")?;
            let dec_limit = match codec {
                CODEC_RAW if len == dec => len,
                CODEC_LZ4 if len != dec => len.saturating_mul(LZ4_MAX_RATIO).saturating_add(16),
                CODEC_ZSTD if len != dec => len.saturating_mul(ZSTD_MAX_RATIO),
                _ => return Err(invalid(format!("block codec {codec}"))),
            };
            if encoding > super::format::ENCODING_PACKED {
                return Err(invalid(format!("block encoding {encoding}")));
            }
            kinds[col][group] = (codec, encoding);
            offsets[col][group] = at;
            stored[col][group] = bounded(len, sections_start, "block")?;
            decoded[col][group] = bounded(dec, dec_limit, "decoded block")?;
            crcs[col][group] = u32_at(e, 36);
        }
        Ok(Places {
            offsets,
            stored,
            decoded,
            crcs,
            kinds,
        })
    }
}

/// How many bytes one section of a volume file takes
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SectionSize {
    /// The section's kind, as the section table names it
    pub kind: u32,
    /// Bytes in the file
    pub stored: u64,
    /// Bytes once decoded
    pub decoded: u64,
    /// The codec the section is stored in
    pub codec: u8,
}

/// How many bytes one column's blocks take, over every row group
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColumnSize {
    /// Bytes in the file
    pub stored: u64,
    /// Bytes once decoded
    pub decoded: u64,
    /// How many blocks the column has
    pub blocks: u32,
    /// How many of them are stored raw
    pub raw_blocks: u32,
    /// How many of them are packed: narrower than the plain layout
    pub packed_blocks: u32,
}

/// Where the bytes of a volume file go: its sections and, by column, its
/// blocks
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SizeReport {
    /// The whole file
    pub file_len: u64,
    /// The rows the volume holds
    pub rows: u64,
    /// Every section in the order the section table lists them
    pub sections: Vec<SectionSize>,
    /// Every column in schema order
    pub columns: Vec<ColumnSize>,
}

impl SizeReport {
    /// The bytes the file stores for the sections of `kind`
    pub fn section_stored(&self, kind: u32) -> u64 {
        self.sections
            .iter()
            .filter(|s| s.kind == kind)
            .map(|s| s.stored)
            .sum()
    }

    /// The bytes the file stores for every column block
    pub fn blocks_stored(&self) -> u64 {
        self.columns.iter().map(|c| c.stored).sum()
    }
}

/// Sizes the sections and the blocks of the file `read_at` reads by
/// position, `len` bytes long, from its tables; no block is read
pub(crate) fn size_report(
    len: u64,
    read_at: &dyn Fn(&mut [u8], u64) -> io::Result<()>,
) -> io::Result<SizeReport> {
    let sections = section_sizes(len, read_at)?;
    // Every kind the file lists is asked for, so a required section this
    // function does not interpret is no reason to refuse the file
    let kinds: Vec<u32> = sections.iter().map(|s| s.kind).collect();
    let opened = open(len, &kinds, &[], read_at)?;
    let cols = opened.root.cols as usize;
    let mut columns = vec![ColumnSize::default(); cols];
    for e in opened.blocks.chunks_exact(opened.block_entry) {
        let col = u32_at(e, 24) as usize;
        let Some(column) = columns.get_mut(col) else {
            return Err(invalid("block table names a column out of range"));
        };
        column.stored += u64_at(e, 8);
        column.decoded += u64_at(e, 16);
        column.blocks += 1;
        column.raw_blocks += u32::from(e[32] == CODEC_RAW);
        column.packed_blocks += u32::from(e[33] == super::format::ENCODING_PACKED);
    }
    Ok(SizeReport {
        file_len: len,
        rows: opened.root.rows,
        sections,
        columns,
    })
}

/// The section table's entries of a file an open accepts
fn section_sizes(
    len: u64,
    read_at: &dyn Fn(&mut [u8], u64) -> io::Result<()>,
) -> io::Result<Vec<SectionSize>> {
    if len < HEADER_LEN + FOOTER_LEN {
        return Err(invalid("file too small"));
    }
    let mut footer = [0u8; FOOTER_LEN as usize];
    read_at(&mut footer, len - FOOTER_LEN)?;
    if footer[28..32] != V5_MAGIC || checksum(&footer[0..24]) != u32_at(&footer, 24) {
        return Err(invalid("bad footer"));
    }
    let tail_end = len - FOOTER_LEN;
    let (table_at, table_len) = (u64_at(&footer, 0), u64_at(&footer, 8));
    if table_at < HEADER_LEN || table_at.checked_add(table_len).is_none_or(|e| e > tail_end) {
        return Err(invalid("section table outside the file"));
    }
    let mut table = vec![0u8; bounded(table_len, tail_end, "section table")?];
    read_at(&mut table, table_at)?;
    if checksum(&table) != u32_at(&footer, 16) || table.len() < 8 {
        return Err(invalid("section table CRC mismatch"));
    }
    let (count, entry) = (u32_at(&table, 0) as usize, u32_at(&table, 4) as usize);
    if entry < SECTION_ENTRY
        || count
            .checked_mul(entry)
            .and_then(|n| n.checked_add(8))
            .is_none_or(|n| n != table.len())
    {
        return Err(invalid("section table size"));
    }
    Ok(table[8..]
        .chunks_exact(entry)
        .map(|e| SectionSize {
            kind: u32_at(e, 0),
            stored: u64_at(e, 16),
            decoded: u64_at(e, 24),
            codec: e[32],
        })
        .collect())
}

/// A random nonce for a new volume file
pub(crate) fn new_nonce() -> u64 {
    rand::random::<u64>()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BLOCK: &[u8] = b"abcd";

    fn section(kind: u32, required: bool, compress: bool, bytes: Vec<u8>) -> V5Section {
        V5Section {
            kind,
            required,
            encoding: 1,
            compress,
            bytes,
        }
    }

    /// One raw block of one column in one group, then `meta` and the tail
    fn file(meta: Vec<V5Section>) -> Vec<u8> {
        file_of(meta, (CODEC_RAW, 0))
    }

    /// `file`, its block's entry naming the codec and encoding `kind`
    fn file_of(meta: Vec<V5Section>, kind: (u8, u8)) -> Vec<u8> {
        let mut out = header().to_vec();
        let entry = BlockEntry::new(HEADER_LEN, BLOCK, BLOCK.len(), 0, 0, kind).unwrap();
        out.extend_from_slice(BLOCK);
        let root = Root {
            cols: 1,
            groups: 1,
            group_rows: 4,
            rows: 4,
            volume_id: 3,
            nonce: new_nonce(),
        };
        let pos = out.len() as u64;
        write_tail(&mut out, pos, &root, meta, &[entry], false).unwrap();
        out
    }

    fn known_meta() -> Vec<V5Section> {
        vec![
            section(5, true, false, vec![7; 24]),
            section(6, true, true, vec![b'x'; 300]),
        ]
    }

    fn open_bytes(bytes: &[u8], known: &[u32]) -> io::Result<Opened> {
        let read_at = |buf: &mut [u8], at: u64| {
            let at = at as usize;
            buf.copy_from_slice(&bytes[at..at + buf.len()]);
            Ok(())
        };
        open(bytes.len() as u64, known, &[], &read_at)
    }

    #[test]
    fn an_intact_file_opens_with_its_root_blocks_and_sections() {
        let bytes = file(known_meta());
        let opened = open_bytes(&bytes, &[5, 6]).unwrap();
        let root = &opened.root;
        assert_eq!(
            (
                root.cols,
                root.groups,
                root.group_rows,
                root.rows,
                root.volume_id
            ),
            (1, 1, 4, 4, 3)
        );
        let places = opened.places(1, 1).unwrap();
        assert_eq!(places.offsets, vec![vec![HEADER_LEN]]);
        assert_eq!(places.stored, vec![vec![BLOCK.len()]]);
        assert_eq!(places.decoded, vec![vec![BLOCK.len()]]);
        assert_eq!(places.crcs, vec![vec![checksum(BLOCK)]]);
        assert_eq!(
            opened.meta,
            vec![(5, 1, vec![7; 24]), (6, 1, vec![b'x'; 300])]
        );
    }

    /// Edits the section table and seals the footer over it again
    fn edit_table(bytes: &mut [u8], edit: impl FnOnce(&mut [u8])) {
        let footer = bytes.len() - FOOTER_LEN as usize;
        let at = u64_at(bytes, footer) as usize;
        let len = u64_at(bytes, footer + 8) as usize;
        edit(&mut bytes[at..at + len]);
        let crc = checksum(&bytes[at..at + len]);
        bytes[footer + 16..footer + 20].copy_from_slice(&crc.to_le_bytes());
        let crc = checksum(&bytes[footer..footer + 24]);
        bytes[footer + 24..footer + 28].copy_from_slice(&crc.to_le_bytes());
    }

    #[test]
    fn a_block_in_an_unknown_codec_or_encoding_is_refused() {
        for (kind, what) in [
            ((9, 0), "block codec 9"),
            ((CODEC_RAW, 7), "block encoding 7"),
        ] {
            let bytes = file_of(known_meta(), kind);
            let opened = open_bytes(&bytes, &[5, 6]).unwrap();
            let error = opened.places(1, 1).err().unwrap();
            assert!(error.to_string().contains(what), "{error}");
        }
    }

    #[test]
    fn a_file_asks_for_the_oldest_reader_that_reads_its_blocks() {
        let packed = super::super::format::ENCODING_PACKED;
        for (kind, reader) in [
            ((CODEC_RAW, 0), PLAIN_READER),
            ((CODEC_RAW, packed), PACKED_READER),
        ] {
            let bytes = file_of(known_meta(), kind);
            let opened = open_bytes(&bytes, &[5, 6]).unwrap();
            assert_eq!(opened.places(1, 1).unwrap().kinds, vec![vec![kind]]);
            // The root's reader version, which the table's first entry places
            let footer = bytes.len() - FOOTER_LEN as usize;
            let table = u64_at(&bytes, footer) as usize;
            let root = u64_at(&bytes, table + 8 + 8) as usize;
            assert_eq!(u32_at(&bytes, root + 8), reader);
        }
        let zstd = BlockEntry::new(HEADER_LEN, BLOCK, 9, 0, 0, (CODEC_ZSTD, 0)).unwrap();
        assert_eq!(reader_for(&[zstd], false), PACKED_READER);
        assert_eq!(reader_for(&[], true), PACKED_READER);
        assert_eq!(reader_for(&[], false), PLAIN_READER);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn a_zstd_frame_decodes_to_the_length_the_file_gives_and_no_other() {
        let bytes: Vec<u8> = (0..40_000u32).flat_map(|i| (i / 7).to_le_bytes()).collect();
        let stored = zstd_compress(&bytes).unwrap();
        assert!(stored.len() < bytes.len() / 2, "{}", stored.len());
        let mut out = vec![0u8; bytes.len()];
        zstd_decompress(&stored, &mut out).unwrap();
        assert_eq!(out, bytes);
        // A frame of more bytes than the file gives stops at that length
        let mut short = vec![0u8; bytes.len() - 1];
        assert!(zstd_decompress(&stored, &mut short).is_err());
        let mut long = vec![0u8; bytes.len() + 1];
        assert!(zstd_decompress(&stored, &mut long).is_err());
        // The decoder is fit for the next frame after one it refused
        zstd_decompress(&stored, &mut out).unwrap();
        assert!(zstd_decompress(&stored[..stored.len() / 2], &mut out).is_err());
        zstd_decompress(&stored, &mut out).unwrap();
        assert_eq!(out, bytes);
    }

    #[cfg(feature = "zstd")]
    #[test]
    fn a_section_written_with_zstd_reads_back() {
        let text: Vec<u8> = (0..3000u32)
            .flat_map(|i| format!("value {}", i % 40).into_bytes())
            .collect();
        let mut out = header().to_vec();
        out.extend_from_slice(BLOCK);
        let entry = BlockEntry::new(HEADER_LEN, BLOCK, BLOCK.len(), 0, 0, (CODEC_RAW, 0)).unwrap();
        let root = Root {
            cols: 1,
            groups: 1,
            group_rows: 4,
            rows: 4,
            volume_id: 3,
            nonce: new_nonce(),
        };
        let pos = out.len() as u64;
        let meta = vec![section(5, true, true, text.clone())];
        write_tail(&mut out, pos, &root, meta, &[entry], true).unwrap();
        // The header asks for the reader the root does
        out[HEADER_READER_AT as usize..][..4].copy_from_slice(&PACKED_READER.to_le_bytes());
        // The section is the table's third entry; byte 32 is its codec
        let footer = out.len() - FOOTER_LEN as usize;
        let table = u64_at(&out, footer) as usize;
        assert_eq!(out[table + 8 + 2 * SECTION_ENTRY + 32], CODEC_ZSTD);
        let opened = open_bytes(&out, &[5]).unwrap();
        assert_eq!(opened.meta, vec![(5, 1, text)]);
    }

    #[cfg(not(feature = "zstd"))]
    #[test]
    fn a_zstd_block_or_section_is_refused_by_a_build_without_zstd() {
        let bytes = file_of(known_meta(), (CODEC_ZSTD, 0));
        let error = open_bytes(&bytes, &[5, 6]).unwrap().places(1, 1).err();
        let error = error.unwrap().to_string();
        assert!(error.contains("zstd"), "{error}");
        // A section the reader would skip is refused all the same: the
        // third entry of the table is the first section after the root
        // and the block table
        let mut bytes = file(known_meta());
        edit_table(&mut bytes, |table| {
            table[8 + 2 * SECTION_ENTRY + 32] = CODEC_ZSTD
        });
        let error = open_bytes(&bytes, &[]).err().unwrap().to_string();
        assert!(error.contains("zstd"), "{error}");
    }

    #[test]
    fn a_root_in_an_unknown_encoding_is_refused() {
        let mut bytes = file(known_meta());
        // The root is the table's first entry; byte 33 is its encoding
        edit_table(&mut bytes, |table| table[8 + 33] = 2);
        let error = open_bytes(&bytes, &[5, 6]).err().unwrap();
        assert!(error.to_string().contains("root encoding"), "{error}");
    }

    #[test]
    fn block_places_are_sized_only_by_counts_the_metadata_confirms() {
        let mut out = header().to_vec();
        let root = Root {
            cols: u32::MAX,
            groups: 0,
            group_rows: 4,
            rows: 0,
            volume_id: 3,
            nonce: new_nonce(),
        };
        let pos = out.len() as u64;
        write_tail(&mut out, pos, &root, known_meta(), &[], false).unwrap();
        let opened = open_bytes(&out, &[5, 6]).unwrap();
        let error = opened.places(1, 0).err().unwrap();
        assert!(error.to_string().contains("block table size"), "{error}");
    }

    #[test]
    fn a_root_whose_groups_have_no_blocks_is_refused_at_open() {
        let mut out = header().to_vec();
        let root = Root {
            cols: 1,
            groups: 16_384,
            group_rows: 65_536,
            rows: 1 << 30,
            volume_id: 3,
            nonce: new_nonce(),
        };
        let pos = out.len() as u64;
        write_tail(&mut out, pos, &root, known_meta(), &[], false).unwrap();
        let error = open_bytes(&out, &[5, 6]).err().unwrap();
        assert!(error.to_string().contains("block table size"), "{error}");
    }

    #[test]
    fn every_flipped_byte_after_the_blocks_is_refused() {
        let bytes = file(known_meta());
        let tail = HEADER_LEN as usize + BLOCK.len();
        for at in tail..bytes.len() {
            let mut damaged = bytes.clone();
            damaged[at] ^= 0x01;
            assert!(
                open_bytes(&damaged, &[5, 6]).is_err(),
                "a flipped byte at {at} of {} was accepted",
                bytes.len()
            );
        }
    }

    #[test]
    fn every_truncation_is_refused() {
        let bytes = file(known_meta());
        for len in 0..bytes.len() {
            assert!(
                open_bytes(&bytes[..len], &[5, 6]).is_err(),
                "the first {len} bytes were accepted"
            );
        }
    }

    #[test]
    fn an_unknown_required_section_is_refused_and_an_unknown_optional_one_skipped() {
        let mut meta = known_meta();
        meta.push(section(99, false, false, vec![1; 8]));
        let opened = open_bytes(&file(meta), &[5, 6]).unwrap();
        assert!(opened.meta.iter().all(|(kind, _, _)| *kind != 99));

        let mut meta = known_meta();
        meta.push(section(99, true, false, vec![1; 8]));
        let error = open_bytes(&file(meta), &[5, 6]).err().unwrap();
        assert!(
            error.to_string().contains("unknown required section 99"),
            "{error}"
        );
    }

    #[test]
    fn a_section_listed_twice_is_refused() {
        let mut meta = known_meta();
        meta.push(section(5, true, false, vec![7; 24]));
        let error = open_bytes(&file(meta), &[5, 6]).err().unwrap();
        assert!(error.to_string().contains("appears twice"), "{error}");
    }

    #[test]
    fn a_file_for_a_newer_reader_is_refused() {
        let mut bytes = file(known_meta());
        bytes[8..12].copy_from_slice(&(READER_VERSION + 1).to_le_bytes());
        let error = open_bytes(&bytes, &[5, 6]).err().unwrap();
        assert!(error.to_string().contains("newer reader"), "{error}");
    }
}
