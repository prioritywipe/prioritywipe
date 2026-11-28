//! Btrfs: the superblock copies at 64 KiB, 64 MiB and 256 GiB, the system chunks listed in the
//! superblock, and every system and metadata chunk found by walking the chunk tree, mapped to the
//! stripes that lie on this device. The metadata chunks hold every tree, file names included. The file
//! heads come from the filesystem tree and the subvolume trees that the root tree lists: the first data
//! extent of every regular file, mapped through the chunks to this device.

use super::{
    le16, le32, le64, padded_text, uuid_text, Filesystem, Folders, FsError, FsKind, RegionKind, Scan, Vol,
};

const SUPERBLOCK_OFFSETS: [(u64, &str); 3] = [
    (64 << 10, "primary"),
    (64 << 20, "copy at 64 MiB"),
    (256 << 30, "copy at 256 GiB"),
];
const SUPERBLOCK_BYTES: u64 = 4096;
const MAGIC: &[u8; 8] = b"_BHRfS_M";
const SYS_CHUNK_ARRAY_OFFSET: usize = 0x32B;
const SYS_CHUNK_ARRAY_BYTES: usize = 2048;
const DEV_ITEM_OFFSET: usize = 201;
const LABEL_OFFSET: usize = 0x12B;
const KEY_BYTES: usize = 17;
const CHUNK_HEADER_BYTES: usize = 48;
const STRIPE_BYTES: usize = 32;
const NODE_HEADER_BYTES: usize = 101;
const ITEM_BYTES: usize = 25;
const KEY_POINTER_BYTES: usize = 33;
const CHUNK_ITEM_KEY: u8 = 228;
const FLAG_SYSTEM: u64 = 0x2;
const FLAG_METADATA: u64 = 0x4;
const FLAG_RAID0: u64 = 0x8;
const FLAG_RAID10: u64 = 0x40;
const FLAG_RAID5: u64 = 0x80;
const FLAG_RAID6: u64 = 0x100;
const MAX_NODES: usize = 1024;
const MAX_DEPTH: u32 = 8;
const INODE_ITEM_KEY: u8 = 1;
const INODE_REF_KEY: u8 = 12;
const EXTENT_DATA_KEY: u8 = 108;
const ROOT_ITEM_KEY: u8 = 132;
/// Object id of the default filesystem tree; subvolumes use ids from 256 on.
const FS_TREE_OBJECTID: u64 = 5;
const FIRST_FREE_OBJECTID: u64 = 256;
/// Object ids from here on are reserved for internal trees.
const LAST_FREE_OBJECTID: u64 = u64::MAX - 256;
/// Offset of `bytenr` (the root node's logical address) in a root item.
const ROOT_ITEM_BYTENR: usize = 176;
const EXTENT_INLINE: u8 = 0;
const EXTENT_REGULAR: u8 = 1;
/// Most tree nodes read for the file heads, over all trees.
const MAX_TREE_NODES: usize = 1 << 20;

#[derive(Debug, Clone)]
struct Chunk {
    logical: u64,
    length: u64,
    flags: u64,
    /// Bytes each stripe holds on its device.
    stripe_bytes: u64,
    /// `(device id, device offset)` of every stripe.
    stripes: Vec<(u64, u64)>,
}

/// Parse a chunk item whose key offset (the logical address) is `logical`; returns the chunk and the
/// number of bytes it occupied.
fn parse_chunk(logical: u64, b: &[u8]) -> Option<(Chunk, usize)> {
    if b.len() < CHUNK_HEADER_BYTES {
        return None;
    }
    let length = le64(b, 0);
    let flags = le64(b, 24);
    let num_stripes = usize::from(le16(b, 44));
    let sub_stripes = u64::from(le16(b, 46)).max(1);
    let used = CHUNK_HEADER_BYTES + num_stripes * STRIPE_BYTES;
    if num_stripes == 0 || b.len() < used {
        return None;
    }
    let stripes: Vec<(u64, u64)> = (0..num_stripes)
        .map(|i| {
            let s = CHUNK_HEADER_BYTES + i * STRIPE_BYTES;
            (le64(b, s), le64(b, s + 8))
        })
        .collect();
    let n = num_stripes as u64;
    let data_stripes = if flags & (FLAG_RAID0 | FLAG_RAID10) != 0 {
        (n / sub_stripes).max(1)
    } else if flags & FLAG_RAID5 != 0 {
        n.saturating_sub(1).max(1)
    } else if flags & FLAG_RAID6 != 0 {
        n.saturating_sub(2).max(1)
    } else {
        1
    };
    Some((
        Chunk {
            logical,
            length,
            flags,
            stripe_bytes: length / data_stripes,
            stripes,
        },
        used,
    ))
}

