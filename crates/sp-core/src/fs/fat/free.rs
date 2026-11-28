//! Free-space analysis of a FAT12/16/32 volume: the FAT copies (equal, clean), the free clusters, every
//! live chain checked against them, and the deleted directory entries with the clusters their files
//! started at.

use super::{geometry, Geometry, LongName};
use crate::fs::free::{
    add_data_left, after_end_warning, data_left_root, read_exact, Checks, DataLeftKind, DeletedFile, Digest,
    FreeError, FreeSpace, Mode, Refusal, ScrubList, VolumeIdentity, VolumeMap,
};
use crate::fs::{le16, le32, Extent, FsKind, Vol};
use std::collections::HashSet;

/// Largest FAT copy read into memory.
const MAX_FAT_BYTES: u64 = 1 << 30;
/// A FAT directory holds at most 65,536 entries.
const MAX_DIR_BYTES: u64 = 65_536 * 32;
/// Most clusters of a deleted directory followed: its chain is gone, so its clusters are taken one
/// after the other while they are free and hold directory entries.
const MAX_DELETED_DIR_CLUSTERS: usize = 256;
/// Deepest level of deleted directories inside deleted directories that is read.
const MAX_DELETED_DEPTH: usize = 8;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0F;

/// The first FAT copy in memory.
struct Fat {
    kind: FsKind,
    bytes: Vec<u8>,
}

impl Fat {
    /// The entry of `cluster`, masked to its significant bits.
    fn entry(&self, cluster: u64) -> u32 {
        let c = cluster as usize;
        match self.kind {
            FsKind::Fat12 => {
                let v = u32::from(le16(&self.bytes, c * 3 / 2));
                if c & 1 == 1 {
                    v >> 4
                } else {
                    v & 0xFFF
                }
            }
            FsKind::Fat16 => u32::from(le16(&self.bytes, c * 2)),
            _ => le32(&self.bytes, c * 4) & 0x0FFF_FFFF,
        }
    }

    /// The first value that ends a chain, and the bad-cluster mark.
    fn limits(&self) -> (u32, u32) {
        match self.kind {
            FsKind::Fat12 => (0xFF8, 0xFF7),
            FsKind::Fat16 => (0xFFF8, 0xFFF7),
            _ => (0x0FFF_FFF8, 0x0FFF_FFF7),
        }
    }

    /// The clusters of the chain from `first`, each checked to be allocated; refuses a chain that leaves
    /// the volume, loops, holds a bad-cluster mark or reaches a free entry.
    fn chain(&self, g: &Geometry, first: u64, what: &str) -> Result<Vec<u64>, Refusal> {
        let (end, bad) = self.limits();
        let mut out = Vec::new();
        let mut c = first;
        loop {
            if !g.holds(c) {
                return Err(Refusal::DirectoryCorrupt(format!(
                    "{what} has a cluster chain outside the volume"
                )));
            }
            let v = self.entry(c);
            if v == 0 {
                return Err(Refusal::LiveClusterFree {
                    what: what.to_owned(),
                    cluster: c,
                });
            }
            out.push(c);
            if out.len() as u64 > g.clusters {
                return Err(Refusal::DirectoryCorrupt(format!(
                    "{what} has a cluster chain that loops"
                )));
            }
            if v >= end {
                return Ok(out);
            }
            if v == bad || v < 2 {
                return Err(Refusal::DirectoryCorrupt(format!(
                    "{what} has a damaged cluster chain"
                )));
            }
            c = u64::from(v);
        }
    }
}

/// A directory still to walk: its byte runs and the data-left kind it belongs to.
struct Pending {
    runs: Vec<(u64, u64)>,
    tag: Option<DataLeftKind>,
    root: bool,
}

