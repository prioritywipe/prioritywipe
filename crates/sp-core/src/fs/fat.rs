//! FAT12, FAT16 and FAT32: the reserved area (boot sector, FSInfo and backup boot sector), every copy
//! of the file allocation table, and the root directory (fixed on FAT12/16, a cluster chain on FAT32).
//! Then the directory tree is walked for the file heads: the first contiguous run of clusters of every
//! file, found through the first FAT.

use super::{le16, le32, padded_text, Filesystem, FsError, FsKind, RegionKind, Runs, Scan, Vol, Window};
use std::collections::HashSet;

pub(super) mod free;

/// Longest root-directory chain followed on FAT32.
const MAX_ROOT_CLUSTERS: u64 = 4096;
/// Longest cluster chain of a subdirectory that is followed.
const MAX_DIR_CLUSTERS: u64 = 65536;
/// Most bytes of one directory read for its entries.
const MAX_DIR_BYTES: u64 = 64 * 1024 * 1024;
/// Most directories walked for file heads.
const MAX_DIRECTORIES: usize = 1 << 20;
/// Bytes of a directory read per device access.
const DIR_CHUNK: u64 = 1 << 20;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIRECTORY: u8 = 0x10;
const ATTR_LONG_NAME: u8 = 0x0F;

struct Geometry {
    kind: FsKind,
    bps: u64,
    cluster: u64,
    reserved: u64,
    fats: u64,
    fat_sectors: u64,
    root_sectors: u64,
    data_start: u64,
    total_sectors: u64,
    clusters: u64,
    root_cluster: u64,
    serial: u32,
    label: String,
}

fn geometry(b: &[u8]) -> Option<Geometry> {
    if b.len() < 512 || !matches!(b[0], 0xEB | 0xE9) || le16(b, 510) != 0xAA55 {
        return None;
    }
    let bps = u64::from(le16(b, 11));
    let spc = u64::from(b[13]);
    let reserved = u64::from(le16(b, 14));
    let fats = u64::from(b[16]);
    let root_entries = u64::from(le16(b, 17));
    let total_sectors = match le16(b, 19) {
        0 => u64::from(le32(b, 32)),
        n => u64::from(n),
    };
    let fat16_sectors = u64::from(le16(b, 22));
    let fat_sectors = if fat16_sectors != 0 {
        fat16_sectors
    } else {
        u64::from(le32(b, 36))
    };
    let ok = matches!(bps, 512 | 1024 | 2048 | 4096)
        && spc.is_power_of_two()
        && spc <= 128
        && reserved > 0
        && (1..=2).contains(&fats)
        && b[21] >= 0xF0
        && total_sectors > 0
        && fat_sectors > 0;
    if !ok {
        return None;
    }
    let root_sectors = (root_entries * 32).div_ceil(bps);
    let data_start = reserved + fats * fat_sectors + root_sectors;
    if data_start >= total_sectors {
        return None;
    }
    let clusters = (total_sectors - data_start) / spc;
    let fat32 = fat16_sectors == 0;
    let kind = if fat32 {
        FsKind::Fat32
    } else if clusters < 4085 {
        FsKind::Fat12
    } else {
        FsKind::Fat16
    };
    if !fat32 && root_entries == 0 {
        return None;
    }
    let (serial, label) = if fat32 {
        (le32(b, 67), padded_text(&b[71..82]))
    } else {
        (le32(b, 39), padded_text(&b[43..54]))
    };
    let label = if label == "NO NAME" { String::new() } else { label };
    Some(Geometry {
        kind,
        bps,
        cluster: bps * spc,
        reserved,
        fats,
        fat_sectors,
        root_sectors,
        data_start,
        total_sectors,
        clusters,
        root_cluster: if fat32 { u64::from(le32(b, 44)) } else { 0 },
        serial,
        label,
    })
}

