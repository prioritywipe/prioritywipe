//! Read-only reader of partition tables and filesystem layouts. It finds the structures a sanitization
//! overwrites first (partition tables with their backups, then filesystem metadata) and reports them as
//! sector-aligned byte ranges on the device, sorted and coalesced for the planner. For NTFS, FAT, exFAT
//! and ext it also walks the files and records the first extent of every file whose content lies
//! outside that metadata: the file heads of phase 3. Every byte comes in through [`BlockDevice::read_at`]; nothing
//! here writes.
//!
//! Partition tables: MBR with the extended-partition chain, GPT with its backup header and entry array.
//! Filesystems whose metadata is located: NTFS, FAT12/16/32, exFAT, ext2/3/4, HFS+, APFS, Btrfs, XFS,
//! ZFS, LUKS, LVM2, Linux RAID members and swap. ReFS and BitLocker volumes are recognized by signature.
//! Damaged or unexpected structures produce warnings, never a failure; only a failed device read fails
//! the scan.

mod apple;
mod btrfs;
mod exfat;
mod ext;
mod fat;
#[cfg(test)]
pub(crate) mod fixtures;
pub mod free;
mod gpt;
mod mbr;
mod ntfs;
mod other;
#[cfg(test)]
pub(crate) mod tests;
mod xfs;

use crate::block::{BlockDevice, BlockError};
use crate::filetype::{self, FileClass};
use crate::identity::TablePrint;
use std::collections::HashMap;
use std::fmt;

/// Bytes read from the start of every volume to identify its filesystem.
const HEAD_BYTES: u64 = 64 * 1024;

/// Partitioning scheme found on a device.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Scheme {
    /// No partition table: the device is empty, holds one filesystem directly, or is not recognized.
    None,
    /// Master boot record, with or without an extended-partition chain.
    Mbr,
    /// GUID partition table.
    Gpt,
}

impl fmt::Display for Scheme {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::None => "none",
            Self::Mbr => "MBR",
            Self::Gpt => "GPT",
        })
    }
}

/// The pass of a sanitization a region belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Partition tables and their backups.
    PartitionTable,
    /// Filesystem metadata and its backups.
    Metadata,
}

/// What a region holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RegionKind {
    /// MBR or an extended boot record.
    BootRecord,
    /// GPT header (primary or backup).
    GptHeader,
    /// GPT partition entry array (primary or backup).
    GptEntries,
    /// Boot sector or boot region of a volume.
    BootSector,
    /// Backup boot sector or boot region.
    BackupBootSector,
    /// NTFS master file table.
    Mft,
    /// NTFS `$MFTMirr`.
    MftMirror,
    /// NTFS `$LogFile`.
    LogFile,
    /// Allocation bitmap (NTFS `$Bitmap`, exFAT bitmap, ext block and inode bitmaps).
    Bitmap,
    /// NTFS change journal (`$UsnJrnl:$J`).
    UsnJournal,
    /// File allocation table.
    Fat,
    /// Root directory.
    RootDirectory,
    /// Contents of a subdirectory: the entries with the file names (NTFS index records, FAT and exFAT
    /// directory clusters, ext directory blocks).
    Directory,
    /// exFAT up-case table.
    UpcaseTable,
    /// Superblock (primary or backup) or AG headers.
    Superblock,
    /// ext group descriptor table (primary or backup).
    GroupDescriptors,
    /// Inode table or inode chunk.
    InodeTable,
    /// Filesystem journal.
    Journal,
    /// Volume header (primary or alternate).
    VolumeHeader,
    /// HFS+ catalog file.
    CatalogFile,
    /// HFS+ extents overflow file.
    ExtentsFile,
    /// HFS+ attributes file.
    AttributesFile,
    /// HFS+ allocation file.
    AllocationFile,
    /// APFS checkpoint descriptor or data area.
    Checkpoints,
    /// APFS object map.
    ObjectMap,
    /// Btrfs system or metadata chunk.
    MetadataChunk,
    /// ZFS vdev label.
    Label,
    /// Header and key material of a container (LUKS, LVM2, RAID member, swap).
    Header,
}

impl RegionKind {
    /// The pass this kind of region belongs to.
    #[must_use]
    pub fn phase(self) -> Phase {
        match self {
            Self::BootRecord | Self::GptHeader | Self::GptEntries => Phase::PartitionTable,
            _ => Phase::Metadata,
        }
    }
}

