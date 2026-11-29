//! Apple filesystems. HFS+ and HFSX: the volume header at byte 1024 and its alternate 1024 bytes
//! before the end, the extents of the allocation, extents-overflow, catalog and attributes files that
//! the header lists, and the journal; the leaf nodes of the catalog B-tree are walked for the first
//! extent of every file's data fork (the file heads). Classic HFS is recognized by its master directory block. APFS: the
//! container superblock, the checkpoint descriptor and data areas and the object map, then through the
//! newest container superblock the volume superblocks, their object maps and file-system trees (every
//! node a metadata block, since the trees hold the file names) and the first extent of every regular
//! file. Encrypted volumes are reported, not walked.

use super::{
    be16, be32, be64, hex, le16, le32, le64, padded_text, regions_from_runs, uuid_text, Filesystem, Folders,
    FsError, FsKind, RegionKind, Runs, Scan, Vol,
};
use std::collections::BTreeMap;

const HFSPLUS_SIGNATURE: u16 = 0x482B;
const HFSX_SIGNATURE: u16 = 0x4858;
const HFS_SIGNATURE: u16 = 0x4244;
const HEADER_OFFSET: usize = 1024;
const HEADER_BYTES: u64 = 512;
const ATTRIBUTE_JOURNALED: u32 = 1 << 13;
const JOURNAL_IN_FS: u32 = 1;
const APFS_MAGIC: u32 = 0x4253_584E;
/// B-tree node kinds (`BTNodeDescriptor.kind`).
const NODE_LEAF: u8 = 0xFF;
const NODE_HEADER: u8 = 1;
/// Catalog record type of a folder (`kHFSPlusFolderRecord`).
const RECORD_FOLDER: u16 = 1;
/// Catalog record type of a file (`kHFSPlusFileRecord`).
const RECORD_FILE: u16 = 2;
/// Catalog node ID of the root folder (`kHFSRootFolderID`).
const HFS_ROOT_FOLDER: u64 = 2;
/// Inode number of an APFS volume's root folder (`ROOT_DIR_INO_NUM`).
const APFS_ROOT_FOLDER: u64 = 2;
/// Offset of the data fork in a catalog file record.
const FILE_DATA_FORK: usize = 88;
/// Most catalog leaf nodes walked, so that a damaged link chain cannot loop for ever.
const MAX_LEAF_NODES: u64 = 4 << 20;
const APFS_NONCONTIGUOUS: u32 = 0x8000_0000;

pub(super) fn probe_hfs(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let Some(h) = head.get(HEADER_OFFSET..HEADER_OFFSET + HEADER_BYTES as usize) else {
        return Ok(None);
    };
    let kind = match be16(h, 0) {
        HFSPLUS_SIGNATURE => FsKind::HfsPlus,
        HFSX_SIGNATURE => FsKind::Hfsx,
        HFS_SIGNATURE => return Ok(Some(classic(vol, h, out))),
        _ => return Ok(None),
    };
    let block = u64::from(be32(h, 40));
    let total_blocks = u64::from(be32(h, 44));
    if !block.is_power_of_two() || block < 512 || total_blocks == 0 {
        vol.warn(
            out,
            "HFS+ signature with an invalid volume header; the volume is not parsed",
        );
        return Ok(None);
    }
    let size = total_blocks * block;
    let fs = Filesystem {
        kind,
        label: String::new(),
        id: hex(&h[104..112]),
        block_bytes: block as u32,
        size_bytes: size,
    };
    vol.region(
        out,
        RegionKind::VolumeHeader,
        "",
        HEADER_OFFSET as u64,
        HEADER_BYTES,
    );
    vol.region(
        out,
        RegionKind::VolumeHeader,
        "alternate",
        size.saturating_sub(1024),
        HEADER_BYTES,
    );
    let mut catalog: Vec<(u64, u64)> = Vec::new();
    for (off, kind, name) in [
        (112, RegionKind::AllocationFile, "allocation file"),
        (192, RegionKind::ExtentsFile, "extents overflow file"),
        (272, RegionKind::CatalogFile, "catalog file"),
        (352, RegionKind::AttributesFile, "attributes file"),
    ] {
        let fork = &h[off..off + 80];
        let total = u64::from(be32(fork, 12));
        let mut runs = Runs::default();
        let mut listed = 0u64;
        for i in 0..8 {
            let start = u64::from(be32(fork, 16 + 8 * i));
            let count = u64::from(be32(fork, 20 + 8 * i));
            if count == 0 {
                continue;
            }
            runs.push(start * block, count * block);
            listed += count;
        }
        if listed < total {
            vol.warn(
                out,
                format!("the {name} has extents beyond the eight in the header; those are not located"),
            );
        }
        let runs = runs.into_vec();
        if kind == RegionKind::CatalogFile {
            catalog = runs.clone();
        }
        regions_from_runs(vol, out, kind, "", &runs);
    }
    let journal_info_block = u64::from(be32(h, 12));
    if be32(h, 4) & ATTRIBUTE_JOURNALED != 0 && journal_info_block != 0 {
        vol.region(
            out,
            RegionKind::Journal,
            "info block",
            journal_info_block * block,
            block,
        );
        if let Some(info) = vol.read(journal_info_block * block, 512)? {
            if be32(&info, 0) & JOURNAL_IN_FS != 0 {
                vol.region(out, RegionKind::Journal, "", be64(&info, 36), be64(&info, 44));
            } else {
                vol.warn(out, "the HFS+ journal is on another device and is not located");
            }
        }
    }
    catalog_file_heads(vol, out, &catalog, block)?;
    Ok(Some(fs))
}