/// Chunks listed in the superblock's system chunk array.
fn sys_chunks(sb: &[u8]) -> Vec<Chunk> {
    let size = (le32(sb, 160) as usize).min(SYS_CHUNK_ARRAY_BYTES);
    let array = &sb[SYS_CHUNK_ARRAY_OFFSET..SYS_CHUNK_ARRAY_OFFSET + size];
    let mut chunks = Vec::new();
    let mut pos = 0;
    while pos + KEY_BYTES + CHUNK_HEADER_BYTES <= array.len() {
        let logical = le64(array, pos + 9);
        let Some((chunk, used)) = parse_chunk(logical, &array[pos + KEY_BYTES..]) else {
            break;
        };
        chunks.push(chunk);
        pos += KEY_BYTES + used;
    }
    chunks
}

/// Device offset of logical address `addr` on device `devid`, through the system chunks.
fn to_physical(chunks: &[Chunk], devid: u64, addr: u64) -> Option<u64> {
    let chunk = chunks
        .iter()
        .find(|c| c.logical <= addr && addr < c.logical + c.length)?;
    let (_, offset) = chunk.stripes.iter().find(|(d, _)| *d == devid)?;
    Some(offset + (addr - chunk.logical))
}

struct Walk<'a> {
    sys: Vec<Chunk>,
    devid: u64,
    nodesize: u64,
    found: Vec<Chunk>,
    nodes: usize,
    vol: &'a Vol<'a>,
}