pub(in crate::fs) fn read(vol: &Vol<'_>, head: &[u8], mode: Mode) -> Result<Option<FreeSpace>, FreeError> {
    let Some(g) = geometry(head) else {
        return Ok(None);
    };
    let mut checks = Checks::new(mode);
    let device_sector = vol.sector_bytes();
    if g.bps < device_sector || g.bps % device_sector != 0 {
        return Err(Refusal::SectorSize {
            fs: g.bps,
            device: device_sector,
        }
        .into());
    }
    if g.total_sectors * g.bps > vol.len() {
        return Err(Refusal::LargerThanPartition.into());
    }
    let by_count_fat32 = g.clusters >= 65_525;
    if (g.kind == FsKind::Fat32) != by_count_fat32 {
        return Err(Refusal::FatTypeAmbiguous.into());
    }
    if g.kind == FsKind::Fat32 && le16(head, 40) & 0x80 != 0 {
        return Err(Refusal::FatMirroringOff.into());
    }
    let entry_bits: u64 = match g.kind {
        FsKind::Fat12 => 12,
        FsKind::Fat16 => 16,
        _ => 32,
    };
    let needed = ((g.clusters + 2) * entry_bits).div_ceil(8);
    if g.fat_sectors * g.bps < needed {
        return Err(
            Refusal::MapIncomplete("the FAT is shorter than the cluster count needs".to_owned()).into(),
        );
    }
    if needed > MAX_FAT_BYTES {
        return Err(Refusal::MapIncomplete("the FAT is larger than 1 GiB".to_owned()).into());
    }
    let state = head[if g.kind == FsKind::Fat32 { 0x41 } else { 0x25 }];
    if state & 0x03 != 0 {
        checks.state(Refusal::Dirty(
            "the boot sector marks the volume as in use".to_owned(),
        ))?;
    }
    let fat = Fat {
        kind: g.kind,
        bytes: read_exact(vol, g.reserved * g.bps, needed, "the FAT")?,
    };
    let (clean_bit, error_bit, entry1) = match g.kind {
        FsKind::Fat16 => (0x8000u32, 0x4000u32, u32::from(le16(&fat.bytes, 2))),
        FsKind::Fat32 => (0x0800_0000, 0x0400_0000, le32(&fat.bytes, 4) & 0x0FFF_FFFF),
        _ => (0, 0, 0),
    };
    if entry1 & clean_bit != clean_bit || entry1 & error_bit != error_bit {
        checks.state(Refusal::Dirty(
            "the FAT marks the volume as not cleanly unmounted or as having had a disk error".to_owned(),
        ))?;
    }
    let mut alloc = Digest::default();
    alloc.add(0, &fat.bytes);
    // From entry 2 on every byte belongs to cluster entries; the copies must agree there.
    let first_byte = (2 * entry_bits / 8) as usize;
    for copy in 1..g.fats {
        let other = read_exact(
            vol,
            (g.reserved + copy * g.fat_sectors) * g.bps,
            needed,
            "a FAT copy",
        )?;
        alloc.add(copy, &other);
        let differing: Vec<usize> = (first_byte..needed as usize)
            .filter(|&i| other[i] != fat.bytes[i])
            .collect();
        if let (Some(&first), Some(&last)) = (differing.first(), differing.last()) {
            let to_cluster = |byte: usize| byte as u64 * 8 / entry_bits;
            checks.state(Refusal::FatCopiesDiffer {
                first: to_cluster(first),
                count: to_cluster(last) - to_cluster(first) + 1,
            })?;
        }
    }
    let mut map = VolumeMap::new(g.bps, g.cluster, g.data_start * g.bps, 2, g.clusters);
    for c in 2..g.clusters + 2 {
        if fat.entry(c) == 0 {
            map.set_free(c);
        }
    }
    map.alloc_digest = alloc.finish();

    let root = if g.kind == FsKind::Fat32 {
        let chain = fat.chain(&g, g.root_cluster, "the root directory")?;
        runs_of(&g, &chain)
    } else {
        vec![(
            (g.reserved + g.fats * g.fat_sectors) * g.bps,
            g.root_sectors * g.bps,
        )]
    };
    let mut walk = Walk {
        vol,
        g: &g,
        fat: &fat,
        checks,
        scrubs: ScrubList::default(),
        deleted: Vec::new(),
        records: 0,
        live: Digest::default(),
        data_left: Vec::new(),
        visited: HashSet::new(),
        deleted_visited: HashSet::new(),
        after_end_live: 0,
    };
    let mut pending = vec![Pending {
        runs: root,
        tag: None,
        root: true,
    }];
    while let Some(dir) = pending.pop() {
        walk.directory(dir, &mut pending)?;
    }
    if walk.after_end_live > 0 {
        walk.checks.warn(after_end_warning(walk.after_end_live));
    }
    map.live_digest = walk.live.finish();
    let label = g.label.clone();
    Ok(Some(FreeSpace {
        identity: VolumeIdentity {
            fs: g.kind,
            id: format!("{:04X}-{:04X}", g.serial >> 16, g.serial & 0xFFFF),
            label,
            cluster_bytes: g.cluster,
            clusters: g.clusters,
            bytes: g.total_sectors * g.bps,
        },
        map,
        deleted: walk.deleted,
        scrubs: walk.scrubs.into_sorted(),
        records: walk.records,
        records_skipped: 0,
        data_left: walk.data_left,
        warnings: walk.checks.warnings,
    }))
}

