//! Hard stops: a run cut off at any write, as by a crash, a pulled stick or a power cut. The writes
//! before the last flush have landed; of the writes since, the device may have kept any of their
//! sectors and lost the others. After any such stop the volume must read as it did before the run (its
//! allocation, its live metadata, where its files are), every record the run had not finished must
//! still be found, and a second run must finish the job.

use super::*;
use crate::fs::free::tests::Rng;
use crate::fs::FileHead;

/// What a run did to its device, in order.
enum Event {
    Write(u64, Vec<u8>),
    Flush,
}

/// A RAM disk that keeps a log of every write and flush.
struct Recorder {
    inner: MemDisk,
    log: Vec<Event>,
}

impl BlockDevice for Recorder {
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
        self.inner.write_at(offset, buf)?;
        self.log.push(Event::Write(offset, buf.to_vec()));
        Ok(())
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.inner.flush()?;
        self.log.push(Event::Flush);
        Ok(())
    }
}

/// The device `base` as a stop just after write `k` (0-based, writes only) leaves it: the writes before
/// the last flush in full, and of the writes since, write `k` included, each 512-byte sector kept or lost
/// by a coin toss.
fn stopped(base: &[u8], log: &[Event], k: usize, rng: &mut Rng) -> Vec<u8> {
    let mut out = base.to_vec();
    let mut pending: Vec<(u64, &[u8])> = Vec::new();
    let mut writes = 0;
    for event in log {
        match event {
            Event::Flush => {
                for (offset, data) in pending.drain(..) {
                    out[offset as usize..offset as usize + data.len()].copy_from_slice(data);
                }
            }
            Event::Write(offset, data) => {
                pending.push((*offset, data));
                writes += 1;
                if writes > k {
                    break;
                }
            }
        }
    }
    for (offset, data) in pending {
        for (i, sector) in data.chunks(512).enumerate() {
            if rng.next() & 1 == 1 {
                let at = offset as usize + i * 512;
                out[at..at + sector.len()].copy_from_slice(sector);
            }
        }
    }
    out
}

/// True when the multi-sector structure `bytes` (an NTFS record or index block) carries its update
/// sequence number at the end of every 512-byte stride, as NTFS checks before it trusts the structure.
fn fixups_hold(bytes: &[u8]) -> bool {
    let le = |o: usize| usize::from(u16::from_le_bytes([bytes[o], bytes[o + 1]]));
    let (usa, count) = (le(4), le(6));
    count >= 2
        && usa + 2 * count <= bytes.len()
        && (1..count).all(|i| bytes[i * 512 - 2..i * 512] == bytes[usa..usa + 2])
}