impl fmt::Display for RegionKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BootRecord => "boot record",
            Self::GptHeader => "GPT header",
            Self::GptEntries => "GPT entries",
            Self::BootSector => "boot sector",
            Self::BackupBootSector => "backup boot sector",
            Self::Mft => "$MFT",
            Self::MftMirror => "$MFTMirr",
            Self::LogFile => "$LogFile",
            Self::Bitmap => "bitmap",
            Self::UsnJournal => "$UsnJrnl",
            Self::Fat => "FAT",
            Self::RootDirectory => "root directory",
            Self::Directory => "directory",
            Self::UpcaseTable => "up-case table",
            Self::Superblock => "superblock",
            Self::GroupDescriptors => "group descriptors",
            Self::InodeTable => "inode table",
            Self::Journal => "journal",
            Self::VolumeHeader => "volume header",
            Self::CatalogFile => "catalog file",
            Self::ExtentsFile => "extents file",
            Self::AttributesFile => "attributes file",
            Self::AllocationFile => "allocation file",
            Self::Checkpoints => "checkpoints",
            Self::ObjectMap => "object map",
            Self::MetadataChunk => "metadata chunk",
            Self::Label => "label",
            Self::Header => "header",
        })
    }
}

/// One structure to overwrite: a sector-aligned byte range on the device.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Region {
    /// Byte offset on the device, a multiple of the sector size.
    pub offset: u64,
    /// Length in bytes, a multiple of the sector size.
    pub len: u64,
    /// The pass the region belongs to.
    pub phase: Phase,
    /// What the region holds.
    pub kind: RegionKind,
    /// Which instance, for example `backup`, `run 2 of 3` or `groups 0-15`.
    pub detail: String,
    /// Number of the partition the region belongs to; `None` for disk-level structures and for a
    /// filesystem that occupies the whole device.
    pub partition: Option<u32>,
}

impl Region {
    /// Byte offset just past the region.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset + self.len
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.detail.is_empty() {
            write!(f, "{}", self.kind)
        } else {
            write!(f, "{} ({})", self.kind, self.detail)
        }
    }
}

/// A coalesced byte range: the union of overlapping and adjacent regions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Extent {
    /// Byte offset on the device.
    pub offset: u64,
    /// Length in bytes.
    pub len: u64,
}

/// The first extent of a file's content: what phase 3 of a sanitization overwrites.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FileHead {
    /// Byte offset of the file's first extent on the device, a multiple of the sector size.
    pub offset: u64,
    /// Length of that extent in bytes, a multiple of the sector size and at most the file's content
    /// rounded up to whole allocation units.
    pub len: u64,
    /// Size of the file's content in bytes; the content continues in further extents when it is larger
    /// than `len`.
    pub size: u64,
    /// Number of the partition the file lies in; `None` for a filesystem that occupies the whole device.
    pub partition: Option<u32>,
    /// Extension of the file's name, lower case without the dot; empty when the name has none or the
    /// filesystem walk does not record names.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub ext: String,
    /// Type class: from the extension when it is known, else from the signature at the start of the
    /// content (see [`crate::filetype`]), else [`FileClass::Other`].
    #[serde(default)]
    pub class: FileClass,
    /// The type's content can be recovered past its first bytes (ZIP containers, databases, plain text,
    /// frame-synchronized media; see [`filetype::needs_whole_extent`]): phase 3 covers the whole first
    /// extent before it goes deeper into other files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub whole_extent: bool,
    /// The file's path in its volume, from `/`, for the screen-only list of `scan --names`: filled only
    /// by [`scan_with_names`], empty otherwise. Never serialized, so no JSON form, plan or report
    /// carries a file name. `?/` in front means a folder above it was not found; empty when the walk
    /// reads no names (XFS).
    #[serde(skip)]
    pub path: String,
}

impl FileHead {
    /// Byte offset just past the first extent.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset + self.len
    }
}

/// Filesystem or container type recognized in a volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsKind {
    /// NTFS.
    Ntfs,
    /// FAT12.
    Fat12,
    /// FAT16.
    Fat16,
    /// FAT32.
    Fat32,
    /// exFAT.
    ExFat,
    /// ext2.
    Ext2,
    /// ext3.
    Ext3,
    /// ext4.
    Ext4,
    /// HFS+ (case-insensitive).
    HfsPlus,
    /// HFSX (case-sensitive HFS+).
    Hfsx,
    /// Classic HFS.
    Hfs,
    /// APFS container.
    Apfs,
    /// Btrfs.
    Btrfs,
    /// XFS.
    Xfs,
    /// ZFS pool member.
    Zfs,
    /// LUKS encrypted container.
    Luks,
    /// LVM2 physical volume.
    Lvm,
    /// Linux software RAID member.
    MdRaid,
    /// Linux swap.
    Swap,
    /// ReFS (recognized only).
    Refs,
    /// BitLocker encrypted volume (recognized only).
    BitLocker,
}

