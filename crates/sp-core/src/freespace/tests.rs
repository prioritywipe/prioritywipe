//! Free-space runs on synthetic FAT16, exFAT and NTFS volumes: after a run every changed byte lies in
//! a free cluster or is one a record patch may change, the files are where they were, and the analysis
//! finds no deleted file any more; plus the order of a budgeted plan, the compare-and-write skip, the
//! fence, the identity check and the slices of an image.

use super::*;
use crate::block::MemDisk;
use crate::devices::{BusType, Disk, MediaType};
use crate::fs::fixtures::{self, ExFatFile, Fat, FatFile, Image, NtfsFile};
use crate::fs::free::VolumeMap;
use crate::fs::tests::{exfat_file, fat_file, file, ntfs_spec};
use crate::fs::FsKind;
use crate::report::RunKind;
use probe::tests::Counterfeit;

const MIB: u64 = 1 << 20;

fn bench(bps: u64, iops: u32) -> BenchResult {
    BenchResult {
        sequential_bytes_per_sec: bps,
        sequential_start_bytes_per_sec: bps,
        sequential_middle_bytes_per_sec: bps,
        sequential_end_bytes_per_sec: bps,
        random_4k_iops: iops,
        ordered_4k_iops: 0,
        sector_bytes: 512,
        bytes_read: 0,
        elapsed_secs: 0.0,
    }
}

/// A device fast enough that every tier covers all free space of the test volumes, and slow enough to
/// read that stage 5 never reads before it writes on a RAM disk.
fn fast() -> BenchResult {
    bench(64 << 20, 100_000)
}

fn disk_of(img: &Image) -> MemDisk {
    Image {
        bytes: img.bytes.clone(),
    }
    .disk(512)
}

fn go(volume: &mut dyn BlockDevice, request: &Request, expected: Option<&VolumeIdentity>) -> FreeOutcome {
    run(volume, &fast(), request, expected, &mut |_| Control::Continue).expect("run")
}

/// Fill every free cluster of the volume with `byte`, as old content would, and return the analysis.
fn dirty_free_space(disk: &mut MemDisk, byte: u8) -> FreeSpace {
    let analysis = free::read(disk, Mode::Locked).expect("analysis");
    for e in analysis.map.free_extents() {
        disk.write_at(e.offset, &vec![byte; e.len as usize])
            .expect("fill");
    }
    analysis
}

/// Every byte that differs between `before` and `after` lies in a free cluster of `a`, or is one a patch
/// of `a` may change: bytes 1 to 31 of a scrubbed directory entry; in a free MFT record the bytes-in-use
/// field, the update sequence and everything from the first attribute on.
#[track_caller]
fn assert_only_allowed_changes(before: &[u8], after: &[u8], a: &FreeSpace) {
    let free = a.map.free_extents();
    let mut changed = 0u64;
    for (i, (x, y)) in before.iter().zip(after).enumerate() {
        if x == y {
            continue;
        }
        changed += 1;
        let off = i as u64;
        if covers(&free, off, 1) {
            continue;
        }
        let allowed = a.scrubs.iter().any(|s| {
            if off < s.offset || off >= s.offset + u64::from(s.len) {
                return false;
            }
            let at = (off - s.offset) as usize;
            match &s.kind {
                ScrubKind::FatEntries(slots) | ScrubKind::ExfatEntries(slots) => slots.iter().any(|&slot| {
                    let slot = usize::from(slot);
                    at > slot && at < slot + 32
                }),
                ScrubKind::NtfsRecord(_) | ScrubKind::NtfsRecordSlack(_) | ScrubKind::NtfsIndex { .. } => {
                    let rec = &before[s.offset as usize..(s.offset + u64::from(s.len)) as usize];
                    let le = |o: usize| usize::from(u16::from_le_bytes([rec[o], rec[o + 1]]));
                    let le32 =
                        |o: usize| u32::from_le_bytes([rec[o], rec[o + 1], rec[o + 2], rec[o + 3]]) as usize;
                    let (usa, count) = (le(4), le(6));
                    let fixups = (usa..usa + 2 * count).contains(&at) || at % 512 >= 510;
                    fixups
                        || match &s.kind {
                            // A free record: from its first attribute on, and its bytes in use.
                            ScrubKind::NtfsRecord(_) => at >= le(0x14) || (0x18..0x1C).contains(&at),
                            // A record in use: its unused space only.
                            ScrubKind::NtfsRecordSlack(_) => at >= le32(0x18),
                            // An index block: its entries and what follows them.
                            _ => at >= 0x18 + le32(0x18),
                        }
                }
            }
        });
        assert!(
            allowed,
            "byte {off} changed outside the free space and the patches"
        );
    }
    assert!(changed > 0, "nothing changed");
}

#[track_caller]
fn assert_free_space_zero(disk: &MemDisk, a: &FreeSpace) {
    for e in a.map.free_extents() {
        let range = e.offset as usize..(e.offset + e.len) as usize;
        assert!(
            disk.contents()[range].iter().all(|&b| b == 0),
            "free extent {e:?} not overwritten"
        );
    }
}

/// FAT16 of 8 MiB with 1 KiB clusters (the root directory at byte 35840, cluster 2 at 52224): a file
/// and a subdirectory with a file, a deleted file in each directory and a deleted directory.
fn fat16_files() -> Vec<FatFile<'static>> {
    vec![
        fat_file("A.TXT", None, 5000, &[10, 11, 12, 13, 14]),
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
        FatFile {
            deleted: true,
            directory: true,
            ..fat_file("GONE", None, 0, &[80])
        },
    ]
}

