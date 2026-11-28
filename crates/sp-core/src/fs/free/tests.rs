//! Free-space analysis of synthetic FAT, exFAT and NTFS volumes: the free clusters, the records of
//! deleted files and the patches that remove them, checked against what the fixtures wrote; one refusal
//! per state the overwrite must not run on; randomized checks that a patch changes only what it may.

use super::*;
use crate::fs::fixtures::{self, ExFatFile, Ext, ExtJournal, Fat, FatFile, Image, NtfsFile};
use crate::fs::tests::{exfat_file, fat_file, file, ntfs_spec};

const MIB: u64 = 1 << 20;

fn analyse(img: &Image, sector: u32, mode: Mode) -> Result<FreeSpace, FreeError> {
    let disk = Image {
        bytes: img.bytes.clone(),
    }
    .disk(sector);
    read(&disk, mode)
}

#[track_caller]
fn refused(img: &Image, sector: u32) -> Refusal {
    match analyse(img, sector, Mode::Locked) {
        Err(FreeError::Refused(r)) => r,
        Err(e) => panic!("device error: {e}"),
        Ok(f) => panic!("not refused; warnings: {:?}", f.warnings),
    }
}

/// The bytes of a name as UTF-16, as directory entries and file records hold it.
fn utf16(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// xorshift64*: deterministic pseudo-random numbers for the randomized tests.
pub(crate) struct Rng(pub(crate) u64);

impl Rng {
    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn fill(&mut self, buf: &mut [u8]) {
        for b in buf {
            *b = (self.next() >> 32) as u8;
        }
    }
}

/// FAT16 of 8 MiB with 1 KiB clusters: two FATs of 33 sectors from sector 4, the root directory at
/// sector 70, the data area from sector 102, 8141 clusters.
fn fat16(files: &[FatFile<'_>]) -> Image {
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
            files,
        },
    );
    img
}

const FAT16_ROOT: u64 = 70 * 512;
const FAT16_FATS: [usize; 2] = [4 * 512, (4 + 33) * 512];

fn fat16_cluster(c: u64) -> u64 {
    102 * 512 + (c - 2) * 1024
}

/// FAT32 of 36 MiB with 512-byte clusters: two FATs of 577 sectors from sector 32, the data area from
/// sector 1186, 72542 clusters (FAT32 needs at least 65525).
fn fat32(files: &[FatFile<'_>]) -> Image {
    let mut img = Image::new(36 * MIB as usize);
    let fat_sectors = fixtures::fat(
        &mut img,
        0,
        36 * MIB as usize,
        &Fat {
            bits: 32,
            bps: 512,
            spc: 1,
            reserved: 32,
            fats: 2,
            root_entries: 0,
            root_chain: &[2],
            label: "BIG",
            files,
        },
    );
    assert_eq!(fat_sectors, 577);
    img
}

fn fat32_cluster(c: u64) -> u64 {
    (1186 + c - 2) * 512
}

/// A deleted long-name entry holding `part` (at most 13 characters) of a name.
fn deleted_long_name(part: &str) -> [u8; 32] {
    let mut units: Vec<u16> = part.encode_utf16().collect();
    if units.len() < 13 {
        units.push(0);
    }
    units.resize(13, 0xFFFF);
    let mut e = [0u8; 32];
    e[0] = 0xE5;
    e[11] = 0x0F;
    let offsets = (1..11)
        .step_by(2)
        .chain((14..26).step_by(2))
        .chain((28..32).step_by(2));
    for (u, off) in units.iter().zip(offsets) {
        e[off..off + 2].copy_from_slice(&u.to_le_bytes());
    }
    e
}

/// A short directory entry with name `name` (11 bytes, the first may be 0xE5 or 0x00).
fn short_entry(name: &[u8; 11], first: u16, size: u32) -> [u8; 32] {
    let mut e = [0u8; 32];
    e[..11].copy_from_slice(name);
    e[11] = 0x20;
    e[26..28].copy_from_slice(&first.to_le_bytes());
    e[28..32].copy_from_slice(&size.to_le_bytes());
    e
}

#[test]
fn fat16_free_clusters_deleted_entries_and_patches() {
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
            ..fat_file("D.OLD", None, 3000, &[60, 61, 62])
        },
        FatFile {
            deleted: true,
            ..fat_file("E.JPG", Some(40), 100, &[70])
        },
        fat_file("F.NUL", None, 0, &[]),
    ];
    let img = fat16(&files);
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert!(fs.warnings.is_empty(), "{:?}", fs.warnings);
    assert_eq!(
        fs.identity,
        VolumeIdentity {
            fs: FsKind::Fat16,
            id: "1234-ABCD".into(),
            label: "DATA".into(),
            cluster_bytes: 1024,
            clusters: 8141,
            bytes: 8 * MIB,
        }
    );
    // In use: A 5, B 10, SUB 1, C 1. Deleting a file frees its clusters.
    assert_eq!(fs.map.free_clusters, 8141 - 17);
    for c in [10, 14, 20, 37, 40, 50] {
        assert!(!fs.map.is_free(c), "cluster {c}");
    }
    for c in [2, 15, 22, 60, 61, 62, 70, 8142] {
        assert!(fs.map.is_free(c), "cluster {c}");
    }
    assert!(!fs.map.is_free(1) && !fs.map.is_free(8143));
    assert_eq!(fs.map.cluster_offset(60), fat16_cluster(60));
    assert_eq!(
        fs.map.free_extents().iter().map(|e| e.len).sum::<u64>(),
        fs.map.free_bytes()
    );
    // The deleted entries: the name for the screen (its first character is lost), the size, and where
    // the content started, assumed contiguous as recovery tools assume it.
    let deleted: Vec<_> = fs
        .deleted
        .iter()
        .map(|d| (d.name.as_str(), d.size, d.directory, d.extents.clone()))
        .collect();
    assert_eq!(
        deleted,
        [
            (
                "_.OLD",
                3000,
                false,
                vec![Extent {
                    offset: fat16_cluster(60),
                    len: 3072
                }]
            ),
            (
                "_.JPG",
                100,
                false,
                vec![Extent {
                    offset: fat16_cluster(70),
                    len: 1024
                }]
            ),
        ]
    );
    assert_eq!(fs.deleted[1].class, FileClass::Images);
    assert_eq!(fs.records, 2);
    assert!(fs.data_left.is_empty());
    // One patch per directory sector holding a deleted entry.
    assert_eq!(
        fs.scrubs
            .iter()
            .map(|s| (s.offset, s.len, s.kind.clone(), s.records))
            .collect::<Vec<_>>(),
        [
            (FAT16_ROOT, 512, ScrubKind::FatEntries(vec![96]), 1),
            (fat16_cluster(40), 512, ScrubKind::FatEntries(vec![96]), 1),
        ]
    );
    // The patch keeps the deletion mark, clears the rest of the entry and nothing else.
    let scrub = &fs.scrubs[0];
    let sector = &img.bytes[FAT16_ROOT as usize..FAT16_ROOT as usize + 512];
    assert_eq!(digest(sector), scrub.digest);
    let patched = replacement(scrub, sector).expect("patch");
    assert_eq!(patched[96], 0xE5);
    assert!(patched[97..128].iter().all(|&b| b == 0));
    assert_eq!(patched[..96], sector[..96]);
    assert_eq!(patched[128..], sector[128..]);
    assert!(scrubbed(scrub, &patched) && !scrubbed(scrub, sector));
    // An entry in use again by the time of writing is left alone.
    let mut reused = sector.to_vec();
    reused[96] = b'N';
    assert_eq!(replacement(scrub, &reused), None);
    assert_eq!(replacement(scrub, &sector[..256]), None);
}

