//! Free-space analysis of an exFAT volume: the allocation bitmap and the FAT, every live entry set's
//! clusters checked against them, and the deleted entry sets with the clusters their files occupied.

use super::{
    geometry, Geometry, BAD_CLUSTER, END_OF_CHAIN, ENTRY_BITMAP, ENTRY_FILE, ENTRY_LABEL, ENTRY_NAME,
    ENTRY_STREAM, ENTRY_UPCASE, FILE_ATTR_DIRECTORY, STREAM_NO_FAT_CHAIN,
};
use crate::fs::free::{
    add_data_left, after_end_warning, data_left_root, read_exact, Checks, DataLeft, DataLeftKind,
    DeletedFile, Digest, FreeError, FreeSpace, Mode, Refusal, ScrubList, VolumeIdentity, VolumeMap,
};
use crate::fs::{le16, le32, le64, Extent, FsKind, Vol};
use std::collections::HashSet;

/// An exFAT directory holds at most 256 MiB of entries.
const MAX_DIR_BYTES: u64 = 256 << 20;
/// Deepest level of deleted directories inside deleted directories that is read.
const MAX_DELETED_DEPTH: usize = 8;
/// Largest FAT read into memory.
const MAX_FAT_BYTES: u64 = 1 << 30;
const ENTRY_DELETED_FILE: u8 = ENTRY_FILE & 0x7F;
const ENTRY_DELETED_STREAM: u8 = ENTRY_STREAM & 0x7F;
const ENTRY_DELETED_NAME: u8 = ENTRY_NAME & 0x7F;
/// The vendor allocation secondary entry, which owns clusters.
const ENTRY_VENDOR_ALLOCATION: u8 = 0xE1;
const VOLUME_DIRTY: u16 = 0x0002;
const MEDIA_FAILURE: u16 = 0x0004;

struct Tables {
    fat: Vec<u8>,
    bitmap: Vec<u8>,
}

impl Tables {
    fn fat_entry(&self, cluster: u64) -> u32 {
        le32(&self.fat, cluster as usize * 4)
    }

    fn allocated(&self, g: &Geometry, cluster: u64) -> bool {
        let i = (cluster - 2) as usize;
        g.holds(cluster) && self.bitmap.get(i / 8).is_some_and(|b| b & (1 << (i % 8)) != 0)
    }

    /// The clusters of a stream of `length` bytes from `first`, contiguous or through the FAT, each
    /// checked to be allocated.
    fn clusters(
        &self,
        g: &Geometry,
        first: u64,
        length: u64,
        contiguous: bool,
        what: &str,
    ) -> Result<Vec<u64>, Refusal> {
        let count = length.div_ceil(g.cluster);
        let mut out = Vec::with_capacity(count.min(1 << 20) as usize);
        let mut c = first;
        for i in 0..count {
            if !g.holds(c) {
                return Err(Refusal::DirectoryCorrupt(format!(
                    "{what} reaches past the cluster heap"
                )));
            }
            if !self.allocated(g, c) {
                return Err(Refusal::LiveClusterFree {
                    what: what.to_owned(),
                    cluster: c,
                });
            }
            out.push(c);
            if i + 1 == count {
                break;
            }
            c = if contiguous {
                c + 1
            } else {
                match self.fat_entry(c) {
                    END_OF_CHAIN | BAD_CLUSTER | 0 | 1 => {
                        return Err(Refusal::DirectoryCorrupt(format!(
                            "{what}'s cluster chain is shorter than its length"
                        )))
                    }
                    n => u64::from(n),
                }
            };
        }
        Ok(out)
    }
}

fn runs_of(g: &Geometry, clusters: &[u64]) -> Vec<(u64, u64)> {
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for &c in clusters {
        let offset = g.cluster_offset(c);
        match runs.last_mut() {
            Some((o, len)) if *o + *len == offset => *len += g.cluster,
            _ => runs.push((offset, g.cluster)),
        }
    }
    runs
}