impl fmt::Display for FsKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Ntfs => "NTFS",
            Self::Fat12 => "FAT12",
            Self::Fat16 => "FAT16",
            Self::Fat32 => "FAT32",
            Self::ExFat => "exFAT",
            Self::Ext2 => "ext2",
            Self::Ext3 => "ext3",
            Self::Ext4 => "ext4",
            Self::HfsPlus => "HFS+",
            Self::Hfsx => "HFSX",
            Self::Hfs => "HFS",
            Self::Apfs => "APFS",
            Self::Btrfs => "Btrfs",
            Self::Xfs => "XFS",
            Self::Zfs => "ZFS",
            Self::Luks => "LUKS",
            Self::Lvm => "LVM2 PV",
            Self::MdRaid => "Linux RAID member",
            Self::Swap => "Linux swap",
            Self::Refs => "ReFS",
            Self::BitLocker => "BitLocker",
        })
    }
}

/// A filesystem (or container) found in a volume, as described by its own header.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Filesystem {
    /// Type.
    pub kind: FsKind,
    /// Volume label; empty when there is none.
    pub label: String,
    /// Serial number or UUID as text; empty when there is none.
    pub id: String,
    /// Allocation unit (cluster or block) in bytes; 0 when the type has none.
    pub block_bytes: u32,
    /// Size of the volume according to its own header, in bytes; 0 when unknown.
    pub size_bytes: u64,
}

/// One partition of the table.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Partition {
    /// Partition number: MBR slots 1-4 then logical partitions from 5; GPT entry index plus one.
    pub number: u32,
    /// Byte offset of the partition on the device.
    pub offset: u64,
    /// Size in bytes as recorded in the table (may reach past the device; see the warnings).
    pub size_bytes: u64,
    /// Type as recorded: a two-digit hex type byte (MBR) or a type GUID (GPT).
    pub type_id: String,
    /// Human-readable type.
    pub type_name: String,
    /// Partition name (GPT only).
    pub name: String,
    /// True for a logical partition inside an MBR extended partition.
    pub logical: bool,
    /// The filesystem found in the partition, when one is recognized.
    pub filesystem: Option<Filesystem>,
}

/// Everything the scan found on one device.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Layout {
    /// Name of the device (`disk 1`, `image D:\tmp\test.img`, `RAM disk`).
    pub target: String,
    /// Capacity of the device in bytes.
    pub size_bytes: u64,
    /// Logical sector size of the device in bytes.
    pub sector_bytes: u32,
    /// Partitioning scheme.
    pub scheme: Scheme,
    /// GPT disk GUID or MBR disk signature; empty without a table.
    pub disk_id: String,
    /// Partitions in table order.
    pub partitions: Vec<Partition>,
    /// A filesystem that occupies the device directly, without a partition table.
    pub whole_disk: Option<Filesystem>,
    /// Structures to overwrite first, sorted by offset. Regions may overlap.
    pub regions: Vec<Region>,
    /// The regions coalesced: sorted, non-overlapping, non-adjacent.
    pub extents: Vec<Extent>,
    /// Total bytes covered by the extents.
    pub metadata_bytes: u64,
    /// The first extent of every file whose content lies outside the located metadata, sorted by
    /// offset: what phase 3 of a sanitization overwrites. Located for NTFS, FAT, exFAT and ext
    /// volumes; empty for the other filesystems.
    pub file_heads: Vec<FileHead>,
    /// Bytes of content in the files of `file_heads`.
    pub file_bytes: u64,
    /// Files whose whole content lies inside the located metadata (NTFS resident data in the `$MFT`);
    /// the metadata phase covers them.
    pub resident_files: usize,
    /// Anything unexpected that was found and worked around.
    pub warnings: Vec<String>,
    /// Fingerprint of the partition-table area as the scan read it, which the write openers compare
    /// with the disk once it is locked; not part of the JSON form.
    #[serde(skip)]
    pub table: TablePrint,
}