#[test]
fn fat_long_names_of_deleted_files_are_found_and_cleared() {
    let mut img = fat16(&[fat_file("A.TXT", None, 100, &[10])]);
    let root = FAT16_ROOT as usize;
    // "Holiday photo.jpg": two long-name entries, last part first, then the short entry.
    img.put(root + 32, &deleted_long_name(".jpg"));
    img.put(root + 64, &deleted_long_name("Holiday photo"));
    let mut short = short_entry(b"\xE5OLIDA~1JPG", 60, 3000);
    short[22..24].copy_from_slice(&0x6000u16.to_le_bytes());
    short[24..26].copy_from_slice(&0x5A21u16.to_le_bytes());
    img.put(root + 96, &short);
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert_eq!(fs.deleted.len(), 1);
    let d = &fs.deleted[0];
    assert_eq!(
        (d.name.as_str(), d.ext.as_str(), d.class, d.size, d.changed),
        ("Holiday photo.jpg", "jpg", FileClass::Images, 3000, 0x5A21_6000)
    );
    assert_eq!(
        d.extents,
        [Extent {
            offset: fat16_cluster(60),
            len: 3072
        }]
    );
    // The long-name entries share the short entry's patch; together they are one record.
    assert_eq!(fs.scrubs.len(), 1);
    assert_eq!(
        (fs.scrubs[0].offset, &fs.scrubs[0].kind, fs.scrubs[0].records),
        (FAT16_ROOT, &ScrubKind::FatEntries(vec![32, 64, 96]), 1)
    );
    assert_eq!(fs.records, 1);
    let sector = &img.bytes[root..root + 512];
    let patched = replacement(&fs.scrubs[0], sector).expect("patch");
    // A long-name entry holds its characters in three groups; "Holid" is the first group.
    assert!(contains(sector, &utf16("Holid")) && contains(sector, &utf16(".jpg")));
    assert!(!contains(&patched, &utf16("Holid")) && !contains(&patched, &utf16(".jpg")));
    assert!(!contains(&patched, b"OLIDA~1"));
    assert!(scrubbed(&fs.scrubs[0], &patched));
}

#[test]
fn fat_entries_after_the_end_marker() {
    let mut img = fat16(&[fat_file("A.TXT", None, 100, &[10])]);
    let root = FAT16_ROOT as usize;
    // The end marker with an old entry's bytes behind it, a deleted entry after it, and an entry after
    // it that looks live (Linux reads past the marker, Windows does not).
    img.put(root + 32, &short_entry(b"\0LD     TXT", 0, 0));
    img.put(root + 64, &short_entry(b"\xE5HOST   TXT", 300, 10));
    let lingering = short_entry(b"KEEP    TXT", 0, 0);
    img.put(root + 96, &lingering);
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    // The stale entries are cleared but are not records of deleted files; the live-looking one stays.
    assert_eq!(fs.scrubs.len(), 1);
    assert_eq!(
        (&fs.scrubs[0].kind, fs.scrubs[0].records),
        (&ScrubKind::FatEntries(vec![32, 64]), 0)
    );
    assert_eq!(fs.records, 0);
    assert!(fs.deleted.is_empty());
    assert_eq!(
        fs.warnings,
        ["1 directory entry after an end-of-directory marker was left untouched"]
    );
    let patched = replacement(&fs.scrubs[0], &img.bytes[root..root + 512]).expect("patch");
    assert_eq!(patched[96..128], lingering);
}

