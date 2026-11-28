//! XFS (big-endian on disk): the superblock, AGF, AGI and AGFL of every allocation group together with
//! the root blocks of its B-trees, the internal log and every inode chunk, found by walking each group's
//! inode B-tree. In-use inodes in extents format give the first extent of each regular file (the file
//! heads) and the blocks of each directory, which hold the file names. XFS keeps names only in the
//! directories, which are not parsed, so its files are typed by their content signature.

use super::{be16, be32, be64, padded_text, uuid_text, Filesystem, FsError, FsKind, RegionKind, Scan, Vol};

const MAGIC: &[u8; 4] = b"XFSB";
/// Blocks at the start of each AG that hold its headers and B-tree roots.
const AG_HEADER_BLOCKS: u64 = 8;
const INODES_PER_CHUNK: u64 = 64;
/// Inode B-tree block magics: version 5 (with CRC header) and earlier.
const IBT_V5: &[u8; 4] = b"IAB3";
const IBT_V4: &[u8; 4] = b"IABT";
/// Most inode B-tree blocks read per group, so that a damaged tree cannot loop.
const MAX_IBT_BLOCKS: usize = 1 << 16;
const MODE_TYPE: u16 = 0xF000;
const MODE_FILE: u16 = 0x8000;
const MODE_DIRECTORY: u16 = 0x4000;
const FORMAT_EXTENTS: u8 = 2;
const FORMAT_BTREE: u8 = 3;
/// Most extents recorded per directory.
const MAX_DIR_EXTENTS: u32 = 4096;

/// The geometry the walk needs.
struct Geo {
    block: u64,
    sector: u64,
    agblocks: u64,
    agblklog: u32,
    inode_size: u64,
    inopblock: u64,
    inopblog: u32,
    v5: bool,
}

impl Geo {
    /// Byte offset in the volume of filesystem block `fsb` (AG number in the high bits).
    fn fsb_offset(&self, fsb: u64) -> u64 {
        let agno = fsb >> self.agblklog;
        let agbno = fsb & ((1u64 << self.agblklog) - 1);
        (agno * self.agblocks + agbno) * self.block
    }

    /// Byte offset in the volume of AG-relative inode `agino` of group `ag`.
    fn inode_offset(&self, ag: u64, agino: u64) -> u64 {
        let agbno = agino >> self.inopblog;
        let index = agino & (self.inopblock - 1);
        (ag * self.agblocks + agbno) * self.block + index * self.inode_size
    }
}

/// One extent of a data fork: file offset, filesystem block and length, in blocks.
fn extent(rec: &[u8]) -> (u64, u64, u64) {
    let l0 = be64(rec, 0);
    let l1 = be64(rec, 8);
    let startoff = (l0 >> 9) & ((1u64 << 54) - 1);
    let startblock = ((l0 & 0x1FF) << 43) | (l1 >> 21);
    let count = l1 & 0x1F_FFFF;
    (startoff, startblock, count)
}

/// Walk the inode B-tree of every allocation group: record each inode chunk as metadata, the blocks of
/// each directory, and the first extent of each regular file.
fn walk_inodes(vol: &Vol<'_>, out: &mut Scan, g: &Geo, agcount: u64) -> Result<(), FsError> {
    let mut btree_files = 0u64;
    let mut btree_dirs = 0u64;
    let hdr = if g.v5 { 56 } else { 16 };
    let mut no_agi: Vec<String> = Vec::new();
    for ag in 0..agcount {
        let agi_at = ag * g.agblocks * g.block + 2 * g.sector;
        let Some(agi) = vol.read(agi_at, 512)? else {
            continue;
        };
        if &agi[..4] != b"XAGI" {
            no_agi.push(ag.to_string());
            continue;
        }
        let mut level: Vec<u64> = vec![u64::from(be32(&agi, 20))];
        let mut reads = 0usize;
        let mut chunks: Vec<(u64, u64)> = Vec::new();
        while !level.is_empty() {
            let mut next = Vec::new();
            for agbno in level {
                reads += 1;
                if reads > MAX_IBT_BLOCKS {
                    break;
                }
                let Some(b) = vol.read((ag * g.agblocks + agbno) * g.block, g.block as usize)? else {
                    continue;
                };
                if &b[..4] != IBT_V5 && &b[..4] != IBT_V4 {
                    continue;
                }
                let depth = be16(&b, 4);
                let recs = usize::from(be16(&b, 6));
                if depth == 0 {
                    for r in 0..recs {
                        let at = hdr + 16 * r;
                        let startino = u64::from(be32(&b, at));
                        let free = be64(&b, at + 8);
                        chunks.push((startino, free));
                    }
                } else {
                    let maxrecs = (g.block as usize - hdr) / 8;
                    for r in 0..recs {
                        next.push(u64::from(be32(&b, hdr + 4 * maxrecs + 4 * r)));
                    }
                }
            }
            level = next;
        }
        for (startino, free) in chunks {
            vol.region(
                out,
                RegionKind::InodeTable,
                format!("AG {ag} inode chunk"),
                g.inode_offset(ag, startino),
                INODES_PER_CHUNK * g.inode_size,
            );
            for i in 0..INODES_PER_CHUNK {
                if free & (1u64 << i) != 0 {
                    continue;
                }
                let Some(ino) = vol.read(g.inode_offset(ag, startino + i), g.inode_size as usize)? else {
                    continue;
                };
                if &ino[..2] != b"IN" {
                    continue;
                }
                let kind = be16(&ino, 2) & MODE_TYPE;
                let format = ino[5];
                if kind != MODE_FILE && kind != MODE_DIRECTORY {
                    continue;
                }
                if format == FORMAT_BTREE {
                    if kind == MODE_FILE {
                        btree_files += 1;
                    } else {
                        btree_dirs += 1;
                    }
                    continue;
                }
                if format != FORMAT_EXTENTS {
                    if kind == MODE_FILE && be64(&ino, 56) > 0 {
                        out.resident_file();
                    }
                    continue;
                }
                let core = if ino[4] >= 3 { 176 } else { 100 };
                let nextents = be32(&ino, 76);
                if kind == MODE_DIRECTORY {
                    for e in 0..nextents.min(MAX_DIR_EXTENTS) as usize {
                        let (_, fsb, count) = extent(&ino[core + 16 * e..]);
                        vol.region(out, RegionKind::Directory, "", g.fsb_offset(fsb), count * g.block);
                    }
                    continue;
                }
                let size = be64(&ino, 56);
                if nextents == 0 || size == 0 || core + 16 > ino.len() {
                    continue;
                }
                let (startoff, fsb, count) = extent(&ino[core..core + 16]);
                if startoff != 0 {
                    continue;
                }
                let len = (count * g.block).min(size.div_ceil(g.block) * g.block);
                vol.file_head(out, g.fsb_offset(fsb), len, size, "");
            }
        }
    }
    if !no_agi.is_empty() {
        let (what, verb) = if no_agi.len() == 1 {
            ("AG", "has")
        } else {
            ("AGs", "have")
        };
        vol.warn(
            out,
            format!(
                "XFS {what} {} {verb} no valid AGI; their inodes are not located",
                no_agi.join(", ")
            ),
        );
    }
    if btree_files + btree_dirs > 0 {
        vol.warn(
            out,
            format!(
                "{btree_files} XFS files and {btree_dirs} directories keep their extents in a B-tree (very \
                 fragmented); their heads and blocks are not located"
            ),
        );
    }
    Ok(())
}