impl Layout {
    /// Regions of one partition (`Some(number)`) or of the disk level (`None`).
    pub fn regions_of(&self, partition: Option<u32>) -> impl Iterator<Item = &Region> {
        self.regions.iter().filter(move |r| r.partition == partition)
    }

    /// File heads of one partition (`Some(number)`) or of a whole-disk filesystem (`None`).
    pub fn file_heads_of(&self, partition: Option<u32>) -> impl Iterator<Item = &FileHead> {
        self.file_heads.iter().filter(move |h| h.partition == partition)
    }
}

/// Errors from the scan.
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    /// A read from the device failed.
    #[error(transparent)]
    Device(#[from] BlockError),
}

/// Read the partition table and the filesystems of `dev` and locate their metadata, and take the
/// fingerprint of the partition-table area ([`Layout::table`]). Read-only.
pub fn scan(dev: &dyn BlockDevice) -> Result<Layout, FsError> {
    scan_inner(dev, false)
}

/// [`scan`], and the full path of every file head in [`FileHead::path`], for a list on the screen
/// (`scan --names`, the window's file list). The paths are never serialized. Read-only.
pub fn scan_with_names(dev: &dyn BlockDevice) -> Result<Layout, FsError> {
    scan_inner(dev, true)
}

fn scan_inner(dev: &dyn BlockDevice, names: bool) -> Result<Layout, FsError> {
    let size = dev.size_bytes();
    let mut out = Scan {
        names,
        ..Scan::default()
    };
    let mut layout = Layout {
        target: dev.identity().name,
        size_bytes: size,
        sector_bytes: dev.sector_bytes(),
        scheme: Scheme::None,
        disk_id: String::new(),
        partitions: Vec::new(),
        whole_disk: None,
        regions: Vec::new(),
        extents: Vec::new(),
        metadata_bytes: 0,
        file_heads: Vec::new(),
        file_bytes: 0,
        resident_files: 0,
        warnings: Vec::new(),
        table: TablePrint::default(),
    };
    let disk = Vol::new(dev, 0, size, None);
    let head = disk.head()?;
    if let Some(fs) = probe_filesystem(&disk, &head, &mut out)? {
        layout.whole_disk = Some(fs);
    } else if let Some(table) = gpt::read(&disk, &head, &mut out)? {
        layout.scheme = Scheme::Gpt;
        layout.disk_id = table.disk_id;
        layout.partitions = table.partitions;
    } else if let Some(table) = mbr::read(&disk, &head, &mut out)? {
        layout.scheme = Scheme::Mbr;
        layout.disk_id = table.disk_id;
        layout.partitions = table.partitions;
    } else if head.iter().any(|&b| b != 0) {
        out.warn("no partition table or filesystem recognized at the start of the device");
    }
    for p in &mut layout.partitions {
        if p.offset >= size {
            out.warn(format!(
                "partition {} starts past the end of the device",
                p.number
            ));
            continue;
        }
        let len = p.size_bytes.min(size - p.offset);
        if len < p.size_bytes {
            out.warn(format!(
                "partition {} reaches past the end of the device; only the first {len} bytes are scanned",
                p.number
            ));
        }
        let vol = Vol::new(dev, p.offset, len, Some(p.number));
        let head = vol.head()?;
        p.filesystem = probe_filesystem(&vol, &head, &mut out)?;
    }
    classify_by_content(dev, &mut out)?;
    out.regions.sort_by_key(|r| (r.offset, r.len));
    layout.extents = coalesce(&out.regions);
    layout.metadata_bytes = layout.extents.iter().map(|e| e.len).sum();
    layout.regions = out.regions;
    out.file_heads.sort_unstable_by_key(|h| (h.offset, h.len));
    layout.file_bytes = out
        .file_heads
        .iter()
        .fold(0u64, |sum, h| sum.saturating_add(h.size));
    layout.file_heads = out.file_heads;
    layout.resident_files = out.resident_files;
    layout.warnings = out.warnings;
    layout.table = TablePrint::read(dev, TablePrint::area(&layout))?;
    Ok(layout)
}

/// Most files the scan reads the first sector of to find their type by signature.
pub const MAX_SIGNATURE_READS: usize = 4096;

