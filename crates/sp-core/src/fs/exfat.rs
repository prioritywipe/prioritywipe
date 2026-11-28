//! exFAT: the main and backup boot regions (24 sectors), every FAT, and the cluster chains of the root
//! directory, the allocation bitmap and the up-case table, the last two found through the root
//! directory's entries. Then the directory tree is walked for the file heads: the first contiguous run
//! of clusters of every file, the whole file when its stream entry says it has no FAT chain.

use super::{le16, le32, le64, utf16_text, Filesystem, FsError, FsKind, RegionKind, Runs, Scan, Vol, Window};
use std::collections::HashSet;

pub(super) mod free;

const OEM: &[u8; 8] = b"EXFAT   ";
const BOOT_REGION_SECTORS: u64 = 12;
const ENTRY_BITMAP: u8 = 0x81;
const ENTRY_UPCASE: u8 = 0x82;
const ENTRY_LABEL: u8 = 0x83;
const ENTRY_FILE: u8 = 0x85;
const ENTRY_STREAM: u8 = 0xC0;
const ENTRY_NAME: u8 = 0xC1;
const FILE_ATTR_DIRECTORY: u16 = 0x10;
const STREAM_NO_FAT_CHAIN: u8 = 0x02;
const END_OF_CHAIN: u32 = 0xFFFF_FFFF;
const BAD_CLUSTER: u32 = 0xFFFF_FFF7;
/// Most bytes of the root directory read for its entries.
const MAX_ROOT_BYTES: u64 = 256 * 1024;
/// Longest cluster chain followed.
const MAX_CHAIN: u64 = 65536;
/// Most bytes of one directory read for its entries.
const MAX_DIR_BYTES: u64 = 64 * 1024 * 1024;
/// Most directories walked for file heads.
const MAX_DIRECTORIES: usize = 1 << 20;
/// Bytes of a directory read per device access.
const DIR_CHUNK: u64 = 1 << 20;

struct Geometry {
    bps: u64,
    cluster: u64,
    fat_offset: u64,
    fat_length: u64,
    fats: u64,
    heap_offset: u64,
    cluster_count: u64,
    root_cluster: u64,
    volume_sectors: u64,
    active_fat: u64,
    serial: u32,
}

fn geometry(b: &[u8]) -> Option<Geometry> {
    if b.len() < 512 || b[0] != 0xEB || &b[3..11] != OEM || le16(b, 510) != 0xAA55 {
        return None;
    }
    if b[11..64].iter().any(|&x| x != 0) {
        return None;
    }
    let bps_shift = u32::from(b[108]);
    let spc_shift = u32::from(b[109]);
    let fats = u64::from(b[110]);
    if !(9..=12).contains(&bps_shift) || spc_shift > 25 - bps_shift || !(1..=2).contains(&fats) {
        return None;
    }
    let g = Geometry {
        bps: 1 << bps_shift,
        cluster: 1 << (bps_shift + spc_shift),
        fat_offset: u64::from(le32(b, 80)),
        fat_length: u64::from(le32(b, 84)),
        fats,
        heap_offset: u64::from(le32(b, 88)),
        cluster_count: u64::from(le32(b, 92)),
        root_cluster: u64::from(le32(b, 96)),
        volume_sectors: le64(b, 72),
        active_fat: u64::from(le16(b, 106) & 1),
        serial: le32(b, 100),
    };
    let ok = g.fat_offset >= 24
        && g.fat_length > 0
        && g.heap_offset >= g.fat_offset + g.fats * g.fat_length
        && g.cluster_count > 0
        && g.root_cluster >= 2
        && g.volume_sectors > g.heap_offset;
    ok.then_some(g)
}

impl Geometry {
    fn cluster_offset(&self, cluster: u64) -> u64 {
        self.heap_offset * self.bps + (cluster - 2) * self.cluster
    }

    fn fat_entry_offset(&self, cluster: u64) -> u64 {
        (self.fat_offset + self.active_fat.min(self.fats - 1) * self.fat_length) * self.bps + cluster * 4
    }

    /// Whether `cluster` lies in the cluster heap.
    fn holds(&self, cluster: u64) -> bool {
        (2..self.cluster_count + 2).contains(&cluster)
    }
}

/// The active FAT, read through a cached window.
struct Table<'v, 'a> {
    window: Window<'v, 'a>,
}

impl<'v, 'a> Table<'v, 'a> {
    /// The next cluster in the chain of `cluster`, or `None` when the chain ends there.
    fn next(&mut self, g: &Geometry, cluster: u64) -> Result<Option<u64>, FsError> {
        let Some(b) = self.window.read(g.fat_entry_offset(cluster), 4)? else {
            return Ok(None);
        };
        let next = u64::from(le32(b, 0));
        Ok(
            (next != u64::from(END_OF_CHAIN) && next != u64::from(BAD_CLUSTER) && g.holds(next))
                .then_some(next),
        )
    }
}