fn fat16_at(img: &mut Image, offset: usize) {
    let files = fat16_files();
    fixtures::fat(
        img,
        offset,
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
}

fn fat16() -> Image {
    let mut img = Image::new(8 * MIB as usize);
    fat16_at(&mut img, 0);
    img
}

fn fat16_cluster(c: u64) -> u64 {
    102 * 512 + (c - 2) * 1024
}

fn disk_record(size_bytes: u64) -> Disk {
    Disk {
        number: 0,
        path: "memory".into(),
        model: "RAM disk".into(),
        serial: String::new(),
        size_bytes,
        bus: BusType::Virtual,
        media: MediaType::Unknown,
        removable: false,
        is_system: false,
        volumes: Vec::new(),
    }
}

#[test]
fn a_full_run_on_fat16_keeps_every_file_and_leaves_no_deleted_record() {
    let mut disk = disk_of(&fat16());
    let analysis = dirty_free_space(&mut disk, 0xC3);
    let before = disk.contents().to_vec();
    let layout = crate::fs::scan(&disk).expect("scan");
    let outcome = go(&mut disk, &Request::new(Tier::Full), Some(&analysis.identity));
    assert!(outcome.completed(), "{}", outcome.stop);
    assert_eq!(
        outcome.phases.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["deleted-file records", "deleted-file starts", "free space"]
    );
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_eq!(check.records_left, 0);
    assert_eq!(
        (
            outcome.records_found,
            outcome.records_removed,
            outcome.records_skipped
        ),
        (3, 3, 0)
    );
    assert_eq!(outcome.free_bytes_written, analysis.map.free_bytes());
    assert!(outcome.plan.complete && outcome.plan.label.starts_with("Free-space overwrite, complete"));
    assert_only_allowed_changes(&before, disk.contents(), &analysis);
    assert_free_space_zero(&disk, &analysis);
    // The files are where they were, and nothing of the deleted ones is listed any more.
    assert_eq!(
        crate::fs::scan(&disk).expect("scan").file_heads,
        layout.file_heads
    );
    let again = free::read(&disk, Mode::Locked).expect("analysis");
    assert!(again.deleted.is_empty() && again.scrubs.is_empty() && again.records == 0);
    assert_eq!(
        (again.map.alloc_digest, again.map.live_digest),
        (analysis.map.alloc_digest, analysis.map.live_digest)
    );
}

#[test]
fn a_full_run_on_exfat_keeps_every_file_and_leaves_no_deleted_record() {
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
    ];
    let mut img = Image::new(16 * MIB as usize);
    fixtures::exfat(&mut img, 0, 16 * MIB as usize, 9, 3, 1, "STICK2", &files);
    let mut disk = disk_of(&img);
    let analysis = dirty_free_space(&mut disk, 0x5A);
    let before = disk.contents().to_vec();
    let layout = crate::fs::scan(&disk).expect("scan");
    let outcome = go(&mut disk, &Request::new(Tier::Quick), Some(&analysis.identity));
    assert!(outcome.completed(), "{}", outcome.stop);
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_eq!((outcome.records_removed, check.records_left), (2, 0));
    assert_only_allowed_changes(&before, disk.contents(), &analysis);
    assert_free_space_zero(&disk, &analysis);
    assert_eq!(
        crate::fs::scan(&disk).expect("scan").file_heads,
        layout.file_heads
    );
    let again = free::read(&disk, Mode::Locked).expect("analysis");
    assert!(again.deleted.is_empty() && again.scrubs.is_empty());
}

fn ntfs_files() -> Vec<NtfsFile<'static>> {
    vec![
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
            ..file("small.txt", 200, &[])
        },
        NtfsFile {
            directory: true,
            ..file("Keep", 0, &[(Some(1500), 1)])
        },
    ]
}

fn ntfs() -> Image {
    let files = ntfs_files();
    let mut img = Image::new(8 * MIB as usize);
    fixtures::ntfs(
        &mut img,
        0,
        8 * MIB as usize,
        &ntfs_spec(&[(16, 64)], &[(Some(700), 4)], &files),
    );
    // Old names in live structures: after the entries of Keep's index block, and after the end marker
    // of the record of report.docx (record 32).
    img.put(
        1500 * 4096,
        &fixtures::ntfs_index_block(0, Some("Secret plan.txt")),
    );
    img.put(16 * 4096 + 32 * 1024 + 0x300, &utf16("Old name.txt"));
    img
}

fn utf16(name: &str) -> Vec<u8> {
    name.encode_utf16().flat_map(u16::to_le_bytes).collect()
}

fn holds(bytes: &[u8], name: &str) -> bool {
    let name = utf16(name);
    bytes.windows(name.len()).any(|w| w == name)
}

#[test]
fn a_full_run_on_ntfs_with_the_record_patch_empties_the_free_records() {
    let mut disk = disk_of(&ntfs());
    let analysis = dirty_free_space(&mut disk, 0x77);
    let before = disk.contents().to_vec();
    let layout = crate::fs::scan(&disk).expect("scan");
    let request = Request {
        ntfs_records: true,
        check_files: true,
        ..Request::new(Tier::Full)
    };
    let outcome = go(&mut disk, &request, Some(&analysis.identity));
    assert!(outcome.completed(), "{}", outcome.stop);
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_eq!(check.files_unchanged, Some(true));
    assert_eq!(
        (outcome.records_found, outcome.records_removed, check.records_left),
        (3, 3, 0)
    );
    assert_only_allowed_changes(&before, disk.contents(), &analysis);
    assert_free_space_zero(&disk, &analysis);
    assert_eq!(
        crate::fs::scan(&disk).expect("scan").file_heads,
        layout.file_heads
    );
    for name in ["small.txt", "Secret plan.txt", "Old name.txt"] {
        assert!(holds(&before, name), "{name}");
        assert!(!holds(disk.contents(), name), "{name}");
    }
    assert_eq!(outcome.plan.patches.len(), 6);
    assert!(outcome
        .plan
        .notes
        .iter()
        .any(|n| n.starts_with("2 NTFS directory index blocks")));
}

#[test]
fn without_the_record_patch_free_mft_records_are_left_and_counted() {
    let mut disk = disk_of(&ntfs());
    let analysis = dirty_free_space(&mut disk, 0x77);
    let mft = 16 * 4096..80 * 4096;
    let before = disk.contents()[mft.clone()].to_vec();
    let request = Request {
        ntfs_records: false,
        ..Request::new(Tier::Full)
    };
    let outcome = go(&mut disk, &request, None);
    assert!(outcome.completed(), "{}", outcome.stop);
    assert!(outcome.plan.patches.is_empty());
    assert_eq!(outcome.plan.records_not_planned, 3);
    assert!(outcome
        .plan
        .notes
        .iter()
        .any(|n| n.starts_with("3 MFT records") && n.contains("--no-ntfs-records")));
    assert!(outcome
        .plan
        .notes
        .iter()
        .any(|n| n.starts_with("2 NTFS directory index blocks")
            && n.contains("turned off (--no-ntfs-records)")));
    assert!(holds(disk.contents(), "Secret plan.txt") && holds(disk.contents(), "Old name.txt"));
    assert!(outcome
        .plan
        .label
        .starts_with("Free-space overwrite, complete: all free space overwritten"));
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_eq!(check.records_left, 3);
    assert_eq!(disk.contents()[mft].to_vec(), before);
    assert_free_space_zero(&disk, &analysis);
}