#[test]
fn fat_deleted_directories_are_followed_and_their_files_found() {
    // A directory of 40 files whose entries fill two clusters, deleted with everything in it as `rm -r`
    // does: every entry marked, every chain freed.
    let names: Vec<String> = (0..40).map(|i| format!("F{i:02}.TXT")).collect();
    let firsts: Vec<u32> = (100..140).collect();
    let mut files = vec![FatFile {
        directory: true,
        ..fat_file("OLDDIR", None, 0, &[80, 81])
    }];
    for (name, first) in names.iter().zip(&firsts) {
        files.push(fat_file(name, Some(80), 100, std::slice::from_ref(first)));
    }
    let mut img = fat16(&files);
    let dir = fat16_cluster(80) as usize;
    for i in 2..42 {
        img.bytes[dir + 32 * i] = 0xE5;
    }
    img.bytes[FAT16_ROOT as usize] = 0xE5;
    for fat in FAT16_FATS {
        for c in [80u32, 81].into_iter().chain(firsts.iter().copied()) {
            img.le16(fat + 2 * c as usize, 0);
        }
    }
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    // One record in a live directory; the rest lie in free clusters.
    assert_eq!((fs.records, fs.scrubs.len()), (1, 1));
    assert_eq!(fs.deleted.len(), 41);
    let d = &fs.deleted[0];
    assert!(d.directory);
    assert_eq!(
        d.extents,
        [Extent {
            offset: fat16_cluster(80),
            len: 2048
        }]
    );
    assert_eq!(fs.deleted[1].name, "_00.TXT");
    assert_eq!(
        fs.deleted[1].extents,
        [Extent {
            offset: fat16_cluster(100),
            len: 1024
        }]
    );
    assert!(fs.deleted[1..].iter().all(|f| !f.directory && f.size == 100));
    // A first cluster in use again holds no directory any more.
    let mut reused = Image {
        bytes: img.bytes.clone(),
    };
    for fat in FAT16_FATS {
        reused.le16(fat + 2 * 80, 0xFFFF);
    }
    let fs = analyse(&reused, 512, Mode::Locked).expect("analysis");
    assert_eq!(fs.deleted.len(), 1);
    assert!(fs.deleted[0].extents.is_empty());
}

#[test]
fn exfat_deleted_directories_are_read_for_the_files_in_them() {
    let files = [
        ExFatFile {
            directory: true,
            ..exfat_file("olddir", None, 4096, 40, &[])
        },
        exfat_file("a.pdf", Some(40), 10_000, 50, &[]),
        exfat_file("b.jpg", Some(40), 5000, 60, &[]),
    ];
    let mut img = exfat(1, &files);
    // Delete the directory and its files: the in-use bit of every entry cleared, the clusters freed.
    let root = exfat_cluster(4) as usize;
    let dir = exfat_cluster(40) as usize;
    for at in [root + 96, root + 128, root + 160]
        .into_iter()
        .chain((0..6).map(|k| dir + 32 * k))
    {
        img.bytes[at] &= 0x7F;
    }
    for c in [40usize, 50, 51, 52, 60, 61] {
        img.bytes[exfat_cluster(2) as usize + (c - 2) / 8] &= !(1 << ((c - 2) % 8));
    }
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert_eq!(fs.records, 1);
    let found: Vec<(&str, u64, Vec<Extent>)> = fs
        .deleted
        .iter()
        .map(|d| (d.name.as_str(), d.size, d.extents.clone()))
        .collect();
    let at = |c: u64, n: u64| {
        vec![Extent {
            offset: exfat_cluster(c),
            len: n * 4096,
        }]
    };
    assert_eq!(
        found,
        [
            ("olddir", 4096, at(40, 1)),
            ("a.pdf", 10_000, at(50, 3)),
            ("b.jpg", 5000, at(60, 2)),
        ]
    );
}

#[test]
fn fat_digests_cover_the_allocation_and_the_live_entries_only() {
    let files = [
        fat_file("A.TXT", None, 5000, &[10, 11, 12, 13, 14]),
        FatFile {
            deleted: true,
            ..fat_file("D.OLD", None, 3000, &[60])
        },
    ];
    let img = fat16(&files);
    let digests = |img: &Image| {
        let m = analyse(img, 512, Mode::Locked).expect("analysis").map;
        (m.alloc_digest, m.live_digest)
    };
    let (alloc, live) = digests(&img);
    assert_eq!(digests(&img), (alloc, live));
    // A run writes free clusters and deleted entries: neither digest changes.
    let mut run = Image {
        bytes: img.bytes.clone(),
    };
    run.put(fat16_cluster(60) as usize, &[0x55; 1024]);
    run.put(FAT16_ROOT as usize + 33, &[0; 31]);
    assert_eq!(digests(&run), (alloc, live));
    // A live entry or a FAT entry that changed is noticed.
    let mut renamed = Image {
        bytes: img.bytes.clone(),
    };
    renamed.put(FAT16_ROOT as usize, b"Z");
    assert_eq!(digests(&renamed).0, alloc);
    assert_ne!(digests(&renamed).1, live);
    let mut allocated = Image {
        bytes: img.bytes.clone(),
    };
    for fat in FAT16_FATS {
        allocated.le16(fat + 2 * 200, 0xFFFF);
    }
    assert_ne!(digests(&allocated).0, alloc);
}