/// `len` bytes at logical offset `logical` of a fork stored in `extents` (byte ranges in order); `None`
/// when the range is not mapped or not readable.
fn fork_read(
    vol: &Vol<'_>,
    extents: &[(u64, u64)],
    logical: u64,
    len: usize,
) -> Result<Option<Vec<u8>>, FsError> {
    let mut out = Vec::with_capacity(len);
    let mut base = 0u64;
    for &(start, size) in extents {
        let want = logical + out.len() as u64;
        if out.len() == len {
            break;
        }
        if want < base + size {
            let n = (size - (want - base)).min((len - out.len()) as u64) as usize;
            match vol.read(start + (want - base), n)? {
                Some(chunk) => out.extend_from_slice(&chunk),
                None => return Ok(None),
            }
        }
        base += size;
    }
    Ok((out.len() == len).then_some(out))
}

/// Walk the leaf nodes of the catalog B-tree (stored in `catalog`) and record the first extent of the
/// data fork of every file record. A catalog whose header node is not valid is reported and skipped.
fn catalog_file_heads(
    vol: &Vol<'_>,
    out: &mut Scan,
    catalog: &[(u64, u64)],
    block: u64,
) -> Result<(), FsError> {
    if catalog.is_empty() {
        return Ok(());
    }
    let Some(head) = fork_read(vol, catalog, 0, 512)? else {
        vol.warn(out, "the HFS+ catalog cannot be read; file heads are not located");
        return Ok(());
    };
    let node_size = u64::from(be16(&head, 32));
    if head[8] != NODE_HEADER || !node_size.is_power_of_two() || !(512..=32768).contains(&node_size) {
        vol.warn(
            out,
            "the HFS+ catalog header node is not valid; file heads are not located",
        );
        return Ok(());
    }
    let total_nodes = u64::from(be32(&head, 36));
    let mut node = u64::from(be32(&head, 24));
    let mut walked = 0u64;
    let mut outside = 0u64;
    let mut folders = Folders::new(HFS_ROOT_FOLDER);
    while node != 0 {
        if walked >= total_nodes.min(MAX_LEAF_NODES) {
            vol.warn(
                out,
                "the HFS+ catalog leaf chain does not end; file heads beyond it are not located",
            );
            break;
        }
        walked += 1;
        let Some(data) = fork_read(vol, catalog, node * node_size, node_size as usize)? else {
            vol.warn(
                out,
                format!("HFS+ catalog node {node} cannot be read; file heads beyond it are not located"),
            );
            break;
        };
        if data[8] != NODE_LEAF {
            vol.warn(
                out,
                format!("HFS+ catalog node {node} is not a leaf; file heads beyond it are not located"),
            );
            break;
        }
        let records = usize::from(be16(&data, 10));
        for i in 0..records {
            let at = node_size as usize - 2 * (i + 1);
            let start = usize::from(be16(&data, at));
            if start + 8 > data.len() {
                continue;
            }
            let key_len = usize::from(be16(&data, start));
            let parent = u64::from(be32(&data, start + 2));
            let name_len = usize::from(be16(&data, start + 6));
            let body = start + 2 + key_len;
            let kind = be16(&data, body);
            let name = || {
                let units: Vec<u16> = (0..name_len).map(|c| be16(&data, start + 8 + 2 * c)).collect();
                String::from_utf16_lossy(&units)
            };
            if kind == RECORD_FOLDER && out.names() && body + 12 <= data.len() {
                folders.folder(u64::from(be32(&data, body + 8)), parent, name());
                continue;
            }
            if kind != RECORD_FILE || body + FILE_DATA_FORK + 80 > data.len() {
                continue;
            }
            let name = name();
            let fork = &data[body + FILE_DATA_FORK..body + FILE_DATA_FORK + 80];
            let size = be64(fork, 0);
            let first = u64::from(be32(fork, 16)) * block;
            let count = u64::from(be32(fork, 20));
            if count == 0 || size == 0 {
                continue;
            }
            let len = (count * block).min(size.div_ceil(block) * block);
            let at = out.heads();
            if !vol.file_head(out, first, len, size, &name) {
                outside += 1;
            }
            folders.head(out, at, parent, &name);
        }
        node = u64::from(be32(&data, 0));
    }
    folders.finish(out);
    if outside > 0 {
        vol.warn(
            out,
            format!("{outside} HFS+ catalog records point past the end of the volume; those file heads are skipped"),
        );
    }
    Ok(())
}