pub(super) fn probe(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let Some(g) = geometry(head) else {
        return Ok(None);
    };
    let fs = Filesystem {
        kind: g.kind,
        label: g.label.clone(),
        id: format!("{:04X}-{:04X}", g.serial >> 16, g.serial & 0xFFFF),
        block_bytes: g.cluster as u32,
        size_bytes: g.total_sectors * g.bps,
    };
    let reserved_detail = match g.kind {
        FsKind::Fat32 => "boot sector, FSInfo and backup boot sector",
        _ if g.reserved > 1 => "reserved sectors",
        _ => "",
    };
    vol.region(
        out,
        RegionKind::BootSector,
        reserved_detail,
        0,
        g.reserved * g.bps,
    );
    for i in 0..g.fats {
        let detail = if g.fats > 1 {
            format!("copy {} of {}", i + 1, g.fats)
        } else {
            String::new()
        };
        vol.region(
            out,
            RegionKind::Fat,
            detail,
            (g.reserved + i * g.fat_sectors) * g.bps,
            g.fat_sectors * g.bps,
        );
    }
    if g.kind == FsKind::Fat32 {
        let runs = root_chain(vol, out, &g)?;
        let n = runs.len();
        for (i, (offset, len)) in runs.into_iter().enumerate() {
            let detail = if n > 1 {
                format!("run {} of {n}", i + 1)
            } else {
                String::new()
            };
            vol.region(out, RegionKind::RootDirectory, detail, offset, len);
        }
    } else {
        vol.region(
            out,
            RegionKind::RootDirectory,
            "",
            (g.reserved + g.fats * g.fat_sectors) * g.bps,
            g.root_sectors * g.bps,
        );
    }
    collect_file_heads(vol, out, &g)?;
    Ok(Some(fs))
}

impl Geometry {
    /// Byte offset of `cluster` (2 or more) within the volume.
    fn cluster_offset(&self, cluster: u64) -> u64 {
        self.data_start * self.bps + (cluster - 2) * self.cluster
    }

    /// Whether `cluster` lies in the data area.
    fn holds(&self, cluster: u64) -> bool {
        (2..self.clusters + 2).contains(&cluster)
    }
}

/// The first FAT, read through a cached window.
struct Table<'v, 'a> {
    window: Window<'v, 'a>,
    kind: FsKind,
    base: u64,
    bytes: u64,
}

impl<'v, 'a> Table<'v, 'a> {
    fn new(vol: &'v Vol<'a>, g: &Geometry) -> Self {
        Self {
            window: Window::new(vol),
            kind: g.kind,
            base: g.reserved * g.bps,
            bytes: g.fat_sectors * g.bps,
        }
    }

    /// The next cluster in the chain of `cluster`, or `None` when the chain ends there: a free, bad or
    /// end-of-chain entry, or an entry that cannot be read.
    fn next(&mut self, cluster: u64) -> Result<Option<u64>, FsError> {
        let (offset, len, last) = match self.kind {
            FsKind::Fat12 => (cluster * 3 / 2, 2, 0xFF7),
            FsKind::Fat16 => (cluster * 2, 2, 0xFFF7),
            _ => (cluster * 4, 4, 0x0FFF_FFF7),
        };
        if offset + len > self.bytes {
            return Ok(None);
        }
        let Some(b) = self.window.read(self.base + offset, len as usize)? else {
            return Ok(None);
        };
        let raw = match self.kind {
            FsKind::Fat12 if cluster & 1 == 1 => u64::from(le16(b, 0)) >> 4,
            FsKind::Fat12 => u64::from(le16(b, 0)) & 0xFFF,
            FsKind::Fat16 => u64::from(le16(b, 0)),
            _ => u64::from(le32(b, 0) & 0x0FFF_FFFF),
        };
        Ok((raw >= 2 && raw < last).then_some(raw))
    }
}

/// A directory to walk: the fixed root directory of FAT12/16, or a cluster chain.
enum Dir {
    Fixed(u64, u64),
    Chain(u64),
}

/// Byte runs of the chain that starts at `first`, at most `max_clusters` long.
fn chain_runs(
    table: &mut Table<'_, '_>,
    g: &Geometry,
    first: u64,
    max_clusters: u64,
) -> Result<Vec<(u64, u64)>, FsError> {
    let mut runs = Runs::default();
    let mut cluster = first;
    let mut steps = 0u64;
    while g.holds(cluster) && steps < max_clusters {
        steps += 1;
        runs.push(g.cluster_offset(cluster), g.cluster);
        match table.next(cluster)? {
            Some(next) => cluster = next,
            None => break,
        }
    }
    Ok(runs.into_vec())
}