#[test]
fn fat_state_problems_refuse_when_locked_and_warn_in_the_preview() {
    let files = [fat_file("A.TXT", None, 5000, &[10, 11, 12, 13, 14])];
    let mut dirty = fat16(&files);
    dirty.bytes[0x25] = 0x01;
    assert!(matches!(refused(&dirty, 512), Refusal::Dirty(m) if m.contains("boot sector")));
    let preview = analyse(&dirty, 512, Mode::Preview).expect("preview");
    assert_eq!(
        preview.warnings,
        [
            "checked again once the volume is locked: the filesystem is not marked clean: the boot \
             sector marks the volume as in use; let Windows check it (chkdsk) or run fsck, then try \
             again"
        ]
    );
    assert_eq!(preview.map.free_clusters, 8141 - 5);
    // FAT entry 1: the clean-shutdown bit cleared, then the disk-error bit cleared.
    for entry1 in [0x7FFF, 0xBFFF] {
        let mut img = fat16(&files);
        img.le16(FAT16_FATS[0] + 2, entry1);
        assert!(
            matches!(refused(&img, 512), Refusal::Dirty(m) if m.contains("FAT marks")),
            "{entry1:#x}"
        );
    }
}

#[test]
fn fat_volumes_the_overwrite_must_not_touch_are_refused() {
    let files = [
        fat_file("A.TXT", None, 5000, &[10, 11, 12, 13, 14]),
        FatFile {
            deleted: true,
            ..fat_file("D.OLD", None, 3000, &[60])
        },
    ];
    // The FAT copies disagree about cluster 100.
    let mut img = fat16(&files);
    img.le16(FAT16_FATS[1] + 2 * 100, 0xFFFF);
    assert_eq!(
        refused(&img, 512),
        Refusal::FatCopiesDiffer { first: 100, count: 1 }
    );
    // A cluster of a live file is marked free in both copies.
    let mut img = fat16(&files);
    for fat in FAT16_FATS {
        img.le16(fat + 2 * 12, 0);
    }
    assert_eq!(
        refused(&img, 512),
        Refusal::LiveClusterFree {
            what: "file A.TXT".into(),
            cluster: 12
        }
    );
    // A live file's chain leaves the volume.
    let img = fat16(&[fat_file("F.FAR", None, 4096, &[8200])]);
    assert!(matches!(refused(&img, 512), Refusal::DirectoryCorrupt(m) if m.contains("F.FAR")));
    // The device's sectors are larger than the filesystem's.
    assert_eq!(
        refused(&fat16(&files), 4096),
        Refusal::SectorSize {
            fs: 512,
            device: 4096
        }
    );
    // The filesystem claims more than the device holds.
    let mut img = fat16(&files);
    img.bytes.truncate(4 * MIB as usize);
    assert_eq!(refused(&img, 512), Refusal::LargerThanPartition);
    // A FAT32 boot sector on a volume with too few clusters for FAT32.
    let mut img = Image::new(8 * MIB as usize);
    fixtures::fat(
        &mut img,
        0,
        8 * MIB as usize,
        &Fat {
            bits: 32,
            bps: 512,
            spc: 1,
            reserved: 32,
            fats: 2,
            root_entries: 0,
            root_chain: &[2],
            label: "SMALL",
            files: &[],
        },
    );
    assert_eq!(refused(&img, 512), Refusal::FatTypeAmbiguous);
}

#[test]
fn fat32_high_cluster_words_and_the_recycle_bin() {
    let files = [
        fat_file("A.TXT", None, 1500, &[10, 11, 12]),
        FatFile {
            directory: true,
            ..fat_file("RECYCLED", None, 0, &[20])
        },
        fat_file("DOC1.TXT", Some(20), 2000, &[21, 22, 23, 24]),
        FatFile {
            deleted: true,
            ..fat_file("B.TXT", None, 1000, &[70_000])
        },
    ];
    let img = fat32(&files);
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert!(fs.warnings.is_empty(), "{:?}", fs.warnings);
    assert_eq!(
        (fs.identity.fs, fs.identity.clusters, fs.identity.label.as_str()),
        (FsKind::Fat32, 72_542, "BIG")
    );
    // In use: the root directory 1, A 3, RECYCLED 1, DOC1 4.
    assert_eq!(fs.map.free_clusters, 72_542 - 9);
    assert_eq!(fs.deleted.len(), 1);
    assert_eq!(
        fs.deleted[0].extents,
        [Extent {
            offset: fat32_cluster(70_000),
            len: 1024
        }]
    );
    assert_eq!(
        fs.data_left,
        [DataLeft {
            kind: DataLeftKind::RecycleBin,
            files: 1,
            bytes: 2000
        }]
    );
    // FAT32 with the mirroring of its FATs switched off.
    let mut img = img;
    img.le16(40, 0x0080);
    assert_eq!(refused(&img, 512), Refusal::FatMirroringOff);
}

