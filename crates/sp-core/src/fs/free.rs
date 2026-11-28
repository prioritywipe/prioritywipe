//! Free-space analysis of one volume, read-only: which clusters are free, which records of deleted files
//! the directories and the master file table still hold, where deleted files started, and what a
//! free-space overwrite cannot reach. The overwrite (`crate::freespace`) plans from an analysis made
//! after the volume is locked; this module only reads.
//!
//! Supported: FAT12/16/32, exFAT, NTFS 3.1. The analysis refuses a volume whose state it cannot trust:
//! not cleanly unmounted, a FAT copy that disagrees, an allocation map it cannot read completely, or a
//! live file whose cluster the map calls free. In [`Mode::Preview`] (a mounted volume, for the preview
//! only) the state checks become warnings, because a mounted volume is legitimately "in use".

use super::{exfat, fat, ntfs, Extent, FsKind, Vol};
use crate::block::{BlockDevice, BlockError};
use crate::filetype::{self, FileClass};
use std::fmt;
use std::hash::{DefaultHasher, Hasher};

/// How strictly the state of the volume is checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A mounted volume, read for the preview: state problems are reported as warnings.
    Preview,
    /// A locked or unmounted volume, read for the overwrite: state problems refuse the run.
    Locked,
}

/// Why a volume is not overwritten.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// Not FAT, exFAT or NTFS.
    #[error(
        "the volume holds {0}, which the free-space overwrite does not support (FAT, exFAT and NTFS are)"
    )]
    Unsupported(String),
    /// The filesystem is not marked clean.
    #[error(
        "the filesystem is not marked clean: {0}; let Windows check it (chkdsk) or run fsck, then try again"
    )]
    Dirty(String),
    /// The NTFS log holds operations not yet applied.
    #[error(
        "the NTFS log is not clean (the volume was not shut down cleanly, for example by Windows fast \
         startup or hibernation); shut Windows down fully or run chkdsk, then try again"
    )]
    LogNotClean,
    /// A Windows installation on the volume is hibernated.
    #[error("hiberfil.sys holds a hibernated Windows; start that Windows and shut it down fully first")]
    Hibernated,
    /// exFAT with two FATs (TexFAT).
    #[error("exFAT with two FATs (TexFAT) is not supported")]
    TexFat,
    /// FAT32 with mirroring of the FATs switched off.
    #[error("FAT32 with FAT mirroring switched off is not supported")]
    FatMirroringOff,
    /// The FAT copies disagree.
    #[error("the FAT copies disagree from cluster {first} on ({count} entries); run chkdsk or fsck first")]
    FatCopiesDiffer {
        /// First cluster whose entries differ.
        first: u64,
        /// Number of differing entries.
        count: u64,
    },
    /// The FAT type by cluster count contradicts the boot-sector layout.
    #[error("the FAT type is ambiguous: the cluster count and the boot-sector layout disagree")]
    FatTypeAmbiguous,
    /// The allocation map or a directory could not be read completely.
    #[error("the allocation information could not be read completely: {0}")]
    MapIncomplete(String),
    /// A cluster a live file uses is marked free.
    #[error("{what} uses cluster {cluster}, which the allocation map marks free; run chkdsk or fsck first")]
    LiveClusterFree {
        /// The file or structure.
        what: String,
        /// The cluster.
        cluster: u64,
    },
    /// The filesystem claims more bytes than its volume has.
    #[error("the filesystem is larger than its partition")]
    LargerThanPartition,
    /// The filesystem's sector is smaller than the device's.
    #[error("the filesystem's sector size ({fs} bytes) is smaller than the device's ({device} bytes)")]
    SectorSize {
        /// Filesystem sector.
        fs: u64,
        /// Device sector.
        device: u64,
    },
    /// An NTFS version other than 3.1.
    #[error("NTFS version {0}.{1} is not supported (3.1 is)")]
    NtfsVersion(u8, u8),
    /// A directory is damaged.
    #[error("a directory is damaged: {0}; run chkdsk or fsck first")]
    DirectoryCorrupt(String),
    /// The volume differs from the one the preview showed.
    #[error("the volume is not the one the preview showed ({0}); nothing was written")]
    VolumeChanged(String),
    /// The capacity probe found that the device does not keep what is written high up in the volume.
    #[error(
        "the device did not keep what was written to it: {0}. It may report more capacity than its flash \
         holds (counterfeit capacity) or be failing, and an overwrite of the free space could destroy the \
         files; the probed sectors were written back and nothing else was written"
    )]
    Capacity(String),
}