#[test]
fn a_budgeted_plan_spreads_the_free_space_it_can_reach() {
    let mut disk = disk_of(&fat16());
    let analysis = dirty_free_space(&mut disk, 0xC3);
    // 16 KiB/s: the Quick tier's five minutes reach about 4.7 MiB of the 7.9 MiB free.
    let slow = bench(16_384, 1000);
    let plan = plan(&analysis, &slow, Tier::Quick, false);
    assert!(!plan.complete);
    assert_eq!(plan.slot_bytes, MIB);
    assert!(
        plan.coverage() > 0.3 && plan.coverage() < 0.8,
        "{}",
        plan.coverage()
    );
    assert!(plan.estimated_secs <= 300.0);
    assert!(plan
        .label
        .starts_with("Time-budgeted free-space overwrite: about"));
    // The deleted directory first, then the other starts.
    assert_eq!(
        plan.heads[0],
        Extent {
            offset: fat16_cluster(80),
            len: 1024
        }
    );
    assert_eq!((plan.head_files, plan.deleted_files), (3, 3));
    // Slots from the start, the middle and the end of the free space, not one block.
    let first = analysis.map.cluster_offset(2);
    let end = analysis.map.cluster_offset(8143);
    let third = (end - first) / 3;
    for part in 0..3 {
        let (lo, hi) = (first + part * third, first + (part + 1) * third);
        assert!(
            plan.rest.iter().any(|e| e.offset < hi && e.offset + e.len > lo),
            "nothing planned between {lo} and {hi}"
        );
    }
    // The slots the budget does not reach wait in coarse-to-fine order; every free byte is planned once.
    assert!(plan.more_heads.is_empty() && plan.later_starts.is_empty());
    let all: Vec<Extent> = plan
        .heads
        .iter()
        .chain(&plan.rest)
        .chain(&plan.more)
        .copied()
        .collect();
    assert_eq!(all.iter().map(|e| e.len).sum::<u64>(), plan.free_bytes);
    assert_eq!(merge(all), analysis.map.free_extents());
    assert!(plan.notes.iter().any(|n| n.starts_with(
        "When the plan is done before the deadline, the run goes on until the deadline with what the budget \
         left out: the rest of the free space, coarse to fine."
    )));
    // Without the time left (an image planned as a slower disk) the run does the plan and no more.
    let mut planned_only = disk_of(&fat16());
    dirty_free_space(&mut planned_only, 0xC3);
    let request = Request {
        use_time_left: false,
        ..Request::new(Tier::Quick)
    };
    let outcome = run(&mut planned_only, &slow, &request, None, &mut |_| {
        Control::Continue
    })
    .expect("run");
    assert!(outcome.completed(), "{}", outcome.stop);
    assert_eq!(
        (outcome.free_bytes_written, outcome.free_bytes_beyond),
        (outcome.plan.planned_free_bytes, 0)
    );
    let still_dirty = analysis
        .map
        .free_extents()
        .iter()
        .map(|e| {
            planned_only.contents()[e.offset as usize..(e.offset + e.len) as usize]
                .iter()
                .filter(|&&b| b == 0xC3)
                .count() as u64
        })
        .sum::<u64>();
    assert_eq!(
        still_dirty,
        outcome.plan.free_bytes - outcome.plan.planned_free_bytes
    );
    // Run it: the RAM disk is far faster than the estimate, so the plan is done long before the deadline
    // and the run goes on with the slots it left out, to the end of the free space. (The run plans from its
    // own analysis, after the old bytes covered the deleted directory's entries too.)
    let outcome = run(&mut disk, &slow, &Request::new(Tier::Quick), None, &mut |_| {
        Control::Continue
    })
    .expect("run");
    assert!(outcome.completed(), "{}", outcome.stop);
    assert_eq!(outcome.free_bytes_written, outcome.plan.free_bytes);
    assert_eq!(
        outcome.free_bytes_beyond,
        outcome.plan.free_bytes - outcome.plan.planned_free_bytes
    );
    assert!(outcome.check.as_ref().expect("checked").passed());
    assert_free_space_zero(&disk, &analysis);
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    assert!(report.label.starts_with("Free-space overwrite, complete"));
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("The plan was done before the deadline; in the time left the run covered")));
}

#[test]
fn with_time_left_the_starts_the_budget_left_out_come_first() {
    let mut disk = disk_of(&fat16());
    let analysis = dirty_free_space(&mut disk, 0xC3);
    // Two bytes a second: not even the deleted directory's first cluster fits the five minutes.
    let crawl = bench(2, 1000);
    let plan = plan(&analysis, &crawl, Tier::Quick, false);
    assert!(plan.heads.is_empty() && plan.rest.is_empty());
    assert_eq!((plan.head_files, plan.later_starts.len()), (0, 3));
    assert_eq!(
        plan.more_heads[0],
        Extent {
            offset: fat16_cluster(80),
            len: 1024
        }
    );
    assert_eq!(plan.slot_bytes, 0);
    let all: Vec<Extent> = plan.more_heads.iter().chain(&plan.more).copied().collect();
    assert_eq!(all.iter().map(|e| e.len).sum::<u64>(), plan.free_bytes);
    assert_eq!(merge(all), analysis.map.free_extents());

    let outcome = run(&mut disk, &crawl, &Request::new(Tier::Quick), None, &mut |_| {
        Control::Continue
    })
    .expect("run");
    assert!(outcome.completed(), "{}", outcome.stop);
    // The run plans from its own analysis, after the old bytes covered the deleted directory's entries:
    // two deleted files, both reached past the plan.
    let n = outcome.plan.deleted_files;
    assert_eq!((n, outcome.plan.later_starts.len()), (2, 2));
    assert_eq!(outcome.head_files, n);
    assert_eq!(outcome.free_bytes_beyond, outcome.plan.free_bytes);
    let names: Vec<&str> = outcome.phases.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        [
            Phase::DeletedRecords.title(),
            Phase::DeletedHeads.title(),
            Phase::FreeSpace.title()
        ]
    );
    assert!(outcome.check.as_ref().expect("checked").passed());
    assert_free_space_zero(&disk, &analysis);
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    assert_eq!(report.free_space.as_ref().map(|r| r.deleted_heads), Some(2));
    assert!(report
        .notes
        .iter()
        .any(|n| n.contains("the starts of 2 more deleted files among it")));
}

/// A write calibration that zeroed `extents` in `secs` at `bps`.
fn calibration(extents: Vec<Extent>, secs: f64, bps: u64) -> Calibration {
    Calibration {
        bytes: extents.iter().map(|e| e.len).sum(),
        elapsed_secs: secs,
        bytes_per_sec: bps,
        mean_bytes_per_sec: bps,
        extents,
        started_at: Timestamp::now(),
        finished_at: Timestamp::now(),
    }
}