/// exFAT of 16 MiB with 4 KiB clusters: the FAT from sector 24, the cluster heap from sector 64, 4088
/// clusters; the bitmap at cluster 2, the up-case table at 3, the root directory at 4 and 5.
fn exfat(fats: u8, files: &[ExFatFile<'_>]) -> Image {
    let mut img = Image::new(16 * MIB as usize);
    fixtures::exfat(&mut img, 0, 16 * MIB as usize, 9, 3, fats, "STICK2", files);
    img
}

fn exfat_cluster(c: u64) -> u64 {
    64 * 512 + (c - 2) * 4096
}

#[test]
fn exfat_free_clusters_deleted_sets_and_patches() {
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
            ..exfat_file("old movie.mp4", None, 9000, 60, &[])
        },
        ExFatFile {
            deleted: true,
            ..exfat_file("frag.doc", Some(40), 9000, 70, &[70, 80, 90])
        },
        exfat_file("empty.txt", None, 0, 0, &[]),
    ];
    let img = exfat(1, &files);
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert!(fs.warnings.is_empty(), "{:?}", fs.warnings);
    assert_eq!(
        fs.identity,
        VolumeIdentity {
            fs: FsKind::ExFat,
            id: "BEEF-0042".into(),
            label: "STICK2".into(),
            cluster_bytes: 4096,
            clusters: 4088,
            bytes: 16 * MIB,
        }
    );
    // In use: the bitmap, the up-case table, the root 2, contig 3, chained 3, sub 1, inner 1.
    assert_eq!(fs.map.free_clusters, 4088 - 12);
    assert!(fs.map.is_free(60) && fs.map.is_free(80) && !fs.map.is_free(30) && !fs.map.is_free(5));
    // A fragmented deleted file is known by its first cluster only; recovery tools assume the rest
    // followed it.
    let deleted: Vec<_> = fs
        .deleted
        .iter()
        .map(|d| (d.name.as_str(), d.class, d.size, d.extents.clone()))
        .collect();
    assert_eq!(
        deleted,
        [
            (
                "old movie.mp4",
                FileClass::Videos,
                9000,
                vec![Extent {
                    offset: exfat_cluster(60),
                    len: 3 * 4096
                }]
            ),
            (
                "frag.doc",
                FileClass::Documents,
                9000,
                vec![Extent {
                    offset: exfat_cluster(70),
                    len: 3 * 4096
                }]
            ),
        ]
    );
    assert_eq!(fs.records, 2);
    let root = exfat_cluster(4);
    assert_eq!(
        fs.scrubs
            .iter()
            .map(|s| (s.offset, s.kind.clone(), s.records))
            .collect::<Vec<_>>(),
        [
            (root, ScrubKind::ExfatEntries(vec![384, 416, 448]), 1),
            (exfat_cluster(40), ScrubKind::ExfatEntries(vec![96, 128, 160]), 1),
        ]
    );
    let sector = &img.bytes[root as usize..root as usize + 512];
    let patched = replacement(&fs.scrubs[0], sector).expect("patch");
    assert_eq!((patched[384], patched[416], patched[448]), (0x05, 0x40, 0x41));
    assert!(patched[384..480]
        .iter()
        .enumerate()
        .all(|(i, &b)| b == 0 || i % 32 == 0));
    assert_eq!(patched[..384], sector[..384]);
    assert_eq!(patched[480..], sector[480..]);
    assert!(contains(sector, &utf16("old movie")) && !contains(&patched, &utf16("old movie")));
    assert!(scrubbed(&fs.scrubs[0], &patched));
    let mut reused = sector.to_vec();
    reused[384] = 0x85;
    assert_eq!(replacement(&fs.scrubs[0], &reused), None);
}

#[test]
fn exfat_volumes_the_overwrite_must_not_touch_are_refused() {
    let files = [exfat_file("contig.bin", None, 10_000, 10, &[])];
    assert_eq!(refused(&exfat(2, &files), 512), Refusal::TexFat);
    let mut img = exfat(1, &files);
    img.le16(106, 0x0002);
    assert!(matches!(refused(&img, 512), Refusal::Dirty(m) if m.contains("in use")));
    assert_eq!(
        analyse(&img, 512, Mode::Preview).expect("preview").warnings.len(),
        1
    );
    let mut img = exfat(1, &files);
    img.le16(106, 0x0004);
    assert!(matches!(refused(&img, 512), Refusal::Dirty(m) if m.contains("media failure")));
    // The bitmap marks the second cluster of a live file free.
    let mut img = exfat(1, &files);
    img.bytes[exfat_cluster(2) as usize + 1] &= !(1 << 1);
    assert_eq!(
        refused(&img, 512),
        Refusal::LiveClusterFree {
            what: "file contig.bin".into(),
            cluster: 11
        }
    );
    // An unused entry inside an entry set in use.
    let mut img = exfat(1, &files);
    img.bytes[exfat_cluster(4) as usize + 96 + 32] = 0x40;
    assert!(matches!(refused(&img, 512), Refusal::DirectoryCorrupt(_)));
}