pub(in crate::fs) fn read(vol: &Vol<'_>, head: &[u8], mode: Mode) -> Result<Option<FreeSpace>, FreeError> {
    let Some(g) = geometry(head) else {
        return Ok(None);
    };
    let mut checks = Checks::new(mode);
    if g.fats != 1 {
        return Err(Refusal::TexFat.into());
    }
    let device_sector = vol.sector_bytes();
    if g.bps < device_sector || g.bps % device_sector != 0 {
        return Err(Refusal::SectorSize {
            fs: g.bps,
            device: device_sector,
        }
        .into());
    }
    if g.volume_sectors * g.bps > vol.len() {
        return Err(Refusal::LargerThanPartition.into());
    }
    let flags = le16(head, 106);
    if flags & VOLUME_DIRTY != 0 {
        checks.state(Refusal::Dirty("the volume flags mark it as in use".to_owned()))?;
    }
    if flags & MEDIA_FAILURE != 0 {
        checks.state(Refusal::Dirty(
            "the volume flags record a media failure".to_owned(),
        ))?;
    }
    let fat_bytes = (g.cluster_count + 2) * 4;
    if g.fat_length * g.bps < fat_bytes {
        return Err(
            Refusal::MapIncomplete("the FAT is shorter than the cluster count needs".to_owned()).into(),
        );
    }
    if fat_bytes > MAX_FAT_BYTES {
        return Err(Refusal::MapIncomplete("the FAT is larger than 1 GiB".to_owned()).into());
    }
    let fat = read_exact(vol, g.fat_offset * g.bps, fat_bytes, "the FAT")?;
    let mut tables = Tables {
        fat,
        bitmap: Vec::new(),
    };
    // The root directory is always a FAT chain; the bitmap entry in it says where the bitmap is.
    let mut root_clusters = Vec::new();
    {
        let mut c = g.root_cluster;
        while g.holds(c) && (root_clusters.len() as u64) <= g.cluster_count {
            root_clusters.push(c);
            match tables.fat_entry(c) {
                END_OF_CHAIN => break,
                BAD_CLUSTER | 0 | 1 => {
                    return Err(
                        Refusal::DirectoryCorrupt("the root directory chain is damaged".to_owned()).into(),
                    )
                }
                n => c = u64::from(n),
            }
        }
    }
    let root_runs = runs_of(&g, &root_clusters);
    let mut root_bytes = Vec::new();
    for &(offset, len) in &root_runs {
        root_bytes.extend(read_exact(vol, offset, len, "the root directory")?);
    }
    let bitmap_entry = root_bytes
        .chunks_exact(32)
        .take_while(|e| e[0] != 0)
        .find(|e| e[0] == ENTRY_BITMAP)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Refusal::MapIncomplete("the root directory names no allocation bitmap".to_owned()))?;
    let bitmap_first = u64::from(le32(&bitmap_entry, 20));
    let bitmap_len = le64(&bitmap_entry, 24);
    if bitmap_len < g.cluster_count.div_ceil(8) {
        return Err(Refusal::MapIncomplete(
            "the allocation bitmap is shorter than the cluster count".to_owned(),
        )
        .into());
    }
    // The bitmap's own clusters: a FAT chain, or contiguous where the FAT holds no chain for it.
    let bitmap_clusters = {
        let count = bitmap_len.div_ceil(g.cluster);
        let mut out = Vec::new();
        let mut c = bitmap_first;
        for _ in 0..count {
            if !g.holds(c) {
                return Err(
                    Refusal::MapIncomplete("the allocation bitmap lies outside the heap".to_owned()).into(),
                );
            }
            out.push(c);
            c = match tables.fat_entry(c) {
                0 => c + 1,
                END_OF_CHAIN => c + 1,
                n => u64::from(n),
            };
        }
        out
    };
    let mut bitmap = Vec::new();
    for (offset, len) in runs_of(&g, &bitmap_clusters) {
        bitmap.extend(read_exact(vol, offset, len, "the allocation bitmap")?);
    }
    bitmap.truncate(bitmap_len as usize);
    tables.bitmap = bitmap;
    let mut map = VolumeMap::new(g.bps, g.cluster, g.heap_offset * g.bps, 2, g.cluster_count);
    for c in 2..g.cluster_count + 2 {
        if !tables.allocated(&g, c) && tables.fat_entry(c) != BAD_CLUSTER {
            map.set_free(c);
        }
    }
    let mut alloc = Digest::default();
    alloc.add(0, &tables.fat);
    alloc.add(1, &tables.bitmap);
    map.alloc_digest = alloc.finish();
    for &c in bitmap_clusters.iter().chain(&root_clusters) {
        if !tables.allocated(&g, c) {
            return Err(Refusal::LiveClusterFree {
                what: "the allocation bitmap or the root directory".to_owned(),
                cluster: c,
            }
            .into());
        }
    }

    let mut walk = Walk {
        vol,
        g: &g,
        tables: &tables,
        checks,
        scrubs: ScrubList::default(),
        deleted: Vec::new(),
        records: 0,
        live: Digest::default(),
        data_left: Vec::new(),
        visited: HashSet::new(),
        deleted_visited: HashSet::new(),
        after_end: 0,
    };
    let mut pending = vec![(root_runs, None, true)];
    while let Some((runs, tag, root)) = pending.pop() {
        walk.directory(&runs, tag, root, &mut pending)?;
    }
    if walk.after_end > 0 {
        walk.checks.warn(after_end_warning(walk.after_end));
    }
    map.live_digest = walk.live.finish();
    Ok(Some(FreeSpace {
        identity: VolumeIdentity {
            fs: FsKind::ExFat,
            id: format!("{:04X}-{:04X}", g.serial >> 16, g.serial & 0xFFFF),
            label: label_of(&root_bytes),
            cluster_bytes: g.cluster,
            clusters: g.cluster_count,
            bytes: g.volume_sectors * g.bps,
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

fn label_of(root: &[u8]) -> String {
    root.chunks_exact(32)
        .take_while(|e| e[0] != 0)
        .find(|e| e[0] == 0x83)
        .map(|e| crate::fs::utf16_text(e, 2, usize::from(e[1]).min(11)))
        .unwrap_or_default()
}

type PendingDir = (Vec<(u64, u64)>, Option<DataLeftKind>, bool);

struct Walk<'v, 'a> {
    vol: &'v Vol<'a>,
    g: &'v Geometry,
    tables: &'v Tables,
    checks: Checks,
    scrubs: ScrubList,
    deleted: Vec<DeletedFile>,
    records: u64,
    live: Digest,
    data_left: Vec<DataLeft>,
    visited: HashSet<u64>,
    /// First clusters of the deleted directories read so far.
    deleted_visited: HashSet<u64>,
    after_end: u64,
}

/// A deleted entry set being collected: its file entry, then its stream and name entries.
struct DeletedSet {
    changed: u64,
    directory: bool,
    stream: Option<(u64, u64, bool, usize)>,
    units: Vec<u16>,
}

impl Walk<'_, '_> {
    fn directory(
        &mut self,
        runs: &[(u64, u64)],
        tag: Option<DataLeftKind>,
        root: bool,
        pending: &mut Vec<PendingDir>,
    ) -> Result<(), FreeError> {
        let total: u64 = runs.iter().map(|r| r.1).sum();
        if total > MAX_DIR_BYTES + self.g.cluster {
            return Err(
                Refusal::DirectoryCorrupt("a directory is larger than exFAT allows".to_owned()).into(),
            );
        }
        let mut entries: Vec<(u64, [u8; 32])> = Vec::with_capacity((total / 32) as usize);
        let mut sectors: Vec<(u64, Vec<u8>)> = Vec::new();
        for &(offset, len) in runs {
            let bytes = read_exact(self.vol, offset, len, "a directory")?;
            for (i, e) in bytes.chunks_exact(32).enumerate() {
                let mut copy = [0u8; 32];
                copy.copy_from_slice(e);
                entries.push((offset + 32 * i as u64, copy));
            }
            let bps = self.g.bps as usize;
            for (i, s) in bytes.chunks_exact(bps).enumerate() {
                sectors.push((offset + (i * bps) as u64, s.to_vec()));
            }
        }
        let sector_of = |offset: u64| -> (u64, &[u8]) {
            let i = sectors.partition_point(|(o, _)| *o <= offset) - 1;
            (sectors[i].0, sectors[i].1.as_slice())
        };
        let mut ended = false;
        let mut i = 0;
        let mut deleted: Option<DeletedSet> = None;
        while i < entries.len() {
            let (offset, e) = entries[i];
            let kind = e[0];
            let tail = e[1..].iter().any(|&b| b != 0);
            if ended {
                if kind == 0 {
                    if tail {
                        let (s, bytes) = sector_of(offset);
                        self.scrubs.entry(true, s, bytes, offset, false);
                    }
                } else {
                    self.after_end += 1;
                }
                i += 1;
                continue;
            }
            if kind == 0 {
                self.finish_deleted(deleted.take(), 0)?;
                ended = true;
                if tail {
                    let (s, bytes) = sector_of(offset);
                    self.scrubs.entry(true, s, bytes, offset, false);
                }
                i += 1;
                continue;
            }
            if kind & 0x80 == 0 {
                if !tail {
                    // Cleared already: only the entry type is left.
                    i += 1;
                    continue;
                }
                // An unused entry: the remains of a deleted entry set.
                let primary = kind == ENTRY_DELETED_FILE;
                if tail {
                    let (s, bytes) = sector_of(offset);
                    self.scrubs.entry(true, s, bytes, offset, primary);
                }
                match kind {
                    ENTRY_DELETED_FILE => {
                        self.finish_deleted(deleted.take(), 0)?;
                        self.records += 1;
                        deleted = Some(DeletedSet {
                            changed: u64::from(le32(&e, 12)),
                            directory: le16(&e, 4) & FILE_ATTR_DIRECTORY != 0,
                            stream: None,
                            units: Vec::new(),
                        });
                    }
                    ENTRY_DELETED_STREAM => {
                        if let Some(d) = deleted.as_mut() {
                            d.stream = Some((
                                u64::from(le32(&e, 20)),
                                le64(&e, 24),
                                e[1] & STREAM_NO_FAT_CHAIN != 0,
                                usize::from(e[3]),
                            ));
                        }
                    }
                    ENTRY_DELETED_NAME => {
                        if let Some(d) = deleted.as_mut() {
                            d.units.extend((0..15).map(|k| le16(&e, 2 + 2 * k)));
                        }
                    }
                    _ => {}
                }
                i += 1;
                continue;
            }
            self.finish_deleted(deleted.take(), 0)?;
            // An entry in use: a primary entry with its secondaries. The bitmap, up-case table and label
            // entries have no secondary count; every other primary entry keeps it in byte 1.
            let secondaries = if matches!(kind, ENTRY_BITMAP | ENTRY_UPCASE | ENTRY_LABEL) {
                0
            } else {
                usize::from(e[1])
            };
            if kind & 0x40 != 0 {
                // A secondary entry without its primary.
                return Err(
                    Refusal::DirectoryCorrupt("a secondary entry has no primary entry".to_owned()).into(),
                );
            }
            if i + secondaries >= entries.len() {
                return Err(Refusal::DirectoryCorrupt(
                    "an entry set runs past the end of its directory".to_owned(),
                )
                .into());
            }
            let set = &entries[i..=i + secondaries];
            for (o, s) in set {
                if s[0] & 0x80 == 0 {
                    return Err(Refusal::DirectoryCorrupt(
                        "an unused entry lies inside an entry set in use".to_owned(),
                    )
                    .into());
                }
                self.live.add(*o, s);
            }
            match kind {
                ENTRY_FILE => self.live_file(set, root, tag, pending)?,
                ENTRY_UPCASE | ENTRY_BITMAP => {
                    let what = if kind == ENTRY_BITMAP {
                        "the allocation bitmap"
                    } else {
                        "the up-case table"
                    };
                    let first = u64::from(le32(&e, 20));
                    let length = le64(&e, 24);
                    if kind == ENTRY_UPCASE && length > 0 {
                        // The up-case table is contiguous where the FAT holds no chain for it.
                        let contiguous = self.tables.fat_entry(first) == 0;
                        self.tables.clusters(self.g, first, length, contiguous, what)?;
                    }
                }
                _ => {}
            }
            i += secondaries + 1;
        }
        self.finish_deleted(deleted.take(), 0)?;
        Ok(())
    }

    /// A live file or directory entry set: check its clusters, queue a directory.
    fn live_file(
        &mut self,
        set: &[(u64, [u8; 32])],
        root: bool,
        tag: Option<DataLeftKind>,
        pending: &mut Vec<PendingDir>,
    ) -> Result<(), FreeError> {
        let attrs = le16(&set[0].1, 4);
        let mut units: Vec<u16> = Vec::new();
        let mut stream: Option<&[u8; 32]> = None;
        for (_, s) in &set[1..] {
            match s[0] {
                ENTRY_STREAM => stream = Some(s),
                ENTRY_NAME => units.extend((0..15).map(|k| le16(s, 2 + 2 * k))),
                ENTRY_VENDOR_ALLOCATION => {
                    let first = u64::from(le32(s, 20));
                    let length = le64(s, 24);
                    if length > 0 {
                        let contiguous = s[1] & STREAM_NO_FAT_CHAIN != 0;
                        self.tables
                            .clusters(self.g, first, length, contiguous, "a vendor allocation")?;
                    }
                }
                _ => {}
            }
        }
        let Some(stream) = stream else {
            return Err(Refusal::DirectoryCorrupt("a file entry set has no stream entry".to_owned()).into());
        };
        units.truncate(usize::from(stream[3]));
        let name = String::from_utf16_lossy(&units);
        let first = u64::from(le32(stream, 20));
        let length = le64(stream, 24);
        let contiguous = stream[1] & STREAM_NO_FAT_CHAIN != 0;
        let what = if attrs & FILE_ATTR_DIRECTORY != 0 {
            format!("directory {name}")
        } else {
            format!("file {name}")
        };
        if length == 0 || first == 0 {
            return Ok(());
        }
        let clusters = self.tables.clusters(self.g, first, length, contiguous, &what)?;
        if attrs & FILE_ATTR_DIRECTORY != 0 {
            if self.visited.insert(first) {
                let tag = tag.or_else(|| if root { data_left_root(&name) } else { None });
                pending.push((runs_of(self.g, &clusters), tag, false));
            }
        } else if let Some(kind) = tag {
            add_data_left(&mut self.data_left, kind, 1, length);
        }
        Ok(())
    }

    /// A deleted entry set, complete. The free clusters of a deleted directory are read and the entry
    /// sets in them taken as deleted files as well, `depth` levels down.
    fn finish_deleted(&mut self, set: Option<DeletedSet>, depth: usize) -> Result<(), FreeError> {
        let Some(mut d) = set else {
            return Ok(());
        };
        let (first, length, contiguous, name_len) = d.stream.unwrap_or((0, 0, false, 0));
        d.units.truncate(name_len);
        let name = String::from_utf16_lossy(&d.units);
        let extents = if self.g.holds(first) && length > 0 {
            // A contiguous file is known whole; a fragmented one only by its first cluster, and recovery
            // tools assume the rest followed it.
            let clusters = if contiguous || !d.directory {
                length.div_ceil(self.g.cluster)
            } else {
                1
            }
            .min(self.g.cluster_count + 2 - first);
            vec![Extent {
                offset: self.g.cluster_offset(first),
                len: clusters * self.g.cluster,
            }]
        } else {
            Vec::new()
        };
        let mut contents = None;
        if let (true, Some(e)) = (d.directory && depth < MAX_DELETED_DEPTH, extents.first()) {
            // The clusters from the first one on that are still free hold the directory's entries.
            let free = (0..e.len / self.g.cluster)
                .take_while(|&i| !self.tables.allocated(self.g, first + i))
                .count() as u64;
            if free > 0 && self.deleted_visited.insert(first) {
                contents = self.vol.read(e.offset, (free * self.g.cluster) as usize)?;
            }
        }
        self.deleted
            .push(DeletedFile::new(name, length, d.changed, d.directory, extents));
        if let Some(bytes) = contents {
            self.deleted_contents(&bytes, depth + 1)?;
        }
        Ok(())
    }

    /// The entry sets in the clusters of a deleted directory, deleted or not, taken as deleted files.
    /// They lie in free clusters, which the overwrite covers, so they are no records to patch.
    fn deleted_contents(&mut self, bytes: &[u8], depth: usize) -> Result<(), FreeError> {
        let mut set: Option<DeletedSet> = None;
        for e in bytes.chunks_exact(32) {
            if e[0] == 0 {
                break;
            }
            match e[0] & 0x7F {
                // A file entry has 2 to 18 secondary entries; anything else is not one.
                ENTRY_DELETED_FILE if (2..=18).contains(&e[1]) => {
                    self.finish_deleted(set.take(), depth)?;
                    set = Some(DeletedSet {
                        changed: u64::from(le32(e, 12)),
                        directory: le16(e, 4) & FILE_ATTR_DIRECTORY != 0,
                        stream: None,
                        units: Vec::new(),
                    });
                }
                ENTRY_DELETED_STREAM => {
                    if let Some(d) = set.as_mut() {
                        d.stream = Some((
                            u64::from(le32(e, 20)),
                            le64(e, 24),
                            e[1] & STREAM_NO_FAT_CHAIN != 0,
                            usize::from(e[3]),
                        ));
                    }
                }
                ENTRY_DELETED_NAME => {
                    if let Some(d) = set.as_mut() {
                        d.units.extend((0..15).map(|k| le16(e, 2 + 2 * k)));
                    }
                }
                _ => self.finish_deleted(set.take(), depth)?,
            }
        }
        self.finish_deleted(set.take(), depth)
    }
}