#[test]
fn a_calibrated_plan_counts_what_the_calibration_zeroed_and_its_time() {
    let at = |cluster: u64, len: u64| Extent {
        offset: cluster * 4096,
        len,
    };
    let analysis = synthetic(vec![
        DeletedFile::new("big.pdf".into(), 4 * MIB, 1, false, vec![at(100, 4 * MIB)]),
        DeletedFile::new("photo.jpg".into(), MIB, 2, false, vec![at(5000, MIB)]),
    ]);
    // Read at 546 bytes/s the volume looks slow: five minutes reach the starts and little more.
    let slow = bench(546, 100);
    assert!(!plan(&analysis, &slow, Tier::Quick, false).complete);
    // The calibration zeroed the PDF whole and 6 MiB of free space in 15 s, and writes at 1 MiB/s: the
    // other 90 MiB fit the 95% of the 285 s left.
    let zeroed = vec![at(100, 4 * MIB), at(10_000, 6 * MIB)];
    let p = plan_calibrated(
        &analysis,
        &slow,
        Tier::Quick,
        false,
        calibration(zeroed.clone(), 15.0, MIB),
    );
    assert!(p.complete, "{}", p.coverage());
    assert_eq!((p.head_files, p.deleted_files), (2, 2));
    // Nothing the calibration zeroed is planned again; with it every free byte is covered once.
    assert_eq!(p.heads, [at(5000, 4096), at(5001, HEAD_BYTES - 4096)]);
    assert!(p.rest.iter().all(|e| subtract(&[*e], &zeroed) == [*e]));
    let all: Vec<Extent> = p.heads.iter().chain(&p.rest).chain(&zeroed).copied().collect();
    assert_eq!(all.iter().map(|e| e.len).sum::<u64>(), p.free_bytes);
    assert_eq!(merge(all), analysis.map.free_extents());
    assert_eq!(p.planned_free_bytes, p.free_bytes);
    assert!(p.estimated_secs > 15.0 + 90.0 && p.estimated_secs < 15.0 + 0.95 * 285.0);
    assert!(p
        .notes
        .iter()
        .any(|n| n.starts_with("The plan is timed with a write calibration: 10.5 MB of zeros")));

    // At a rate where the 90 MiB take 278 s the plan leaves the last 5% of the budget to the time left.
    let tight = plan_calibrated(
        &analysis,
        &slow,
        Tier::Quick,
        false,
        calibration(zeroed, 15.0, 90 * MIB / 278),
    );
    assert!(!tight.complete);
    assert!(tight.estimated_secs <= 15.0 + 0.95 * 285.0 + 1e-6);
    assert!(tight.estimated_secs > 15.0 + 0.9 * 285.0);
    assert!(!tight.more.is_empty());
}

#[test]
fn a_calibrated_run_writes_its_calibration_first_and_keeps_every_file() {
    let mut disk = disk_of(&fat16());
    let analysis = dirty_free_space(&mut disk, 0xC3);
    let before = disk.contents().to_vec();
    let request = Request {
        write_calibration: true,
        ..Request::new(Tier::Quick)
    };
    // Read at 16 KiB/s the plan would reach about half the free space; the RAM disk writes far faster.
    let mut first = None;
    let outcome = run(&mut disk, &bench(16_384, 1000), &request, None, &mut |p| {
        first.get_or_insert((p.phase, p.phase_number, p.phase_count));
        Control::Continue
    })
    .expect("run");
    assert!(outcome.completed(), "{}", outcome.stop);
    assert_eq!(first, Some((Phase::Calibration, 1, 4)));
    let c = outcome.plan.calibration.as_ref().expect("calibrated");
    // A tenth of the 8 MiB volume at most, the deleted file's clusters first, all inside the free space.
    assert!(c.bytes > 0 && c.bytes <= 8 * MIB / 10, "{}", c.bytes);
    assert!(c
        .extents
        .iter()
        .all(|e| covers(&analysis.map.free_extents(), e.offset, e.len)));
    assert!(covers(&c.extents, fat16_cluster(60), 3072) && covers(&c.extents, fat16_cluster(80), 1024));
    assert!(outcome.plan.complete);
    // It took every deleted file's clusters, so stage 2 has nothing left.
    assert_eq!(
        outcome.phases.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        [
            Phase::Calibration.title(),
            Phase::DeletedRecords.title(),
            Phase::FreeSpace.title()
        ]
    );
    assert_eq!(outcome.phases[0].bytes_written, c.bytes);
    assert_eq!(outcome.free_bytes_written, analysis.map.free_bytes());
    assert_eq!(outcome.head_files, outcome.plan.deleted_files);
    assert!(outcome.check.as_ref().expect("checked").passed());
    assert_only_allowed_changes(&before, disk.contents(), &analysis);
    assert_free_space_zero(&disk, &analysis);
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    assert!(report.label.starts_with("Free-space overwrite, complete"));
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("The plan is timed with a write calibration")));

    // A stop before the calibration writes nothing.
    let mut disk = disk_of(&fat16());
    let before = disk.contents().to_vec();
    let outcome = run(&mut disk, &fast(), &request, None, &mut |_| Control::Stop).expect("run");
    assert!(matches!(outcome.stop, Stop::Cancelled));
    assert!(outcome.plan.calibration.is_none() && outcome.check.is_none());
    assert_eq!(disk.contents(), before.as_slice());
}

#[test]
fn a_file_counts_as_covered_when_all_its_start_was_written() {
    let ext = |offset: u64, len: u64| Extent { offset, len };
    let starts = [
        vec![ext(0, 10)],
        vec![ext(20, 10), ext(40, 10)],
        vec![ext(60, 10)],
        vec![],
    ];
    // Written in pieces and out of order, as the runs append them.
    let written = [ext(20, 10), ext(5, 5), ext(0, 5), ext(40, 5), ext(70, 10)];
    assert_eq!(files_covered(&starts, &written), 1);
    assert_eq!(files_covered(&starts, &[ext(0, 100)]), 3);
    assert_eq!(files_covered(&starts, &[]), 0);
}