/// Byte runs of a chain of clusters, consecutive clusters merged.
fn runs_of(g: &Geometry, chain: &[u64]) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &c in chain {
        let offset = g.cluster_offset(c);
        match runs.last_mut() {
            Some((o, len)) if *o + *len == offset => *len += g.cluster,
            _ => runs.push((offset, g.cluster)),
        }
    }
    runs
}

struct Walk<'v, 'a> {
    vol: &'v Vol<'a>,
    g: &'v Geometry,
    fat: &'v Fat,
    checks: Checks,
    scrubs: ScrubList,
    deleted: Vec<DeletedFile>,
    records: u64,
    live: Digest,
    data_left: Vec<crate::fs::free::DataLeft>,
    visited: HashSet<u64>,
    /// First clusters of the deleted directories read so far.
    deleted_visited: HashSet<u64>,
    after_end_live: u64,
}

impl Walk<'_, '_> {
    fn directory(&mut self, dir: Pending, pending: &mut Vec<Pending>) -> Result<(), FreeError> {
        let total: u64 = dir.runs.iter().map(|r| r.1).sum();
        if total > MAX_DIR_BYTES + self.g.cluster {
            return Err(Refusal::DirectoryCorrupt("a directory is larger than FAT allows".to_owned()).into());
        }
        let mut ended = false;
        let mut long = LongName::default();
        let mut deleted_long: Vec<[u8; 32]> = Vec::new();
        for (run_offset, run_len) in dir.runs {
            let bytes = read_exact(self.vol, run_offset, run_len, "a directory")?;
            let bps = self.g.bps as usize;
            for (i, entry) in bytes.chunks_exact(32).enumerate() {
                let offset = run_offset + 32 * i as u64;
                let sector_start = i * 32 / bps * bps;
                let sector = &bytes[sector_start..sector_start + bps];
                let sector_offset = run_offset + sector_start as u64;
                let tail = entry[1..].iter().any(|&b| b != 0);
                if ended {
                    match entry[0] {
                        0x00 | 0xE5 => {
                            if tail {
                                self.scrubs.entry(false, sector_offset, sector, offset, false);
                            }
                        }
                        // Windows stops at the end marker; Linux reads on. Leave such entries alone and
                        // treat them as live.
                        _ => {
                            self.after_end_live += 1;
                            self.live_entry(entry, offset, &mut long, dir.root, dir.tag, pending)?;
                        }
                    }
                    continue;
                }
                match entry[0] {
                    0x00 => {
                        ended = true;
                        if tail {
                            self.scrubs.entry(false, sector_offset, sector, offset, false);
                        }
                    }
                    0xE5 => {
                        long = LongName::default();
                        if !tail {
                            // Cleared already: nothing of a file is left in the entry.
                            deleted_long.clear();
                            continue;
                        }
                        if entry[11] == ATTR_LONG_NAME {
                            if tail {
                                self.scrubs.entry(false, sector_offset, sector, offset, false);
                            }
                            let mut copy = [0u8; 32];
                            copy.copy_from_slice(entry);
                            deleted_long.push(copy);
                            continue;
                        }
                        let record = entry[11] & ATTR_VOLUME_ID == 0;
                        if tail {
                            self.scrubs.entry(false, sector_offset, sector, offset, record);
                        }
                        if record {
                            self.records += 1;
                            self.deleted_entry(entry, &deleted_long, 0)?;
                        }
                        deleted_long.clear();
                    }
                    _ => {
                        deleted_long.clear();
                        self.live_entry(entry, offset, &mut long, dir.root, dir.tag, pending)?;
                    }
                }
            }
        }
        Ok(())
    }