/// Give the files whose name gives no known type a class from the signature at the start of their
/// content: one sector read per file, in offset order, for at most [`MAX_SIGNATURE_READS`] files.
fn classify_by_content(dev: &dyn BlockDevice, out: &mut Scan) -> Result<(), FsError> {
    let mut unknown: Vec<usize> = (0..out.file_heads.len())
        .filter(|&i| out.file_heads[i].class == FileClass::Other)
        .collect();
    if unknown.is_empty() {
        return Ok(());
    }
    unknown.sort_unstable_by_key(|&i| out.file_heads[i].offset);
    if unknown.len() > MAX_SIGNATURE_READS {
        out.warn(format!(
            "{} files have no known extension; the type of the first {MAX_SIGNATURE_READS} by position \
             was read from their content, the rest count as other files",
            unknown.len()
        ));
        unknown.truncate(MAX_SIGNATURE_READS);
    }
    let sector = u64::from(dev.sector_bytes()).max(1);
    let read = (512u64.div_ceil(sector) * sector) as usize;
    let mut buf = vec![0u8; read];
    for i in unknown {
        let h = &out.file_heads[i];
        if h.offset + read as u64 > dev.size_bytes() {
            continue;
        }
        dev.read_at(h.offset, &mut buf)?;
        let valid = (h.size.min(h.len) as usize).min(read);
        buf[valid..].fill(0);
        if let Some((class, name)) = filetype::class_of_content(&buf) {
            out.file_heads[i].class = class;
            out.file_heads[i].whole_extent = filetype::type_needs_whole_extent(name);
        }
    }
    Ok(())
}

/// Merge overlapping and adjacent regions into sorted extents.
#[must_use]
pub fn coalesce(regions: &[Region]) -> Vec<Extent> {
    let mut sorted: Vec<(u64, u64)> = regions
        .iter()
        .filter(|r| r.len > 0)
        .map(|r| (r.offset, r.end()))
        .collect();
    sorted.sort_unstable();
    let mut extents: Vec<Extent> = Vec::new();
    for (start, end) in sorted {
        match extents.last_mut() {
            Some(last) if start <= last.offset + last.len => {
                last.len = end.max(last.offset + last.len) - last.offset;
            }
            _ => extents.push(Extent {
                offset: start,
                len: end - start,
            }),
        }
    }
    extents
}

/// A filesystem prober: identifies the volume from its first bytes and records its metadata regions.
type Probe = fn(&Vol<'_>, &[u8], &mut Scan) -> Result<Option<Filesystem>, FsError>;

/// Probers in the order tried. Types with a strict boot-sector check come first.
const PROBES: [Probe; 15] = [
    ntfs::probe,
    exfat::probe,
    fat::probe,
    ext::probe,
    apple::probe_hfs,
    apple::probe_apfs,
    xfs::probe,
    btrfs::probe,
    other::probe_luks,
    other::probe_lvm,
    other::probe_md,
    other::probe_swap,
    other::probe_zfs,
    other::probe_refs,
    other::probe_bitlocker,
];

fn probe_filesystem(vol: &Vol<'_>, head: &[u8], out: &mut Scan) -> Result<Option<Filesystem>, FsError> {
    for probe in PROBES {
        if let Some(fs) = probe(vol, head, out)? {
            return Ok(Some(fs));
        }
    }
    Ok(None)
}

/// Regions and warnings collected during a scan.
#[derive(Debug, Default)]
pub(crate) struct Scan {
    regions: Vec<Region>,
    file_heads: Vec<FileHead>,
    resident_files: usize,
    warnings: Vec<String>,
    /// Keep each file's name and path ([`FileHead::path`]).
    names: bool,
}

impl Scan {
    pub(crate) fn warn(&mut self, message: impl Into<String>) {
        self.warnings.push(message.into());
    }

    /// True when the scan keeps file names ([`scan_with_names`]).
    pub(crate) fn names(&self) -> bool {
        self.names
    }

    /// Number of file heads recorded so far: the index the next one gets.
    pub(crate) fn heads(&self) -> usize {
        self.file_heads.len()
    }

    /// Put the folder path `dir` in front of the name of the head at index `i`, when the scan keeps
    /// names and that head was recorded.
    pub(crate) fn place(&mut self, i: usize, dir: &str) {
        if !self.names {
            return;
        }
        if let Some(h) = self.file_heads.get_mut(i) {
            h.path = format!("{dir}/{}", h.path);
        }
    }

    /// Set the path of the head at index `i`, when the scan keeps names.
    pub(crate) fn set_path(&mut self, i: usize, path: String) {
        if !self.names {
            return;
        }
        if let Some(h) = self.file_heads.get_mut(i) {
            h.path = path;
        }
    }

    /// Count a file whose whole content lies inside the located metadata.
    pub(crate) fn resident_file(&mut self) {
        self.resident_files += 1;
    }
}

/// A byte range of the device that holds one volume: the whole device or one partition. Reads are
/// addressed relative to the volume start and bounded by its length.
pub(crate) struct Vol<'a> {
    dev: &'a dyn BlockDevice,
    start: u64,
    len: u64,
    partition: Option<u32>,
}