/// NTFS of 8 MiB with 4 KiB clusters and 1 KiB records, the MFT at cluster 16, `$LogFile` at 512,
/// `$Bitmap` at 256 and the change journal at 700; files from record 32 on, two records each.
fn ntfs_image(files: &[NtfsFile<'_>]) -> Image {
    let mut img = Image::new(8 * MIB as usize);
    fixtures::ntfs(
        &mut img,
        0,
        8 * MIB as usize,
        &ntfs_spec(&[(16, 64)], &[(Some(700), 4)], files),
    );
    img
}

/// Volume offset of MFT record `n`.
fn record_at(n: u64) -> usize {
    (16 * 4096 + n * 1024) as usize
}

#[test]
fn ntfs_free_clusters_free_records_and_patches() {
    let files = [
        file("report.docx", 10_000, &[(Some(1000), 3)]),
        NtfsFile {
            deleted: true,
            ..file("old.log", 4096, &[(Some(1900), 1)])
        },
        NtfsFile {
            deleted: true,
            via_list: true,
            ..file("photo.jpg", 20_000, &[(Some(1200), 5)])
        },
        file("notes.txt", 300, &[]),
        NtfsFile {
            deleted: true,
            directory: true,
            ..file("Gone", 0, &[(Some(1300), 2)])
        },
        file("pagefile.sys", 8192, &[(Some(1400), 2)]),
        NtfsFile {
            deleted: true,
            ..file("small.txt", 200, &[])
        },
    ];
    let img = ntfs_image(&files);
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert!(fs.warnings.is_empty(), "{:?}", fs.warnings);
    assert_eq!(
        fs.identity,
        VolumeIdentity {
            fs: FsKind::Ntfs,
            id: "123456789ABCDEF0".into(),
            label: "DataVol".into(),
            cluster_bytes: 4096,
            clusters: 2047,
            bytes: 8 * MIB - 512,
        }
    );
    // In use: the boot sectors 2, the MFT mirror 1, the MFT 64, the log 128, $Bitmap 2, the change
    // journal 4, report.docx 3, pagefile.sys 2.
    assert_eq!(fs.map.free_clusters, 2047 - 206);
    assert!(fs.map.is_free(1900) && fs.map.is_free(1204) && !fs.map.is_free(1002));
    assert!(!fs.map.is_free(703) && !fs.map.is_free(79) && fs.map.is_free(80));
    let deleted: Vec<_> = fs
        .deleted
        .iter()
        .map(|d| (d.name.as_str(), d.size, d.directory, d.extents.clone()))
        .collect();
    assert_eq!(
        deleted,
        [
            (
                "old.log",
                4096,
                false,
                vec![Extent {
                    offset: 1900 * 4096,
                    len: 4096
                }]
            ),
            // Its runs are in an extension record, found through the attribute list.
            (
                "photo.jpg",
                20_000,
                false,
                vec![Extent {
                    offset: 1200 * 4096,
                    len: 5 * 4096
                }]
            ),
            (
                "Gone",
                0,
                true,
                vec![Extent {
                    offset: 1300 * 4096,
                    len: 2 * 4096
                }]
            ),
            // Resident: the content is inside the record, which the patch empties.
            ("small.txt", 200, false, vec![]),
        ]
    );
    assert_eq!((fs.records, fs.records_skipped), (4, 0));
    // One patch per free record that still holds attributes; the extension record is not a record of
    // its own.
    assert_eq!(
        fs.scrubs
            .iter()
            .map(|s| (s.offset, s.len, s.kind.clone(), s.records))
            .collect::<Vec<_>>(),
        [34u64, 36, 37, 40, 44].map(|n| (
            record_at(n) as u64,
            1024,
            ScrubKind::NtfsRecord(n),
            u32::from(n != 37)
        ))
    );
    assert_eq!(
        fs.data_left,
        [
            DataLeft {
                kind: DataLeftKind::LogFile,
                files: 0,
                bytes: 128 * 4096
            },
            DataLeft {
                kind: DataLeftKind::UsnJournal,
                files: 0,
                bytes: 4 * 4096
            },
            DataLeft {
                kind: DataLeftKind::PageFile,
                files: 1,
                bytes: 8192
            },
        ]
    );
    // The patch empties the record: no name, no runs, no resident content; the header and the update
    // sequence number are kept.
    let at = record_at(44);
    let raw = &img.bytes[at..at + 1024];
    let scrub = &fs.scrubs[4];
    let patched = replacement(scrub, raw).expect("patch");
    assert!(scrubbed(scrub, &patched) && !scrubbed(scrub, raw));
    assert!(contains(raw, &utf16("small.txt")) && contains(raw, &[0xAB; 64]));
    assert!(!contains(&patched, &utf16("small.txt")) && !contains(&patched, &[0xAB; 4]));
    assert_eq!(patched[..24], raw[..24]);
    assert_eq!(patched[28..48], raw[28..48]);
    assert_eq!(u16::from_le_bytes([patched[48], patched[49]]), 0x1337);
    // A record in use, or one with another number, is never patched.
    let live = Scrub {
        kind: ScrubKind::NtfsRecord(32),
        ..scrub.clone()
    };
    assert_eq!(
        replacement(&live, &img.bytes[record_at(32)..record_at(32) + 1024]),
        None
    );
    let other = Scrub {
        kind: ScrubKind::NtfsRecord(45),
        ..scrub.clone()
    };
    assert_eq!(replacement(&other, raw), None);
}

#[test]
fn ntfs_volumes_the_overwrite_must_not_touch_are_refused() {
    let files = [file("report.docx", 10_000, &[(Some(1000), 3)])];
    // The volume information of $Volume: version 3.1, flags 0.
    let info = |img: &Image| {
        let rec = record_at(3);
        rec + img.bytes[rec..rec + 1024]
            .windows(12)
            .position(|w| w == [0, 0, 0, 0, 0, 0, 0, 0, 3, 1, 0, 0])
            .expect("volume information")
    };
    let mut img = ntfs_image(&files);
    let at = info(&img);
    img.bytes[at + 10] = 0x01;
    assert!(matches!(refused(&img, 512), Refusal::Dirty(m) if m.contains("dirty")));
    let mut img = ntfs_image(&files);
    let at = info(&img);
    img.bytes[at + 9] = 0;
    assert_eq!(refused(&img, 512), Refusal::NtfsVersion(3, 0));
    // A log that is neither empty nor has a clean restart area.
    let mut img = ntfs_image(&files);
    img.put(512 * 4096, &[0; 8192]);
    assert_eq!(refused(&img, 512), Refusal::LogNotClean);
    assert_eq!(
        analyse(&img, 512, Mode::Preview).expect("preview").warnings.len(),
        1
    );
    // $Bitmap marks the second cluster of a live file free.
    let mut img = ntfs_image(&files);
    img.bytes[MIB as usize + 1001 / 8] &= !(1 << (1001 % 8));
    assert_eq!(
        refused(&img, 512),
        Refusal::LiveClusterFree {
            what: "MFT record 32".into(),
            cluster: 1001
        }
    );
    // A hibernated Windows on the volume.
    let mut img = ntfs_image(&[file("hiberfil.sys", 4096, &[(Some(1500), 1)])]);
    img.put(1500 * 4096, b"hibr");
    assert_eq!(refused(&img, 512), Refusal::Hibernated);
    let preview = analyse(&img, 512, Mode::Preview).expect("preview");
    assert!(preview.data_left.contains(&DataLeft {
        kind: DataLeftKind::Hibernation,
        files: 1,
        bytes: 4096
    }));
}

#[test]
fn other_filesystems_are_not_supported() {
    assert_eq!(
        refused(&Image::new(MIB as usize), 512),
        Refusal::Unsupported("no recognized filesystem".into())
    );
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
            uninit_groups: &[],
            extents_feature: true,
            journal: ExtJournal::Extents(&[(500, 64)]),
            label: "linux",
            files: &[],
        },
    );
    assert_eq!(refused(&img, 512), Refusal::Unsupported("ext4".into()));
    assert!(!Refusal::Unsupported("ext4".into()).is_state());
    assert!(Refusal::LogNotClean.is_state());
}

