//! Scans of synthetic images: every structure the readers locate is checked against the position the
//! fixture wrote it to.

use super::fixtures::{
    self, ApfsFile, BtrfsFile, ExFatFile, Ext, ExtFile, ExtJournal, ExtMap, Fat, FatFile, HfsFile, Image,
    Ntfs, NtfsFile, XfsInode,
};
use super::*;
use crate::block::{FileDisk, MemDisk, TempImage};
use crate::filetype::FileClass;

const KIB: u64 = 1024;
const MIB: u64 = 1 << 20;

fn regions(layout: &Layout, partition: Option<u32>, kind: RegionKind, detail: &str) -> Vec<(u64, u64)> {
    layout
        .regions_of(partition)
        .filter(|r| r.kind == kind && r.detail.contains(detail))
        .map(|r| (r.offset, r.len))
        .collect()
}

#[track_caller]
fn assert_region(
    layout: &Layout,
    partition: Option<u32>,
    kind: RegionKind,
    detail: &str,
    offset: u64,
    len: u64,
) {
    let found = regions(layout, partition, kind, detail);
    assert!(
        found.contains(&(offset, len)),
        "no {kind} ({detail}) region at {offset}+{len} for partition {partition:?}; found {found:?}\nwarnings: {:?}",
        layout.warnings
    );
}

fn fs_of(layout: &Layout, number: u32) -> &Filesystem {
    layout
        .partitions
        .iter()
        .find(|p| p.number == number)
        .and_then(|p| p.filesystem.as_ref())
        .unwrap_or_else(|| panic!("partition {number} has no filesystem: {layout:?}"))
}

fn check_invariants(layout: &Layout) {
    let sector = u64::from(layout.sector_bytes);
    for r in &layout.regions {
        assert_eq!(r.offset % sector, 0, "{r:?}");
        assert_eq!(r.len % sector, 0, "{r:?}");
        assert!(r.end() <= layout.size_bytes, "{r:?}");
        assert_eq!(r.phase, r.kind.phase());
    }
    assert!(layout.regions.windows(2).all(|w| w[0].offset <= w[1].offset));
    assert!(layout
        .extents
        .windows(2)
        .all(|w| w[0].offset + w[0].len < w[1].offset));
    assert_eq!(
        layout.metadata_bytes,
        layout.extents.iter().map(|e| e.len).sum::<u64>()
    );
    for r in &layout.regions {
        assert!(
            layout
                .extents
                .iter()
                .any(|e| e.offset <= r.offset && r.end() <= e.offset + e.len),
            "{r:?} not covered"
        );
    }
    for h in &layout.file_heads {
        assert_eq!(h.offset % sector, 0, "{h:?}");
        assert_eq!(h.len % sector, 0, "{h:?}");
        assert!(h.len > 0 && h.size > 0, "{h:?}");
        assert!(h.end() <= layout.size_bytes, "{h:?}");
    }
    assert!(layout.file_heads.windows(2).all(|w| w[0].offset <= w[1].offset));
    assert_eq!(
        layout.file_bytes,
        layout.file_heads.iter().map(|h| h.size).sum::<u64>()
    );
}

pub(crate) fn ntfs_spec<'a>(
    mft_runs: &'a [(u64, u64)],
    usn_runs: &'a [(Option<u64>, u64)],
    files: &'a [NtfsFile<'a>],
) -> Ntfs<'a> {
    Ntfs {
        bps: 512,
        cluster: 4096,
        record: 1024,
        mft_runs,
        mirror_lcn: 2,
        logfile_runs: &[(512, 128)],
        bitmap_runs: &[(256, 2)],
        usn_runs,
        label: "DataVol",
        files,
    }
}

/// A file of the synthetic NTFS volumes: in use, its `$DATA` stream in its own record.
pub(crate) fn file<'a>(name: &'a str, size: u64, runs: &'a [(Option<u64>, u64)]) -> NtfsFile<'a> {
    NtfsFile {
        name,
        size,
        runs,
        deleted: false,
        via_list: false,
        directory: false,
    }
}

/// A file of the synthetic FAT volumes, in use.
pub(crate) fn fat_file<'a>(name: &'a str, parent: Option<u32>, size: u64, chain: &'a [u32]) -> FatFile<'a> {
    FatFile {
        name,
        parent,
        size,
        chain,
        directory: false,
        deleted: false,
    }
}

/// A file of the synthetic exFAT volumes, in use; contiguous when `chain` is empty.
pub(crate) fn exfat_file<'a>(
    name: &'a str,
    parent: Option<u32>,
    size: u64,
    first: u32,
    chain: &'a [u32],
) -> ExFatFile<'a> {
    ExFatFile {
        name,
        parent,
        size,
        first,
        chain,
        directory: false,
        deleted: false,
    }
}

/// MBR disk of 64 MiB: NTFS, FAT32 and FAT12 primaries and an extended partition holding FAT16 and ext4.
fn mbr_image() -> (Image, u64) {
    let mut img = Image::new(64 * MIB as usize);
    fixtures::mbr(
        &mut img,
        &[
            (0x07, 2048, 32768),
            (0x0C, 34816, 16384),
            (0x05, 51200, 65536),
            (0x01, 118784, 4096),
        ],
    );
    fixtures::ebr(&mut img, 51200, (0x06, 2048, 14336), Some((16384, 16384)));
    fixtures::ebr(&mut img, 67584, (0x83, 2048, 14336), None);
    fixtures::ntfs(
        &mut img,
        MIB as usize,
        16 * MIB as usize,
        &ntfs_spec(
            &[(16, 64), (1024, 16)],
            &[(None, 8), (Some(2048), 4)],
            &[
                file("notes.txt", 100, &[]),
                file("photo.jpg", 8192, &[(Some(1536), 2)]),
            ],
        ),
    );
    let fat_sectors = fixtures::fat(
        &mut img,
        17 * MIB as usize,
        8 * MIB as usize,
        &Fat {
            bits: 32,
            bps: 512,
            spc: 1,
            reserved: 32,
            fats: 2,
            root_entries: 0,
            root_chain: &[2, 3, 7],
            label: "USBFAT",
            files: &[fat_file("PHOTO.JPG", None, 2000, &[100, 101, 102, 103])],
        },
    );
    fixtures::fat(
        &mut img,
        26 * MIB as usize,
        7 * MIB as usize,
        &Fat {
            bits: 16,
            bps: 512,
            spc: 2,
            reserved: 4,
            fats: 2,
            root_entries: 512,
            root_chain: &[],
            label: "OLDFAT",
            files: &[],
        },
    );
    fixtures::fat(
        &mut img,
        58 * MIB as usize,
        2 * MIB as usize,
        &Fat {
            bits: 12,
            bps: 512,
            spc: 1,
            reserved: 1,
            fats: 2,
            root_entries: 224,
            root_chain: &[],
            label: "FLOPPY",
            files: &[],
        },
    );
    fixtures::ext(
        &mut img,
        34 * MIB as usize,
        7 * MIB as usize,
        &Ext {
            block: 1024,
            blocks_per_group: 1024,
            inodes_per_group: 128,
            inode_size: 128,
            sparse_super: true,
            gdt_csum: true,
            uninit_groups: &[4, 6],
            extents_feature: true,
            journal: ExtJournal::Extents(&[(600, 100), (3000, 50)]),
            label: "linuxvol",
            files: &[],
        },
    );
    (img, fat_sectors)
}

#[test]
fn empty_disk_has_nothing() {
    let disk = MemDisk::new(4 * MIB, 512).expect("disk");
    let layout = scan(&disk).expect("scan");
    assert_eq!(layout.target, "RAM disk");
    assert_eq!(layout.scheme, Scheme::None);
    assert!(layout.partitions.is_empty());
    assert!(layout.whole_disk.is_none());
    assert!(layout.regions.is_empty());
    assert!(layout.extents.is_empty());
    assert_eq!(layout.metadata_bytes, 0);
    assert!(layout.warnings.is_empty());
}