/// Length in clusters of the contiguous run that starts at `first`, at most `max_clusters`.
fn first_run(table: &mut Table<'_, '_>, g: &Geometry, first: u64, max_clusters: u64) -> Result<u64, FsError> {
    let mut count = 1u64;
    let mut cluster = first;
    while count < max_clusters {
        match table.next(cluster)? {
            Some(next) if next == cluster + 1 && g.holds(next) => {
                count += 1;
                cluster = next;
            }
            _ => break,
        }
    }
    Ok(count)
}

/// Walk the directory tree from the root and record the first contiguous run of every file. Deleted
/// entries, long-name entries, the volume label and the `.` and `..` entries are skipped.
fn collect_file_heads(vol: &Vol<'_>, out: &mut Scan, g: &Geometry) -> Result<(), FsError> {
    let mut table = Table::new(vol, g);
    let root = if g.kind == FsKind::Fat32 {
        Dir::Chain(g.root_cluster)
    } else {
        Dir::Fixed(
            (g.reserved + g.fats * g.fat_sectors) * g.bps,
            g.root_sectors * g.bps,
        )
    };
    // Each directory with its path when the scan keeps names (empty otherwise).
    let mut pending = vec![(root, String::new())];
    let mut visited: HashSet<u64> = HashSet::new();
    let mut directories = 0usize;
    let mut outside = 0u64;
    let mut cut = false;
    while let Some((dir, path)) = pending.pop() {
        if directories >= MAX_DIRECTORIES {
            cut = true;
            break;
        }
        directories += 1;
        let runs = match dir {
            Dir::Fixed(offset, len) => vec![(offset, len)],
            Dir::Chain(first) => chain_runs(&mut table, g, first, MAX_DIR_CLUSTERS)?,
        };
        // The root directory is a region of its own already; every subdirectory's clusters hold file
        // names and are metadata too.
        if directories > 1 {
            super::regions_from_runs(vol, out, RegionKind::Directory, "", &runs);
        }
        let mut read = 0u64;
        let mut long = LongName::default();
        'dir: for (offset, len) in runs {
            let mut pos = 0u64;
            while pos < len {
                let take = (len - pos).min(DIR_CHUNK).min(MAX_DIR_BYTES - read);
                if take == 0 {
                    break 'dir;
                }
                let Some(block) = vol.read(offset + pos, take as usize)? else {
                    break 'dir;
                };
                for entry in block.chunks_exact(32) {
                    match entry[0] {
                        0 => break 'dir,
                        0xE5 | b'.' => {
                            long = LongName::default();
                            continue;
                        }
                        _ => {}
                    }
                    let attr = entry[11];
                    if attr & ATTR_LONG_NAME == ATTR_LONG_NAME {
                        long.add(entry);
                        continue;
                    }
                    let name = long.take(entry);
                    if attr & ATTR_VOLUME_ID != 0 {
                        continue;
                    }
                    let mut cluster = u64::from(le16(entry, 26));
                    if g.kind == FsKind::Fat32 {
                        cluster |= u64::from(le16(entry, 20)) << 16;
                    }
                    if attr & ATTR_DIRECTORY != 0 {
                        if g.holds(cluster) && visited.insert(cluster) {
                            let sub = if out.names() {
                                format!("{path}/{name}")
                            } else {
                                String::new()
                            };
                            pending.push((Dir::Chain(cluster), sub));
                        }
                        continue;
                    }
                    let size = u64::from(le32(entry, 28));
                    if size == 0 || cluster < 2 {
                        continue;
                    }
                    if !g.holds(cluster) {
                        outside += 1;
                        continue;
                    }
                    let needed = size.div_ceil(g.cluster);
                    let run = first_run(&mut table, g, cluster, needed)?;
                    let len = run.min(needed).saturating_mul(g.cluster);
                    let at = out.heads();
                    if !vol.file_head(out, g.cluster_offset(cluster), len, size, &name) {
                        outside += 1;
                    }
                    out.place(at, &path);
                }
                pos += take;
                read += take;
            }
        }
    }
    if cut {
        vol.warn(
            out,
            format!("more than {MAX_DIRECTORIES} directories; the file heads of the rest are not located"),
        );
    }
    if outside > 0 {
        let what = if outside == 1 {
            "1 directory entry points past the end of the volume; its file head is skipped".to_owned()
        } else {
            format!(
                "{outside} directory entries point past the end of the volume; their file heads are skipped"
            )
        };
        vol.warn(out, what);
    }
    Ok(())
}