/// A volume of 100 MiB of free 4 KiB clusters with the deleted files `deleted`.
fn synthetic(deleted: Vec<DeletedFile>) -> FreeSpace {
    let clusters = 25_600;
    let mut map = VolumeMap::new(512, 4096, 0, 0, clusters);
    for c in 0..clusters {
        map.set_free(c);
    }
    FreeSpace {
        identity: VolumeIdentity {
            fs: FsKind::Fat32,
            id: String::new(),
            label: String::new(),
            cluster_bytes: 4096,
            clusters,
            bytes: clusters * 4096,
        },
        map,
        deleted,
        scrubs: Vec::new(),
        records: 0,
        records_skipped: 0,
        data_left: Vec::new(),
        warnings: Vec::new(),
    }
}

#[test]
fn writes_in_offset_order_are_priced_at_the_ordered_access_time() {
    // 2,000 deleted files of 16 KiB, 48 KiB apart: two writes each in stage 2.
    let analysis = synthetic(
        (0..2000u64)
            .map(|i| {
                DeletedFile::new(
                    format!("f{i}.jpg"),
                    16384,
                    i,
                    false,
                    vec![Extent {
                        offset: i * 12 * 4096,
                        len: 16384,
                    }],
                )
            })
            .collect(),
    );
    // A USB hard disk: 34 random reads a second (29 ms each), 150 in ascending order.
    let random = bench(MIB, 34);
    let ordered = BenchResult {
        ordered_4k_iops: 150,
        ..random.clone()
    };
    let r = plan(&analysis, &random, Tier::Standard, false);
    let o = plan(&analysis, &ordered, Tier::Standard, false);
    assert!(r.complete && o.complete);
    // 6,000 writes (two per file, one per gap of free space between them) at 6.7 ms instead of 29.4 ms:
    // about 136 s less.
    let saved = r.estimated_secs - o.estimated_secs;
    assert!(saved > 130.0 && saved < 140.0, "{saved}");
    // Ordered reads slower than random ones (a device that gains nothing from order) keep the random price.
    let slower = BenchResult {
        ordered_4k_iops: 20,
        ..random.clone()
    };
    assert_eq!(
        plan(&analysis, &slower, Tier::Standard, false).estimated_secs,
        r.estimated_secs
    );
}

#[test]
fn deleted_starts_go_by_kind_and_newest_first() {
    let at = |cluster: u64, len: u64| {
        vec![Extent {
            offset: cluster * 4096,
            len,
        }]
    };
    let analysis = synthetic(vec![
        DeletedFile::new("old.pdf".into(), MIB, 1, false, at(100, MIB)),
        DeletedFile::new("photo.jpg".into(), MIB, 5, false, at(1000, MIB)),
        DeletedFile::new("new.pdf".into(), MIB, 3, false, at(2000, MIB)),
        DeletedFile::new("mid.pdf".into(), MIB, 2, false, at(3000, MIB)),
        DeletedFile::new("Folder".into(), 0, 0, true, at(4000, 8192)),
    ]);
    // 546 bytes/s: a cluster takes 7.5 s, the next 60 KiB of a file almost two minutes. Five minutes reach
    // the folder and the first cluster of every file, then the next 60 KiB of the two newest documents;
    // the photo's class comes after the documents.
    let plan = plan(&analysis, &bench(546, 100), Tier::Quick, false);
    let ext = |cluster: u64, skip: u64, len: u64| Extent {
        offset: cluster * 4096 + skip,
        len,
    };
    assert_eq!(
        plan.heads,
        [
            ext(4000, 0, 8192),
            ext(100, 0, 4096),
            ext(2000, 0, 4096),
            ext(3000, 0, 4096),
            ext(1000, 0, 4096),
            ext(2000, 4096, HEAD_BYTES - 4096),
            ext(3000, 4096, HEAD_BYTES - 4096),
        ]
    );
    assert_eq!((plan.head_files, plan.deleted_files), (5, 5));
    assert!(plan.rest.is_empty() && !plan.complete);
}

#[test]
fn every_deleted_start_comes_before_the_rest_of_a_whole_extent_type() {
    // A text file, which carving reads without a header and which is overwritten whole, and a photo.
    let at = |cluster: u64| {
        vec![Extent {
            offset: cluster * 4096,
            len: MIB,
        }]
    };
    let analysis = synthetic(vec![
        DeletedFile::new("notes.txt".into(), MIB, 2, false, at(100)),
        DeletedFile::new("photo.jpg".into(), MIB, 1, false, at(1000)),
    ]);
    let plan = plan(&analysis, &fast(), Tier::Full, false);
    let ext = |cluster: u64, skip: u64, len: u64| Extent {
        offset: cluster * 4096 + skip,
        len,
    };
    // The first cluster of each, then the first 64 KiB of each, then the rest of the text.
    assert_eq!(
        plan.heads,
        [
            ext(100, 0, 4096),
            ext(1000, 0, 4096),
            ext(100, 4096, HEAD_BYTES - 4096),
            ext(1000, 4096, HEAD_BYTES - 4096),
            ext(100, HEAD_BYTES, MIB - HEAD_BYTES),
        ]
    );
    assert_eq!(plan.head_files, 2);
    assert!(plan.complete);
}

/// A RAM disk that changes the byte at `at` just before the first write, as if something else had
/// written there after the analysis.
struct Meddling {
    inner: MemDisk,
    at: u64,
    done: bool,
}

impl BlockDevice for Meddling {
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }

    fn sector_bytes(&self) -> u32 {
        self.inner.sector_bytes()
    }

    fn identity(&self) -> Identity {
        self.inner.identity()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        self.inner.read_at(offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        if !self.done {
            self.done = true;
            let start = self.at / 512 * 512;
            let mut sector = vec![0u8; 512];
            self.inner.read_at(start, &mut sector)?;
            sector[(self.at - start) as usize] ^= 0xFF;
            self.inner.write_at(start, &sector)?;
        }
        self.inner.write_at(offset, buf)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.inner.flush()
    }
}

#[test]
fn a_patch_whose_bytes_changed_after_the_analysis_is_left_alone() {
    // The first write patches the root directory; by then the deleted entry in SUB has changed.
    let mut disk = Meddling {
        inner: disk_of(&fat16()),
        at: fat16_cluster(40) + 96 + 5,
        done: false,
    };
    let outcome = go(&mut disk, &Request::new(Tier::Full), None);
    assert!(outcome.completed(), "{}", outcome.stop);
    assert_eq!((outcome.records_removed, outcome.records_skipped), (2, 1));
    assert_eq!(outcome.phases[0].skipped, 1);
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_eq!((check.patches_checked, check.records_left), (1, 1));
}