impl<'a> Vol<'a> {
    pub(crate) fn new(dev: &'a dyn BlockDevice, start: u64, len: u64, partition: Option<u32>) -> Self {
        Self {
            dev,
            start,
            len,
            partition,
        }
    }

    /// Length of the volume in bytes.
    pub(crate) fn len(&self) -> u64 {
        self.len
    }

    /// Logical sector size of the device.
    pub(crate) fn sector_bytes(&self) -> u64 {
        u64::from(self.dev.sector_bytes())
    }

    /// The first [`HEAD_BYTES`] of the volume (less on a smaller volume).
    pub(crate) fn head(&self) -> Result<Vec<u8>, FsError> {
        let len = self.len.min(HEAD_BYTES) as usize;
        Ok(self.read(0, len)?.unwrap_or_default())
    }

    /// `len` bytes at `offset` within the volume, or `None` when the range reaches past its end.
    pub(crate) fn read(&self, offset: u64, len: usize) -> Result<Option<Vec<u8>>, FsError> {
        let Some(end) = offset.checked_add(len as u64) else {
            return Ok(None);
        };
        if end > self.len {
            return Ok(None);
        }
        if len == 0 {
            return Ok(Some(Vec::new()));
        }
        let sector = self.sector_bytes();
        let abs = self.start + offset;
        let first = abs / sector * sector;
        let last = ((abs + len as u64).div_ceil(sector) * sector).min(self.dev.size_bytes());
        if last <= first {
            return Ok(None);
        }
        let mut buf = vec![0u8; (last - first) as usize];
        self.dev.read_at(first, &mut buf)?;
        let skip = (abs - first) as usize;
        if skip + len > buf.len() {
            return Ok(None);
        }
        buf.drain(..skip);
        buf.truncate(len);
        Ok(Some(buf))
    }

    /// Record a warning about this volume.
    pub(crate) fn warn(&self, out: &mut Scan, message: impl AsRef<str>) {
        let message = message.as_ref();
        out.warn(match self.partition {
            Some(n) => format!("partition {n}: {message}"),
            None => message.to_owned(),
        });
    }

    /// Record a region of `len` bytes at `offset` within the volume. The range is clipped to the volume
    /// (with a warning) and widened to whole device sectors.
    pub(crate) fn region(
        &self,
        out: &mut Scan,
        kind: RegionKind,
        detail: impl Into<String>,
        offset: u64,
        len: u64,
    ) {
        let detail = detail.into();
        let name = Region {
            offset,
            len,
            phase: kind.phase(),
            kind,
            detail: detail.clone(),
            partition: self.partition,
        }
        .to_string();
        if len == 0 {
            return;
        }
        let Some(end) = offset.checked_add(len) else {
            self.warn(out, format!("{name} has an impossible size and is skipped"));
            return;
        };
        if offset >= self.len {
            self.warn(
                out,
                format!("{name} lies past the end of the volume and is skipped"),
            );
            return;
        }
        let end = if end > self.len {
            self.warn(
                out,
                format!("{name} reaches past the end of the volume and is cut there"),
            );
            self.len
        } else {
            end
        };
        let sector = self.sector_bytes();
        let first = (self.start + offset) / sector * sector;
        let last = ((self.start + end).div_ceil(sector) * sector).min(self.dev.size_bytes());
        if last <= first {
            return;
        }
        out.regions.push(Region {
            offset: first,
            len: last - first,
            phase: kind.phase(),
            kind,
            detail,
            partition: self.partition,
        });
    }