    /// A live entry: record it in the digest, follow its chain against the map, queue a directory.
    #[allow(clippy::too_many_arguments)]
    fn live_entry(
        &mut self,
        entry: &[u8],
        offset: u64,
        long: &mut LongName,
        root: bool,
        tag: Option<DataLeftKind>,
        pending: &mut Vec<Pending>,
    ) -> Result<(), FreeError> {
        self.live.add(offset, entry);
        let attr = entry[11];
        if attr & ATTR_LONG_NAME == ATTR_LONG_NAME {
            long.add(entry);
            return Ok(());
        }
        if entry[0] == b'.' {
            *long = LongName::default();
            return Ok(());
        }
        let name = long.take(entry);
        if attr & ATTR_VOLUME_ID != 0 {
            return Ok(());
        }
        let mut first = u64::from(le16(entry, 26));
        if self.g.kind == FsKind::Fat32 {
            first |= u64::from(le16(entry, 20)) << 16;
        }
        let size = u64::from(le32(entry, 28));
        if attr & ATTR_DIRECTORY != 0 {
            if first == 0 || !self.visited.insert(first) {
                return Ok(());
            }
            let chain = self.fat.chain(self.g, first, &format!("directory {name}"))?;
            let tag = tag.or_else(|| if root { data_left_root(&name) } else { None });
            pending.push(Pending {
                runs: runs_of(self.g, &chain),
                tag,
                root: false,
            });
            return Ok(());
        }
        if first == 0 {
            if size > 0 {
                self.checks
                    .warn(format!("{name} has a size but no clusters; it was left as it is"));
            }
            return Ok(());
        }
        self.fat.chain(self.g, first, &format!("file {name}"))?;
        if let Some(kind) = tag {
            add_data_left(&mut self.data_left, kind, 1, size);
        }
        Ok(())
    }

    /// A deleted short entry with the long-name entries that preceded it. A deleted directory's clusters
    /// are followed and the files listed in them are taken as deleted as well, `depth` levels down.
    fn deleted_entry(&mut self, entry: &[u8], long: &[[u8; 32]], depth: usize) -> Result<(), FreeError> {
        let mut first = u64::from(le16(entry, 26));
        if self.g.kind == FsKind::Fat32 {
            first |= u64::from(le16(entry, 20)) << 16;
        }
        let size = u64::from(le32(entry, 28));
        let directory = entry[11] & ATTR_DIRECTORY != 0;
        let changed = u64::from(le16(entry, 24)) << 16 | u64::from(le16(entry, 22));
        let name = deleted_name(entry, long);
        if !self.g.holds(first) {
            self.deleted
                .push(DeletedFile::new(name, size, changed, directory, Vec::new()));
            return Ok(());
        }
        if directory {
            // Deletion clears the chain and a directory records no size: recovery tools follow the
            // clusters after the first while they hold directory entries, and so does this.
            let clusters = if self.deleted_visited.insert(first) {
                self.deleted_directory(first)?
            } else {
                Vec::new()
            };
            let extents = if clusters.is_empty() {
                Vec::new()
            } else {
                vec![Extent {
                    offset: self.vol_offset(first),
                    len: clusters.len() as u64 * self.g.cluster,
                }]
            };
            self.deleted
                .push(DeletedFile::new(name, 0, changed, true, extents));
            if depth < MAX_DELETED_DEPTH {
                self.deleted_contents(&clusters.concat(), depth + 1)?;
            }
            return Ok(());
        }
        // Deletion clears the chain; recovery tools assume the file was contiguous, so that is where its
        // content most likely is.
        let clusters = size
            .div_ceil(self.g.cluster)
            .max(1)
            .min(self.g.clusters + 2 - first);
        let extents = vec![Extent {
            offset: self.vol_offset(first),
            len: clusters * self.g.cluster,
        }];
        self.deleted
            .push(DeletedFile::new(name, size, changed, false, extents));
        Ok(())
    }

