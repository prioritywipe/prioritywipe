//! ext2, ext3 and ext4: the primary superblock, the backup superblocks and group descriptor tables
//! (sparse_super and meta_bg placement), the block and inode bitmaps and the initialized inode tables
//! of every group, and the journal's extents read from its inode. Then the used part of every inode
//! table is read for the file heads: the first extent of every regular file with content.

use super::{
    le16, le32, padded_text, regions_from_runs, uuid_text, Filesystem, Folders, FsError, FsKind, RegionKind,
    Runs, Scan, Vol,
};
use crate::filetype;
use std::collections::{HashMap, HashSet};

const SUPERBLOCK_OFFSET: usize = 1024;
const SUPERBLOCK_BYTES: u64 = 1024;
const MAGIC: u16 = 0xEF53;
const COMPAT_HAS_JOURNAL: u32 = 0x4;
const COMPAT_SPARSE_SUPER2: u32 = 0x200;
const INCOMPAT_JOURNAL_DEV: u32 = 0x8;
const INCOMPAT_META_BG: u32 = 0x10;
const INCOMPAT_EXTENTS: u32 = 0x40;
const INCOMPAT_64BIT: u32 = 0x80;
const INCOMPAT_FLEX_BG: u32 = 0x200;
const RO_COMPAT_SPARSE_SUPER: u32 = 0x1;
const RO_COMPAT_EXT4_ONLY: u32 = 0x8 | 0x10 | 0x20 | 0x40 | 0x400;
const RO_COMPAT_GDT_CSUM: u32 = 0x10;
const RO_COMPAT_METADATA_CSUM: u32 = 0x400;
const BG_INODE_UNINIT: u16 = 0x1;
const INODE_FLAG_EXTENTS: u32 = 0x0008_0000;
const INODE_FLAG_INLINE_DATA: u32 = 0x1000_0000;
const MODE_TYPE_MASK: u16 = 0xF000;
const MODE_REGULAR: u16 = 0x8000;
const MODE_DIRECTORY: u16 = 0x4000;
const ROOT_INODE: u64 = 2;
/// Most directory bytes read to find the names of the located files.
const MAX_NAME_BYTES: u64 = 256 << 20;
/// Most blocks of one directory that are read for names.
const MAX_DIR_BLOCKS: u64 = 4096;
const EXTENT_MAGIC: u16 = 0xF30A;
/// An extent length above this marks an unwritten (preallocated) extent without content.
const EXTENT_INITIALIZED_MAX: u64 = 32768;
const MAX_GROUPS: u64 = 1 << 20;
const MAX_JOURNAL_BYTES: u64 = 4 << 30;
const MAX_EXTENT_NODES: usize = 256;
/// Bytes of an inode table read per device access.
const INODE_CHUNK: u64 = 1 << 20;
/// First inode number of ordinary files when the superblock does not say.
const DEFAULT_FIRST_INO: u64 = 11;

struct Sb {
    kind: FsKind,
    block: u64,
    blocks_count: u64,
    first_data_block: u64,
    blocks_per_group: u64,
    inodes_per_group: u64,
    inode_size: u64,
    desc_size: u64,
    groups: u64,
    compat: u32,
    incompat: u32,
    ro_compat: u32,
    journal_inum: u64,
    first_meta_bg: u64,
    backup_bgs: [u64; 2],
    first_ino: u64,
}

fn parse_sb(b: &[u8]) -> Option<Sb> {
    if b.len() < 1024 || le16(b, 56) != MAGIC {
        return None;
    }
    let log = le32(b, 24);
    if log > 6 {
        return None;
    }
    let block = 1024u64 << log;
    let incompat = le32(b, 96);
    let ro_compat = le32(b, 100);
    let compat = le32(b, 92);
    let blocks_count = if incompat & INCOMPAT_64BIT != 0 {
        u64::from(le32(b, 4)) | (u64::from(le32(b, 0x150)) << 32)
    } else {
        u64::from(le32(b, 4))
    };
    let first_data_block = u64::from(le32(b, 20));
    let blocks_per_group = u64::from(le32(b, 32));
    let inodes_per_group = u64::from(le32(b, 40));
    let inode_size = if le32(b, 76) >= 1 {
        u64::from(le16(b, 88))
    } else {
        128
    };
    let desc_size = match (incompat & INCOMPAT_64BIT != 0, u64::from(le16(b, 254))) {
        (true, n) if n >= 32 && n.is_power_of_two() && n <= 1024 => n,
        _ => 32,
    };
    let ok = blocks_count > first_data_block
        && blocks_per_group > 0
        && blocks_per_group <= 8 * block
        && inodes_per_group > 0
        && inode_size.is_power_of_two()
        && (128..=block).contains(&inode_size)
        && inodes_per_group * inode_size / block <= blocks_per_group;
    if !ok {
        return None;
    }
    let groups = (blocks_count - first_data_block).div_ceil(blocks_per_group);
    if groups > MAX_GROUPS {
        return None;
    }
    let kind = if incompat & (INCOMPAT_EXTENTS | INCOMPAT_64BIT | INCOMPAT_FLEX_BG) != 0
        || ro_compat & RO_COMPAT_EXT4_ONLY != 0
    {
        FsKind::Ext4
    } else if compat & COMPAT_HAS_JOURNAL != 0 {
        FsKind::Ext3
    } else {
        FsKind::Ext2
    };
    Some(Sb {
        kind,
        block,
        blocks_count,
        first_data_block,
        blocks_per_group,
        inodes_per_group,
        inode_size,
        desc_size,
        groups,
        compat,
        incompat,
        ro_compat,
        journal_inum: u64::from(le32(b, 224)),
        first_meta_bg: u64::from(le32(b, 260)),
        backup_bgs: [u64::from(le32(b, 0x24C)), u64::from(le32(b, 0x250))],
        first_ino: match le32(b, 84) {
            0 => DEFAULT_FIRST_INO,
            n => u64::from(n),
        },
    })
}