/// A directory to walk: the root directory's runs, or the cluster chain a stream entry describes.
enum Dir {
    Runs(Vec<(u64, u64)>),
    Chain {
        first: u64,
        length: u64,
        contiguous: bool,
    },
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
        match table.next(g, cluster)? {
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
        match table.next(g, cluster)? {
            Some(next) if next == cluster + 1 => {
                count += 1;
                cluster = next;
            }
            _ => break,
        }
    }
    Ok(count)
}

/// Walk the directory tree from the root directory's `root` runs and record the first contiguous run
/// of every file: the whole file when its stream entry has no FAT chain, otherwise the run found
/// through the active FAT. Deleted entries, the label, the bitmap and the up-case table are skipped.
fn collect_file_heads(
    vol: &Vol<'_>,
    out: &mut Scan,
    g: &Geometry,
    root: &[(u64, u64)],
) -> Result<(), FsError> {
    let mut table = Table {
        window: Window::new(vol),
    };
    // Each directory with its path when the scan keeps names (empty otherwise).
    let mut pending = vec![(Dir::Runs(root.to_vec()), String::new())];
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
            Dir::Runs(runs) => runs,
            Dir::Chain {
                first,
                length,
                contiguous,
            } => {
                let clusters = length.div_ceil(g.cluster).clamp(1, MAX_CHAIN);
                if contiguous {
                    vec![(g.cluster_offset(first), clusters * g.cluster)]
                } else {
                    chain_runs(&mut table, g, first, clusters)?
                }
            }
        };
        // The root directory is a region of its own already; every subdirectory's clusters hold file
        // names and are metadata too.
        if directories > 1 {
            push_runs(vol, out, RegionKind::Directory, "", &runs);
        }
        let mut read = 0u64;
        let mut file_attrs: Option<u16> = None;
        let mut named: Option<Named> = None;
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
                    if entry[0] == ENTRY_NAME {
                        if let Some(p) = named.as_mut() {
                            p.units.extend((0..15).map(|i| le16(entry, 2 + 2 * i)));
                        }
                        continue;
                    }
                    if let Some(p) = named.take() {
                        p.record(vol, out, &mut outside, &path, &mut pending);
                    }
                    match entry[0] {
                        0 => break 'dir,
                        ENTRY_FILE => file_attrs = Some(le16(entry, 4)),
                        ENTRY_STREAM => {
                            let Some(attrs) = file_attrs.take() else {
                                continue;
                            };
                            let contiguous = entry[1] & STREAM_NO_FAT_CHAIN != 0;
                            let first = u64::from(le32(entry, 20));
                            let size = le64(entry, 24);
                            if attrs & FILE_ATTR_DIRECTORY != 0 {
                                if g.holds(first) && visited.insert(first) {
                                    // Pushed once its name entries are read.
                                    named = Some(Named {
                                        target: Target::Dir(Dir::Chain {
                                            first,
                                            length: size,
                                            contiguous,
                                        }),
                                        name_chars: usize::from(entry[3]),
                                        units: Vec::new(),
                                    });
                                }
                                continue;
                            }
                            if size == 0 || first < 2 {
                                continue;
                            }
                            if !g.holds(first) {
                                outside += 1;
                                continue;
                            }
                            let needed = size.div_ceil(g.cluster);
                            let run = if contiguous {
                                needed
                            } else {
                                first_run(&mut table, g, first, needed)?
                            };
                            named = Some(Named {
                                target: Target::File {
                                    offset: g.cluster_offset(first),
                                    len: run.min(needed).saturating_mul(g.cluster),
                                    size,
                                },
                                name_chars: usize::from(entry[3]),
                                units: Vec::new(),
                            });
                        }
                        _ => {}
                    }
                }
                pos += take;
                read += take;
            }
        }
        if let Some(p) = named.take() {
            p.record(vol, out, &mut outside, &path, &mut pending);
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

pub(super) fn probe(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    let Some(g) = geometry(head) else {
        return Ok(None);
    };
    let mut fs = Filesystem {
        kind: FsKind::ExFat,
        label: String::new(),
        id: format!("{:04X}-{:04X}", g.serial >> 16, g.serial & 0xFFFF),
        block_bytes: g.cluster as u32,
        size_bytes: g.volume_sectors * g.bps,
    };
    let region_bytes = BOOT_REGION_SECTORS * g.bps;
    vol.region(out, RegionKind::BootSector, "main boot region", 0, region_bytes);
    vol.region(
        out,
        RegionKind::BackupBootSector,
        "backup boot region",
        region_bytes,
        region_bytes,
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
            (g.fat_offset + i * g.fat_length) * g.bps,
            g.fat_length * g.bps,
        );
    }
    let root = chain(vol, out, &g, g.root_cluster, u64::MAX, false, "root directory")?;
    push_runs(vol, out, RegionKind::RootDirectory, "", &root);
    let mut dir = Vec::new();
    for &(offset, len) in &root {
        if dir.len() as u64 >= MAX_ROOT_BYTES {
            break;
        }
        let take = len.min(MAX_ROOT_BYTES - dir.len() as u64) as usize;
        match vol.read(offset, take)? {
            Some(chunk) => dir.extend_from_slice(&chunk),
            None => break,
        }
    }
    let mut seen_bitmap = false;
    let mut seen_upcase = false;
    for entry in dir.chunks_exact(32) {
        match entry[0] {
            0 => break,
            ENTRY_LABEL => fs.label = utf16_text(entry, 2, usize::from(entry[1]).min(11)),
            ENTRY_BITMAP if !seen_bitmap => {
                seen_bitmap = true;
                let runs = chain_of_entry(vol, out, &g, entry, "allocation bitmap")?;
                push_runs(vol, out, RegionKind::Bitmap, "allocation bitmap", &runs);
            }
            ENTRY_UPCASE if !seen_upcase => {
                seen_upcase = true;
                let runs = chain_of_entry(vol, out, &g, entry, "up-case table")?;
                push_runs(vol, out, RegionKind::UpcaseTable, "", &runs);
            }
            _ => {}
        }
    }
    if !seen_bitmap {
        vol.warn(out, "the root directory names no allocation bitmap");
    }
    collect_file_heads(vol, out, &g, &root)?;
    Ok(Some(fs))
}