#[test]
fn the_fence_refuses_writes_outside_the_free_space_and_the_patches() {
    let mut inner = MemDisk::new(64 * 1024, 512).expect("disk");
    let mut fence = Fence {
        inner: &mut inner,
        allowed: vec![Extent {
            offset: 4096,
            len: 8192,
        }],
    };
    assert!(fence.write_at(4096, &[1; 4096]).is_ok());
    assert!(fence.write_at(8192, &[1; 4096]).is_ok());
    assert!(fence.write_at(0, &[1; 512]).is_err());
    assert!(fence.write_at(11_776, &[1; 1024]).is_err());
    let mut buf = [0u8; 512];
    assert!(fence.read_at(0, &mut buf).is_ok());
    assert!(inner.contents()[..4096].iter().all(|&b| b == 0));
    assert!(inner.contents()[12_288..].iter().all(|&b| b == 0));
}

#[test]
fn the_volume_must_be_the_one_the_preview_showed() {
    let mut disk = disk_of(&fat16());
    let preview = preview(&disk, &fast(), false).expect("preview");
    assert_eq!(preview.plans.len(), Tier::ALL.len());
    assert!(preview.plans.iter().all(|p| p.complete));
    let before = disk.contents().to_vec();
    let mut other = preview.analysis.identity.clone();
    other.label = "OTHER".into();
    let refused = run(
        &mut disk,
        &fast(),
        &Request::new(Tier::Full),
        Some(&other),
        &mut |_| Control::Continue,
    );
    assert!(matches!(
        refused,
        Err(FreeError::Refused(Refusal::VolumeChanged(_)))
    ));
    assert_eq!(disk.contents(), before.as_slice());
}

#[test]
fn a_stick_with_counterfeit_capacity_is_refused_before_anything_is_overwritten() {
    let img = fat16();
    let stick = |wrap: bool| {
        let mut real = MemDisk::new(4 * MIB, 512).expect("disk");
        real.write_at(0, &img.bytes[..4 * MIB as usize]).expect("copy");
        Counterfeit {
            real,
            size: 8 * MIB,
            wrap,
        }
    };
    let probing = Request {
        probe_capacity: true,
        ..Request::new(Tier::Full)
    };
    for wrap in [true, false] {
        let mut stick = stick(wrap);
        let refused = run(&mut stick, &fast(), &probing, None, &mut |_| Control::Continue);
        assert!(
            matches!(&refused, Err(FreeError::Refused(Refusal::Capacity(_)))),
            "wrap {wrap}: {:?}",
            refused.map(|o| o.summary())
        );
        assert_eq!(
            stick.real.contents(),
            &img.bytes[..4 * MIB as usize],
            "wrap {wrap}"
        );
    }
    // Without the probe the overwrite of the upper half lands on the lower one, the FAT and the files
    // among it; the check afterwards notices, too late.
    let mut wrapping = stick(true);
    let outcome = go(&mut wrapping, &Request::new(Tier::Full), None);
    assert!(outcome.completed(), "{}", outcome.stop);
    assert!(outcome.check.as_ref().is_some_and(|c| !c.passed()));
    assert_ne!(wrapping.real.contents(), &img.bytes[..4 * MIB as usize]);
}

#[test]
fn the_capacity_probe_passes_on_a_device_that_keeps_what_is_written() {
    let mut disk = disk_of(&fat16());
    let analysis = dirty_free_space(&mut disk, 0xC3);
    let before = disk.contents().to_vec();
    let request = Request {
        probe_capacity: true,
        ..Request::new(Tier::Full)
    };
    let outcome = go(&mut disk, &request, Some(&analysis.identity));
    assert!(outcome.completed(), "{}", outcome.stop);
    // The first free cluster and the sectors 1, 2 and 4 MiB above it.
    assert_eq!(outcome.probed_sectors, Some(4));
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_only_allowed_changes(&before, disk.contents(), &analysis);
    assert_free_space_zero(&disk, &analysis);
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    assert_eq!(report.free_space.as_ref().and_then(|f| f.probed_sectors), Some(4));
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("Capacity probe: 4 markers")));
    // Not asked for, the probe does not run and the report says nothing about it.
    let outcome = go(&mut disk_of(&fat16()), &Request::new(Tier::Full), None);
    assert_eq!(outcome.probed_sectors, None);
}

/// The state of a run for calling a stage directly.
fn exec<'d, 'p>(
    writer: Writer<'d>,
    progress: &'p mut dyn FnMut(&Progress) -> Control,
    deadline: Option<Instant>,
) -> Exec<'d, 'p> {
    let start = Instant::now();
    Exec {
        writer,
        progress,
        start,
        interval: Duration::from_secs(1),
        last_report: start,
        deadline,
        phase: Phase::FreeSpace,
        phase_number: 1,
        phase_count: 1,
        phase_planned: 0,
        phase_done: 0,
        items_done: 0,
        items: 0,
        done: 0,
        planned: 0,
        written: Vec::new(),
        empty: Vec::new(),
        read_first: None,
        patched: Vec::new(),
        removed: 0,
        skipped: 0,
    }
}