pub(super) fn probe(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    if head.len() < 512 || &head[..4] != MAGIC {
        return Ok(None);
    }
    let block = u64::from(be32(head, 4));
    let dblocks = be64(head, 8);
    let agblocks = u64::from(be32(head, 84));
    let agcount = u64::from(be32(head, 88));
    let logstart = be64(head, 48);
    let logblocks = u64::from(be32(head, 96));
    let inode_size = u64::from(be16(head, 104));
    let inopblock = u64::from(be16(head, 106));
    let inopblog = u32::from(head[123]);
    let agblklog = u32::from(head[124]);
    let sector = u64::from(be16(head, 102));
    let ok = block.is_power_of_two()
        && (512..=65536).contains(&block)
        && dblocks > 0
        && agcount > 0
        && agblocks > 0
        && agcount.saturating_mul(agblocks) >= dblocks
        && (256..=2048).contains(&inode_size)
        && inopblock > 0
        && agblklog < 64
        && inopblog < 16
        && inopblock.is_power_of_two()
        && sector.is_power_of_two()
        && (512..=block).contains(&sector);
    if !ok {
        vol.warn(
            out,
            "XFS signature with an invalid superblock; the volume is not parsed",
        );
        return Ok(None);
    }
    let fs = Filesystem {
        kind: FsKind::Xfs,
        label: padded_text(&head[108..120]),
        id: uuid_text(&head[32..48]),
        block_bytes: block as u32,
        size_bytes: dblocks * block,
    };
    for ag in 0..agcount {
        let first = ag * agblocks;
        let blocks = agblocks.min(dblocks.saturating_sub(first));
        vol.region(
            out,
            RegionKind::Superblock,
            format!("AG {ag} headers"),
            first * block,
            AG_HEADER_BLOCKS.min(blocks) * block,
        );
    }
    if logstart != 0 && logblocks != 0 {
        let agno = logstart >> agblklog;
        let agbno = logstart & ((1u64 << agblklog) - 1);
        vol.region(
            out,
            RegionKind::Journal,
            "internal log",
            (agno * agblocks + agbno) * block,
            logblocks * block,
        );
    } else {
        vol.warn(out, "the XFS log is on an external device and is not located");
    }
    let rootino = be64(head, 56);
    let agno = rootino >> (agblklog + inopblog);
    let agino = rootino & ((1u64 << (agblklog + inopblog)) - 1);
    let chunk_blocks = INODES_PER_CHUNK.div_ceil(inopblock);
    let agbno = (agino >> inopblog) / chunk_blocks * chunk_blocks;
    vol.region(
        out,
        RegionKind::InodeTable,
        "root inode chunk",
        (agno * agblocks + agbno) * block,
        INODES_PER_CHUNK * inode_size,
    );
    let geo = Geo {
        block,
        sector,
        agblocks,
        agblklog,
        inode_size,
        inopblock,
        inopblog,
        v5: be16(head, 100) & 0xF == 5,
    };
    walk_inodes(vol, out, &geo, agcount)?;
    Ok(Some(fs))
}