impl Sb {
    fn group_start(&self, g: u64) -> u64 {
        self.first_data_block + g * self.blocks_per_group
    }

    /// Whether group `g` holds a superblock (and descriptor) backup.
    fn has_super(&self, g: u64) -> bool {
        if g == 0 {
            return true;
        }
        if self.compat & COMPAT_SPARSE_SUPER2 != 0 {
            return self.backup_bgs.contains(&g);
        }
        if self.ro_compat & RO_COMPAT_SPARSE_SUPER == 0 {
            return true;
        }
        g == 1 || [3u64, 5, 7].iter().any(|&base| is_power_of(g, base))
    }

    fn descriptors_per_block(&self) -> u64 {
        self.block / self.desc_size
    }

    /// Groups whose descriptors live in the classic table that follows the superblock.
    fn classic_groups(&self) -> u64 {
        if self.incompat & INCOMPAT_META_BG != 0 {
            self.groups.min(self.first_meta_bg * self.descriptors_per_block())
        } else {
            self.groups
        }
    }

    fn classic_gdt_blocks(&self) -> u64 {
        (self.classic_groups() * self.desc_size).div_ceil(self.block)
    }

    fn has_group_checksums(&self) -> bool {
        self.ro_compat & (RO_COMPAT_GDT_CSUM | RO_COMPAT_METADATA_CSUM) != 0
    }
}

fn is_power_of(n: u64, base: u64) -> bool {
    let mut v = base;
    while v < n {
        v = v.saturating_mul(base);
    }
    v == n
}

pub(super) fn probe(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let Some(sbb) = head.get(SUPERBLOCK_OFFSET..SUPERBLOCK_OFFSET + 1024) else {
        return Ok(None);
    };
    let Some(sb) = parse_sb(sbb) else {
        if le16(sbb, 56) == MAGIC {
            vol.warn(
                out,
                "ext superblock signature with invalid fields; the volume is not parsed",
            );
        }
        return Ok(None);
    };
    let fs = Filesystem {
        kind: sb.kind,
        label: padded_text(&sbb[120..136]),
        id: uuid_text(&sbb[104..120]),
        block_bytes: sb.block as u32,
        size_bytes: sb.blocks_count * sb.block,
    };
    vol.region(
        out,
        RegionKind::Superblock,
        "primary",
        SUPERBLOCK_OFFSET as u64,
        SUPERBLOCK_BYTES,
    );
    let classic_gdt_blocks = sb.classic_gdt_blocks();
    for g in (0..sb.groups).filter(|&g| sb.has_super(g)) {
        let start = sb.group_start(g);
        if g > 0 {
            vol.region(
                out,
                RegionKind::Superblock,
                format!("backup, group {g}"),
                start * sb.block,
                SUPERBLOCK_BYTES,
            );
        }
        if classic_gdt_blocks > 0 {
            let detail = if g == 0 {
                "primary".to_owned()
            } else {
                format!("backup, group {g}")
            };
            vol.region(
                out,
                RegionKind::GroupDescriptors,
                detail,
                (start + 1) * sb.block,
                classic_gdt_blocks * sb.block,
            );
        }
    }
    let descriptors = read_descriptors(vol, out, &sb, classic_gdt_blocks)?;
    group_regions(vol, out, &sb, &descriptors);
    if sb.compat & COMPAT_HAS_JOURNAL != 0 {
        if sb.incompat & INCOMPAT_JOURNAL_DEV != 0 {
            vol.warn(out, "the journal is on an external device and is not located");
        } else if sb.journal_inum == 0 {
            vol.warn(out, "the superblock names no journal inode");
        } else {
            journal_regions(vol, out, &sb, &descriptors)?;
        }
    }
    collect_file_heads(vol, out, &sb, &descriptors)?;
    Ok(Some(fs))
}