#[test]
fn mbr_with_extended_chain_and_four_filesystems() {
    let (img, fat_sectors) = mbr_image();
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    assert_eq!(layout.scheme, Scheme::Mbr);
    assert_eq!(layout.disk_id, "CAFE1234");
    let numbers: Vec<u32> = layout.partitions.iter().map(|p| p.number).collect();
    assert_eq!(numbers, [1, 2, 4, 5, 6]);
    let p = &layout.partitions;
    assert_eq!(
        (p[0].offset, p[0].size_bytes, p[0].logical),
        (MIB, 16 * MIB, false)
    );
    assert_eq!((p[1].offset, p[1].size_bytes), (17 * MIB, 8 * MIB));
    assert_eq!((p[2].offset, p[2].size_bytes), (58 * MIB, 2 * MIB));
    assert_eq!(
        (p[3].offset, p[3].size_bytes, p[3].logical),
        (26 * MIB, 7 * MIB, true)
    );
    assert_eq!(
        (p[4].offset, p[4].size_bytes, p[4].logical),
        (34 * MIB, 7 * MIB, true)
    );
    assert_eq!(p[0].type_name, "NTFS or exFAT");
    assert_eq!(p[0].type_id, "07");
    assert_eq!(p[4].type_name, "Linux");
    assert_region(&layout, None, RegionKind::BootRecord, "MBR", 0, 512);
    assert_region(&layout, None, RegionKind::BootRecord, "EBR 1", 51200 * 512, 512);
    assert_region(&layout, None, RegionKind::BootRecord, "EBR 2", 67584 * 512, 512);

    let ntfs = fs_of(&layout, 1);
    assert_eq!(
        (ntfs.kind, ntfs.label.as_str(), ntfs.block_bytes),
        (FsKind::Ntfs, "DataVol", 4096)
    );
    assert_eq!(ntfs.size_bytes, 16 * MIB - 512);
    assert_eq!(ntfs.id, "123456789ABCDEF0");
    let v = MIB;
    assert_region(&layout, Some(1), RegionKind::BootSector, "", v, 512);
    assert_region(
        &layout,
        Some(1),
        RegionKind::BackupBootSector,
        "",
        v + 16 * MIB - 512,
        512,
    );
    assert_region(
        &layout,
        Some(1),
        RegionKind::Mft,
        "run 1 of 2",
        v + 64 * KIB,
        256 * KIB,
    );
    assert_region(
        &layout,
        Some(1),
        RegionKind::Mft,
        "run 2 of 2",
        v + 4 * MIB,
        64 * KIB,
    );
    assert_region(&layout, Some(1), RegionKind::MftMirror, "", v + 8 * KIB, 4 * KIB);
    assert_region(&layout, Some(1), RegionKind::LogFile, "", v + 2 * MIB, 512 * KIB);
    assert_region(&layout, Some(1), RegionKind::Bitmap, "", v + MIB, 8 * KIB);
    assert_region(
        &layout,
        Some(1),
        RegionKind::UsnJournal,
        "$J",
        v + 8 * MIB,
        16 * KIB,
    );
    assert_eq!(regions(&layout, Some(1), RegionKind::UsnJournal, "").len(), 1);
    // The NTFS file at LCN 1536, then PHOTO.JPG at cluster 100 of the FAT32 volume (512-byte clusters
    // behind 32 reserved sectors and two FATs).
    assert_eq!(
        bare(&layout.file_heads),
        [
            FileHead {
                offset: v + 1536 * 4096,
                len: 8192,
                size: 8192,
                partition: Some(1),
                ..FileHead::default()
            },
            FileHead {
                offset: 17 * MIB + (32 + 2 * fat_sectors + 98) * 512,
                len: 2048,
                size: 2000,
                partition: Some(2),
                ..FileHead::default()
            }
        ]
    );
    assert_eq!((layout.file_bytes, layout.resident_files), (8192 + 2000, 1));
    assert_eq!(layout.file_heads_of(Some(1)).count(), 1);
    assert_eq!(layout.file_heads_of(Some(2)).count(), 1);
    assert_eq!(layout.file_heads_of(Some(4)).count(), 0);

    let fat32 = fs_of(&layout, 2);
    assert_eq!(
        (fat32.kind, fat32.label.as_str(), fat32.block_bytes),
        (FsKind::Fat32, "USBFAT", 512)
    );
    assert_eq!(fat32.id, "1234-ABCD");
    assert_eq!(fat32.size_bytes, 8 * MIB);
    let v = 17 * MIB;
    assert_region(&layout, Some(2), RegionKind::BootSector, "FSInfo", v, 32 * 512);
    assert_region(
        &layout,
        Some(2),
        RegionKind::Fat,
        "copy 1 of 2",
        v + 32 * 512,
        fat_sectors * 512,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Fat,
        "copy 2 of 2",
        v + (32 + fat_sectors) * 512,
        fat_sectors * 512,
    );
    let data = v + (32 + 2 * fat_sectors) * 512;
    assert_region(
        &layout,
        Some(2),
        RegionKind::RootDirectory,
        "run 1 of 2",
        data,
        1024,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::RootDirectory,
        "run 2 of 2",
        data + 5 * 512,
        512,
    );

    let fat12 = fs_of(&layout, 4);
    assert_eq!((fat12.kind, fat12.label.as_str()), (FsKind::Fat12, "FLOPPY"));
    assert_region(&layout, Some(4), RegionKind::BootSector, "", 58 * MIB, 512);
    assert_eq!(regions(&layout, Some(4), RegionKind::Fat, "").len(), 2);
    assert_eq!(regions(&layout, Some(4), RegionKind::RootDirectory, "").len(), 1);

    let fat16 = fs_of(&layout, 5);
    assert_eq!(
        (fat16.kind, fat16.label.as_str(), fat16.block_bytes),
        (FsKind::Fat16, "OLDFAT", 1024)
    );
    let v = 26 * MIB;
    assert_region(&layout, Some(5), RegionKind::BootSector, "reserved", v, 4 * 512);
    let fat16_sectors = regions(&layout, Some(5), RegionKind::Fat, "copy 1")[0].1 / 512;
    assert_eq!(fat16_sectors, 29);
    assert_region(
        &layout,
        Some(5),
        RegionKind::RootDirectory,
        "",
        v + (4 + 2 * 29) * 512,
        512 * 32,
    );

    let ext4 = fs_of(&layout, 6);
    assert_eq!(
        (ext4.kind, ext4.label.as_str(), ext4.block_bytes),
        (FsKind::Ext4, "linuxvol", 1024)
    );
    assert_eq!(ext4.id, "ABABABAB-ABAB-ABAB-ABAB-ABABABABABAB");
    assert_eq!(ext4.size_bytes, 7 * MIB);
    let v = 34 * MIB;
    assert_region(&layout, Some(6), RegionKind::Superblock, "primary", v + KIB, KIB);
    for g in [1u64, 3, 5] {
        let start = v + (1 + g * 1024) * KIB;
        assert_region(
            &layout,
            Some(6),
            RegionKind::Superblock,
            &format!("backup, group {g}"),
            start,
            KIB,
        );
        assert_region(
            &layout,
            Some(6),
            RegionKind::GroupDescriptors,
            &format!("backup, group {g}"),
            start + KIB,
            KIB,
        );
    }
    assert_region(
        &layout,
        Some(6),
        RegionKind::GroupDescriptors,
        "primary",
        v + 2 * KIB,
        KIB,
    );
    assert_eq!(regions(&layout, Some(6), RegionKind::Superblock, "").len(), 4);
    for g in 0..7u64 {
        let start = v + (1 + g * 1024) * KIB;
        let k = if [0, 1, 3, 5].contains(&g) { 2 } else { 0 };
        assert_region(
            &layout,
            Some(6),
            RegionKind::Bitmap,
            &format!("block bitmap, group {g}"),
            start + k * KIB,
            KIB,
        );
        assert_region(
            &layout,
            Some(6),
            RegionKind::Bitmap,
            &format!("inode bitmap, group {g}"),
            start + (k + 1) * KIB,
            KIB,
        );
        let tables = regions(&layout, Some(6), RegionKind::InodeTable, &format!("group {g}"));
        if [4, 6].contains(&g) {
            assert!(tables.is_empty(), "group {g} is uninitialized: {tables:?}");
        } else {
            assert_eq!(tables, [(start + (k + 2) * KIB, 16 * KIB)], "group {g}");
        }
    }
    assert_region(
        &layout,
        Some(6),
        RegionKind::Journal,
        "run 1 of 2",
        v + 600 * KIB,
        100 * KIB,
    );
    assert_region(
        &layout,
        Some(6),
        RegionKind::Journal,
        "run 2 of 2",
        v + 3000 * KIB,
        50 * KIB,
    );
    assert!(layout.metadata_bytes > MIB, "{}", layout.metadata_bytes);
    assert!(layout.metadata_bytes < 2 * MIB, "{}", layout.metadata_bytes);
}