/// Classic HFS: master directory block and its alternate; nothing else is located.
fn classic(vol: &Vol<'_>, mdb: &[u8], out: &mut Scan) -> Filesystem {
    let name_len = usize::from(mdb[36]).min(27);
    let label = String::from_utf8_lossy(&mdb[37..37 + name_len]).trim().to_owned();
    vol.region(
        out,
        RegionKind::VolumeHeader,
        "master directory block",
        HEADER_OFFSET as u64,
        HEADER_BYTES,
    );
    vol.region(
        out,
        RegionKind::VolumeHeader,
        "alternate master directory block",
        vol.len().saturating_sub(1024),
        HEADER_BYTES,
    );
    if &mdb[124..126] == b"H+" {
        vol.warn(
            out,
            "HFS wrapper around an embedded HFS+ volume; the embedded volume is not parsed",
        );
    } else {
        vol.warn(
            out,
            "classic HFS: only the master directory block and its alternate are located",
        );
    }
    Filesystem {
        kind: FsKind::Hfs,
        label,
        id: String::new(),
        block_bytes: be32(mdb, 20),
        size_bytes: 0,
    }
}

pub(super) fn probe_apfs(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    if head.len() < 4096 || le32(head, 32) != APFS_MAGIC {
        return Ok(None);
    }
    let block = u64::from(le32(head, 36));
    let block_count = le64(head, 40);
    if !block.is_power_of_two() || !(4096..=65536).contains(&block) || block_count == 0 {
        vol.warn(
            out,
            "APFS signature with an invalid container superblock; the container is not parsed",
        );
        return Ok(None);
    }
    let fs = Filesystem {
        kind: FsKind::Apfs,
        label: String::new(),
        id: uuid_text(&head[72..88]),
        block_bytes: block as u32,
        size_bytes: block_count * block,
    };
    vol.region(out, RegionKind::VolumeHeader, "container superblock", 0, block);
    for (count_off, base_off, name) in [(104, 112, "descriptor area"), (108, 120, "data area")] {
        let blocks = le32(head, count_off);
        let base = le64(head, base_off);
        if blocks & APFS_NONCONTIGUOUS != 0 {
            vol.warn(
                out,
                format!("the checkpoint {name} is a tree of fragments and is not located"),
            );
            continue;
        }
        vol.region(
            out,
            RegionKind::Checkpoints,
            name,
            base * block,
            u64::from(blocks) * block,
        );
    }
    // The newest container superblock is the one with the highest transaction in the descriptor area;
    // block 0 holds a copy that may be older.
    let mut nx = head.to_vec();
    let desc_blocks = le32(head, 104);
    if desc_blocks & APFS_NONCONTIGUOUS == 0 {
        let base = le64(head, 112);
        for i in 0..u64::from(desc_blocks).min(MAX_DESCRIPTOR_BLOCKS) {
            let Some(b) = vol.read((base + i) * block, block as usize)? else {
                break;
            };
            if le32(&b, 32) == APFS_MAGIC
                && le32(&b, 24) & 0xFFFF == OBJ_TYPE_NX_SUPERBLOCK
                && le64(&b, 16) > le64(&nx, 16)
            {
                nx = b;
            }
        }
    }
    let omap = le64(&nx, 160);
    if omap != 0 {
        vol.region(out, RegionKind::ObjectMap, "", omap * block, block);
        if let Some(map) = vol.read(omap * block, block as usize)? {
            let root = le64(&map, 48);
            if root != 0 {
                vol.region(out, RegionKind::ObjectMap, "tree root", root * block, block);
            }
        }
        apfs_volumes(vol, out, &nx, block)?;
    } else {
        vol.warn(
            out,
            "the APFS container has no object map; its volumes are not located",
        );
    }
    Ok(Some(fs))
}