    /// The clusters of the deleted directory that starts at `first`, as read: the first while it is free
    /// and begins with the directory's own `.` entry, then the next ones while they are free and hold
    /// directory entries.
    fn deleted_directory(&self, first: u64) -> Result<Vec<Vec<u8>>, FreeError> {
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut c = first;
        while out.len() < MAX_DELETED_DIR_CLUSTERS && self.g.holds(c) && self.fat.entry(c) == 0 {
            let Some(bytes) = self.vol.read(self.g.cluster_offset(c), self.g.cluster as usize)? else {
                break;
            };
            if !holds_entries(&bytes, out.is_empty()) {
                break;
            }
            out.push(bytes);
            c += 1;
        }
        Ok(out)
    }

    /// The files listed in the clusters of a deleted directory, taken as deleted files. Their entries
    /// lie in free clusters, which the overwrite covers, so they are no records to patch.
    fn deleted_contents(&mut self, bytes: &[u8], depth: usize) -> Result<(), FreeError> {
        let mut long: Vec<[u8; 32]> = Vec::new();
        for e in bytes.chunks_exact(32) {
            if e[0] == 0x00 {
                break;
            }
            if e[11] == ATTR_LONG_NAME {
                let mut copy = [0u8; 32];
                copy.copy_from_slice(e);
                long.push(copy);
                continue;
            }
            if e[0] != b'.' && e[11] & ATTR_VOLUME_ID == 0 {
                self.deleted_entry(e, &long, depth)?;
            }
            long.clear();
        }
        Ok(())
    }

    fn vol_offset(&self, cluster: u64) -> u64 {
        self.g.cluster_offset(cluster)
    }
}

/// True when a cluster looks like part of a directory: some entry in it, and every entry empty, a
/// long-name part, or with a plausible first byte and attribute; the first cluster of a directory
/// begins with its own `.` entry.
fn holds_entries(bytes: &[u8], first: bool) -> bool {
    if first && bytes.first() != Some(&b'.') {
        return false;
    }
    let mut any = false;
    for e in bytes.chunks_exact(32) {
        if e.iter().all(|&b| b == 0) {
            continue;
        }
        any = true;
        if e[11] == ATTR_LONG_NAME {
            continue;
        }
        if e[11] & 0xC0 != 0 || (e[0] != 0 && e[0] < 0x20 && e[0] != 0x05) {
            return false;
        }
    }
    any
}

/// The name of a deleted entry: the long name its long-name entries still hold (they precede it, last
/// part first), else the short name, its lost first character shown as `_` when it is marked deleted.
fn deleted_name(entry: &[u8], long: &[[u8; 32]]) -> String {
    if !long.is_empty() {
        let mut units: Vec<u16> = Vec::new();
        for part in long.iter().rev() {
            let chars = (1..11)
                .step_by(2)
                .chain((14..26).step_by(2))
                .chain((28..32).step_by(2));
            units.extend(chars.map(|off| le16(part, off)));
        }
        let units: Vec<u16> = units.into_iter().take_while(|&u| u != 0 && u != 0xFFFF).collect();
        if !units.is_empty() {
            return String::from_utf16_lossy(&units);
        }
    }
    let lead = if entry[0] == 0xE5 {
        "_".to_owned()
    } else {
        String::from_utf8_lossy(&entry[..1]).into_owned()
    };
    let base = String::from_utf8_lossy(&entry[1..8]).trim_end().to_owned();
    let ext = String::from_utf8_lossy(&entry[8..11]).trim_end().to_owned();
    if ext.is_empty() {
        format!("{lead}{base}")
    } else {
        format!("{lead}{base}.{ext}")
    }
}