impl Refusal {
    /// True for refusals that describe the volume's state rather than its type: these can be passing
    /// conditions on a mounted volume, so the preview reports them as warnings.
    #[must_use]
    pub fn is_state(&self) -> bool {
        matches!(
            self,
            Self::Dirty(_)
                | Self::LogNotClean
                | Self::Hibernated
                | Self::FatCopiesDiffer { .. }
                | Self::MapIncomplete(_)
                | Self::LiveClusterFree { .. }
                | Self::DirectoryCorrupt(_)
        )
    }
}

/// Errors of the analysis.
#[derive(Debug, thiserror::Error)]
pub enum FreeError {
    /// A read from the device failed.
    #[error(transparent)]
    Device(#[from] BlockError),
    /// The volume is refused.
    #[error("refused: {0}")]
    Refused(#[from] Refusal),
}

impl From<super::FsError> for FreeError {
    fn from(e: super::FsError) -> Self {
        match e {
            super::FsError::Device(e) => Self::Device(e),
        }
    }
}

/// What identifies the volume, compared between the preview and the locked analysis.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VolumeIdentity {
    /// Filesystem type.
    pub fs: FsKind,
    /// Serial number as text.
    pub id: String,
    /// Volume label.
    pub label: String,
    /// Cluster size in bytes.
    pub cluster_bytes: u64,
    /// Clusters in the map.
    pub clusters: u64,
    /// Bytes the filesystem occupies.
    pub bytes: u64,
}

impl fmt::Display for VolumeIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}, serial {}, {} clusters of {} bytes",
            self.fs,
            if self.label.is_empty() {
                "(no label)"
            } else {
                &self.label
            },
            if self.id.is_empty() { "(none)" } else { &self.id },
            self.clusters,
            self.cluster_bytes
        )
    }
}

/// Which clusters of the volume are free.
#[derive(Debug, Clone)]
pub struct VolumeMap {
    /// Filesystem sector size: the unit of record patches.
    pub sector_bytes: u64,
    /// Cluster size in bytes.
    pub cluster_bytes: u64,
    /// Volume byte offset of the first cluster the map describes.
    pub heap_offset: u64,
    /// Number of the first cluster the map describes (2 for FAT and exFAT, 0 for NTFS).
    pub first_cluster: u64,
    /// Clusters the map describes.
    pub clusters: u64,
    /// Free clusters.
    pub free_clusters: u64,
    /// Bit i set: cluster `first_cluster + i` is free.
    free: Vec<u64>,
    /// Digest of the allocation structures (FATs, exFAT bitmap, NTFS `$Bitmap`): unchanged by a run.
    pub alloc_digest: u64,
    /// Digest of the live metadata (live directory entries, in-use MFT records): unchanged by a run.
    pub live_digest: u64,
}

impl VolumeMap {
    pub(crate) fn new(
        sector_bytes: u64,
        cluster_bytes: u64,
        heap_offset: u64,
        first_cluster: u64,
        clusters: u64,
    ) -> Self {
        Self {
            sector_bytes,
            cluster_bytes,
            heap_offset,
            first_cluster,
            clusters,
            free_clusters: 0,
            free: vec![0; clusters.div_ceil(64) as usize],
            alloc_digest: 0,
            live_digest: 0,
        }
    }

    pub(crate) fn set_free(&mut self, cluster: u64) {
        let i = cluster - self.first_cluster;
        let word = &mut self.free[(i / 64) as usize];
        if *word & (1 << (i % 64)) == 0 {
            *word |= 1 << (i % 64);
            self.free_clusters += 1;
        }
    }

    /// True when `cluster` is described by the map and free.
    #[must_use]
    pub fn is_free(&self, cluster: u64) -> bool {
        let Some(i) = cluster.checked_sub(self.first_cluster) else {
            return false;
        };
        i < self.clusters && self.free[(i / 64) as usize] & (1 << (i % 64)) != 0
    }

    /// Free bytes.
    #[must_use]
    pub fn free_bytes(&self) -> u64 {
        self.free_clusters * self.cluster_bytes
    }