/// Walk the used part of every initialized inode table and record the first extent of every regular
/// file with content: the first initialized extent of an extent tree (one block read per level of
/// depth), or the first run of a classic block map, continued into the single-indirect block when all
/// direct blocks are contiguous. Files with inline data are counted; the reserved inodes, inodes
/// without links and the other kinds of inode are skipped.
fn collect_file_heads(vol: &Vol<'_>, out: &mut Scan, sb: &Sb, descriptors: &[u8]) -> Result<(), FsError> {
    let groups = (descriptors.len() as u64 / sb.desc_size).min(sb.groups);
    let table_blocks = (sb.inodes_per_group * sb.inode_size).div_ceil(sb.block);
    let checksums = sb.has_group_checksums();
    let per_chunk = (INODE_CHUNK / sb.inode_size).max(1);
    let mut outside = 0u64;
    // Heads recorded by this walk with their inode numbers, and the block runs of every directory with
    // its inode number, for the names read after the walk.
    let mut owners: Vec<(usize, u64)> = Vec::new();
    let mut directories: Vec<(u64, u64, u64)> = Vec::new();
    for g in 0..groups {
        let d = &descriptors[(g * sb.desc_size) as usize..((g + 1) * sb.desc_size) as usize];
        if checksums && le16(d, 0x12) & BG_INODE_UNINIT != 0 {
            continue;
        }
        let unused = if !checksums {
            0
        } else if sb.desc_size >= 64 {
            u64::from(le16(d, 0x1C)) | (u64::from(le16(d, 0x32)) << 16)
        } else {
            u64::from(le16(d, 0x1C))
        };
        let used = sb.inodes_per_group.saturating_sub(unused);
        let table = desc_block(d, sb.desc_size, 8, 0x28);
        if used == 0 || table + table_blocks > sb.blocks_count {
            continue;
        }
        let base = table * sb.block;
        let mut index = 0u64;
        while index < used {
            let count = per_chunk.min(used - index);
            let Some(block) = vol.read(base + index * sb.inode_size, (count * sb.inode_size) as usize)?
            else {
                break;
            };
            for (i, inode) in block.chunks_exact(sb.inode_size as usize).enumerate() {
                let number = g * sb.inodes_per_group + index + i as u64 + 1;
                let mode = le16(inode, 0) & MODE_TYPE_MASK;
                if mode == MODE_DIRECTORY
                    && le16(inode, 26) != 0
                    && (number == ROOT_INODE || number >= sb.first_ino)
                {
                    let runs = directory_runs(vol, sb, inode)?;
                    directories.extend(runs.into_iter().map(|(start, len)| (number, start, len)));
                    continue;
                }
                if number < sb.first_ino || mode != MODE_REGULAR || le16(inode, 26) == 0 {
                    continue;
                }
                let size = u64::from(le32(inode, 4)) | (u64::from(le32(inode, 108)) << 32);
                if size == 0 {
                    continue;
                }
                let flags = le32(inode, 32);
                if flags & INODE_FLAG_INLINE_DATA != 0 {
                    out.resident_file();
                    continue;
                }
                let needed = size.div_ceil(sb.block);
                let map = &inode[40..100];
                let run = if flags & INODE_FLAG_EXTENTS != 0 {
                    first_extent(vol, sb, map)?
                } else {
                    first_mapped_run(vol, sb, map, needed)?
                };
                let Some((start, blocks)) = run else {
                    continue;
                };
                if start >= sb.blocks_count {
                    outside += 1;
                    continue;
                }
                let len = blocks.min(needed).saturating_mul(sb.block);
                let before = out.file_heads.len();
                if !vol.file_head(out, start * sb.block, len, size, "") {
                    outside += 1;
                }
                if out.file_heads.len() > before {
                    owners.push((before, number));
                }
            }
            index += count;
        }
    }
    if outside > 0 {
        let what = if outside == 1 {
            "1 inode points past the end of the volume; its file head is skipped".to_owned()
        } else {
            format!("{outside} inodes point past the end of the volume; their file heads are skipped")
        };
        vol.warn(out, what);
    }
    let blocks: Vec<(u64, u64)> = directories
        .iter()
        .map(|&(_, start, len)| (start * sb.block, len * sb.block))
        .collect();
    regions_from_runs(vol, out, RegionKind::Directory, "", &blocks);
    name_file_heads(vol, out, sb, &owners, &directories)
}