/// GPT disk of 48 MiB: exFAT, ext3 with a block-mapped journal, HFS+.
fn gpt_image() -> Image {
    let mut img = Image::new(48 * MIB as usize);
    fixtures::gpt(
        &mut img,
        512,
        &[
            (
                "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
                2048,
                34815,
                "EFI system partition",
            ),
            ("0FC63DAF-8483-4772-8E79-3D69D8477DE4", 34816, 63487, "home"),
            (
                "48465300-0000-11AA-AA11-00306543ECAC",
                63488,
                96255,
                "Macintosh HD",
            ),
        ],
    );
    fixtures::exfat(&mut img, MIB as usize, 16 * MIB as usize, 9, 3, 1, "EFI", &[]);
    let blocks: Vec<u64> = (1000..1016).collect();
    fixtures::ext(
        &mut img,
        17 * MIB as usize,
        14 * MIB as usize,
        &Ext {
            block: 4096,
            blocks_per_group: 32768,
            inodes_per_group: 256,
            inode_size: 256,
            sparse_super: false,
            gdt_csum: false,
            uninit_groups: &[],
            extents_feature: false,
            journal: ExtJournal::BlockMap {
                blocks: &blocks,
                indirect: 2000,
            },
            label: "home",
            files: &[],
        },
    );
    fixtures::hfsplus(
        &mut img,
        31 * MIB as usize,
        16 * MIB as usize,
        4096,
        [(1, 1), (2, 4), (6, 8), (14, 2)],
        Some((16, 17 * 4096, 64 * 4096)),
        &[],
    );
    img
}