/// Object header fields and B-tree node layout of APFS.
const OBJ_TYPE_NX_SUPERBLOCK: u32 = 1;
const BTNODE_ROOT: u16 = 0x1;
const BTNODE_LEAF: u16 = 0x2;
const BTNODE_FIXED_KV_SIZE: u16 = 0x4;
/// `btree_node_phys.btn_data`: where the table of contents starts.
const BTNODE_DATA: usize = 56;
/// `btree_info_t` at the end of a root node.
const BTREE_INFO_BYTES: usize = 40;
const APSB_MAGIC: u32 = 0x4253_5041;
/// `APFS_FS_UNENCRYPTED` in `apfs_fs_flags`.
const APFS_FS_UNENCRYPTED: u64 = 0x1;
const MAX_VOLUMES: usize = 100;
/// Most B-tree nodes read in one container.
const MAX_APFS_NODES: usize = 1 << 20;
/// Most checkpoint descriptor blocks searched for the newest container superblock.
const MAX_DESCRIPTOR_BLOCKS: u64 = 4096;
const OBJ_ID_MASK: u64 = 0x0FFF_FFFF_FFFF_FFFF;
const J_TYPE_INODE: u64 = 3;
const J_TYPE_FILE_EXTENT: u64 = 8;
/// Extended fields of an inode: the name and the data stream (whose size is the file size).
const INO_EXT_TYPE_NAME: u8 = 4;
const INO_EXT_TYPE_DSTREAM: u8 = 8;
/// Offset of `mode` and of the extended fields in `j_inode_val_t`.
const INODE_MODE: usize = 80;
const INODE_XFIELDS: usize = 92;

/// The (key, value) records of one B-tree node.
type Records<'n> = Vec<(&'n [u8], &'n [u8])>;
/// An object map: virtual object id to (transaction, physical address).
type ObjectMap = BTreeMap<u64, (u64, u64)>;

/// The keys and values of one B-tree node, and whether it is a leaf; `None` when it does not parse.
fn node_items(node: &[u8]) -> Option<(bool, Records<'_>)> {
    // OBJECT_TYPE_BTREE (a root) or OBJECT_TYPE_BTREE_NODE, in the low 16 bits of o_type.
    if !matches!(le32(node, 24) & 0xFFFF, 2 | 3) {
        return None;
    }
    let flags = le16(node, 32);
    let count = le32(node, 36) as usize;
    let toc = BTNODE_DATA + usize::from(le16(node, 40));
    let keys = toc + usize::from(le16(node, 42));
    let values_end = node.len().checked_sub(if flags & BTNODE_ROOT != 0 {
        BTREE_INFO_BYTES
    } else {
        0
    })?;
    let leaf = flags & BTNODE_LEAF != 0;
    let fixed = flags & BTNODE_FIXED_KV_SIZE != 0;
    let mut items = Vec::with_capacity(count);
    for i in 0..count {
        let (k, kl, v, vl) = if fixed {
            let e = toc + 4 * i;
            (le16(node, e), 16, le16(node, e + 2), if leaf { 16 } else { 8 })
        } else {
            let e = toc + 8 * i;
            (
                le16(node, e),
                le16(node, e + 2),
                le16(node, e + 4),
                le16(node, e + 6),
            )
        };
        let key = node.get(keys + usize::from(k)..keys + usize::from(k) + usize::from(kl))?;
        let start = values_end.checked_sub(usize::from(v))?;
        let value = node.get(start..start + usize::from(vl))?;
        items.push((key, value));
    }
    Some((leaf, items))
}