    /// Volume byte offset of `cluster`.
    #[must_use]
    pub fn cluster_offset(&self, cluster: u64) -> u64 {
        self.heap_offset + (cluster - self.first_cluster) * self.cluster_bytes
    }

    /// Free space as sorted, disjoint volume byte ranges.
    #[must_use]
    pub fn free_extents(&self) -> Vec<Extent> {
        let mut out: Vec<Extent> = Vec::new();
        let mut start: Option<u64> = None;
        for i in 0..=self.clusters {
            let free = i < self.clusters && self.free[(i / 64) as usize] & (1 << (i % 64)) != 0;
            match (free, start) {
                (true, None) => start = Some(i),
                (false, Some(s)) => {
                    out.push(Extent {
                        offset: self.heap_offset + s * self.cluster_bytes,
                        len: (i - s) * self.cluster_bytes,
                    });
                    start = None;
                }
                _ => {}
            }
        }
        out
    }

    /// The whole free clusters inside `extents` (volume byte ranges, in any order), as sorted, disjoint
    /// byte ranges.
    #[must_use]
    pub fn free_parts(&self, extents: &[Extent]) -> Vec<Extent> {
        let mut out: Vec<Extent> = Vec::new();
        for e in extents {
            if e.offset < self.heap_offset || e.len == 0 {
                continue;
            }
            let first = (e.offset - self.heap_offset).div_ceil(self.cluster_bytes) + self.first_cluster;
            let end = ((e.offset + e.len - self.heap_offset) / self.cluster_bytes + self.first_cluster)
                .min(self.first_cluster + self.clusters);
            let mut c = first;
            while c < end {
                if !self.is_free(c) {
                    c += 1;
                    continue;
                }
                let start = c;
                while c < end && self.is_free(c) {
                    c += 1;
                }
                out.push(Extent {
                    offset: self.cluster_offset(start),
                    len: (c - start) * self.cluster_bytes,
                });
            }
        }
        crate::extent::merge(out)
    }
}

/// A deleted file or directory whose record the analysis found.
#[derive(Debug, Clone)]
pub struct DeletedFile {
    /// Type class, from the name's extension.
    pub class: FileClass,
    /// Lower-case extension of the name; empty when unknown.
    pub ext: String,
    /// The type needs its whole first extent overwritten (`filetype::needs_whole_extent`).
    pub whole_extent: bool,
    /// Size in bytes as the record states it.
    pub size: u64,
    /// When the file was last changed, in the filesystem's own unit: comparable within one volume only.
    pub changed: u64,
    /// A directory: its clusters held the names of the files in it.
    pub directory: bool,
    /// Volume byte ranges where its content started (a guess for FAT, whose chains are cleared on
    /// deletion); the planner overwrites only the free clusters inside them.
    pub extents: Vec<Extent>,
    /// The name, for the screen only: never written to a report.
    pub name: String,
}

impl DeletedFile {
    pub(crate) fn new(name: String, size: u64, changed: u64, directory: bool, extents: Vec<Extent>) -> Self {
        let ext = filetype::extension(&name);
        Self {
            class: filetype::class_of_extension(&ext).unwrap_or_default(),
            whole_extent: filetype::needs_whole_extent(&ext),
            ext,
            size,
            changed,
            directory,
            extents,
            name,
        }
    }
}

/// How a record patch changes its sector or record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScrubKind {
    /// FAT directory entries at these byte offsets within the patch: keep byte 0 (0xE5 or 0x00), zero
    /// bytes 1 to 31.
    FatEntries(Vec<u16>),
    /// exFAT directory entries at these byte offsets: keep byte 0 (an unused entry type), zero 1 to 31.
    ExfatEntries(Vec<u16>),
    /// The NTFS file record of this number, not in use: keep its header, remove every attribute.
    NtfsRecord(u64),
    /// The NTFS file record of this number, in use: clear its unused space after "bytes in use", where
    /// attributes it no longer holds (an index root's entries, older names) leave their bytes.
    NtfsRecordSlack(u64),
    /// An index block of an NTFS directory, its header giving `vcn`: in a block in use (`used`) clear the
    /// space after its entries, where removed entries leave their names; in a block the index bitmap marks
    /// unused clear every entry.
    NtfsIndex {
        /// The block's VCN as its header gives it.
        vcn: u64,
        /// The index bitmap marks the block in use.
        used: bool,
    },
}