    /// Record the first extent of a file: `len` bytes at `offset` within the volume, the start of
    /// `size` bytes of content. The range is cut at the end of the volume and widened to whole device
    /// sectors. Returns `false`, recording nothing, when the extent starts past the end of the volume.
    pub(crate) fn file_head(&self, out: &mut Scan, offset: u64, len: u64, size: u64, name: &str) -> bool {
        if offset >= self.len {
            return false;
        }
        let end = offset.saturating_add(len).min(self.len);
        if end <= offset || size == 0 {
            return true;
        }
        let sector = self.sector_bytes();
        let first = (self.start + offset) / sector * sector;
        let last = ((self.start + end).div_ceil(sector) * sector).min(self.dev.size_bytes());
        if last <= first {
            return true;
        }
        let ext = filetype::extension(name);
        out.file_heads.push(FileHead {
            offset: first,
            len: last - first,
            size,
            partition: self.partition,
            class: filetype::class_of_extension(&ext).unwrap_or_default(),
            whole_extent: filetype::needs_whole_extent(&ext),
            ext,
            path: if out.names { name.to_owned() } else { String::new() },
        });
        true
    }
}

/// Most folders a path is followed up through, so that a damaged parent link cannot loop.
const MAX_PATH_DEPTH: usize = 256;

/// The folders a filesystem walk found, by number, with their parent folder and name: the full paths
/// of `scan --names` for filesystems that store a parent folder per file (NTFS, HFS+, APFS, ext,
/// Btrfs). Filled only when the scan keeps names.
#[derive(Debug, Default)]
pub(crate) struct Folders {
    root: u64,
    folders: HashMap<u64, (u64, String)>,
    /// Heads waiting for their path: head index, parent folder, name.
    heads: Vec<(usize, u64, String)>,
}

impl Folders {
    /// No folders yet; `root` is the number of the root folder, where a path starts.
    pub(crate) fn new(root: u64) -> Self {
        Self {
            root,
            ..Self::default()
        }
    }

    /// Folder `id`, named `name`, in folder `parent`.
    pub(crate) fn folder(&mut self, id: u64, parent: u64, name: String) {
        if id != self.root {
            self.folders.insert(id, (parent, name));
        }
    }

    /// The head that `out` recorded at index `i` (if it did), named `name`, lies in folder `parent`.
    pub(crate) fn head(&mut self, out: &Scan, i: usize, parent: u64, name: &str) {
        if out.names && i < out.heads() {
            self.heads.push((i, parent, name.to_owned()));
        }
    }

    /// `/folder/…/name` for `name` in folder `parent`; `?/` in front when a folder above is not
    /// known or the chain does not reach the root.
    pub(crate) fn path(&self, parent: u64, name: &str) -> String {
        let mut parts: Vec<&str> = vec![name];
        let mut at = parent;
        for _ in 0..MAX_PATH_DEPTH {
            if at == self.root {
                parts.push("");
                parts.reverse();
                return parts.join("/");
            }
            let Some((up, folder)) = self.folders.get(&at) else {
                break;
            };
            parts.push(folder);
            at = *up;
        }
        parts.push("?");
        parts.reverse();
        parts.join("/")
    }

    /// Give every head recorded through [`Folders::head`] its full path.
    pub(crate) fn finish(self, out: &mut Scan) {
        for (i, parent, name) in &self.heads {
            let path = self.path(*parent, name);
            out.set_path(*i, path);
        }
    }
}

/// Little-endian `u16` at `off`, or 0 when out of range.
pub(crate) fn le16(b: &[u8], off: usize) -> u16 {
    b.get(off..off + 2)
        .map_or(0, |s| u16::from_le_bytes([s[0], s[1]]))
}

/// Little-endian `u32` at `off`, or 0 when out of range.
pub(crate) fn le32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map_or(0, |s| u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
}