/// Byte runs of the FAT32 root directory, followed through the first FAT.
fn root_chain(vol: &Vol<'_>, out: &mut Scan, g: &Geometry) -> Result<Vec<(u64, u64)>, FsError> {
    let fat_base = g.reserved * g.bps;
    let mut runs = Runs::default();
    let mut cluster = g.root_cluster;
    let mut cached: Option<(u64, Vec<u8>)> = None;
    let mut steps = 0u64;
    while (2..g.clusters + 2).contains(&cluster) {
        if steps >= MAX_ROOT_CLUSTERS {
            vol.warn(
                out,
                "the root directory chain is unusually long; it is cut after 4096 clusters",
            );
            break;
        }
        steps += 1;
        runs.push((g.data_start * g.bps) + (cluster - 2) * g.cluster, g.cluster);
        let entry_offset = fat_base + cluster * 4;
        let sector_offset = entry_offset / g.bps * g.bps;
        if cached.as_ref().map_or(true, |(o, _)| *o != sector_offset) {
            let Some(buf) = vol.read(sector_offset, g.bps as usize)? else {
                vol.warn(
                    out,
                    "the FAT lies past the end of the volume; the root directory chain is cut",
                );
                break;
            };
            cached = Some((sector_offset, buf));
        }
        let Some((_, buf)) = &cached else { break };
        let next = le32(buf, (entry_offset - sector_offset) as usize) & 0x0FFF_FFFF;
        cluster = u64::from(next);
    }
    Ok(runs.into_vec())
}

/// The long file name being collected from the LFN entries that precede a short entry.
#[derive(Default)]
struct LongName {
    units: Vec<u16>,
    checksum: Option<u8>,
}

impl LongName {
    /// Most LFN entries of one name (255 characters, 13 per entry).
    const MAX_ENTRIES: usize = 20;

    /// Store the characters of one LFN entry at their place in the name.
    fn add(&mut self, entry: &[u8]) {
        let ord = entry[0];
        let seq = usize::from(ord & 0x1F);
        if seq == 0 || seq > Self::MAX_ENTRIES {
            *self = Self::default();
            return;
        }
        if ord & 0x40 != 0 {
            self.units = vec![0xFFFF; seq * 13];
            self.checksum = Some(entry[13]);
        } else if self.checksum != Some(entry[13]) || self.units.len() < seq * 13 {
            *self = Self::default();
            return;
        }
        let at = (seq - 1) * 13;
        let chars = (1..11)
            .step_by(2)
            .chain((14..26).step_by(2))
            .chain((28..32).step_by(2));
        for (i, off) in chars.enumerate() {
            self.units[at + i] = le16(entry, off);
        }
    }

    /// The name of the short entry `entry`: the collected long name when its checksum matches the
    /// short name, else the 8.3 name. Resets the collection.
    fn take(&mut self, entry: &[u8]) -> String {
        let collected = std::mem::take(self);
        let sum = entry[..11]
            .iter()
            .fold(0u8, |s, &b| s.rotate_right(1).wrapping_add(b));
        if collected.checksum == Some(sum) && !collected.units.is_empty() {
            let units: Vec<u16> = collected
                .units
                .into_iter()
                .take_while(|&u| u != 0 && u != 0xFFFF)
                .collect();
            return String::from_utf16_lossy(&units);
        }
        let base = String::from_utf8_lossy(&entry[..8]).trim_end().to_owned();
        let ext = String::from_utf8_lossy(&entry[8..11]).trim_end().to_owned();
        if ext.is_empty() {
            base
        } else {
            format!("{base}.{ext}")
        }
    }
}