/// Reads the trees of one APFS container and remembers the blocks it read as metadata.
struct Container<'a> {
    vol: &'a Vol<'a>,
    block: u64,
    budget: usize,
    blocks: Vec<u64>,
}

impl Container<'_> {
    fn read(&mut self, paddr: u64) -> Result<Option<Vec<u8>>, FsError> {
        self.vol.read(paddr * self.block, self.block as usize)
    }

    /// Walk the B-tree rooted at `root`, whose child pointers are physical addresses or, with `omap`,
    /// virtual object ids resolved through it; `visit` gets every leaf record. False when a node could
    /// not be read or parsed.
    fn walk(
        &mut self,
        root: u64,
        omap: Option<&ObjectMap>,
        visit: &mut dyn FnMut(&[u8], &[u8]),
    ) -> Result<bool, FsError> {
        let mut pending = vec![root];
        let mut complete = true;
        while let Some(id) = pending.pop() {
            if self.budget == 0 {
                return Ok(false);
            }
            self.budget -= 1;
            let paddr = match omap {
                Some(map) => match map.get(&id) {
                    Some(&(_, paddr)) => paddr,
                    None => {
                        complete = false;
                        continue;
                    }
                },
                None => id,
            };
            let Some(node) = self.read(paddr)? else {
                complete = false;
                continue;
            };
            let Some((leaf, items)) = node_items(&node) else {
                complete = false;
                continue;
            };
            self.blocks.push(paddr);
            for (key, value) in items {
                if leaf {
                    visit(key, value);
                } else {
                    pending.push(le64(value, 0));
                }
            }
        }
        Ok(complete)
    }

    /// The object map whose `omap_phys` is at `paddr`: virtual object id to (transaction, physical
    /// address), the newest transaction of each id.
    fn object_map(&mut self, paddr: u64) -> Result<Option<ObjectMap>, FsError> {
        let Some(omap) = self.read(paddr)? else {
            return Ok(None);
        };
        self.blocks.push(paddr);
        let mut map = ObjectMap::new();
        let complete = self.walk(le64(&omap, 48), None, &mut |key, value| {
            let (oid, xid, target) = (le64(key, 0), le64(key, 8), le64(value, 8));
            let entry = map.entry(oid).or_insert((xid, target));
            if xid >= entry.0 {
                *entry = (xid, target);
            }
        })?;
        Ok((complete || !map.is_empty()).then_some(map))
    }
}

/// The value of extended field `kind` in the extended-field blob of an inode.
fn xfield(blob: &[u8], kind: u8) -> Option<&[u8]> {
    let count = usize::from(le16(blob, 0));
    let mut data = 4 + 4 * count;
    for i in 0..count {
        let e = 4 + 4 * i;
        let size = usize::from(le16(blob, e + 2));
        if *blob.get(e)? == kind {
            return blob.get(data..data + size);
        }
        data += size.div_ceil(8) * 8;
    }
    None
}