#[test]
fn volume_map_free_extents_and_parts() {
    let mut map = VolumeMap::new(512, 1024, 10_240, 2, 100);
    for c in [5, 6, 7, 9, 50, 5] {
        map.set_free(c);
    }
    assert_eq!((map.free_clusters, map.free_bytes()), (5, 5 * 1024));
    assert!(map.is_free(9) && !map.is_free(8) && !map.is_free(1) && !map.is_free(102));
    let at = |c: u64| map.cluster_offset(c);
    let ext = |offset: u64, len: u64| Extent { offset, len };
    assert_eq!(
        map.free_extents(),
        [ext(at(5), 3072), ext(at(9), 1024), ext(at(50), 1024)]
    );
    // Only whole free clusters inside the extents count: from the middle of cluster 4 to the middle of
    // cluster 10.
    assert_eq!(
        map.free_parts(&[ext(at(4) + 100, 6 * 1024)]),
        [ext(at(5), 3072), ext(at(9), 1024)]
    );
    // Unsorted and overlapping extents merge; bytes before the first cluster are ignored.
    assert_eq!(
        map.free_parts(&[
            ext(at(50), 4096),
            ext(at(6), 1024),
            ext(at(5), 2048),
            ext(0, 4096)
        ]),
        [ext(at(5), 2048), ext(at(50), 1024)]
    );
}

#[test]
fn data_left_folders_are_recognized_by_name() {
    assert_eq!(data_left_root("$Recycle.Bin"), Some(DataLeftKind::RecycleBin));
    assert_eq!(data_left_root("RECYCLER"), Some(DataLeftKind::RecycleBin));
    assert_eq!(data_left_root(".Trash-1000"), Some(DataLeftKind::Trash));
    assert_eq!(data_left_root(".Trashes"), Some(DataLeftKind::Trash));
    assert_eq!(data_left_root(".Spotlight-V100"), Some(DataLeftKind::MacMetadata));
    assert_eq!(data_left_root("Documents"), None);
    let mut list = Vec::new();
    add_data_left(&mut list, DataLeftKind::Trash, 2, 100);
    add_data_left(&mut list, DataLeftKind::Trash, 1, 50);
    assert_eq!(
        list,
        [DataLeft {
            kind: DataLeftKind::Trash,
            files: 3,
            bytes: 150
        }]
    );
    assert!(list[0].to_string().starts_with("desktop trash folder"));
}

#[test]
fn fat_and_exfat_patches_change_only_bytes_1_to_31_of_their_entries() {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    for round in 0..500 {
        let exfat = round % 2 == 1;
        let mut sector = vec![0u8; 512];
        rng.fill(&mut sector);
        let slots: Vec<u16> = (0..16u16)
            .filter(|_| rng.next() % 3 == 0)
            .map(|s| s * 32)
            .collect();
        for &s in &slots {
            let b = &mut sector[usize::from(s)];
            *b = match (exfat, rng.next() % 2) {
                (true, _) => *b & 0x7F,
                (false, 0) => 0xE5,
                (false, _) => 0x00,
            };
        }
        let scrub = Scrub {
            offset: 0,
            len: 512,
            digest: digest(&sector),
            kind: if exfat {
                ScrubKind::ExfatEntries(slots.clone())
            } else {
                ScrubKind::FatEntries(slots.clone())
            },
            records: 0,
        };
        let out = replacement(&scrub, &sector).expect("qualifying entries");
        assert!(scrubbed(&scrub, &out));
        for (i, (&before, &after)) in sector.iter().zip(&out).enumerate() {
            let tail = slots
                .iter()
                .any(|&s| (usize::from(s) + 1..usize::from(s) + 32).contains(&i));
            if tail {
                assert_eq!(after, 0, "round {round}, byte {i}");
            } else {
                assert_eq!(after, before, "round {round}, byte {i}");
            }
        }
        // An entry that came back into use refuses the whole patch.
        if let Some(&s) = slots.first() {
            let mut reused = sector.clone();
            reused[usize::from(s)] = if exfat { 0x85 } else { b'A' };
            assert_eq!(replacement(&scrub, &reused), None, "round {round}");
        }
    }
}