#[test]
fn stage_5_reads_first_when_writing_is_slower_than_reading_and_most_chunks_are_empty() {
    let ext = |offset: u64, len: u64| Extent { offset, len };
    // Old data in two places of an otherwise empty disk (one zeroed, the other erased flash); the plan
    // reached the first half, the second is beyond its estimate.
    let fresh = || {
        let mut disk = MemDisk::new(8 * MIB, 512).expect("disk");
        disk.write_at(0, &vec![0xC3; MIB as usize]).expect("old data");
        disk.write_at(2 * MIB, &vec![0xFF; MIB as usize]).expect("erased");
        disk.write_at(5 * MIB, &vec![0xC3; 1 << 19]).expect("old data");
        disk
    };
    let rest = [ext(0, 4 * MIB)];
    let more = [ext(6 * MIB, 2 * MIB), ext(4 * MIB, 2 * MIB)];
    let far = Some(Instant::now() + Duration::from_secs(3600));
    let mut keep_going = |_: &Progress| Control::Continue;

    // Reading is far faster than writing: after the first MiB written blind each chunk is read first,
    // and so are the slots beyond the estimate that follow with time left.
    let mut disk = fresh();
    let mut e = exec(Writer::new(&mut disk, 1 << 16, far), &mut keep_going, far);
    e.free_space(&rest, Some(1 << 50)).expect("stage 5");
    e.beyond(Phase::FreeSpace, &more, true).expect("beyond");
    let r = e.read_first.clone().expect("chosen");
    assert!(r.used && r.write_bytes_per_sec > 0 && r.read_bytes_per_sec == 1 << 50);
    assert_eq!(r.samples, 256);
    // Samples every 16 KiB, 64 KiB each: the 64 in the first MiB hold data, and so do the 8 that straddle
    // the edges of the erased MiB (zeros and 0xFF together are data).
    assert_eq!(r.empty_share, 184.0 / 256.0);
    assert_eq!(e.written, [ext(0, MIB), ext(5 * MIB, 1 << 19)]);
    assert_eq!(
        e.empty,
        [
            ext(MIB, 3 * MIB),
            ext(6 * MIB, 2 * MIB),
            ext(4 * MIB, MIB),
            ext(5 * MIB + (1 << 19), 1 << 19)
        ]
    );
    drop(e);
    assert!(disk.contents().iter().take(2 * MIB as usize).all(|&b| b == 0));
    assert!(disk.contents()[2 * MIB as usize..3 * MIB as usize]
        .iter()
        .all(|&b| b == 0xFF));
    assert!(disk.contents()[3 * MIB as usize..].iter().all(|&b| b == 0));

    // Past the deadline the slots beyond the estimate end at once, without interrupting the run.
    let mut disk = fresh();
    let past = Some(Instant::now());
    let mut e = exec(Writer::new(&mut disk, 1 << 16, past), &mut keep_going, past);
    e.beyond(Phase::FreeSpace, &more, true).expect("beyond");
    assert!(e.written.is_empty() && e.empty.is_empty());
    drop(e);
    assert!(disk.contents()[5 * MIB as usize..].contains(&0xC3));

    // Reading barely faster than writing: every chunk is written.
    let mut disk = fresh();
    let mut e = exec(Writer::new(&mut disk, 1 << 16, far), &mut keep_going, far);
    e.free_space(&rest, Some(1)).expect("stage 5");
    assert!(e.read_first.as_ref().is_some_and(|r| !r.used));
    assert_eq!((e.written.clone(), e.empty.len()), (vec![ext(0, 4 * MIB)], 0));

    // A hard disk, or too little free space: no choice, no sample.
    let mut disk = fresh();
    let mut e = exec(Writer::new(&mut disk, 1 << 16, far), &mut keep_going, far);
    e.free_space(&rest, None).expect("stage 5");
    assert_eq!((e.read_first.clone(), e.writer.bytes_read), (None, 0));
    let mut e = exec(Writer::new(&mut disk, 1 << 16, far), &mut keep_going, far);
    e.free_space(&[ext(0, MIB)], Some(1 << 50)).expect("stage 5");
    assert_eq!((e.read_first.clone(), e.writer.bytes_read), (None, 0));
}

#[test]
fn a_full_run_on_mostly_empty_flash_reads_first_and_covers_all_free_space() {
    let mut disk = disk_of(&fat16());
    let analysis = free::read(&disk, Mode::Locked).expect("analysis");
    // Old data in the first MiB of the free space only; the rest reads as zeros.
    let mut left = MIB;
    for e in analysis.map.free_extents() {
        let n = e.len.min(left);
        disk.write_at(e.offset, &vec![0xC3; n as usize])
            .expect("old data");
        left -= n;
        if left == 0 {
            break;
        }
    }
    let before = disk.contents().to_vec();
    let outcome = run(
        &mut disk,
        &bench(1 << 50, 100_000),
        // Chunks small enough that the write speed is measured long before the stage ends.
        &Request {
            chunk_bytes: 64 << 10,
            ..Request::new(Tier::Full)
        },
        Some(&analysis.identity),
        &mut |_| Control::Continue,
    )
    .expect("run");
    assert!(outcome.completed(), "{}", outcome.stop);
    assert!(outcome.read_first.as_ref().is_some_and(|r| r.used));
    assert!(outcome.free_bytes_empty > 4 * MIB, "{}", outcome.free_bytes_empty);
    assert_eq!(
        outcome.free_bytes_written + outcome.free_bytes_empty,
        outcome.plan.free_bytes
    );
    assert_eq!(outcome.coverage(), 1.0);
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{}", check.summary());
    assert_only_allowed_changes(&before, disk.contents(), &analysis);
    assert_free_space_zero(&disk, &analysis);
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    let record = report.free_space.as_ref().expect("free-space record");
    assert_eq!(record.free_bytes_empty, outcome.free_bytes_empty);
    assert_eq!(record.coverage(), 1.0);
    assert!(report.label.starts_with("Free-space overwrite, complete"));
    assert!(report
        .notes
        .iter()
        .any(|n| n.starts_with("Stage 5 sampled 256 chunks") && n.contains("each chunk was read first")));
    assert!(report.to_string().contains("found empty"));
}

#[test]
fn partitions_the_system_needs_are_refused_by_type() {
    let partition = |type_id: &str| crate::fs::Partition {
        number: 1,
        offset: MIB,
        size_bytes: 100 * MIB,
        type_id: type_id.to_owned(),
        type_name: String::new(),
        name: String::new(),
        logical: false,
        filesystem: None,
    };
    for (id, why) in [
        (
            "C12A7328-F81F-11D2-BA4B-00A0C93EC93B",
            "the EFI system partition the computer starts from",
        ),
        (
            "c12a7328-f81f-11d2-ba4b-00a0c93ec93b",
            "the EFI system partition the computer starts from",
        ),
        ("EF", "the EFI system partition the computer starts from"),
        (
            "E3C9E316-0B5C-4DB8-817D-F92DF00215AE",
            "the Microsoft reserved partition",
        ),
        (
            "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC",
            "the Windows recovery partition",
        ),
        ("27", "the Windows recovery partition"),
        ("4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709", "a Linux root partition"),
    ] {
        assert_eq!(system_disk_refusal(&partition(id)), Some(why), "{id}");
    }
    // Data partitions, whose volumes the device layer checks further.
    for id in [
        "EBD0A0A2-B9E5-4433-87C0-68B6B72699C7",
        "07",
        "0C",
        "0FC63DAF-8483-4772-8E79-3D69D8477DE4",
    ] {
        assert_eq!(system_disk_refusal(&partition(id)), None, "{id}");
    }
}

#[test]
fn a_stop_at_the_start_writes_nothing_and_is_recorded() {
    let mut disk = disk_of(&fat16());
    let before = disk.contents().to_vec();
    let outcome = run(&mut disk, &fast(), &Request::new(Tier::Full), None, &mut |_| {
        Control::Stop
    })
    .expect("run");
    assert!(matches!(outcome.stop, Stop::Cancelled));
    assert!(outcome.check.is_none());
    assert_eq!(disk.contents(), before.as_slice());
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    assert_eq!(report.label, write::INTERRUPTED_LABEL);
}