/// Walk the volumes of the container whose newest superblock is `nx`: their superblocks, object maps
/// and file-system trees become metadata, and the first extent of every regular file a file head.
fn apfs_volumes(vol: &Vol<'_>, out: &mut Scan, nx: &[u8], block: u64) -> Result<(), FsError> {
    let mut c = Container {
        vol,
        block,
        budget: MAX_APFS_NODES,
        blocks: Vec::new(),
    };
    let Some(container_map) = c.object_map(le64(nx, 160))? else {
        vol.warn(
            out,
            "the APFS container object map cannot be read; its volumes are not located",
        );
        return Ok(());
    };
    let volumes = (le32(nx, 180) as usize).min(MAX_VOLUMES);
    let mut found = 0usize;
    for i in 0..volumes {
        let oid = le64(nx, 184 + 8 * i);
        if oid == 0 {
            continue;
        }
        let Some(&(_, paddr)) = container_map.get(&oid) else {
            vol.warn(
                out,
                format!("APFS volume {} is not in the container object map", i + 1),
            );
            continue;
        };
        let Some(sb) = c.read(paddr)? else {
            continue;
        };
        if le32(&sb, 32) != APSB_MAGIC {
            vol.warn(
                out,
                format!("APFS volume {} has no valid volume superblock", i + 1),
            );
            continue;
        }
        found += 1;
        vol.region(
            out,
            RegionKind::VolumeHeader,
            "volume superblock",
            paddr * block,
            block,
        );
        let name = padded_text(&sb[704..960]);
        if le64(&sb, 264) & APFS_FS_UNENCRYPTED == 0 {
            vol.warn(
                out,
                format!(
                    "APFS volume \"{name}\" is encrypted: its file-system tree is not readable here and its file \
                     heads are not located (for this volume, macOS or the drive itself can erase its keys)"
                ),
            );
            continue;
        }
        let Some(volume_map) = c.object_map(le64(&sb, 128))? else {
            vol.warn(
                out,
                format!("the object map of APFS volume \"{name}\" cannot be read"),
            );
            continue;
        };
        // Regular files by data stream: name, size and parent folder.
        let mut inodes: BTreeMap<u64, (String, u64, u64)> = BTreeMap::new();
        let mut extents: BTreeMap<u64, (u64, u64)> = BTreeMap::new();
        let mut folders = Folders::new(APFS_ROOT_FOLDER);
        let names = out.names();
        let complete = c.walk(le64(&sb, 136), Some(&volume_map), &mut |key, value| {
            let head = le64(key, 0);
            let id = head & OBJ_ID_MASK;
            match head >> 60 {
                J_TYPE_INODE if value.len() > INODE_XFIELDS => {
                    let mode = le16(value, INODE_MODE) & 0xF000;
                    let directory = mode == 0x4000;
                    if mode != 0x8000 && !(directory && names) {
                        return;
                    }
                    let blob = &value[INODE_XFIELDS..];
                    let name = xfield(blob, INO_EXT_TYPE_NAME)
                        .map(|n| String::from_utf8_lossy(n).trim_end_matches('\0').to_owned())
                        .unwrap_or_default();
                    let parent = le64(value, 0);
                    if directory {
                        folders.folder(id, parent, name);
                        return;
                    }
                    let size = xfield(blob, INO_EXT_TYPE_DSTREAM).map_or(0, |d| le64(d, 0));
                    inodes.insert(le64(value, 8), (name, size, parent));
                }
                J_TYPE_FILE_EXTENT if le64(key, 8) == 0 && value.len() >= 16 => {
                    extents.insert(id, (le64(value, 8), le64(value, 0) & 0x00FF_FFFF_FFFF_FFFF));
                }
                _ => {}
            }
        })?;
        if !complete {
            vol.warn(
                out,
                format!("the file-system tree of APFS volume \"{name}\" could not be read completely; file heads may be missing"),
            );
        }
        for (stream, (name, size, parent)) in &inodes {
            let Some(&(first, len)) = extents.get(stream) else {
                continue;
            };
            if first == 0 || *size == 0 {
                continue;
            }
            let len = len.min(size.div_ceil(block) * block);
            let at = out.heads();
            vol.file_head(out, first * block, len, *size, name);
            folders.head(out, at, *parent, name);
        }
        folders.finish(out);
    }
    c.blocks.sort_unstable();
    c.blocks.dedup();
    let mut runs = Runs::default();
    for b in &c.blocks {
        runs.push(b * block, block);
    }
    regions_from_runs(vol, out, RegionKind::ObjectMap, "B-tree nodes", &runs.into_vec());
    if found == 0 && volumes > 0 {
        vol.warn(
            out,
            "no APFS volume superblock was found; file metadata is not located",
        );
    }
    Ok(())
}