impl ScrubKind {
    /// True for the patches of NTFS structures, which wait for their check under Windows chkdsk.
    #[must_use]
    pub fn is_ntfs(&self) -> bool {
        matches!(
            self,
            Self::NtfsRecord(_) | Self::NtfsRecordSlack(_) | Self::NtfsIndex { .. }
        )
    }
}

/// A planned patch of one sector (or one NTFS record) that removes records of deleted files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Scrub {
    /// Volume byte offset, a multiple of the filesystem sector.
    pub offset: u64,
    /// Bytes the patch covers.
    pub len: u32,
    /// Digest of those bytes as the analysis read them.
    pub digest: u64,
    /// What the patch changes.
    pub kind: ScrubKind,
    /// Records of deleted files the patch removes (0 for stale entries after a directory's end).
    pub records: u32,
}

/// The replacement bytes for `scrub`, built from `fresh` (the bytes as read again just before writing),
/// or `None` when `fresh` no longer meets the conditions the patch was planned under.
#[must_use]
pub fn replacement(scrub: &Scrub, fresh: &[u8]) -> Option<Vec<u8>> {
    if fresh.len() != scrub.len as usize {
        return None;
    }
    match &scrub.kind {
        ScrubKind::FatEntries(slots) => {
            let mut out = fresh.to_vec();
            for &slot in slots {
                let s = usize::from(slot);
                let entry = out.get_mut(s..s + 32)?;
                if !matches!(entry[0], 0x00 | 0xE5) {
                    return None;
                }
                entry[1..].fill(0);
            }
            Some(out)
        }
        ScrubKind::ExfatEntries(slots) => {
            let mut out = fresh.to_vec();
            for &slot in slots {
                let s = usize::from(slot);
                let entry = out.get_mut(s..s + 32)?;
                if entry[0] & 0x80 != 0 {
                    return None;
                }
                entry[1..].fill(0);
            }
            Some(out)
        }
        ScrubKind::NtfsRecord(number) => ntfs::free::clean_record(fresh, *number),
        ScrubKind::NtfsRecordSlack(number) => ntfs::free::clean_record_slack(fresh, *number),
        ScrubKind::NtfsIndex { vcn, used } => ntfs::free::clean_index(fresh, *vcn, *used),
    }
}

/// Check, after a run, that the patched bytes `now` are what `scrub` was meant to leave.
#[must_use]
pub fn scrubbed(scrub: &Scrub, now: &[u8]) -> bool {
    match &scrub.kind {
        ScrubKind::FatEntries(slots) => slots.iter().all(|&s| {
            let s = usize::from(s);
            now.get(s..s + 32)
                .is_some_and(|e| matches!(e[0], 0x00 | 0xE5) && e[1..].iter().all(|&b| b == 0))
        }),
        ScrubKind::ExfatEntries(slots) => slots.iter().all(|&s| {
            let s = usize::from(s);
            now.get(s..s + 32)
                .is_some_and(|e| e[0] & 0x80 == 0 && e[1..].iter().all(|&b| b == 0))
        }),
        ScrubKind::NtfsRecord(number) => ntfs::free::is_clean_record(now, *number),
        ScrubKind::NtfsRecordSlack(number) => ntfs::free::is_clean_record_slack(now, *number),
        ScrubKind::NtfsIndex { vcn, used } => ntfs::free::is_clean_index(now, *vcn, *used),
    }
}

/// Kinds of data a free-space overwrite does not reach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DataLeftKind {
    /// `$RECYCLE.BIN` or `RECYCLER`: deleted files are still files there.
    RecycleBin,
    /// `.Trash-*` or `.Trashes`: the desktop's trash, still files.
    Trash,
    /// `.Spotlight-V100`, `.fseventsd`, `.DocumentRevisions-V100`: macOS indexes and file histories.
    MacMetadata,
    /// Volume shadow copies: earlier versions of blocks.
    ShadowCopies,
    /// The NTFS change journal `$UsnJrnl`: names of deleted files.
    UsnJournal,
    /// The NTFS `$LogFile`: recent names and small data.
    LogFile,
    /// `pagefile.sys` or `swapfile.sys`: fragments of memory.
    PageFile,
    /// `hiberfil.sys`: a memory image.
    Hibernation,
}