impl Walk<'_> {
    fn node(&mut self, logical: u64, depth: u32) -> Result<bool, FsError> {
        if depth > MAX_DEPTH || self.nodes >= MAX_NODES {
            return Ok(false);
        }
        self.nodes += 1;
        let Some(physical) = to_physical(&self.sys, self.devid, logical) else {
            return Ok(false);
        };
        let Some(node) = self.vol.read(physical, self.nodesize as usize)? else {
            return Ok(false);
        };
        if le64(&node, 48) != logical {
            return Ok(false);
        }
        let items = le32(&node, 96) as usize;
        let level = node[100];
        if level == 0 {
            for i in 0..items {
                let item = NODE_HEADER_BYTES + i * ITEM_BYTES;
                if item + ITEM_BYTES > node.len() {
                    break;
                }
                if node[item + 8] != CHUNK_ITEM_KEY {
                    continue;
                }
                let logical = le64(&node, item + 9);
                let data_off = NODE_HEADER_BYTES + le32(&node, item + 17) as usize;
                let data_len = le32(&node, item + 21) as usize;
                if let Some(data) = node.get(data_off..data_off + data_len) {
                    if let Some((chunk, _)) = parse_chunk(logical, data) {
                        self.found.push(chunk);
                    }
                }
            }
        } else {
            for i in 0..items {
                let ptr = NODE_HEADER_BYTES + i * KEY_POINTER_BYTES;
                if ptr + KEY_POINTER_BYTES > node.len() {
                    break;
                }
                let child = le64(&node, ptr + 17);
                if !self.node(child, depth + 1)? {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Receives the key (object id, type, offset) and the data of one leaf item.
type Visit<'v> = dyn FnMut(u64, u8, u64, &[u8]) + 'v;

/// What it takes to read any tree of the filesystem from this device.
struct Trees<'a> {
    vol: &'a Vol<'a>,
    chunks: &'a [Chunk],
    devid: u64,
    nodesize: u64,
}

impl Trees<'_> {
    /// Calls `visit` for every leaf item of the tree whose root node is at logical address `root`. False
    /// when a node could not be read or the node budget ran out.
    fn walk(&self, root: u64, budget: &mut usize, visit: &mut Visit<'_>) -> Result<bool, FsError> {
        self.node(root, 0, budget, visit)
    }

    fn node(
        &self,
        logical: u64,
        depth: u32,
        budget: &mut usize,
        visit: &mut Visit<'_>,
    ) -> Result<bool, FsError> {
        if depth > MAX_DEPTH || *budget == 0 {
            return Ok(false);
        }
        *budget -= 1;
        let Some(physical) = to_physical(self.chunks, self.devid, logical) else {
            return Ok(false);
        };
        let Some(data) = self.vol.read(physical, self.nodesize as usize)? else {
            return Ok(false);
        };
        if le64(&data, 48) != logical {
            return Ok(false);
        }
        let items = le32(&data, 96) as usize;
        if data[100] == 0 {
            for i in 0..items {
                let item = NODE_HEADER_BYTES + i * ITEM_BYTES;
                if item + ITEM_BYTES > data.len() {
                    break;
                }
                let start = NODE_HEADER_BYTES + le32(&data, item + 17) as usize;
                let len = le32(&data, item + 21) as usize;
                if let Some(value) = data.get(start..start + len) {
                    visit(le64(&data, item), data[item + 8], le64(&data, item + 9), value);
                }
            }
            return Ok(true);
        }
        let mut complete = true;
        for i in 0..items {
            let ptr = NODE_HEADER_BYTES + i * KEY_POINTER_BYTES;
            if ptr + KEY_POINTER_BYTES > data.len() {
                break;
            }
            complete &= self.node(le64(&data, ptr + 17), depth + 1, budget, visit)?;
        }
        Ok(complete)
    }
}

/// What a filesystem tree says about one inode.
#[derive(Default)]
struct Inode {
    size: u64,
    regular: bool,
    directory: bool,
    name: String,
    /// The folder of the first name (the inode reference's key offset).
    parent: u64,
    /// The first data extent: device offset and length.
    first: Option<(u64, u64)>,
    inline: bool,
}

/// Record the first data extent of every regular file in the filesystem tree and the subvolume trees
/// listed in the root tree at logical address `root_tree`. Extents shared between subvolumes are
/// recorded once.
fn file_heads(
    vol: &Vol<'_>,
    out: &mut Scan,
    chunks: &[Chunk],
    devid: u64,
    nodesize: u64,
    root_tree: u64,
    sector: u64,
) -> Result<(), FsError> {
    let trees = Trees {
        vol,
        chunks,
        devid,
        nodesize,
    };
    let mut budget = MAX_TREE_NODES;
    let mut roots: Vec<u64> = Vec::new();
    let complete = trees.walk(root_tree, &mut budget, &mut |id, kind, _, data| {
        let fs_tree = id == FS_TREE_OBJECTID || (FIRST_FREE_OBJECTID..=LAST_FREE_OBJECTID).contains(&id);
        if kind == ROOT_ITEM_KEY && fs_tree && data.len() >= ROOT_ITEM_BYTENR + 8 {
            roots.push(le64(data, ROOT_ITEM_BYTENR));
        }
    })?;
    if !complete {
        vol.warn(
            out,
            "the Btrfs root tree could not be read completely; file heads may be missing",
        );
    }
    let mut seen: Vec<u64> = Vec::new();
    let mut unmapped = 0u64;
    for root in roots {
        let mut inodes: std::collections::BTreeMap<u64, Inode> = std::collections::BTreeMap::new();
        let complete = trees.walk(root, &mut budget, &mut |id, kind, offset, data| match kind {
            INODE_ITEM_KEY if data.len() >= 56 => {
                let inode = inodes.entry(id).or_default();
                inode.size = le64(data, 16);
                inode.regular = le32(data, 52) & 0xF000 == 0x8000;
                inode.directory = le32(data, 52) & 0xF000 == 0x4000;
            }
            INODE_REF_KEY if data.len() >= 10 => {
                let n = usize::from(le16(data, 8));
                if let Some(name) = data.get(10..10 + n) {
                    let inode = inodes.entry(id).or_default();
                    if inode.name.is_empty() {
                        inode.name = String::from_utf8_lossy(name).into_owned();
                        inode.parent = offset;
                    }
                }
            }
            EXTENT_DATA_KEY if offset == 0 && data.len() >= 21 => {
                let inode = inodes.entry(id).or_default();
                match data[20] {
                    EXTENT_INLINE => inode.inline = true,
                    EXTENT_REGULAR if data.len() >= 53 => {
                        let disk = le64(data, 21);
                        if disk == 0 {
                            return;
                        }
                        let compressed = data[16] != 0;
                        let (start, len) = if compressed {
                            (disk, le64(data, 29))
                        } else {
                            (disk + le64(data, 37), le64(data, 45))
                        };
                        match to_physical(chunks, devid, start) {
                            Some(physical) => inode.first = Some((physical, len)),
                            None => unmapped += 1,
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        })?;
        if !complete {
            vol.warn(
                out,
                "a Btrfs filesystem tree could not be read completely; file heads may be missing",
            );
        }
        let mut folders = Folders::new(FIRST_FREE_OBJECTID);
        if out.names() {
            for (&id, inode) in inodes.iter().filter(|(_, i)| i.directory) {
                folders.folder(id, inode.parent, inode.name.clone());
            }
        }
        for inode in inodes.values().filter(|i| i.regular && i.size > 0) {
            if inode.inline {
                out.resident_file();
                continue;
            }
            let Some((physical, len)) = inode.first else {
                continue;
            };
            if seen.contains(&physical) {
                continue;
            }
            seen.push(physical);
            let len = len.min(inode.size.div_ceil(sector) * sector);
            let at = out.heads();
            vol.file_head(out, physical, len, inode.size, &inode.name);
            folders.head(out, at, inode.parent, &inode.name);
        }
        folders.finish(out);
    }
    if unmapped > 0 {
        vol.warn(
            out,
            format!(
                "{unmapped} Btrfs file extents lie on another device of the filesystem; they are not located"
            ),
        );
    }
    Ok(())
}

pub(super) fn probe(vol: &Vol<'_>, _head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let Some(sb) = vol.read(SUPERBLOCK_OFFSETS[0].0, SUPERBLOCK_BYTES as usize)? else {
        return Ok(None);
    };
    if &sb[64..72] != MAGIC {
        return Ok(None);
    }
    let sector = u64::from(le32(&sb, 144));
    let nodesize = u64::from(le32(&sb, 148));
    if !nodesize.is_power_of_two() || !(4096..=65536).contains(&nodesize) || !sector.is_power_of_two() {
        vol.warn(
            out,
            "Btrfs signature with an invalid superblock; the volume is not parsed",
        );
        return Ok(None);
    }
    let devid = le64(&sb, DEV_ITEM_OFFSET);
    let fs = Filesystem {
        kind: FsKind::Btrfs,
        label: padded_text(&sb[LABEL_OFFSET..LABEL_OFFSET + 256]),
        id: uuid_text(&sb[32..48]),
        block_bytes: sector as u32,
        size_bytes: le64(&sb, DEV_ITEM_OFFSET + 8),
    };
    for (offset, detail) in SUPERBLOCK_OFFSETS {
        if offset + SUPERBLOCK_BYTES <= vol.len() {
            vol.region(out, RegionKind::Superblock, detail, offset, SUPERBLOCK_BYTES);
        }
    }
    let sys = sys_chunks(&sb);
    if sys.is_empty() {
        vol.warn(
            out,
            "the Btrfs superblock lists no system chunks; the chunk tree is not located",
        );
        return Ok(Some(fs));
    }
    let mut walk = Walk {
        sys: sys.clone(),
        devid,
        nodesize,
        found: Vec::new(),
        nodes: 0,
        vol,
    };
    let complete = walk.node(le64(&sb, 88), 0)?;
    if !complete {
        vol.warn(
            out,
            "the Btrfs chunk tree could not be read completely; only the superblock's system chunks and \
             the chunks read so far are located",
        );
    }
    let mut chunks = sys;
    for c in walk.found {
        if !chunks.iter().any(|s| s.logical == c.logical) {
            chunks.push(c);
        }
    }
    chunks.sort_by_key(|c| c.logical);
    for c in chunks
        .iter()
        .filter(|c| c.flags & (FLAG_SYSTEM | FLAG_METADATA) != 0)
    {
        let name = if c.flags & FLAG_SYSTEM != 0 {
            "system chunk"
        } else {
            "metadata chunk"
        };
        for (i, &(d, offset)) in c.stripes.iter().enumerate() {
            if d != devid {
                continue;
            }
            let detail = if c.stripes.len() > 1 {
                format!("{name}, stripe {} of {}", i + 1, c.stripes.len())
            } else {
                name.to_owned()
            };
            vol.region(out, RegionKind::MetadataChunk, detail, offset, c.stripe_bytes);
        }
    }
    if complete {
        file_heads(vol, out, &chunks, devid, nodesize, le64(&sb, 80), sector)?;
    }
    Ok(Some(fs))
}