/// Cluster chain of a bitmap or up-case entry, limited to the entry's data length.
fn chain_of_entry(
    vol: &Vol<'_>,
    out: &mut Scan,
    g: &Geometry,
    entry: &[u8],
    what: &str,
) -> Result<Vec<(u64, u64)>, FsError> {
    let first = u64::from(le32(entry, 20));
    let length = le64(entry, 24);
    let clusters = length.div_ceil(g.cluster).max(1);
    chain(vol, out, g, first, clusters, true, what)
}

/// Byte runs of the chain that starts at `first`, at most `max_clusters` long. A FAT entry of zero
/// ends the chain, or, with `contiguous` (data of a known length), continues it in the next cluster.
fn chain(
    vol: &Vol<'_>,
    out: &mut Scan,
    g: &Geometry,
    first: u64,
    max_clusters: u64,
    contiguous: bool,
    what: &str,
) -> Result<Vec<(u64, u64)>, FsError> {
    let mut runs = Runs::default();
    let mut cluster = first;
    let mut steps = 0u64;
    let mut cached: Option<(u64, Vec<u8>)> = None;
    while (2..g.cluster_count + 2).contains(&cluster) && steps < max_clusters {
        if steps >= MAX_CHAIN {
            vol.warn(
                out,
                format!("the {what} chain is unusually long; it is cut after {MAX_CHAIN} clusters"),
            );
            break;
        }
        steps += 1;
        runs.push(g.cluster_offset(cluster), g.cluster);
        let entry_offset = g.fat_entry_offset(cluster);
        let sector_offset = entry_offset / g.bps * g.bps;
        if cached.as_ref().map_or(true, |(o, _)| *o != sector_offset) {
            let Some(buf) = vol.read(sector_offset, g.bps as usize)? else {
                vol.warn(
                    out,
                    format!("the FAT lies past the end of the volume; the {what} chain is cut"),
                );
                break;
            };
            cached = Some((sector_offset, buf));
        }
        let Some((_, buf)) = &cached else { break };
        let next = le32(buf, (entry_offset - sector_offset) as usize);
        cluster = match next {
            END_OF_CHAIN | BAD_CLUSTER => break,
            0 if contiguous => cluster + 1,
            0 => break,
            n => u64::from(n),
        };
    }
    Ok(runs.into_vec())
}

fn push_runs(vol: &Vol<'_>, out: &mut Scan, kind: RegionKind, name: &str, runs: &[(u64, u64)]) {
    super::regions_from_runs(vol, out, kind, name, runs);
}

/// What a stream entry described: a file's first run, or a subdirectory to walk.
enum Target {
    File { offset: u64, len: u64, size: u64 },
    Dir(Dir),
}

/// A file or directory whose stream entry has been read, waiting for the name entries that follow it.
struct Named {
    target: Target,
    name_chars: usize,
    units: Vec<u16>,
}

impl Named {
    /// With the name collected so far, in the directory at `path`: record the file's head, or queue
    /// the subdirectory in `pending`.
    fn record(
        mut self,
        vol: &Vol<'_>,
        out: &mut Scan,
        outside: &mut u64,
        path: &str,
        pending: &mut Vec<(Dir, String)>,
    ) {
        self.units.truncate(self.name_chars);
        let name = String::from_utf16_lossy(&self.units);
        match self.target {
            Target::File { offset, len, size } => {
                let at = out.heads();
                if !vol.file_head(out, offset, len, size, &name) {
                    *outside += 1;
                }
                out.place(at, path);
            }
            Target::Dir(dir) => {
                let sub = if out.names() {
                    format!("{path}/{name}")
                } else {
                    String::new()
                };
                pending.push((dir, sub));
            }
        }
    }
}