impl DataLeftKind {
    /// What it is and what to do, for the user.
    #[must_use]
    pub fn advice(self) -> &'static str {
        match self {
            Self::RecycleBin => "Recycle Bin: deleted files are still files there; empty it before the run",
            Self::Trash => "desktop trash folder: deleted files are still files there; empty it first",
            Self::MacMetadata => "macOS index and version folders: may hold names and text of files",
            Self::ShadowCopies => {
                "shadow copies (restore points): earlier versions of files; remove them in System Protection"
            }
            Self::UsnJournal => "NTFS change journal: names of deleted files (fsutil usn deletejournal)",
            Self::LogFile => "NTFS log: recent names and small data, overwritten as the volume is used",
            Self::PageFile => "page or swap file: fragments of memory",
            Self::Hibernation => "hibernation file: a memory image",
        }
    }
}

/// Data the overwrite does not reach, found on the volume.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DataLeft {
    /// What it is.
    pub kind: DataLeftKind,
    /// Files it holds (0 when not counted).
    pub files: u64,
    /// Bytes it holds.
    pub bytes: u64,
}

impl fmt::Display for DataLeft {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.kind.advice())?;
        if self.files > 0 {
            write!(
                f,
                " ({} files, {})",
                self.files,
                crate::report::human_size(self.bytes)
            )
        } else {
            write!(f, " ({})", crate::report::human_size(self.bytes))
        }
    }
}

/// The analysis of one volume.
#[derive(Debug, Clone)]
pub struct FreeSpace {
    /// What identifies the volume.
    pub identity: VolumeIdentity,
    /// Free clusters.
    pub map: VolumeMap,
    /// Deleted files and directories whose records were found.
    pub deleted: Vec<DeletedFile>,
    /// Patches that remove the records of deleted files, sorted by offset.
    pub scrubs: Vec<Scrub>,
    /// Records of deleted files the patches remove.
    pub records: u64,
    /// Free records left alone because a condition did not hold (NTFS flag and bitmap disagree, a
    /// record across two MFT runs, a record whose update sequence does not check out).
    pub records_skipped: u64,
    /// Data the overwrite does not reach.
    pub data_left: Vec<DataLeft>,
    /// Anything unexpected, and in [`Mode::Preview`] the state checks that did not pass.
    pub warnings: Vec<String>,
}

/// Collects state refusals: in [`Mode::Locked`] the first one refuses, in [`Mode::Preview`] they become
/// warnings.
pub(crate) struct Checks {
    mode: Mode,
    pub(crate) warnings: Vec<String>,
}

impl Checks {
    pub(crate) fn new(mode: Mode) -> Self {
        Self {
            mode,
            warnings: Vec::new(),
        }
    }

    /// A state problem: refuses when locked, a warning in the preview.
    pub(crate) fn state(&mut self, refusal: Refusal) -> Result<(), FreeError> {
        match self.mode {
            Mode::Locked => Err(refusal.into()),
            Mode::Preview => {
                self.warnings
                    .push(format!("checked again once the volume is locked: {refusal}"));
                Ok(())
            }
        }
    }

    pub(crate) fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }
}

/// Builds patches from the entries to scrub, one per sector.
#[derive(Default)]
pub(crate) struct ScrubList {
    scrubs: Vec<Scrub>,
}

impl ScrubList {
    /// Scrub the 32-byte entry at volume offset `entry` inside the sector that starts at `sector` and
    /// holds `bytes` (as read).
    pub(crate) fn entry(&mut self, exfat: bool, sector: u64, bytes: &[u8], entry: u64, record: bool) {
        let slot = (entry - sector) as u16;
        if let Some(last) = self.scrubs.last_mut().filter(|s| s.offset == sector) {
            match &mut last.kind {
                ScrubKind::FatEntries(slots) | ScrubKind::ExfatEntries(slots) => slots.push(slot),
                ScrubKind::NtfsRecord(_) | ScrubKind::NtfsRecordSlack(_) | ScrubKind::NtfsIndex { .. } => {}
            }
            last.records += u32::from(record);
            return;
        }
        self.scrubs.push(Scrub {
            offset: sector,
            len: bytes.len() as u32,
            digest: digest(bytes),
            kind: if exfat {
                ScrubKind::ExfatEntries(vec![slot])
            } else {
                ScrubKind::FatEntries(vec![slot])
            },
            records: u32::from(record),
        });
    }