#[test]
fn xfs_inode_chunks_directories_and_file_heads_are_located() {
    let mut img = Image::new(8 * MIB as usize);
    fixtures::xfs(&mut img, 0, 8 * MIB as usize, "xfsvol");
    // AG 1 starts at block 1024 (agblklog 10); filesystem block numbers carry the AG in the high bits.
    fixtures::xfs_inodes(
        &mut img,
        0,
        &[
            XfsInode {
                mode: 0x4000,
                size: 4096,
                extent: (0, 40, 1),
            },
            XfsInode {
                mode: 0x8000,
                size: 10_000,
                extent: (0, 100, 3),
            },
            XfsInode {
                mode: 0x8000,
                size: 20_000,
                extent: (0, (1 << 10) | 50, 5),
            },
            XfsInode {
                mode: 0x8000,
                size: 8192,
                extent: (1, 200, 1),
            },
        ],
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_region(
        &layout,
        None,
        RegionKind::InodeTable,
        "AG 0 inode chunk",
        16 * 4096,
        32 * KIB,
    );
    assert_region(&layout, None, RegionKind::Directory, "", 40 * 4096, 4096);
    let heads: Vec<(u64, u64, u64)> = layout
        .file_heads
        .iter()
        .map(|h| (h.offset, h.len, h.size))
        .collect();
    assert_eq!(
        heads,
        [(100 * 4096, 12_288, 10_000), ((1024 + 50) * 4096, 20_480, 20_000)]
    );
    assert!(
        layout
            .warnings
            .iter()
            .any(|w| w == "XFS AG 1 has no valid AGI; their inodes are not located"),
        "{:?}",
        layout.warnings
    );
}

#[test]
fn btrfs_file_heads_are_located() {
    let mut img = Image::new(24 * MIB as usize);
    fixtures::btrfs(
        &mut img,
        0,
        24 * MIB as usize,
        "btrfsvol",
        &[
            BtrfsFile {
                name: "ledger.csv",
                size: 10_000,
                extent: Some((0, 12_288)),
                compressed: false,
            },
            BtrfsFile {
                name: "clip.mp4",
                size: 1_000_000,
                extent: Some((MIB, 128 * KIB)),
                compressed: true,
            },
            BtrfsFile {
                name: "tiny.txt",
                size: 20,
                extent: None,
                compressed: false,
            },
        ],
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    let heads: Vec<(u64, u64, u64, &str)> = layout
        .file_heads
        .iter()
        .map(|h| (h.offset, h.len, h.size, h.ext.as_str()))
        .collect();
    assert_eq!(
        heads,
        [
            (16 * MIB, 12_288, 10_000, "csv"),
            (17 * MIB, 128 * KIB, 1_000_000, "mp4")
        ]
    );
    assert_eq!(layout.resident_files, 1);
}

/// An APFS container of 4 MiB with 4 KiB blocks, its object map at block 64 with the tree at 65, and one
/// volume holding `files`.
fn apfs_image(encrypted: bool, files: &[ApfsFile<'_>]) -> Image {
    let mut img = Image::new(4 * MIB as usize);
    fixtures::apfs(&mut img, 0, 4 * MIB as usize, 4096, (8, 16), (24, 32), (64, 65));
    fixtures::apfs_volume(&mut img, 0, 4096, 65, encrypted, files);
    img
}

#[test]
fn apfs_volumes_trees_and_file_heads_are_located() {
    let img = apfs_image(
        false,
        &[
            ApfsFile {
                name: "Taxes 2025.pdf",
                size: 10_000,
                extent: (200, 12_288),
            },
            ApfsFile {
                name: "IMG_0001.HEIC",
                size: 2_000_000,
                extent: (300, 2_002_944),
            },
        ],
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    assert_region(
        &layout,
        None,
        RegionKind::VolumeHeader,
        "volume superblock",
        70 * 4096,
        4096,
    );
    for b in [65, 71, 72, 73] {
        assert!(
            layout
                .regions
                .iter()
                .any(|r| r.kind == RegionKind::ObjectMap && r.offset <= b * 4096 && b * 4096 < r.end()),
            "block {b} is not metadata"
        );
    }
    let heads: Vec<(u64, u64, u64, &str, FileClass)> = layout
        .file_heads
        .iter()
        .map(|h| (h.offset, h.len, h.size, h.ext.as_str(), h.class))
        .collect();
    assert_eq!(
        heads,
        [
            (200 * 4096, 12_288, 10_000, "pdf", FileClass::Documents),
            (300 * 4096, 2_002_944, 2_000_000, "heic", FileClass::Images),
        ]
    );
}

#[test]
fn encrypted_apfs_volumes_are_reported() {
    let img = apfs_image(
        true,
        &[ApfsFile {
            name: "secret.txt",
            size: 100,
            extent: (200, 4096),
        }],
    );
    let layout = scan(&img.disk(512)).expect("scan");
    assert!(layout.file_heads.is_empty());
    assert!(
        layout
            .warnings
            .iter()
            .any(|w| w.contains("APFS volume \"Data\" is encrypted")),
        "{:?}",
        layout.warnings
    );
}

#[test]
fn hfsplus_file_heads_are_located() {
    let mut img = Image::new(16 * MIB as usize);
    fixtures::hfsplus(
        &mut img,
        0,
        16 * MIB as usize,
        4096,
        [(1, 1), (2, 4), (6, 8), (14, 2)],
        None,
        &[
            HfsFile {
                name: "Budget 2026.xlsx",
                size: 10_000,
                start: 100,
                blocks: 3,
            },
            HfsFile {
                name: "notes.txt",
                size: 300,
                start: 200,
                blocks: 1,
            },
            HfsFile {
                name: "film.mov",
                size: 9 * 4096,
                start: 300,
                blocks: 5,
            },
            HfsFile {
                name: "empty",
                size: 0,
                start: 0,
                blocks: 0,
            },
        ],
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    let heads: Vec<(u64, u64, u64, &str, FileClass, bool)> = layout
        .file_heads
        .iter()
        .map(|h| (h.offset, h.len, h.size, h.ext.as_str(), h.class, h.whole_extent))
        .collect();
    assert_eq!(
        heads,
        [
            (100 * 4096, 12_288, 10_000, "xlsx", FileClass::Documents, true),
            (200 * 4096, 4096, 300, "txt", FileClass::Documents, true),
            (300 * 4096, 5 * 4096, 9 * 4096, "mov", FileClass::Videos, false),
        ]
    );
    assert_eq!(layout.file_bytes, 10_000 + 300 + 9 * 4096);
}

/// The paths `scan_with_names` gives the file heads, in offset order.
fn paths(img: Image) -> Vec<String> {
    scan_with_names(&img.disk(512))
        .expect("scan")
        .file_heads
        .into_iter()
        .map(|h| h.path)
        .collect()
}

#[test]
fn hfsplus_names_give_full_paths_on_the_screen_only() {
    let mut img = Image::new(16 * MIB as usize);
    let file = |name, start| HfsFile {
        name,
        size: 5000,
        start,
        blocks: 2,
    };
    fixtures::hfsplus(
        &mut img,
        0,
        16 * MIB as usize,
        4096,
        [(1, 1), (2, 4), (6, 8), (14, 2)],
        None,
        &[
            file("Documents/Taxes/2025.pdf", 100),
            file("Documents/notes.txt", 200),
            file("photo.jpg", 300),
        ],
    );
    let disk = img.disk(512);
    let named = scan_with_names(&disk).expect("scan");
    let got: Vec<&str> = named.file_heads.iter().map(|h| h.path.as_str()).collect();
    assert_eq!(
        got,
        ["/Documents/Taxes/2025.pdf", "/Documents/notes.txt", "/photo.jpg"]
    );
    // The ordinary scan keeps no names, and the paths never reach the JSON form.
    let plain = scan(&disk).expect("scan");
    assert!(plain.file_heads.iter().all(|h| h.path.is_empty()));
    let json = serde_json::to_string(&named).expect("json");
    assert!(!json.contains("Taxes") && !json.contains("notes"), "{json}");
    let back: Layout = serde_json::from_str(&json).expect("parse");
    assert!(back.file_heads.iter().all(|h| h.path.is_empty()));
    assert_eq!(bare(&back.file_heads), bare(&plain.file_heads));
}

#[test]
fn ntfs_names_give_full_paths() {
    let files = [
        NtfsFile {
            directory: true,
            ..file("Docs", 0, &[(Some(1300), 1)])
        },
        NtfsFile {
            directory: true,
            ..file("Docs/2019", 0, &[(Some(1310), 1)])
        },
        file("Docs/2019/report.docx", 10_000, &[(Some(1000), 3)]),
        file("Docs/plan.xlsx", 9000, &[(Some(1100), 3)]),
        file("top.bin", 8192, &[(Some(1200), 2)]),
    ];
    let mut img = Image::new(8 * MIB as usize);
    fixtures::ntfs(
        &mut img,
        0,
        8 * MIB as usize,
        &ntfs_spec(&[(16, 64)], &[(Some(700), 4)], &files),
    );
    assert_eq!(
        paths(img),
        ["/Docs/2019/report.docx", "/Docs/plan.xlsx", "/top.bin"]
    );
}

#[test]
fn fat_exfat_apfs_and_btrfs_names_give_full_paths() {
    let fat_files = [
        fat_file("A.TXT", None, 5000, &[10, 11, 12, 13, 14]),
        FatFile {
            directory: true,
            ..fat_file("SUB", None, 0, &[40])
        },
        fat_file("C.DAT", Some(40), 1024, &[50]),
    ];
    let mut img = Image::new(8 * MIB as usize);
    fixtures::fat(
        &mut img,
        0,
        8 * MIB as usize,
        &Fat {
            bits: 16,
            bps: 512,
            spc: 2,
            reserved: 4,
            fats: 2,
            root_entries: 512,
            root_chain: &[],
            label: "DATA",
            files: &fat_files,
        },
    );
    assert_eq!(paths(img), ["/A.TXT", "/SUB/C.DAT"]);

    let exfat_files = [
        exfat_file("contig.bin", None, 10_000, 10, &[]),
        ExFatFile {
            directory: true,
            ..exfat_file("sub", None, 4096, 40, &[])
        },
        exfat_file("inner.txt", Some(40), 100, 50, &[]),
    ];
    let mut img = Image::new(16 * MIB as usize);
    fixtures::exfat(&mut img, 0, 16 * MIB as usize, 9, 3, 1, "STICK2", &exfat_files);
    assert_eq!(paths(img), ["/contig.bin", "/sub/inner.txt"]);

    let img = apfs_image(
        false,
        &[ApfsFile {
            name: "Taxes 2025.pdf",
            size: 10_000,
            extent: (200, 12_288),
        }],
    );
    assert_eq!(paths(img), ["/Taxes 2025.pdf"]);

    let mut img = Image::new(24 * MIB as usize);
    fixtures::btrfs(
        &mut img,
        0,
        24 * MIB as usize,
        "btrfsvol",
        &[BtrfsFile {
            name: "ledger.csv",
            size: 10_000,
            extent: Some((0, 12_288)),
            compressed: false,
        }],
    );
    assert_eq!(paths(img), ["/ledger.csv"]);
}

#[test]
fn a_path_with_an_unknown_or_looping_folder_is_marked() {
    let mut f = Folders::new(2);
    f.folder(10, 2, "a".to_owned());
    f.folder(11, 10, "b".to_owned());
    f.folder(20, 99, "lost".to_owned());
    f.folder(30, 31, "x".to_owned());
    f.folder(31, 30, "y".to_owned());
    assert_eq!(f.path(11, "c.txt"), "/a/b/c.txt");
    assert_eq!(f.path(2, "top.txt"), "/top.txt");
    assert_eq!(f.path(20, "d.txt"), "?/lost/d.txt");
    assert!(f.path(30, "e.txt").starts_with("?/"));
}

#[test]
fn gpt_with_backup_header_and_three_filesystems() {
    let layout = scan(&gpt_image().disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    assert_eq!(layout.scheme, Scheme::Gpt);
    assert_eq!(layout.disk_id, "12345678-9ABC-DEF0-1234-56789ABCDEF0");
    let p = &layout.partitions;
    assert_eq!(p.len(), 3);
    assert_eq!((p[0].number, p[0].offset, p[0].size_bytes), (1, MIB, 16 * MIB));
    assert_eq!(p[0].type_name, "EFI system");
    assert_eq!(p[0].type_id, "C12A7328-F81F-11D2-BA4B-00A0C93EC93B");
    assert_eq!(p[0].name, "EFI system partition");
    assert_eq!(
        (p[1].number, p[1].type_name.as_str(), p[1].name.as_str()),
        (2, "Linux filesystem", "home")
    );
    assert_eq!(
        (p[2].number, p[2].type_name.as_str(), p[2].name.as_str()),
        (3, "Apple HFS+", "Macintosh HD")
    );
    let last = 48 * MIB - 512;
    assert_region(&layout, None, RegionKind::BootRecord, "protective", 0, 512);
    assert_region(&layout, None, RegionKind::GptHeader, "primary", 512, 512);
    assert_region(&layout, None, RegionKind::GptEntries, "primary", 1024, 16 * KIB);
    assert_region(
        &layout,
        None,
        RegionKind::GptEntries,
        "backup",
        last - 16 * KIB,
        16 * KIB,
    );
    assert_region(&layout, None, RegionKind::GptHeader, "backup", last, 512);
    assert_eq!(layout.regions_of(None).count(), 5);

    let exfat = fs_of(&layout, 1);
    assert_eq!(
        (exfat.kind, exfat.label.as_str(), exfat.block_bytes),
        (FsKind::ExFat, "EFI", 4096)
    );
    assert_eq!(exfat.id, "BEEF-0042");
    assert_eq!(exfat.size_bytes, 16 * MIB);
    let v = MIB;
    assert_region(&layout, Some(1), RegionKind::BootSector, "main", v, 12 * 512);
    assert_region(
        &layout,
        Some(1),
        RegionKind::BackupBootSector,
        "backup",
        v + 12 * 512,
        12 * 512,
    );
    assert_region(&layout, Some(1), RegionKind::Fat, "", v + 24 * 512, 33 * 512);
    assert_eq!(regions(&layout, Some(1), RegionKind::Fat, "").len(), 1);
    let heap = v + 64 * 512;
    assert_region(
        &layout,
        Some(1),
        RegionKind::RootDirectory,
        "",
        heap + 2 * 4096,
        2 * 4096,
    );
    assert_region(&layout, Some(1), RegionKind::Bitmap, "allocation", heap, 4096);
    assert_region(&layout, Some(1), RegionKind::UpcaseTable, "", heap + 4096, 4096);

    let ext3 = fs_of(&layout, 2);
    assert_eq!(
        (ext3.kind, ext3.label.as_str(), ext3.block_bytes),
        (FsKind::Ext3, "home", 4096)
    );
    let v = 17 * MIB;
    assert_region(
        &layout,
        Some(2),
        RegionKind::Superblock,
        "primary",
        v + 1024,
        1024,
    );
    assert_eq!(regions(&layout, Some(2), RegionKind::Superblock, "").len(), 1);
    assert_region(
        &layout,
        Some(2),
        RegionKind::GroupDescriptors,
        "primary",
        v + 4096,
        4096,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Bitmap,
        "block bitmap, group 0",
        v + 2 * 4096,
        4096,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Bitmap,
        "inode bitmap, group 0",
        v + 3 * 4096,
        4096,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::InodeTable,
        "group 0",
        v + 4 * 4096,
        64 * KIB,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Journal,
        "",
        v + 1000 * 4096,
        16 * 4096,
    );
    assert_eq!(regions(&layout, Some(2), RegionKind::Journal, "").len(), 1);

    let hfs = fs_of(&layout, 3);
    assert_eq!(
        (hfs.kind, hfs.block_bytes, hfs.size_bytes),
        (FsKind::HfsPlus, 4096, 16 * MIB)
    );
    assert_eq!(hfs.id, "A5A5A5A5A5A5A5A5");
    let v = 31 * MIB;
    assert_region(&layout, Some(3), RegionKind::VolumeHeader, "", v + 1024, 512);
    assert_region(
        &layout,
        Some(3),
        RegionKind::VolumeHeader,
        "alternate",
        v + 16 * MIB - 1024,
        512,
    );
    assert_region(&layout, Some(3), RegionKind::AllocationFile, "", v + 4096, 4096);
    assert_region(
        &layout,
        Some(3),
        RegionKind::ExtentsFile,
        "",
        v + 2 * 4096,
        4 * 4096,
    );
    assert_region(
        &layout,
        Some(3),
        RegionKind::CatalogFile,
        "",
        v + 6 * 4096,
        8 * 4096,
    );
    assert_region(
        &layout,
        Some(3),
        RegionKind::AttributesFile,
        "",
        v + 14 * 4096,
        2 * 4096,
    );
    assert_region(
        &layout,
        Some(3),
        RegionKind::Journal,
        "info block",
        v + 16 * 4096,
        4096,
    );
    assert_region(
        &layout,
        Some(3),
        RegionKind::Journal,
        "",
        v + 17 * 4096,
        64 * 4096,
    );
}

#[test]
fn damaged_primary_gpt_header_falls_back_to_the_backup() {
    let mut img = gpt_image();
    img.bytes[512 + 40] ^= 0xFF;
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.scheme, Scheme::Gpt);
    assert_eq!(layout.partitions.len(), 3);
    assert_eq!(layout.partitions[2].name, "Macintosh HD");
    assert!(
        layout
            .warnings
            .iter()
            .any(|w| w.contains("primary GPT header is damaged (bad header checksum)")),
        "{:?}",
        layout.warnings
    );
    assert_region(&layout, None, RegionKind::GptHeader, "primary", 512, 512);
    assert_region(
        &layout,
        None,
        RegionKind::GptHeader,
        "backup",
        48 * MIB - 512,
        512,
    );
    assert_region(&layout, None, RegionKind::GptEntries, "primary", 1024, 16 * KIB);

    let mut img = gpt_image();
    img.bytes[512..1024].fill(0);
    img.bytes[48 * MIB as usize - 512..].fill(0);
    let layout = scan(&img.disk(512)).expect("scan");
    assert_eq!(layout.scheme, Scheme::Mbr, "only the protective MBR is left");
    assert_eq!(layout.partitions[0].type_name, "GPT protective");
}

#[test]
fn four_kib_sectors_align_every_region() {
    let mut img = Image::new(32 * MIB as usize);
    let sectors = 32 * MIB / 4096;
    fixtures::gpt(
        &mut img,
        4096,
        &[
            (
                "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
                256,
                256 + 16 * 256 - 1,
                "Data",
            ),
            (
                "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
                17 * 256,
                sectors - 7,
                "root",
            ),
        ],
    );
    fixtures::ntfs(
        &mut img,
        MIB as usize,
        16 * MIB as usize,
        &Ntfs {
            bps: 4096,
            cluster: 4096,
            record: 4096,
            mft_runs: &[(16, 64)],
            mirror_lcn: 2,
            logfile_runs: &[(512, 128)],
            bitmap_runs: &[(256, 2)],
            usn_runs: &[(Some(2048), 4)],
            label: "Big",
            files: &[file("big.iso", 3 * MIB, &[(Some(1024), 768)])],
        },
    );
    let ext_size = ((sectors - 7) - 17 * 256 + 1) * 4096;
    fixtures::ext(
        &mut img,
        17 * MIB as usize,
        ext_size as usize,
        &Ext {
            block: 4096,
            blocks_per_group: 1024,
            inodes_per_group: 64,
            inode_size: 256,
            sparse_super: true,
            gdt_csum: true,
            uninit_groups: &[],
            extents_feature: true,
            journal: ExtJournal::Extents(&[(500, 64)]),
            label: "root",
            files: &[],
        },
    );
    let layout = scan(&img.disk(4096)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    assert_eq!(layout.sector_bytes, 4096);
    assert_region(&layout, None, RegionKind::BootRecord, "protective", 0, 4096);
    assert_region(&layout, None, RegionKind::GptHeader, "primary", 4096, 4096);
    assert_region(&layout, None, RegionKind::GptEntries, "primary", 8192, 16 * KIB);
    assert_region(
        &layout,
        None,
        RegionKind::GptEntries,
        "backup",
        32 * MIB - 5 * 4096,
        16 * KIB,
    );
    assert_region(
        &layout,
        None,
        RegionKind::GptHeader,
        "backup",
        32 * MIB - 4096,
        4096,
    );
    let ntfs = fs_of(&layout, 1);
    assert_eq!((ntfs.kind, ntfs.label.as_str()), (FsKind::Ntfs, "Big"));
    assert_eq!(ntfs.size_bytes, 16 * MIB - 4096);
    assert_region(&layout, Some(1), RegionKind::BootSector, "", MIB, 4096);
    assert_region(
        &layout,
        Some(1),
        RegionKind::BackupBootSector,
        "",
        17 * MIB - 4096,
        4096,
    );
    assert_region(&layout, Some(1), RegionKind::Mft, "", MIB + 64 * KIB, 256 * KIB);
    assert_region(
        &layout,
        Some(1),
        RegionKind::MftMirror,
        "",
        MIB + 8 * KIB,
        16 * KIB,
    );
    assert_region(
        &layout,
        Some(1),
        RegionKind::UsnJournal,
        "$J",
        MIB + 8 * MIB,
        16 * KIB,
    );
    assert_eq!(
        bare(&layout.file_heads),
        [FileHead {
            offset: MIB + 4 * MIB,
            len: 3 * MIB,
            size: 3 * MIB,
            partition: Some(1),
            ..FileHead::default()
        }]
    );
    let ext4 = fs_of(&layout, 2);
    assert_eq!(ext4.kind, FsKind::Ext4);
    assert_region(
        &layout,
        Some(2),
        RegionKind::Superblock,
        "primary",
        17 * MIB,
        4096,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Superblock,
        "backup, group 1",
        17 * MIB + 1024 * 4096,
        4096,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Journal,
        "",
        17 * MIB + 500 * 4096,
        64 * 4096,
    );
}

#[test]
fn filesystem_on_the_whole_disk_without_a_table() {
    let mut img = Image::new(8 * MIB as usize);
    fixtures::fat(
        &mut img,
        0,
        8 * MIB as usize,
        &Fat {
            bits: 32,
            bps: 512,
            spc: 8,
            reserved: 32,
            fats: 2,
            root_entries: 0,
            root_chain: &[2],
            label: "STICK",
            files: &[],
        },
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    assert_eq!(layout.scheme, Scheme::None);
    assert!(layout.partitions.is_empty());
    let fs = layout.whole_disk.as_ref().expect("whole-disk filesystem");
    assert_eq!(
        (fs.kind, fs.label.as_str(), fs.block_bytes),
        (FsKind::Fat32, "STICK", 4096)
    );
    assert!(layout.regions.iter().all(|r| r.partition.is_none()));
    assert_region(&layout, None, RegionKind::BootSector, "", 0, 16 * KIB);
    assert_eq!(regions(&layout, None, RegionKind::Fat, "").len(), 2);
    assert_eq!(regions(&layout, None, RegionKind::RootDirectory, "").len(), 1);
}

#[test]
fn ext2_without_a_journal() {
    let mut img = Image::new(4 * MIB as usize);
    fixtures::ext(
        &mut img,
        0,
        4 * MIB as usize,
        &Ext {
            block: 4096,
            blocks_per_group: 8192,
            inodes_per_group: 128,
            inode_size: 128,
            sparse_super: true,
            gdt_csum: false,
            uninit_groups: &[],
            extents_feature: false,
            journal: ExtJournal::None,
            label: "plain",
            files: &[],
        },
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    let fs = layout.whole_disk.as_ref().expect("ext2");
    assert_eq!((fs.kind, fs.label.as_str()), (FsKind::Ext2, "plain"));
    assert!(regions(&layout, None, RegionKind::Journal, "").is_empty());
    assert_region(&layout, None, RegionKind::Superblock, "primary", 1024, 1024);
    assert_region(
        &layout,
        None,
        RegionKind::InodeTable,
        "group 0",
        4 * 4096,
        16 * KIB,
    );
}

#[test]
fn partition_past_the_end_is_clamped_with_a_warning() {
    let mut img = Image::new(8 * MIB as usize);
    fixtures::mbr(&mut img, &[(0x07, 2048, u32::MAX - 2048)]);
    fixtures::ntfs(
        &mut img,
        MIB as usize,
        4 * MIB as usize,
        &ntfs_spec(&[(16, 64)], &[(Some(600), 2)], &[]),
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.partitions[0].size_bytes, u64::from(u32::MAX - 2048) * 512);
    assert_eq!(fs_of(&layout, 1).kind, FsKind::Ntfs);
    assert!(
        layout
            .warnings
            .iter()
            .any(|w| w.contains("partition 1 reaches past the end of the device")),
        "{:?}",
        layout.warnings
    );
    assert_region(
        &layout,
        Some(1),
        RegionKind::BackupBootSector,
        "",
        5 * MIB - 512,
        512,
    );
}

#[test]
fn boot_signature_without_a_table_is_reported() {
    let mut img = Image::new(MIB as usize);
    img.le16(510, 0xAA55);
    img.bytes[446] = 0x33;
    img.bytes[450] = 0x07;
    let layout = scan(&img.disk(512)).expect("scan");
    assert_eq!(layout.scheme, Scheme::None);
    assert!(layout.regions.is_empty());
    assert!(
        layout
            .warnings
            .iter()
            .any(|w| w.contains("no valid partition table")),
        "{:?}",
        layout.warnings
    );
}

#[test]
fn damaged_mft_record_keeps_the_boot_sectors() {
    let mut img = Image::new(8 * MIB as usize);
    fixtures::ntfs(&mut img, 0, 8 * MIB as usize, &ntfs_spec(&[(16, 64)], &[], &[]));
    img.bytes[64 * KIB as usize + 510] ^= 0xFF;
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.whole_disk.as_ref().map(|f| f.kind), Some(FsKind::Ntfs));
    assert!(layout
        .warnings
        .iter()
        .any(|w| w.contains("first $MFT record is damaged")));
    assert_region(&layout, None, RegionKind::BootSector, "", 0, 512);
    assert_region(
        &layout,
        None,
        RegionKind::BackupBootSector,
        "",
        8 * MIB - 512,
        512,
    );
    assert_region(&layout, None, RegionKind::Mft, "first record", 64 * KIB, 1024);
    assert!(regions(&layout, None, RegionKind::LogFile, "").is_empty());
    assert!(layout.file_heads.is_empty());
}

#[test]
fn ntfs_file_heads_are_located() {
    let files = [
        file("report.docx", 10_000, &[(Some(1000), 3)]),
        file("notes.txt", 300, &[]),
        file("video.mp4", 300 * 4096, &[(Some(1500), 100), (Some(1800), 200)]),
        file("sparse.bin", 65_536, &[(None, 4), (Some(1700), 12)]),
        NtfsFile {
            deleted: true,
            ..file("old.log", 4096, &[(Some(1900), 1)])
        },
        NtfsFile {
            via_list: true,
            ..file("fragmented.db", 20_000, &[(Some(1200), 5)])
        },
        file("empty.dat", 0, &[]),
        file("beyond.bin", 8192, &[(Some(5000), 2)]),
    ];
    let mut img = Image::new(8 * MIB as usize);
    fixtures::ntfs(
        &mut img,
        0,
        8 * MIB as usize,
        &ntfs_spec(&[(16, 64)], &[(Some(700), 4)], &files),
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.whole_disk.as_ref().map(|f| f.kind), Some(FsKind::Ntfs));
    let head = |lcn: u64, len: u64, size: u64| FileHead {
        offset: lcn * 4096,
        len,
        size,
        partition: None,
        ..FileHead::default()
    };
    assert_eq!(
        bare(&layout.file_heads),
        [
            head(1000, 12_288, 10_000),
            head(1200, 20_480, 20_000),
            head(1500, 100 * 4096, 300 * 4096),
            head(1700, 49_152, 65_536),
        ]
    );
    let exts: Vec<(&str, FileClass)> = layout
        .file_heads
        .iter()
        .map(|h| (h.ext.as_str(), h.class))
        .collect();
    assert!(exts.contains(&("docx", FileClass::Documents)), "{exts:?}");
    assert!(exts.contains(&("mp4", FileClass::Videos)), "{exts:?}");
    assert_eq!(layout.file_bytes, 10_000 + 20_000 + 300 * 4096 + 65_536);
    assert_eq!(layout.resident_files, 1);
    assert_eq!(
        layout.warnings,
        ["1 file record points past the end of the volume; those file heads are skipped"]
    );
}

#[test]
fn ntfs_directory_indexes_in_extension_records_are_located() {
    // Two directories with an index allocation each: one in the directory's own record, one moved to an
    // extension record and reached through the attribute list, as for a large directory.
    let files = [
        NtfsFile {
            directory: true,
            ..file("Small", 0, &[(Some(1300), 2)])
        },
        NtfsFile {
            directory: true,
            via_list: true,
            ..file("Large", 0, &[(Some(1400), 3), (Some(1600), 1)])
        },
    ];
    let mut img = Image::new(8 * MIB as usize);
    fixtures::ntfs(
        &mut img,
        0,
        8 * MIB as usize,
        &ntfs_spec(&[(16, 64)], &[(Some(700), 4)], &files),
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_region(&layout, None, RegionKind::Directory, "", 1300 * 4096, 2 * 4096);
    assert_region(&layout, None, RegionKind::Directory, "", 1400 * 4096, 3 * 4096);
    assert_region(&layout, None, RegionKind::Directory, "", 1600 * 4096, 4096);
    assert!(layout.file_heads.is_empty(), "{:?}", layout.file_heads);
}

#[test]
fn fat16_file_heads_are_located() {
    // 8 MiB, 1 KiB clusters: 33 FAT sectors, the data area from sector 102 (byte 52224).
    let files = [
        fat_file("A.TXT", None, 5000, &[10, 11, 12, 13, 14]),
        fat_file("B.BIN", None, 10_000, &[20, 21, 30, 31, 32, 33, 34, 35, 36, 37]),
        FatFile {
            directory: true,
            ..fat_file("SUB", None, 0, &[40])
        },
        fat_file("C.DAT", Some(40), 1024, &[50]),
        FatFile {
            deleted: true,
            ..fat_file("D.OLD", None, 100, &[60])
        },
        fat_file("E.NUL", None, 0, &[]),
        fat_file("F.FAR", None, 4096, &[8200]),
    ];
    let mut img = Image::new(8 * MIB as usize);
    let fat_sectors = fixtures::fat(
        &mut img,
        0,
        8 * MIB as usize,
        &Fat {
            bits: 16,
            bps: 512,
            spc: 2,
            reserved: 4,
            fats: 2,
            root_entries: 512,
            root_chain: &[],
            label: "DATA",
            files: &files,
        },
    );
    assert_eq!(fat_sectors, 33);
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.whole_disk.as_ref().map(|f| f.kind), Some(FsKind::Fat16));
    let data = (4 + 2 * 33 + 32) * 512;
    let head = |cluster: u64, len: u64, size: u64| FileHead {
        offset: data + (cluster - 2) * 1024,
        len,
        size,
        partition: None,
        ..FileHead::default()
    };
    assert_eq!(
        bare(&layout.file_heads),
        [head(10, 5120, 5000), head(20, 2048, 10_000), head(50, 1024, 1024)]
    );
    let exts: Vec<(&str, FileClass)> = layout
        .file_heads
        .iter()
        .map(|h| (h.ext.as_str(), h.class))
        .collect();
    assert!(exts.contains(&("txt", FileClass::Documents)), "{exts:?}");
    assert!(exts.iter().any(|(e, _)| *e == "bin"), "{exts:?}");
    // The subdirectory's cluster holds the names of the files in it: metadata.
    assert_region(&layout, None, RegionKind::Directory, "", data + 38 * 1024, 1024);
    assert_eq!((layout.file_bytes, layout.resident_files), (16_024, 0));
    assert_eq!(
        layout.warnings,
        ["1 directory entry points past the end of the volume; its file head is skipped"]
    );
}

#[test]
fn exfat_file_heads_are_located() {
    // 16 MiB, 4 KiB clusters: 33 FAT sectors from sector 24, the cluster heap from sector 64 (byte 32768).
    let files = [
        exfat_file("contig.bin", None, 10_000, 10, &[]),
        exfat_file("chained.bin", None, 12_000, 20, &[20, 21, 30]),
        ExFatFile {
            directory: true,
            ..exfat_file("sub", None, 4096, 40, &[])
        },
        exfat_file("inner.txt", Some(40), 100, 50, &[]),
        ExFatFile {
            deleted: true,
            ..exfat_file("old.bin", None, 500, 60, &[])
        },
        exfat_file("empty.txt", None, 0, 0, &[]),
        exfat_file("far.bin", None, 4096, 9000, &[]),
    ];
    let mut img = Image::new(16 * MIB as usize);
    fixtures::exfat(&mut img, 0, 16 * MIB as usize, 9, 3, 1, "STICK2", &files);
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.whole_disk.as_ref().map(|f| f.kind), Some(FsKind::ExFat));
    assert_region(&layout, None, RegionKind::Fat, "", 24 * 512, 33 * 512);
    let head = |cluster: u64, len: u64, size: u64| FileHead {
        offset: 32768 + (cluster - 2) * 4096,
        len,
        size,
        partition: None,
        ..FileHead::default()
    };
    assert_eq!(
        bare(&layout.file_heads),
        [
            head(10, 12_288, 10_000),
            head(20, 8192, 12_000),
            head(50, 4096, 100)
        ]
    );
    let exts: Vec<&str> = layout.file_heads.iter().map(|h| h.ext.as_str()).collect();
    assert!(exts.contains(&"bin") && exts.contains(&"txt"), "{exts:?}");
    assert_region(&layout, None, RegionKind::Directory, "", 32768 + 38 * 4096, 4096);
    assert_eq!((layout.file_bytes, layout.resident_files), (22_100, 0));
    assert_eq!(
        layout.warnings,
        ["1 directory entry points past the end of the volume; its file head is skipped"]
    );
}

#[test]
fn ext4_file_heads_are_located() {
    // 16 MiB, 4 KiB blocks, four groups of 1024 blocks with 64 inodes each; group 3 is uninitialized.
    let big: Vec<u64> = (1300..1314).collect();
    fn file(inode: u64, size: u64, map: ExtMap<'_>) -> ExtFile<'_> {
        ExtFile {
            inode,
            size,
            map,
            links: 1,
        }
    }
    let files = [
        file(12, 20_000, ExtMap::Extents(&[(1000, 5)])),
        file(13, 48_000, ExtMap::Extents(&[(1100, 2), (1200, 10)])),
        file(
            14,
            14 * 4096,
            ExtMap::Blocks {
                blocks: &big,
                indirect: 1400,
            },
        ),
        file(15, 100, ExtMap::Inline),
        ExtFile {
            links: 0,
            ..file(16, 4096, ExtMap::Extents(&[(1500, 1)]))
        },
        file(69, 12_288, ExtMap::Extents(&[(2000, 3)])),
        file(18, 4096, ExtMap::Extents(&[(5000, 1)])),
        file(19, 16_384, ExtMap::Extents(&[(3500, 32768 + 2), (3600, 2)])),
        file(197, 4096, ExtMap::Extents(&[(3700, 1)])),
    ];
    let mut img = Image::new(16 * MIB as usize);
    fixtures::ext(
        &mut img,
        0,
        16 * MIB as usize,
        &Ext {
            block: 4096,
            blocks_per_group: 1024,
            inodes_per_group: 64,
            inode_size: 256,
            sparse_super: true,
            gdt_csum: true,
            uninit_groups: &[3],
            extents_feature: true,
            journal: ExtJournal::Extents(&[(500, 64)]),
            label: "files",
            files: &files,
        },
    );
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert_eq!(layout.whole_disk.as_ref().map(|f| f.kind), Some(FsKind::Ext4));
    let head = |block: u64, len: u64, size: u64| FileHead {
        offset: block * 4096,
        len,
        size,
        partition: None,
        ..FileHead::default()
    };
    // Inode 16 has no links, 197 lies in the uninitialized group, 18 points past the volume, and the
    // first extent of 19 is unwritten.
    assert_eq!(
        bare(&layout.file_heads),
        [
            head(1000, 20_480, 20_000),
            head(1100, 8192, 48_000),
            head(1300, 14 * 4096, 14 * 4096),
            head(2000, 12_288, 12_288),
            head(3600, 8192, 16_384),
        ]
    );
    assert_eq!(
        (layout.file_bytes, layout.resident_files),
        (20_000 + 48_000 + 14 * 4096 + 12_288 + 16_384, 1)
    );
    assert_eq!(
        layout.warnings,
        ["1 inode points past the end of the volume; its file head is skipped"]
    );
}

#[test]
fn fat12_file_heads_are_located() {
    // 2 MiB, 512-byte clusters: 13 FAT sectors, 14 root sectors, the data area from sector 41.
    let files = [
        fat_file("X.TXT", None, 1500, &[5, 6, 7]),
        fat_file("Y.BIN", None, 600, &[9, 11]),
    ];
    let mut img = Image::new(2 * MIB as usize);
    let fat_sectors = fixtures::fat(
        &mut img,
        0,
        2 * MIB as usize,
        &Fat {
            bits: 12,
            bps: 512,
            spc: 1,
            reserved: 1,
            fats: 2,
            root_entries: 224,
            root_chain: &[],
            label: "FLOPPY2",
            files: &files,
        },
    );
    assert_eq!(fat_sectors, 13);
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    assert!(layout.warnings.is_empty(), "{:?}", layout.warnings);
    assert_eq!(layout.whole_disk.as_ref().map(|f| f.kind), Some(FsKind::Fat12));
    let data = (1 + 2 * 13 + 14) * 512;
    assert_eq!(
        bare(&layout.file_heads),
        [
            FileHead {
                offset: data + 3 * 512,
                len: 1536,
                size: 1500,
                partition: None,
                ..FileHead::default()
            },
            FileHead {
                offset: data + 7 * 512,
                len: 512,
                size: 600,
                partition: None,
                ..FileHead::default()
            }
        ]
    );
    assert_eq!(layout.file_bytes, 2100);
}

#[test]
fn containers_and_other_signatures() {
    let mut img = Image::new(64 * MIB as usize);
    let s = |mib: u64| mib * MIB / 512;
    fixtures::gpt(
        &mut img,
        512,
        &[
            ("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", s(1), s(21) - 1, "btrfs"),
            ("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", s(21), s(29) - 1, "xfs"),
            ("6A898CC3-1DD2-11B2-99A6-080020736631", s(29), s(31) - 1, "zfs"),
            ("CA7D7CCB-63ED-4C53-861C-1742536059CC", s(31), s(33) - 1, "luks1"),
            ("CA7D7CCB-63ED-4C53-861C-1742536059CC", s(33), s(37) - 1, "luks2"),
            ("E6D6D379-F507-44C2-A23C-238F2A3DF928", s(37), s(41) - 1, "lvm"),
            ("A19D880F-05FC-4D3B-A006-743F0F84911E", s(41), s(42) - 1, "md"),
            ("0657FD6D-A4AB-43C4-84E5-0933C84B4F4F", s(42), s(43) - 1, "swap"),
            ("7C3457EF-0000-11AA-AA11-00306543ECAC", s(43), s(47) - 1, "apfs"),
            ("EBD0A0A2-B9E5-4433-87C0-68B6B72699C7", s(47), s(49) - 1, "refs"),
            (
                "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
                s(49),
                s(50) - 1,
                "bitlocker",
            ),
        ],
    );
    let at = |mib: u64| (mib * MIB) as usize;
    fixtures::btrfs(&mut img, at(1), 20 * MIB as usize, "btrfsvol", &[]);
    fixtures::xfs(&mut img, at(21), 8 * MIB as usize, "xfsvol");
    fixtures::zfs(&mut img, at(29));
    fixtures::luks1(&mut img, at(31), 2048);
    fixtures::luks2(&mut img, at(33), 16 * KIB, 2 * MIB, "secret");
    fixtures::lvm(&mut img, at(37), 4 * MIB, (4096, MIB - 4096));
    fixtures::md(&mut img, at(41), "host:0");
    fixtures::swap(&mut img, at(42), 256, "swaplabel");
    fixtures::apfs(
        &mut img,
        at(43),
        4 * MIB as usize,
        4096,
        (8, 16),
        (24, 32),
        (64, 65),
    );
    fixtures::refs(&mut img, at(47), 2 * MIB as usize);
    fixtures::bitlocker(&mut img, at(49));
    let layout = scan(&img.disk(512)).expect("scan");
    check_invariants(&layout);
    let kinds: Vec<FsKind> = (1..=11).map(|n| fs_of(&layout, n).kind).collect();
    assert_eq!(
        kinds,
        [
            FsKind::Btrfs,
            FsKind::Xfs,
            FsKind::Zfs,
            FsKind::Luks,
            FsKind::Luks,
            FsKind::Lvm,
            FsKind::MdRaid,
            FsKind::Swap,
            FsKind::Apfs,
            FsKind::Refs,
            FsKind::BitLocker,
        ]
    );

    let btrfs = fs_of(&layout, 1);
    assert_eq!(
        (btrfs.label.as_str(), btrfs.block_bytes, btrfs.size_bytes),
        ("btrfsvol", 4096, 20 * MIB)
    );
    assert_eq!(btrfs.id, "77777777-7777-7777-7777-777777777777");
    let v = MIB;
    assert_region(
        &layout,
        Some(1),
        RegionKind::Superblock,
        "primary",
        v + 64 * KIB,
        4 * KIB,
    );
    assert_eq!(regions(&layout, Some(1), RegionKind::Superblock, "").len(), 1);
    assert_region(
        &layout,
        Some(1),
        RegionKind::MetadataChunk,
        "system chunk",
        v + MIB,
        4 * MIB,
    );
    assert_region(
        &layout,
        Some(1),
        RegionKind::MetadataChunk,
        "metadata chunk",
        v + 8 * MIB,
        8 * MIB,
    );
    assert_eq!(regions(&layout, Some(1), RegionKind::MetadataChunk, "").len(), 2);

    let xfs = fs_of(&layout, 2);
    assert_eq!(
        (xfs.label.as_str(), xfs.block_bytes, xfs.size_bytes),
        ("xfsvol", 4096, 8 * MIB)
    );
    let v = 21 * MIB;
    let agblocks = 8 * MIB / 4096 / 2;
    assert_region(&layout, Some(2), RegionKind::Superblock, "AG 0", v, 32 * KIB);
    assert_region(
        &layout,
        Some(2),
        RegionKind::Superblock,
        "AG 1",
        v + agblocks * 4096,
        32 * KIB,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::Journal,
        "internal log",
        v + (agblocks + 8) * 4096,
        64 * 4096,
    );
    assert_region(
        &layout,
        Some(2),
        RegionKind::InodeTable,
        "root inode chunk",
        v + 16 * 4096,
        32 * KIB,
    );

    let v = 29 * MIB;
    for (i, offset) in [0, 256 * KIB, 2 * MIB - 512 * KIB, 2 * MIB - 256 * KIB]
        .into_iter()
        .enumerate()
    {
        assert_region(
            &layout,
            Some(3),
            RegionKind::Label,
            &format!("vdev label {i}"),
            v + offset,
            256 * KIB,
        );
    }

    let luks1 = fs_of(&layout, 4);
    assert_eq!(luks1.id, "11111111-2222-3333-4444-555555555555");
    assert_region(&layout, Some(4), RegionKind::Header, "LUKS1", 31 * MIB, MIB);
    let luks2 = fs_of(&layout, 5);
    assert_eq!(
        (luks2.label.as_str(), luks2.id.as_str()),
        ("secret", "66666666-7777-8888-9999-000000000000")
    );
    assert_region(&layout, Some(5), RegionKind::Header, "LUKS2", 33 * MIB, 2 * MIB);

    let lvm = fs_of(&layout, 6);
    assert_eq!(
        (lvm.id.as_str(), lvm.size_bytes),
        ("abcdefghijklmnopqrstuvwxyz012345", 4 * MIB)
    );
    assert_region(&layout, Some(6), RegionKind::Header, "label", 37 * MIB + 512, 512);
    assert_region(
        &layout,
        Some(6),
        RegionKind::Header,
        "metadata area",
        37 * MIB + 4096,
        MIB - 4096,
    );

    let md = fs_of(&layout, 7);
    assert_eq!(
        (md.label.as_str(), md.id.as_str()),
        ("host:0", "42424242424242424242424242424242")
    );
    assert_region(
        &layout,
        Some(7),
        RegionKind::Header,
        "RAID",
        41 * MIB + 4096,
        4096,
    );

    let swap = fs_of(&layout, 8);
    assert_eq!(
        (swap.label.as_str(), swap.size_bytes, swap.block_bytes),
        ("swaplabel", 256 * 4096, 4096)
    );
    assert_eq!(swap.id, "11111111-1111-1111-1111-111111111111");
    assert_region(&layout, Some(8), RegionKind::Header, "swap", 42 * MIB, 4096);

    let apfs = fs_of(&layout, 9);
    assert_eq!((apfs.block_bytes, apfs.size_bytes), (4096, 4 * MIB));
    let v = 43 * MIB;
    assert_region(&layout, Some(9), RegionKind::VolumeHeader, "container", v, 4096);
    assert_region(
        &layout,
        Some(9),
        RegionKind::Checkpoints,
        "descriptor",
        v + 8 * 4096,
        16 * 4096,
    );
    assert_region(
        &layout,
        Some(9),
        RegionKind::Checkpoints,
        "data",
        v + 24 * 4096,
        32 * 4096,
    );
    assert_region(&layout, Some(9), RegionKind::ObjectMap, "", v + 64 * 4096, 4096);
    assert_region(
        &layout,
        Some(9),
        RegionKind::ObjectMap,
        "tree root",
        v + 65 * 4096,
        4096,
    );

    let refs = fs_of(&layout, 10);
    assert_eq!(
        (refs.block_bytes, refs.size_bytes, refs.id.as_str()),
        (4096, 2 * MIB, "0102030405060708")
    );
    assert_region(&layout, Some(10), RegionKind::BootSector, "", 47 * MIB, 512);
    assert_region(&layout, Some(11), RegionKind::BootSector, "", 49 * MIB, 512);

    for needle in [
        "ZFS pool metadata",
        "logical volumes inside",
        "array's filesystem",
        "object map",
        "ReFS metadata",
        "BitLocker",
        "no valid AGI",
    ] {
        assert!(
            layout.warnings.iter().any(|w| w.contains(needle)),
            "no warning about {needle}: {:?}",
            layout.warnings
        );
    }
    assert_eq!(layout.warnings.len(), 7, "{:?}", layout.warnings);
}

#[test]
fn coalesce_merges_overlapping_and_adjacent_regions() {
    let region = |offset: u64, len: u64| Region {
        offset,
        len,
        phase: Phase::Metadata,
        kind: RegionKind::Mft,
        detail: String::new(),
        partition: None,
    };
    let extents = coalesce(&[
        region(4096, 512),
        region(0, 512),
        region(512, 512),
        region(1536, 1024),
        region(2048, 2048),
        region(8192, 0),
    ]);
    assert_eq!(
        extents,
        [
            Extent { offset: 0, len: 1024 },
            Extent {
                offset: 1536,
                len: 3072
            }
        ]
    );
    assert!(coalesce(&[]).is_empty());
}

#[test]
fn checksum_and_guid_helpers() {
    assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    assert_eq!(crc32(b""), 0);
    let text = "C12A7328-F81F-11D2-BA4B-00A0C93EC93B";
    assert_eq!(guid_text(&fixtures::guid_bytes(text)), text);
    assert_eq!(uuid_text(&[0xAB; 16]), "ABABABAB-ABAB-ABAB-ABAB-ABABABABABAB");
    assert_eq!(utf16_text(&[b'H', 0, b'i', 0, 0, 0, b'x', 0], 0, 4), "Hi");
    assert_eq!(padded_text(b"NAME   \0zz"), "NAME");
    assert_eq!(RegionKind::GptEntries.phase(), Phase::PartitionTable);
    assert_eq!(RegionKind::InodeTable.phase(), Phase::Metadata);
    assert_eq!(RegionKind::Mft.to_string(), "$MFT");
    assert_eq!(FsKind::ExFat.to_string(), "exFAT");
    assert_eq!(Scheme::Gpt.to_string(), "GPT");
}

#[test]
fn scan_runs_on_an_image_file() {
    let (img, _) = mbr_image();
    let bytes = img.bytes.clone();
    let expected = scan(&img.disk(512)).expect("scan");
    let temp = TempImage::new("fs-scan");
    {
        let mut file = FileDisk::open_or_create(&temp.0, bytes.len() as u64, 512).expect("create");
        file.write_at(0, &bytes).expect("write");
        file.flush().expect("flush");
    }
    let file = FileDisk::open(&temp.0, 512).expect("open");
    let layout = scan(&file).expect("scan");
    assert!(layout.target.starts_with("image "), "{}", layout.target);
    assert_eq!(layout.partitions, expected.partitions);
    assert_eq!(layout.regions, expected.regions);
    assert_eq!(layout.extents, expected.extents);
    assert_eq!(layout.file_heads, expected.file_heads);
    assert_eq!(layout.warnings, expected.warnings);
}

#[test]
fn layout_serializes_to_json() {
    let (img, _) = mbr_image();
    let layout = scan(&img.disk(512)).expect("scan");
    let json = serde_json::to_string(&layout).expect("serializes");
    assert!(json.contains("\"scheme\":\"mbr\""));
    assert!(json.contains("\"kind\":\"ntfs\""));
    assert!(json.contains("\"kind\":\"fat32\""));
    assert!(json.contains("\"phase\":\"partition-table\""));
    assert!(json.contains("\"kind\":\"boot-record\""));
    assert!(json.contains("\"kind\":\"usn-journal\""));
    assert!(json.contains("\"file_heads\":[{"));
    assert!(json.contains("\"resident_files\":1"));
    let back: Layout = serde_json::from_str(&json).expect("deserializes");
    assert!(!layout.table.is_empty());
    assert!(
        back.table.is_empty(),
        "the table fingerprint is not part of the JSON form"
    );
    assert_eq!(
        Layout {
            table: layout.table,
            ..back
        },
        layout
    );
}

/// The heads with their names and classes cleared, for comparing positions.
fn bare(heads: &[FileHead]) -> Vec<FileHead> {
    heads
        .iter()
        .map(|h| FileHead {
            ext: String::new(),
            class: crate::filetype::FileClass::Other,
            whole_extent: false,
            ..h.clone()
        })
        .collect()
}