/// The block runs `(start block, blocks)` of the directory `inode`: every leaf extent of its extent
/// tree, or the direct blocks and the single-indirect block of a classic block map, up to
/// [`MAX_DIR_BLOCKS`] blocks.
fn directory_runs(vol: &Vol<'_>, sb: &Sb, inode: &[u8]) -> Result<Vec<(u64, u64)>, FsError> {
    let size = u64::from(le32(inode, 4)) | (u64::from(le32(inode, 108)) << 32);
    let blocks = size.div_ceil(sb.block).min(MAX_DIR_BLOCKS);
    let map = &inode[40..100];
    let mut runs = Vec::new();
    if le32(inode, 32) & INODE_FLAG_EXTENTS != 0 {
        leaf_extents(vol, sb, map, 0, &mut runs)?;
    } else {
        let mut list: Vec<u64> = (0..12).map(|i| u64::from(le32(map, 4 * i))).collect();
        let single = u64::from(le32(map, 48));
        if single != 0 && blocks > 12 && single < sb.blocks_count {
            if let Some(b) = vol.read(single * sb.block, sb.block as usize)? {
                list.extend((0..b.len() / 4).map(|i| u64::from(le32(&b, 4 * i))));
            }
        }
        runs.extend(list.into_iter().filter(|&b| b != 0).map(|b| (b, 1)));
    }
    let mut left = blocks;
    let mut kept = Vec::new();
    for (start, len) in runs {
        if left == 0 {
            break;
        }
        if start >= sb.blocks_count {
            continue;
        }
        let len = len.min(left).min(sb.blocks_count - start);
        kept.push((start, len));
        left -= len;
    }
    Ok(kept)
}

/// Collect every initialized leaf extent of the extent tree node `node` into `runs`, following the
/// index entries down at most five levels and through at most [`MAX_EXTENT_NODES`] entries per node.
fn leaf_extents(
    vol: &Vol<'_>,
    sb: &Sb,
    node: &[u8],
    depth: u32,
    runs: &mut Vec<(u64, u64)>,
) -> Result<(), FsError> {
    if depth > 5 || node.len() < 12 || le16(node, 0) != EXTENT_MAGIC {
        return Ok(());
    }
    let entries = usize::from(le16(node, 2))
        .min((node.len() - 12) / 12)
        .min(MAX_EXTENT_NODES);
    let leaf = le16(node, 6) == 0;
    for i in 0..entries {
        let e = &node[12 + 12 * i..24 + 12 * i];
        if leaf {
            let len = u64::from(le16(e, 4));
            if len == 0 || len > EXTENT_INITIALIZED_MAX {
                continue;
            }
            runs.push((u64::from(le32(e, 8)) | (u64::from(le16(e, 6)) << 32), len));
        } else {
            let child = u64::from(le32(e, 4)) | (u64::from(le16(e, 8)) << 32);
            if child >= sb.blocks_count {
                continue;
            }
            if let Some(b) = vol.read(child * sb.block, sb.block as usize)? {
                leaf_extents(vol, sb, &b, depth + 1, runs)?;
            }
        }
    }
    Ok(())
}

/// Give the heads in `owners` (head index, inode number) the extension of their first name found in
/// the directory blocks `directories` (directory inode, start block, blocks), reading at most
/// [`MAX_NAME_BYTES`]; when the scan keeps names, also their full paths.
fn name_file_heads(
    vol: &Vol<'_>,
    out: &mut Scan,
    sb: &Sb,
    owners: &[(usize, u64)],
    directories: &[(u64, u64, u64)],
) -> Result<(), FsError> {
    if owners.is_empty() {
        return Ok(());
    }
    let wanted: HashMap<u64, usize> = owners.iter().map(|&(head, ino)| (ino, head)).collect();
    let mut names = Names {
        named: HashSet::new(),
        folders: Folders::new(ROOT_INODE),
        directories: if out.names() {
            directories.iter().map(|&(ino, _, _)| ino).collect()
        } else {
            HashSet::new()
        },
    };
    let mut runs = directories.to_vec();
    runs.sort_unstable_by_key(|&(ino, start, _)| (start, ino));
    let mut read = 0u64;
    let mut cut = false;
    for (dir, start, blocks) in runs {
        let mut at = 0u64;
        while at < blocks && !cut {
            let take = (blocks - at).min(INODE_CHUNK / sb.block).max(1);
            if read + take * sb.block > MAX_NAME_BYTES {
                cut = true;
                break;
            }
            read += take * sb.block;
            let Some(data) = vol.read((start + at) * sb.block, (take * sb.block) as usize)? else {
                break;
            };
            for block in data.chunks_exact(sb.block as usize) {
                name_entries(block, dir, &wanted, &mut names, out);
            }
            at += take;
        }
        if cut {
            break;
        }
    }
    if cut {
        vol.warn(
            out,
            "the directories exceed the bytes read for names; the type of some files comes from their content",
        );
    }
    names.folders.finish(out);
    Ok(())
}