#[test]
fn ntfs_record_patches_keep_the_header_and_remove_every_attribute() {
    let img = ntfs_image(&[NtfsFile {
        deleted: true,
        ..file("old.log", 4096, &[(Some(1900), 1)])
    }]);
    let template = img.bytes[record_at(32)..record_at(32) + 1024].to_vec();
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for round in 0..300 {
        // Random attribute bytes and update sequence number; the last two bytes of each sector carry it.
        let mut raw = template.clone();
        rng.fill(&mut raw[56..]);
        let usn = (rng.next() >> 48) as u16;
        raw[48..50].copy_from_slice(&usn.to_le_bytes());
        for end in [510, 1022] {
            raw[end..end + 2].copy_from_slice(&usn.to_le_bytes());
        }
        let scrub = Scrub {
            offset: 0,
            len: 1024,
            digest: digest(&raw),
            kind: ScrubKind::NtfsRecord(32),
            records: 1,
        };
        let out = replacement(&scrub, &raw).expect("a free record in shape");
        assert!(scrubbed(&scrub, &out), "round {round}");
        assert_eq!(out[..24], raw[..24], "round {round}");
        assert_eq!(out[28..48], raw[28..48], "round {round}");
        assert_eq!(u32::from_le_bytes([out[24], out[25], out[26], out[27]]), 64);
        // The update sequence number stays, so that either sector alone still reads as a record.
        assert_eq!(u16::from_le_bytes([out[48], out[49]]), usn, "round {round}");
        assert_eq!(out[56..60], 0xFFFF_FFFFu32.to_le_bytes());
        assert!(out[60..510].iter().chain(&out[512..1022]).all(|&b| b == 0));
        assert_eq!(out[510..512], usn.to_le_bytes());
        assert_eq!(out[1022..1024], usn.to_le_bytes());
        for torn in [
            [&out[..512], &raw[512..]].concat(),
            [&raw[..512], &out[512..]].concat(),
        ] {
            assert!(
                replacement(&scrub, &torn).is_some_and(|o| o == out),
                "round {round}: a record with one sector written is patched again in full"
            );
        }
    }
}

#[test]
fn ntfs_index_blocks_and_records_in_use_lose_the_old_entries_in_their_unused_space() {
    let mut img = ntfs_image(&[
        NtfsFile {
            directory: true,
            ..file("Keep", 0, &[(Some(1500), 2)])
        },
        file("report.docx", 10_000, &[(Some(1000), 3)]),
    ]);
    // The first index block of Keep holds an old name after its entries; the second holds nothing there.
    img.put(
        1500 * 4096,
        &fixtures::ntfs_index_block(0, Some("Secret plan.txt")),
    );
    img.put(1501 * 4096, &fixtures::ntfs_index_block(1, None));
    // The record of report.docx once held more: an old name stays after its end marker.
    img.put(record_at(34) + 0x300, &utf16("Old name.txt"));
    let fs = analyse(&img, 512, Mode::Locked).expect("analysis");
    assert!(fs.warnings.is_empty(), "{:?}", fs.warnings);
    assert_eq!(
        fs.scrubs
            .iter()
            .map(|s| (s.offset, s.len, s.kind.clone(), s.records))
            .collect::<Vec<_>>(),
        [
            (record_at(34) as u64, 1024, ScrubKind::NtfsRecordSlack(34), 0),
            (1500 * 4096, 4096, ScrubKind::NtfsIndex { vcn: 0, used: true }, 0),
        ]
    );
    assert_eq!((fs.records, fs.deleted.len()), (0, 0));
    let mut after = Image {
        bytes: img.bytes.clone(),
    };
    for scrub in &fs.scrubs {
        let at = scrub.offset as usize;
        let raw = &img.bytes[at..at + scrub.len as usize];
        let patched = replacement(scrub, raw).expect("patch");
        assert!(scrubbed(scrub, &patched) && !scrubbed(scrub, raw));
        assert!(contains(raw, &utf16("Secret plan.txt")) || contains(raw, &utf16("Old name.txt")));
        assert!(
            !contains(&patched, &utf16("Secret plan.txt")) && !contains(&patched, &utf16("Old name.txt"))
        );
        // What is in use stays, the update sequence number with it.
        let kept = match scrub.kind {
            ScrubKind::NtfsRecordSlack(_) => {
                u32::from_le_bytes([raw[24], raw[25], raw[26], raw[27]]) as usize
            }
            _ => 0x50,
        };
        assert_eq!(patched[..kept], raw[..kept]);
        assert_eq!(patched[510..512], raw[510..512]);
        assert!(patched[kept..510].iter().all(|&b| b == 0));
        after.put(at, &patched);
    }
    // Afterwards the volume has nothing left to clear and its live metadata reads as before.
    let again = analyse(&after, 512, Mode::Locked).expect("analysis");
    assert!(again.scrubs.is_empty(), "{:?}", again.scrubs);
    assert_eq!(again.map.live_digest, fs.map.live_digest);
    assert_eq!(again.map.alloc_digest, fs.map.alloc_digest);

    // A block the index bitmap marks unused loses every entry; a block of another VCN, or a record not
    // in use, is left alone.
    let raw = fixtures::ntfs_index_block(0, Some("Secret plan.txt"));
    let unused = Scrub {
        offset: 0,
        len: 4096,
        digest: digest(&raw),
        kind: ScrubKind::NtfsIndex { vcn: 0, used: false },
        records: 0,
    };
    let out = replacement(&unused, &raw).expect("patch");
    assert!(scrubbed(&unused, &out) && !scrubbed(&unused, &raw));
    assert!(out[0x40..510].iter().chain(&out[512..1022]).all(|&b| b == 0));
    assert_eq!(out[..0x40], raw[..0x40]);
    let other = Scrub {
        kind: ScrubKind::NtfsIndex { vcn: 1, used: true },
        ..unused.clone()
    };
    assert_eq!(replacement(&other, &raw), None);
    let free = Scrub {
        offset: 0,
        len: 1024,
        digest: 0,
        kind: ScrubKind::NtfsRecordSlack(32),
        records: 0,
    };
    let mut record = img.bytes[record_at(32)..record_at(32) + 1024].to_vec();
    assert!(replacement(&free, &record).is_some());
    record[22] &= !1;
    assert_eq!(replacement(&free, &record), None);
}