    pub(crate) fn push(&mut self, scrub: Scrub) {
        self.scrubs.push(scrub);
    }

    pub(crate) fn into_sorted(mut self) -> Vec<Scrub> {
        self.scrubs.sort_by_key(|s| s.offset);
        self.scrubs
    }
}

/// A 64-bit digest of `bytes`, for comparisons within one run (not stable across builds).
#[must_use]
pub fn digest(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    h.write(bytes);
    h.finish()
}

/// Folds byte strings into one digest.
#[derive(Default)]
pub(crate) struct Digest(DefaultHasher);

impl Digest {
    pub(crate) fn add(&mut self, offset: u64, bytes: &[u8]) {
        self.0.write_u64(offset);
        self.0.write(bytes);
    }

    pub(crate) fn finish(&self) -> u64 {
        self.0.finish()
    }
}

/// The data-left kind a root-level directory name stands for.
pub(crate) fn data_left_root(name: &str) -> Option<DataLeftKind> {
    let lower = name.to_ascii_lowercase();
    match lower.as_str() {
        "$recycle.bin" | "recycler" | "recycled" => Some(DataLeftKind::RecycleBin),
        ".trashes" => Some(DataLeftKind::Trash),
        ".spotlight-v100" | ".fseventsd" | ".documentrevisions-v100" => Some(DataLeftKind::MacMetadata),
        _ if lower.starts_with(".trash-") => Some(DataLeftKind::Trash),
        _ => None,
    }
}

/// The warning for directory entries after an end-of-directory marker that were left alone.
pub(crate) fn after_end_warning(entries: u64) -> String {
    if entries == 1 {
        "1 directory entry after an end-of-directory marker was left untouched".to_owned()
    } else {
        format!("{entries} directory entries after an end-of-directory marker were left untouched")
    }
}

/// Adds `files` and `bytes` to the entry of `kind` in `list`.
pub(crate) fn add_data_left(list: &mut Vec<DataLeft>, kind: DataLeftKind, files: u64, bytes: u64) {
    match list.iter_mut().find(|d| d.kind == kind) {
        Some(d) => {
            d.files += files;
            d.bytes += bytes;
        }
        None => list.push(DataLeft { kind, files, bytes }),
    }
}

/// Analyse the volume that `volume` holds from its first byte (a locked volume, a partition device or
/// an image slice). Read-only.
///
/// # Errors
/// [`FreeError::Refused`] for a volume the overwrite must not touch; [`FreeError::Device`] for a read
/// error.
pub fn read(volume: &dyn BlockDevice, mode: Mode) -> Result<FreeSpace, FreeError> {
    let vol = Vol::new(volume, 0, volume.size_bytes(), None);
    let head = vol.head()?;
    if let Some(found) = ntfs::free::read(&vol, &head, mode)? {
        return Ok(found);
    }
    if let Some(found) = exfat::free::read(&vol, &head, mode)? {
        return Ok(found);
    }
    if let Some(found) = fat::free::read(&vol, &head, mode)? {
        return Ok(found);
    }
    let layout = super::scan(volume)?;
    let what = layout
        .whole_disk
        .map_or_else(|| "no recognized filesystem".to_owned(), |f| f.kind.to_string());
    Err(Refusal::Unsupported(what).into())
}

/// Reads `len` bytes at volume offset `offset`, or refuses with `what` when they are not all there.
pub(crate) fn read_exact(vol: &Vol<'_>, offset: u64, len: u64, what: &str) -> Result<Vec<u8>, FreeError> {
    const CHUNK: u64 = 16 << 20;
    let mut out = Vec::with_capacity(len as usize);
    let mut pos = 0u64;
    while pos < len {
        let n = (len - pos).min(CHUNK);
        match vol.read(offset + pos, n as usize)? {
            Some(chunk) if chunk.len() as u64 == n => out.extend_from_slice(&chunk),
            _ => {
                return Err(Refusal::MapIncomplete(format!("{what} lies past the end of the volume")).into())
            }
        }
        pos += n;
    }
    Ok(out)
}

#[cfg(test)]
pub(crate) mod tests;