/// What the directory entries told so far: the inodes named, and for the full paths the folders.
struct Names {
    named: HashSet<u64>,
    folders: Folders,
    /// Inode numbers of the directories; empty when the scan keeps no names.
    directories: HashSet<u64>,
}

/// Read the linear directory entries of one block of directory `dir` and name the wanted heads.
fn name_entries(block: &[u8], dir: u64, wanted: &HashMap<u64, usize>, names: &mut Names, out: &mut Scan) {
    let mut off = 0usize;
    while off + 8 <= block.len() {
        let ino = u64::from(le32(block, off));
        let rec_len = usize::from(le16(block, off + 4));
        let name_len = usize::from(block[off + 6]);
        if rec_len < 8 || off + rec_len > block.len() {
            break;
        }
        if ino != 0 && 8 + name_len <= rec_len {
            let raw = &block[off + 8..off + 8 + name_len];
            if names.directories.contains(&ino) && raw != b"." && raw != b".." {
                names
                    .folders
                    .folder(ino, dir, String::from_utf8_lossy(raw).into_owned());
            }
            if let Some(&head) = wanted.get(&ino) {
                if names.named.insert(ino) {
                    let name = String::from_utf8_lossy(raw);
                    let ext = filetype::extension(&name);
                    let h = &mut out.file_heads[head];
                    h.class = filetype::class_of_extension(&ext).unwrap_or_default();
                    h.ext = ext;
                    names.folders.head(out, head, dir, &name);
                }
            }
        }
        off += rec_len;
    }
}

/// The first initialized extent `(start block, blocks)` of an extent tree rooted in `root`, following
/// the first index entry down to the leaves.
fn first_extent(vol: &Vol<'_>, sb: &Sb, root: &[u8]) -> Result<Option<(u64, u64)>, FsError> {
    let mut current = root.to_vec();
    for _ in 0..=5 {
        let leaf = {
            let node = &current[..];
            if le16(node, 0) != EXTENT_MAGIC {
                return Ok(None);
            }
            let entries = usize::from(le16(node, 2)).min((node.len() - 12) / 12);
            if entries == 0 {
                return Ok(None);
            }
            if le16(node, 6) == 0 {
                for i in 0..entries {
                    let e = &node[12 + 12 * i..24 + 12 * i];
                    let len = u64::from(le16(e, 4));
                    if len == 0 || len > EXTENT_INITIALIZED_MAX {
                        continue;
                    }
                    let start = u64::from(le32(e, 8)) | (u64::from(le16(e, 6)) << 32);
                    return Ok(Some((start, len)));
                }
                return Ok(None);
            }
            let e = &node[12..24];
            u64::from(le32(e, 4)) | (u64::from(le16(e, 8)) << 32)
        };
        let Some(child) = vol.read(leaf * sb.block, sb.block as usize)? else {
            return Ok(None);
        };
        current = child;
    }
    Ok(None)
}

/// The first run `(start block, blocks)` of a classic block map: from the first mapped direct block
/// through the consecutive ones, continued into the single-indirect block when every direct block is
/// part of the run, up to `needed` blocks.
fn first_mapped_run(vol: &Vol<'_>, sb: &Sb, map: &[u8], needed: u64) -> Result<Option<(u64, u64)>, FsError> {
    let direct: Vec<u64> = (0..12).map(|i| u64::from(le32(map, 4 * i))).collect();
    let Some(first) = direct.iter().position(|&b| b != 0) else {
        return Ok(None);
    };
    let start = direct[first];
    let mut count = 1u64;
    let mut expect = start + 1;
    let mut whole = first == 0;
    for &b in &direct[first + 1..] {
        if b == expect && count < needed {
            count += 1;
            expect += 1;
        } else {
            whole = false;
            break;
        }
    }
    let single = u64::from(le32(map, 48));
    if whole && single != 0 && count < needed {
        if let Some(b) = vol.read(single * sb.block, sb.block as usize)? {
            for i in 0..b.len() / 4 {
                if u64::from(le32(&b, 4 * i)) == expect && count < needed {
                    count += 1;
                    expect += 1;
                } else {
                    break;
                }
            }
        }
    }
    Ok(Some((start, count)))
}