/// Little-endian `u64` at `off`, or 0 when out of range.
pub(crate) fn le64(b: &[u8], off: usize) -> u64 {
    b.get(off..off + 8).map_or(0, |s| {
        u64::from_le_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

/// Big-endian `u16` at `off`, or 0 when out of range.
pub(crate) fn be16(b: &[u8], off: usize) -> u16 {
    b.get(off..off + 2)
        .map_or(0, |s| u16::from_be_bytes([s[0], s[1]]))
}

/// Big-endian `u32` at `off`, or 0 when out of range.
pub(crate) fn be32(b: &[u8], off: usize) -> u32 {
    b.get(off..off + 4)
        .map_or(0, |s| u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

/// Big-endian `u64` at `off`, or 0 when out of range.
pub(crate) fn be64(b: &[u8], off: usize) -> u64 {
    b.get(off..off + 8).map_or(0, |s| {
        u64::from_be_bytes([s[0], s[1], s[2], s[3], s[4], s[5], s[6], s[7]])
    })
}

/// Text from a fixed-size, NUL- or space-padded byte field.
pub(crate) fn padded_text(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(&b[..end]).trim().to_owned()
}

/// Text from `chars` UTF-16LE code units starting at `off`, stopped at the first NUL.
pub(crate) fn utf16_text(b: &[u8], off: usize, chars: usize) -> String {
    let units: Vec<u16> = (0..chars)
        .map(|i| le16(b, off + 2 * i))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16_lossy(&units).trim().to_owned()
}

/// Hex text of a byte slice.
pub(crate) fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02X}")).collect()
}

/// UUID text (big-endian byte order, as ext, XFS and LUKS store it).
pub(crate) fn uuid_text(b: &[u8]) -> String {
    if b.len() < 16 {
        return String::new();
    }
    format!(
        "{}-{}-{}-{}-{}",
        hex(&b[0..4]),
        hex(&b[4..6]),
        hex(&b[6..8]),
        hex(&b[8..10]),
        hex(&b[10..16])
    )
}

/// GUID text (mixed-endian byte order, as GPT stores it).
pub(crate) fn guid_text(b: &[u8]) -> String {
    if b.len() < 16 {
        return String::new();
    }
    format!(
        "{:08X}-{:04X}-{:04X}-{}-{}",
        le32(b, 0),
        le16(b, 4),
        le16(b, 6),
        hex(&b[8..10]),
        hex(&b[10..16])
    )
}

/// CRC-32 (IEEE 802.3), as GPT uses it.
pub(crate) fn crc32(data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in data {
        crc = TABLE[((crc ^ u32::from(byte)) & 0xFF) as usize] ^ (crc >> 8);
    }
    crc ^ 0xFFFF_FFFF
}

/// A run of consecutive device-relative byte ranges, merged as they are added.
#[derive(Debug, Default)]
pub(crate) struct Runs(Vec<(u64, u64)>);

impl Runs {
    /// Add `len` bytes at `offset`, extending the last run when the range continues it.
    pub(crate) fn push(&mut self, offset: u64, len: u64) {
        if len == 0 {
            return;
        }
        match self.0.last_mut() {
            Some((o, l)) if *o + *l == offset => *l += len,
            _ => self.0.push((offset, len)),
        }
    }

    /// The runs in order.
    pub(crate) fn into_vec(self) -> Vec<(u64, u64)> {
        self.0
    }
}

/// Bytes a [`Window`] caches around the last read.
const WINDOW_BYTES: u64 = 256 * 1024;

/// A cached window of the volume for many small reads that cluster together, such as the entries of a
/// file allocation table or the records of an inode table. Every read that falls outside the cached
/// bytes loads a new window of [`WINDOW_BYTES`] around it.
pub(crate) struct Window<'v, 'a> {
    vol: &'v Vol<'a>,
    start: u64,
    data: Vec<u8>,
}

impl<'v, 'a> Window<'v, 'a> {
    pub(crate) fn new(vol: &'v Vol<'a>) -> Self {
        Self {
            vol,
            start: 0,
            data: Vec::new(),
        }
    }

    /// `len` bytes at `offset` within the volume, or `None` when the range reaches past its end.
    pub(crate) fn read(&mut self, offset: u64, len: usize) -> Result<Option<&[u8]>, FsError> {
        let Some(end) = offset.checked_add(len as u64) else {
            return Ok(None);
        };
        if offset < self.start || end > self.start + self.data.len() as u64 {
            let start = offset / WINDOW_BYTES * WINDOW_BYTES;
            if start >= self.vol.len() {
                return Ok(None);
            }
            let want = (end - start).max(WINDOW_BYTES).min(self.vol.len() - start) as usize;
            let Some(data) = self.vol.read(start, want)? else {
                return Ok(None);
            };
            self.start = start;
            self.data = data;
        }
        let from = (offset - self.start) as usize;
        Ok(self.data.get(from..from + len))
    }
}

/// Record each run as a region of `kind`, numbered `run i of n` when there are several.
pub(crate) fn regions_from_runs(
    vol: &Vol<'_>,
    out: &mut Scan,
    kind: RegionKind,
    name: &str,
    runs: &[(u64, u64)],
) {
    let n = runs.len();
    for (i, &(offset, len)) in runs.iter().enumerate() {
        let detail = if n > 1 {
            if name.is_empty() {
                format!("run {} of {n}", i + 1)
            } else {
                format!("{name}, run {} of {n}", i + 1)
            }
        } else {
            name.to_owned()
        };
        vol.region(out, kind, detail, offset, len);
    }
}