#[test]
fn a_partition_of_an_image_is_overwritten_inside_its_bounds_only() {
    let mut img = Image::new(10 * MIB as usize);
    fixtures::mbr(&mut img, &[(0x06, 2048, 16_384)]);
    fat16_at(&mut img, MIB as usize);
    img.put(9 * MIB as usize, &[0xEE; 4096]);
    let mut disk = disk_of(&img);
    let before = disk.contents().to_vec();
    let mut volume = Slice::new(&mut disk, MIB, 8 * MIB).expect("slice");
    let outcome = go(&mut volume, &Request::new(Tier::Full), None);
    assert!(outcome.completed(), "{}", outcome.stop);
    assert!(outcome.check.as_ref().expect("checked").passed());
    let after = disk.contents();
    assert_eq!(after[..MIB as usize], before[..MIB as usize]);
    assert_eq!(after[9 * MIB as usize..], before[9 * MIB as usize..]);
    assert_ne!(
        after[MIB as usize..9 * MIB as usize],
        before[MIB as usize..9 * MIB as usize]
    );
}

#[test]
fn a_slice_is_a_device_of_its_own() {
    let mut inner = MemDisk::new(64 * 1024, 512).expect("disk");
    let mut slice = Slice::new(&mut inner, 8192, 16_384).expect("slice");
    assert_eq!((slice.size_bytes(), slice.sector_bytes()), (16_384, 512));
    slice.write_at(0, &[7; 512]).expect("write");
    assert!(slice.write_at(16_384, &[7; 512]).is_err());
    assert!(slice.write_at(100, &[7; 512]).is_err());
    let mut buf = [0u8; 512];
    slice.read_at(0, &mut buf).expect("read");
    assert_eq!(buf, [7; 512]);
    assert!(slice.identity().name.contains("bytes 8192 to 24576"));
    assert!(inner.contents()[8192..8704].iter().all(|&b| b == 7));
    assert!(inner.contents()[..8192].iter().all(|&b| b == 0));
    assert!(Slice::new(&mut inner, 60 * 1024, 8192).is_err());
    assert!(Slice::new(&mut inner, 100, 512).is_err());
}

#[test]
fn coarse_to_fine_order_halves_the_gaps() {
    assert!(coarse_to_fine(0).is_empty());
    assert_eq!(coarse_to_fine(1), [(0, 0)]);
    assert_eq!(
        coarse_to_fine(5)
            .iter()
            .map(|&(_, slot)| slot)
            .collect::<Vec<_>>(),
        [0, 4, 2, 1, 3]
    );
    for n in [2usize, 3, 7, 16, 1000] {
        let order = coarse_to_fine(n);
        let mut all: Vec<usize> = order.iter().map(|&(_, slot)| slot).collect();
        all.sort_unstable();
        assert_eq!(all, (0..n).collect::<Vec<_>>(), "n {n}");
        assert!(order.windows(2).all(|w| w[0].0 <= w[1].0), "rounds in order");
        // After the first k = 2^m slots no gap is wider than N / k slots, N = n rounded up to a power
        // of two.
        let mut k = 1;
        while k <= n {
            let mut first: Vec<usize> = order[..k].iter().map(|&(_, slot)| slot).collect();
            first.sort_unstable();
            first.push(n);
            let widest = first.windows(2).map(|w| w[1] - w[0]).max().unwrap_or(n);
            assert!(
                widest <= (n.next_power_of_two() / k).max(1),
                "n {n}, k {k}: widest gap {widest}"
            );
            k *= 2;
        }
    }
}

fn scrub(offset: u64, len: u32) -> Scrub {
    Scrub {
        offset,
        len,
        digest: 0,
        kind: ScrubKind::NtfsRecord(0),
        records: 1,
    }
}

fn extent(offset: u64, len: u64) -> Extent {
    Extent { offset, len }
}

#[test]
fn nearby_patches_are_read_together_and_neighbours_written_at_once() {
    // Two neighbouring records and a sector 3 KiB on read together; one more than the tests' 4 KiB
    // further on read alone.
    let patches = [
        scrub(0, 1024),
        scrub(1024, 1024),
        scrub(5120, 512),
        scrub(10_240, 512),
    ];
    assert_eq!(windows(&patches), [0..3, 3..4]);
    assert_eq!(
        write_runs(&patches, 512),
        [extent(0, 2048), extent(5120, 512), extent(10_240, 512)]
    );
    // A window spans at most 1 MiB, however close its patches lie.
    let chain: Vec<Scrub> = (0..2049).map(|i| scrub(i * 512, 512)).collect();
    assert_eq!(windows(&chain), [0..2048, 2048..2049]);
    assert_eq!(write_runs(&chain, 512), [extent(0, MIB), extent(MIB, 512)]);
    assert!(windows(&[]).is_empty());
    // Neighbours written at once cost one write's wait less than the same sectors apart.
    let cost = Cost::of_bench(&bench(100_000_000, 100));
    let apart = patch_secs(&cost, &[scrub(0, 512), scrub(1024, 512)], 512);
    let together = patch_secs(&cost, &[scrub(0, 512), scrub(512, 512)], 512);
    assert!(
        (apart - together - cost.access_secs / 2.0).abs() < 1e-4,
        "{apart} {together}"
    );
}

#[test]
fn the_run_is_recorded_without_the_names_of_deleted_files() {
    let mut disk = disk_of(&fat16());
    let outcome = go(&mut disk, &Request::new(Tier::Full), None);
    let mut report = Report::new(RunKind::FreeSpace, disk_record(8 * MIB));
    outcome.record_in(&mut report, None);
    assert!(!report.read_only);
    assert!(report.label.starts_with("Free-space overwrite, complete"));
    let record = report.free_space.as_ref().expect("free-space record");
    assert_eq!(
        (record.records_found, record.records_removed, record.deleted_files),
        (3, 3, 3)
    );
    assert!((record.coverage() - 1.0).abs() < 1e-9);
    let json = report.to_json().expect("json");
    assert!(json.contains("\"run\": \"free-space\""), "{json}");
    for name in ["OLD", "JPG", "GONE"] {
        assert!(!json.contains(name), "{name} in the report");
    }
    let back = Report::from_json(&json).expect("parses");
    assert_eq!(back, report);
    let text = report.to_text();
    assert!(text.contains("Run: free-space overwrite."), "{text}");
    assert!(
        text.contains("Records of deleted files: 3 found, 3 removed, 0 left alone, 0 not planned"),
        "{text}"
    );
    assert!(text.contains("Check after the run: passed"), "{text}");
}

mod hard_stop;