/// All group descriptors, concatenated in group order; meta_bg descriptor blocks are recorded as
/// regions on the way.
fn read_descriptors(
    vol: &Vol<'_>,
    out: &mut Scan,
    sb: &Sb,
    classic_gdt_blocks: u64,
) -> Result<Vec<u8>, FsError> {
    let mut descriptors = Vec::new();
    if classic_gdt_blocks > 0 {
        match vol.read(
            (sb.group_start(0) + 1) * sb.block,
            (classic_gdt_blocks * sb.block) as usize,
        )? {
            Some(table) => descriptors.extend_from_slice(&table),
            None => {
                vol.warn(out, "the group descriptor table lies past the end of the volume");
                return Ok(descriptors);
            }
        }
    }
    descriptors.truncate((sb.classic_groups() * sb.desc_size) as usize);
    if sb.incompat & INCOMPAT_META_BG == 0 {
        return Ok(descriptors);
    }
    let per_block = sb.descriptors_per_block();
    let meta_groups = sb.groups.div_ceil(per_block);
    for m in sb.first_meta_bg..meta_groups {
        let first = m * per_block;
        let last = (first + per_block).min(sb.groups) - 1;
        let mut copies = vec![first];
        if first < last {
            copies.push(first + 1);
        }
        if last > first + 1 {
            copies.push(last);
        }
        let mut loaded = false;
        for (i, &g) in copies.iter().enumerate() {
            let block = sb.group_start(g) + u64::from(sb.has_super(g));
            vol.region(
                out,
                RegionKind::GroupDescriptors,
                format!("meta group {m}, copy {}", i + 1),
                block * sb.block,
                sb.block,
            );
            if !loaded {
                if let Some(b) = vol.read(block * sb.block, sb.block as usize)? {
                    let n = ((last - first + 1) * sb.desc_size) as usize;
                    descriptors.extend_from_slice(&b[..n.min(b.len())]);
                    loaded = true;
                }
            }
        }
        if !loaded {
            vol.warn(
                out,
                format!("the descriptors of meta group {m} could not be read"),
            );
            return Ok(descriptors);
        }
    }
    Ok(descriptors)
}