/// Check the volume `after` a hard stop of a run on `before`, whose analysis was `a` and whose files
/// started at `heads`; then run again and check that the second run finishes the job.
#[track_caller]
fn assert_recovers(before: &[u8], a: &FreeSpace, heads: &[FileHead], after: Vec<u8>, what: &str) {
    let mut disk = Image { bytes: after }.disk(512);
    let now = disk.contents();
    // Nothing outside the free space and the patches has changed (bytes the fence lets through only).
    let mut fenced = a.map.free_extents();
    fenced.extend(a.scrubs.iter().map(|s| Extent {
        offset: s.offset,
        len: u64::from(s.len),
    }));
    for e in complement(&merge(fenced), before.len() as u64) {
        let range = e.offset as usize..(e.offset + e.len) as usize;
        assert!(
            before[range.clone()] == now[range],
            "{what}: bytes in {e:?} changed outside the free space and the patches"
        );
    }
    let again = free::read(&disk, Mode::Locked)
        .unwrap_or_else(|e| panic!("{what}: the volume no longer reads after the stop: {e}"));
    assert_eq!(
        (again.map.alloc_digest, again.map.live_digest),
        (a.map.alloc_digest, a.map.live_digest),
        "{what}: allocation or live metadata changed"
    );
    assert_eq!(
        crate::fs::scan(&disk).expect("scan").file_heads,
        heads,
        "{what}: files moved"
    );
    for s in &a.scrubs {
        let bytes = &now[s.offset as usize..(s.offset + u64::from(s.len)) as usize];
        if s.kind.is_ntfs() {
            assert!(
                fixups_hold(bytes),
                "{what}: the NTFS structure at {} lost its update sequence ({:?})",
                s.offset,
                s.kind
            );
        }
        assert!(
            scrubbed(s, bytes) || again.scrubs.iter().any(|t| t.offset == s.offset),
            "{what}: the patch at {} ({:?}) was neither finished nor found again",
            s.offset,
            s.kind
        );
    }
    // A second run finishes the job.
    let outcome = go(&mut disk, &Request::new(Tier::Full), Some(&a.identity));
    assert!(outcome.completed(), "{what}: second run: {}", outcome.stop);
    let check = outcome.check.as_ref().expect("checked");
    assert!(check.passed(), "{what}: second run: {}", check.summary());
    let last = free::read(&disk, Mode::Locked).expect("analysis");
    assert!(
        last.deleted.is_empty() && last.scrubs.is_empty() && last.records_skipped == 0,
        "{what}: after the second run {} deleted files, {} patches, {} records skipped",
        last.deleted.len(),
        last.scrubs.len(),
        last.records_skipped
    );
    assert_eq!(
        (last.map.alloc_digest, last.map.live_digest),
        (a.map.alloc_digest, a.map.live_digest),
        "{what}: second run changed allocation or live metadata"
    );
    assert_free_space_zero(&disk, a);
}

/// Run a Full free-space overwrite on `img` (its free space filled with `fill` first), then stop it in
/// turn after every write of the record patches and after `later` writes of the stages after them,
/// `rounds` times each with different sectors kept, and check every stop.
fn hard_stops(img: &Image, fill: u8, rounds: usize, later: usize, seed: u64) {
    let mut device = Recorder {
        inner: disk_of(img),
        log: Vec::new(),
    };
    let a = dirty_free_space(&mut device.inner, fill);
    assert!(!a.scrubs.is_empty(), "the volume has records to remove");
    let before = device.inner.contents().to_vec();
    let heads = crate::fs::scan(&device.inner).expect("scan").file_heads;
    let outcome = go(&mut device, &Request::new(Tier::Full), Some(&a.identity));
    assert!(outcome.completed(), "{}", outcome.stop);
    let log = device.log;
    let writes = log.iter().filter(|e| matches!(e, Event::Write(..))).count();
    let patch_writes = log.iter().take_while(|e| matches!(e, Event::Write(..))).count();
    assert!(patch_writes > 0 && patch_writes < writes);
    let mut rng = Rng(seed);
    let mut points: Vec<usize> = (0..patch_writes).collect();
    points.extend((0..later).map(|_| patch_writes + (rng.next() % (writes - patch_writes) as u64) as usize));
    for k in points {
        let n = if k < patch_writes { rounds } else { 1 };
        for round in 0..n {
            let after = stopped(&before, &log, k, &mut rng);
            assert_recovers(
                &before,
                &a,
                &heads,
                after,
                &format!("stop after write {k} of {writes}, round {round}"),
            );
        }
    }
}

#[test]
fn a_hard_stop_on_fat16_leaves_the_files_and_a_second_run_finishes() {
    hard_stops(&fat16(), 0xC3, 16, 12, 0x9E37_79B9_7F4A_7C15);
}

#[test]
fn a_hard_stop_on_exfat_leaves_the_files_and_a_second_run_finishes() {
    let files = [
        exfat_file("contig.bin", None, 10_000, 10, &[]),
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
    hard_stops(&img, 0x5A, 16, 12, 0xD1B5_4A32_D192_ED03);
}

#[test]
fn a_hard_stop_on_ntfs_leaves_the_files_and_a_second_run_finishes() {
    hard_stops(&ntfs(), 0x77, 32, 12, 0x2545_F491_4F6C_DD1D);
}