/// Block number stored as a 32-bit low part at `lo` and, with 64-byte descriptors, a high part at `hi`.
fn desc_block(d: &[u8], desc_size: u64, lo: usize, hi: usize) -> u64 {
    let low = u64::from(le32(d, lo));
    if desc_size >= 64 {
        low | (u64::from(le32(d, hi)) << 32)
    } else {
        low
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum GroupStructure {
    BlockBitmap,
    InodeBitmap,
    InodeTable,
}

/// Bitmaps and initialized inode tables of every group, contiguous ones merged.
fn group_regions(vol: &Vol<'_>, out: &mut Scan, sb: &Sb, descriptors: &[u8]) {
    let mut items: Vec<(GroupStructure, u64, u64, u64)> = Vec::new();
    let mut bad = 0u64;
    let groups = (descriptors.len() as u64 / sb.desc_size).min(sb.groups);
    if groups < sb.groups {
        vol.warn(
            out,
            format!("descriptors of {} of {} groups were read", groups, sb.groups),
        );
    }
    for g in 0..groups {
        let d = &descriptors[(g * sb.desc_size) as usize..((g + 1) * sb.desc_size) as usize];
        let block_bitmap = desc_block(d, sb.desc_size, 0, 0x20);
        let inode_bitmap = desc_block(d, sb.desc_size, 4, 0x24);
        let inode_table = desc_block(d, sb.desc_size, 8, 0x28);
        let flags = le16(d, 0x12);
        let table_blocks = (sb.inodes_per_group * sb.inode_size).div_ceil(sb.block);
        if block_bitmap >= sb.blocks_count
            || inode_bitmap >= sb.blocks_count
            || inode_table + table_blocks > sb.blocks_count
        {
            bad += 1;
            continue;
        }
        items.push((GroupStructure::BlockBitmap, block_bitmap * sb.block, sb.block, g));
        items.push((GroupStructure::InodeBitmap, inode_bitmap * sb.block, sb.block, g));
        if flags & BG_INODE_UNINIT == 0 || !sb.has_group_checksums() {
            items.push((
                GroupStructure::InodeTable,
                inode_table * sb.block,
                sb.inodes_per_group * sb.inode_size,
                g,
            ));
        }
    }
    if bad > 0 {
        vol.warn(
            out,
            format!("{bad} group descriptors point past the end of the volume and are skipped"),
        );
    }
    items.sort_unstable();
    let mut i = 0;
    while i < items.len() {
        let (kind, offset, mut len, first) = items[i];
        let mut last = first;
        let mut j = i + 1;
        while j < items.len() && items[j].0 == kind && items[j].1 == offset + len {
            len += items[j].2;
            last = items[j].3;
            j += 1;
        }
        let (region_kind, one, many) = match kind {
            GroupStructure::BlockBitmap => (RegionKind::Bitmap, "block bitmap, ", "block bitmaps, "),
            GroupStructure::InodeBitmap => (RegionKind::Bitmap, "inode bitmap, ", "inode bitmaps, "),
            GroupStructure::InodeTable => (RegionKind::InodeTable, "", ""),
        };
        let detail = if last > first {
            format!("{many}groups {first}-{last}")
        } else {
            format!("{one}group {first}")
        };
        vol.region(out, region_kind, detail, offset, len);
        i = j;
    }
}

/// The journal's extents, read from its inode.
fn journal_regions(vol: &Vol<'_>, out: &mut Scan, sb: &Sb, descriptors: &[u8]) -> Result<(), FsError> {
    let inum = sb.journal_inum - 1;
    let g = inum / sb.inodes_per_group;
    let index = inum % sb.inodes_per_group;
    let Some(d) = descriptors.get((g * sb.desc_size) as usize..((g + 1) * sb.desc_size) as usize) else {
        vol.warn(
            out,
            "the journal inode's group descriptor is missing; the journal is not located",
        );
        return Ok(());
    };
    let table = desc_block(d, sb.desc_size, 8, 0x28);
    let offset = table * sb.block + index * sb.inode_size;
    let Some(inode) = vol.read(offset, sb.inode_size as usize)? else {
        vol.warn(
            out,
            "the journal inode lies past the end of the volume; the journal is not located",
        );
        return Ok(());
    };
    let size = u64::from(le32(&inode, 4)) | (u64::from(le32(&inode, 108)) << 32);
    let limit = size.min(MAX_JOURNAL_BYTES).div_ceil(sb.block);
    let mut runs = Runs::default();
    let mut remaining = limit;
    let map = &inode[40..100];
    if le32(&inode, 32) & INODE_FLAG_EXTENTS != 0 {
        let mut nodes = 0usize;
        extent_tree(vol, out, sb, map, &mut runs, &mut remaining, &mut nodes, 0)?;
    } else {
        block_map(vol, out, sb, map, &mut runs, &mut remaining)?;
    }
    let runs = runs.into_vec();
    if runs.is_empty() {
        vol.warn(out, "the journal inode maps no blocks");
    }
    regions_from_runs(vol, out, RegionKind::Journal, "", &runs);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn extent_tree(
    vol: &Vol<'_>,
    out: &mut Scan,
    sb: &Sb,
    node: &[u8],
    runs: &mut Runs,
    remaining: &mut u64,
    nodes: &mut usize,
    level: u32,
) -> Result<(), FsError> {
    if le16(node, 0) != EXTENT_MAGIC || level > 5 || *nodes >= MAX_EXTENT_NODES {
        if level == 0 {
            vol.warn(out, "the journal inode has no valid extent tree");
        }
        return Ok(());
    }
    *nodes += 1;
    let entries = usize::from(le16(node, 2)).min((node.len() - 12) / 12);
    let depth = le16(node, 6);
    for i in 0..entries {
        let e = &node[12 + 12 * i..24 + 12 * i];
        if depth == 0 {
            let len = u64::from(le16(e, 4));
            let len = if len > 32768 { len - 32768 } else { len };
            let start = u64::from(le32(e, 8)) | (u64::from(le16(e, 6)) << 32);
            let take = len.min(*remaining);
            runs.push(start * sb.block, take * sb.block);
            *remaining -= take;
        } else {
            let leaf = u64::from(le32(e, 4)) | (u64::from(le16(e, 8)) << 32);
            let Some(child) = vol.read(leaf * sb.block, sb.block as usize)? else {
                vol.warn(
                    out,
                    "an extent node of the journal lies past the end of the volume",
                );
                return Ok(());
            };
            extent_tree(vol, out, sb, &child, runs, remaining, nodes, level + 1)?;
        }
        if *remaining == 0 {
            return Ok(());
        }
    }
    Ok(())
}

/// Classic block map: twelve direct pointers, then single and double indirection.
fn block_map(
    vol: &Vol<'_>,
    out: &mut Scan,
    sb: &Sb,
    map: &[u8],
    runs: &mut Runs,
    remaining: &mut u64,
) -> Result<(), FsError> {
    let pointers = |b: &[u8]| -> Vec<u64> { (0..b.len() / 4).map(|i| u64::from(le32(b, 4 * i))).collect() };
    let mut push = |block: u64, remaining: &mut u64| {
        if block != 0 && *remaining > 0 {
            runs.push(block * sb.block, sb.block);
            *remaining -= 1;
        }
    };
    let direct = pointers(&map[..48]);
    for block in direct {
        push(block, remaining);
    }
    let single = u64::from(le32(map, 48));
    if single != 0 && *remaining > 0 {
        if let Some(b) = vol.read(single * sb.block, sb.block as usize)? {
            for block in pointers(&b) {
                push(block, remaining);
            }
        }
    }
    let double = u64::from(le32(map, 52));
    if double != 0 && *remaining > 0 {
        if let Some(b) = vol.read(double * sb.block, sb.block as usize)? {
            for indirect in pointers(&b) {
                if indirect == 0 || *remaining == 0 {
                    continue;
                }
                if let Some(leaf) = vol.read(indirect * sb.block, sb.block as usize)? {
                    for block in pointers(&leaf) {
                        push(block, remaining);
                    }
                }
            }
        }
    }
    if le32(map, 56) != 0 && *remaining > 0 {
        vol.warn(
            out,
            "the journal uses triple-indirect blocks, which are not followed",
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::filetype::FileClass;
    use crate::fs::FileHead;

    /// One linear directory entry.
    fn entry(ino: u32, rec_len: u16, name: &str) -> Vec<u8> {
        let mut e = vec![0u8; usize::from(rec_len)];
        e[..4].copy_from_slice(&ino.to_le_bytes());
        e[4..6].copy_from_slice(&rec_len.to_le_bytes());
        e[6] = name.len() as u8;
        e[7] = 1;
        e[8..8 + name.len()].copy_from_slice(name.as_bytes());
        e
    }

    #[test]
    fn directory_entries_name_the_located_files() {
        let mut block = Vec::new();
        block.extend(entry(2, 12, "."));
        block.extend(entry(2, 12, ".."));
        block.extend(entry(12, 20, "Budget.XLSX"));
        block.extend(entry(0, 20, "deleted.pdf"));
        block.extend(entry(13, 16, "clip.mkv"));
        block.extend(entry(12, 20, "hardlink.mp3"));
        block.extend(entry(14, (1024 - block.len()) as u16, "README"));
        assert_eq!(block.len(), 1024);
        let mut out = Scan {
            file_heads: vec![FileHead::default(); 3],
            ..Scan::default()
        };
        let wanted: HashMap<u64, usize> = [(12, 0), (13, 1), (14, 2)].into_iter().collect();
        let mut names = names_of(&[]);
        name_entries(&block, ROOT_INODE, &wanted, &mut names, &mut out);
        let got: Vec<(&str, FileClass)> = out.file_heads.iter().map(|h| (h.ext.as_str(), h.class)).collect();
        assert_eq!(
            got,
            [
                ("xlsx", FileClass::Documents),
                ("mkv", FileClass::Videos),
                ("", FileClass::Other)
            ]
        );
        names.folders.finish(&mut out);
        assert!(
            out.file_heads.iter().all(|h| h.path.is_empty()),
            "no names kept unless asked"
        );
        // A broken record length ends the block without reading past it.
        let mut broken = entry(12, 16, "a.txt");
        broken[4..6].copy_from_slice(&4u16.to_le_bytes());
        name_entries(&broken, ROOT_INODE, &wanted, &mut names_of(&[]), &mut out);
    }

    fn names_of(directories: &[u64]) -> Names {
        Names {
            named: HashSet::new(),
            folders: Folders::new(ROOT_INODE),
            directories: directories.iter().copied().collect(),
        }
    }

    #[test]
    fn directory_entries_give_full_paths_when_names_are_kept() {
        // The root (inode 2) holds folder "Photos" (20) and a file; "Photos" holds folder "2019" (21),
        // which holds a file. The blocks come in an order where the file is named before its folder.
        let mut inner = Vec::new();
        inner.extend(entry(21, 12, "."));
        inner.extend(entry(20, 12, ".."));
        inner.extend(entry(13, (64 - 24) as u16, "clip.mkv"));
        let mut photos = Vec::new();
        photos.extend(entry(20, 12, "."));
        photos.extend(entry(2, 12, ".."));
        photos.extend(entry(21, (64 - 24) as u16, "2019"));
        let mut root = Vec::new();
        root.extend(entry(2, 12, "."));
        root.extend(entry(2, 12, ".."));
        root.extend(entry(20, 16, "Photos"));
        root.extend(entry(12, (64 - 40) as u16, "notes.txt"));
        let mut out = Scan {
            file_heads: vec![FileHead::default(); 2],
            names: true,
            ..Scan::default()
        };
        let wanted: HashMap<u64, usize> = [(12, 0), (13, 1)].into_iter().collect();
        let mut names = names_of(&[ROOT_INODE, 20, 21]);
        name_entries(&inner, 21, &wanted, &mut names, &mut out);
        name_entries(&photos, 20, &wanted, &mut names, &mut out);
        name_entries(&root, ROOT_INODE, &wanted, &mut names, &mut out);
        names.folders.finish(&mut out);
        let paths: Vec<&str> = out.file_heads.iter().map(|h| h.path.as_str()).collect();
        assert_eq!(paths, ["/notes.txt", "/Photos/2019/clip.mkv"]);
    }
}
