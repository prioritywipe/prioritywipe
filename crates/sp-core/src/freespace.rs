//! The free-space overwrite: every file on one volume is kept, and what deleted files left behind is
//! overwritten. Time-budgeted like the planned overwrite, in the order recovery tools find things:
//!
//! 1. the records of deleted files (FAT and exFAT directory entries, free NTFS MFT records), from which
//!    undelete tools list deleted files with their names, sizes and clusters;
//! 2. the first clusters of deleted files, directories first, then by type class and newest first:
//!    carving tools recognise a file by its first bytes;
//! 3. the rest of the free space; when it does not fit the budget, coarse to fine, so that an early end
//!    leaves no large untouched area.
//!
//! Safety. The plan comes from an analysis made after the volume was locked or unmounted
//! ([`crate::fs::free::read`] in [`Mode::Locked`]), compared with the preview the user confirmed. Every
//! write goes through a fence that lets through only the free clusters of that analysis and the sectors
//! of the planned patches; a patch is written only when its bytes, read with the nearby patches just
//! before they are written, are the bytes it was planned for. After the run the volume is analysed again: the allocation structures and the
//! metadata of the files must be byte-identical, the patches and a sample of the free space must read
//! back as planned.

use crate::bench::BenchResult;
use crate::block::{BlockDevice, BlockError, Identity};
use crate::devices::{BusType, Disk, MediaType};
use crate::extent::{complement, covers, merge, round_up, subtract};
use crate::filetype::FileClass;
use crate::fs::free::{
    self, digest, replacement, scrubbed, DataLeft, DeletedFile, Digest, FreeError, FreeSpace, Mode, Refusal,
    Scrub, ScrubKind, VolumeIdentity,
};
use crate::fs::Extent;
use crate::plan::{Calibration, Cost, Phase, Tier, PLAN_MARGIN};
use crate::report::{
    human_secs, human_size, FreeCheck, FreeSpaceRecord, PhaseRecord, ReadFirst, Report, Timestamp,
};
use crate::write::{self, Control, Patch, Progress, Stop, Writer};
use probe::Probe;
use std::time::{Duration, Instant};

mod probe;

/// Bytes at the start of a deleted file that the second pass of stage 2 overwrites; the first pass
/// takes one cluster of every file (a directory whole), the third the rest of the files whose type
/// needs its whole first extent (`filetype::needs_whole_extent`).
pub const HEAD_BYTES: u64 = 64 * 1024;
/// Sectors of the overwritten free space read back after the run.
pub const CHECK_SECTORS: usize = 1024;
/// Smallest slot of the coarse-to-fine stage.
const MIN_SLOT_BYTES: u64 = 1 << 20;
/// Largest slot of the coarse-to-fine stage.
const MAX_SLOT_BYTES: u64 = 64 << 20;
/// Stage 1 reads nearby patches in one go: a patch at most this far past the end of the one before ...
/// (less in the tests, so that the patches of their small volumes still fall into several windows).
const WINDOW_GAP_BYTES: u64 = if cfg!(test) { 4 << 10 } else { 64 << 10 };
/// ... while the patches read together span at most this much.
const WINDOW_BYTES: u64 = 1 << 20;
/// Bytes read at a time for the file check.
const CHECK_CHUNK: u64 = 16 << 20;
/// Stage 5 chooses whether to read before it writes only when it has at least this many bytes (less in
/// the tests, whose volumes are small): the sample reads 16 MiB, an eighth of this (a 256 MB stick with
/// 233 MiB free fell under the earlier 256 MiB, 2026-11-05).
const READ_FIRST_MIN_BYTES: u64 = if cfg!(test) { 2 << 20 } else { 128 << 20 };
/// Chunks of stage 5 sampled for the share that holds no data.
const SAMPLES: u64 = 256;
/// Bytes read per sample, and the pieces stage 5 leaves alone when they hold no data.
const SAMPLE_BYTES: u64 = 64 << 10;
/// Bytes stage 5 writes blind first, to measure the write speed.
const CALIBRATION_BYTES: u64 = if cfg!(test) { 1 << 20 } else { 32 << 20 };
/// Reading first must win by this factor: the empty share must exceed the write-to-read speed ratio
/// times it, since alternating reads and writes costs more than either alone.
const READ_FIRST_MARGIN: f64 = 1.25;

/// What a free-space run is asked to do.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    /// The time budget; the Full tier overwrites all free space without a limit.
    pub tier: Tier,
    /// Also apply the NTFS patches: free MFT records emptied, and the old entries in the unused space of
    /// records in use and of directory index blocks cleared. On by default since those patches passed
    /// their check under Windows chkdsk (docs/07); FAT and exFAT records are always removed.
    pub ntfs_records: bool,
    /// Digest every byte outside the free space and the patched sectors before and after the run: the
    /// strongest check that no file changed, at the cost of reading all used space twice.
    pub check_files: bool,
    /// Largest single write in bytes.
    pub chunk_bytes: usize,
    /// Shortest interval between two progress reports.
    pub progress_interval: Duration,
    /// Before the first write, check that the device keeps what is written high up in the volume
    /// ([`probe`]): for removable flash and cards, where a stick with counterfeit capacity would lose the
    /// files to the overwrite.
    pub probe_capacity: bool,
    /// When the plan is done before the deadline, go on with what the budget left out until the deadline.
    /// Off when the plan's time model is assumed rather than measured (an image planned as a slower disk),
    /// so that the run does what the assumed disk would.
    pub use_time_left: bool,
    /// Once the volume is locked, write zeros over the largest free parts of deleted files and then the
    /// largest free extents for [`write::calibration_window`] of the tier, and time the plan with the
    /// write speed measured ([`plan_calibrated`]) instead of the read benchmark's. Off in
    /// [`Request::new`] and when the time model is assumed.
    pub write_calibration: bool,
}

impl Request {
    /// A run of `tier` with the defaults: the NTFS patches applied, no file check, no capacity probe, the
    /// executor's buffer and progress interval, the time left used.
    #[must_use]
    pub fn new(tier: Tier) -> Self {
        Self {
            tier,
            ntfs_records: true,
            check_files: false,
            chunk_bytes: write::DEFAULT_CHUNK_BYTES,
            progress_interval: write::DEFAULT_PROGRESS_INTERVAL,
            probe_capacity: false,
            use_time_left: true,
            write_calibration: false,
        }
    }
}

/// The work of one free-space run, planned from an analysis of the volume.
#[derive(Debug, Clone, PartialEq)]
pub struct FreePlan {
    /// The tier planned for.
    pub tier: Tier,
    /// The time budget in seconds; `None` without a limit.
    pub budget_secs: Option<u64>,
    /// The write calibration the plan is timed with, already written; `None` for a plan timed with the
    /// read benchmark.
    pub calibration: Option<Calibration>,
    /// Stage 1: the patches that remove records of deleted files, sorted by offset.
    pub patches: Vec<Scrub>,
    /// Records of deleted files the patches remove.
    pub records: u64,
    /// Records of deleted files not planned: NTFS free records while the NTFS record patch is off.
    pub records_not_planned: u64,
    /// Stage 2: the starts of deleted files in writing order (directories, then class by class, each
    /// group by offset).
    pub heads: Vec<Extent>,
    /// Deleted files whose first clusters are still free.
    pub deleted_files: u64,
    /// Of those, the files whose starts stage 2 covers.
    pub head_files: u64,
    /// Stage 5: the rest of the free space in writing order.
    pub rest: Vec<Extent>,
    /// Stage 2 beyond the estimate: the parts of deleted files the budget did not reach, in stage 2's
    /// order. Written when the plan is done before the deadline, until the deadline.
    pub more_heads: Vec<Extent>,
    /// The first clusters of the deleted files whose starts stage 2 does not reach, one list per file, to
    /// count those the time beyond the estimate covers.
    pub later_starts: Vec<Vec<Extent>>,
    /// Stage 5 beyond the estimate: the slots the budget did not reach, in coarse-to-fine order. Written
    /// after [`FreePlan::more_heads`] when the plan is done before the deadline, until the deadline.
    pub more: Vec<Extent>,
    /// Size of the coarse-to-fine slots of stage 5; 0 when it runs in offset order or has nothing planned.
    pub slot_bytes: u64,
    /// Free bytes of the volume.
    pub free_bytes: u64,
    /// Free bytes stages 2 and 5 cover.
    pub planned_free_bytes: u64,
    /// True when stages 2 and 5 cover all free space.
    pub complete: bool,
    /// Estimated duration in seconds, the write calibration included.
    pub estimated_secs: f64,
    /// What the run claims and what not.
    pub label: String,
    /// Caveats and remarks.
    pub notes: Vec<String>,
}

impl FreePlan {
    /// Share of the free space stages 2 and 5 cover, 0 to 1.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.free_bytes == 0 {
            1.0
        } else {
            self.planned_free_bytes as f64 / self.free_bytes as f64
        }
    }

    /// The stages that have work, in running order: phase, planned bytes, items.
    fn stages(&self) -> Vec<(Phase, u64, usize)> {
        let sum = |list: &[Extent]| list.iter().map(|e| e.len).sum::<u64>();
        [
            (
                Phase::DeletedRecords,
                self.patches.iter().map(|s| u64::from(s.len)).sum(),
                self.patches.len(),
            ),
            (Phase::DeletedHeads, sum(&self.heads), self.heads.len()),
            (Phase::FreeSpace, sum(&self.rest), self.rest.len()),
        ]
        .into_iter()
        .filter(|s| s.2 > 0)
        .collect()
    }
}

/// The label of a free-space run: what it claims and what not.
fn label(complete: bool, coverage: f64, records: bool) -> String {
    let records = if records {
        " and the records of deleted files"
    } else {
        ""
    };
    if complete {
        format!(
            "Free-space overwrite, complete: all free space{records} overwritten, the files on the volume \
             kept. Not a sanitization of the disk"
        )
    } else {
        format!(
            "Time-budgeted free-space overwrite: about {:.0}% of the free space{records} overwritten, the \
             files on the volume kept. Not a sanitization of the disk",
            coverage * 100.0
        )
    }
}

/// The first `bytes` of `parts` (in their order).
fn prefix(parts: &[Extent], bytes: u64) -> Vec<Extent> {
    let mut left = bytes;
    let mut out = Vec::new();
    for p in parts {
        if left == 0 {
            break;
        }
        let len = p.len.min(left);
        out.push(Extent {
            offset: p.offset,
            len,
        });
        left -= len;
    }
    out
}

/// Writing priority of a deleted file: directories first (their clusters held names), then the type
/// classes in their order.
fn rank(d: &DeletedFile) -> usize {
    if d.directory {
        0
    } else {
        1 + FileClass::ALL
            .iter()
            .position(|&c| c == d.class)
            .unwrap_or(FileClass::ALL.len())
    }
}

/// The patches stage 1 reads together, as index ranges of `patches` (sorted by offset): each patch
/// starts at most [`WINDOW_GAP_BYTES`] past the end of the one before, and a window spans at most
/// [`WINDOW_BYTES`].
fn windows(patches: &[Scrub]) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    let mut start = 0;
    for i in 1..=patches.len() {
        let split = i == patches.len() || {
            let (first, prev, next) = (&patches[start], &patches[i - 1], &patches[i]);
            next.offset > prev.offset + u64::from(prev.len) + WINDOW_GAP_BYTES
                || next.offset + u64::from(next.len) - first.offset > WINDOW_BYTES
        };
        if split {
            out.push(start..i);
            start = i;
        }
    }
    out
}

/// The writes of stage 1 when every patch is written: the whole sectors of the patches, neighbours
/// joined, never across two windows.
fn write_runs(patches: &[Scrub], sector: u64) -> Vec<Extent> {
    windows(patches)
        .into_iter()
        .flat_map(|w| {
            merge(
                patches[w]
                    .iter()
                    .map(|s| aligned(s.offset, u64::from(s.len), sector))
                    .collect(),
            )
        })
        .collect()
}

/// Estimated seconds of stage 1: per window one access and one read of its span, then each write of
/// neighbouring sectors at half an access, about what a hard disk waits for the platter to bring a
/// sector just behind the last write round again.
fn patch_secs(cost: &Cost, patches: &[Scrub], sector: u64) -> f64 {
    let reads: f64 = windows(patches)
        .into_iter()
        .map(|w| {
            let (first, last) = (&patches[w.start], &patches[w.end - 1]);
            let span = aligned(
                first.offset,
                last.offset + u64::from(last.len) - first.offset,
                sector,
            );
            cost.of(span.len)
        })
        .sum();
    let writes: f64 = write_runs(patches, sector)
        .iter()
        .map(|run| cost.access_secs / 2.0 + run.len as f64 / cost.bps)
        .sum();
    reads + writes
}

/// Slot size of the coarse-to-fine stage: long enough that the access before a slot costs at most a
/// fifth of writing it, in whole MiB and clusters.
fn slot_size(cost: &Cost, cluster: u64) -> u64 {
    let wanted = (4.0 * cost.access_secs * cost.bps) as u64;
    round_up(
        round_up(wanted.clamp(MIN_SLOT_BYTES, MAX_SLOT_BYTES), MIN_SLOT_BYTES),
        cluster.max(1),
    )
}

/// The free space `free` cut into slots of `size` bytes of free space each; a slot may span several
/// extents. Every piece starts and ends on a cluster boundary when `free` and `size` do.
fn slots(free: &[Extent], size: u64) -> Vec<Vec<Extent>> {
    let mut out = Vec::new();
    let mut slot = Vec::new();
    let mut filled = 0;
    for e in free {
        let (mut offset, end) = (e.offset, e.offset + e.len);
        while offset < end {
            let take = (end - offset).min(size - filled);
            slot.push(Extent { offset, len: take });
            filled += take;
            offset += take;
            if filled == size {
                out.push(std::mem::take(&mut slot));
                filled = 0;
            }
        }
    }
    if !slot.is_empty() {
        out.push(slot);
    }
    out
}

/// Slot numbers `0..n` in coarse-to-fine order with their round: the bit-reversed counter, so that
/// after the first `2^k` slots no gap between written slots is wider than `N / 2^k` slots, `N` being
/// `n` rounded up to a power of two. Round 0 is the first slot, round `m` the slots of counter values
/// `2^(m-1)` to `2^m - 1`.
fn coarse_to_fine(n: usize) -> Vec<(u32, usize)> {
    if n == 0 {
        return Vec::new();
    }
    let bits = usize::BITS - (n - 1).leading_zeros();
    let mut out = Vec::with_capacity(n);
    for j in 0..(1usize << bits) {
        let slot = if bits == 0 {
            0
        } else {
            j.reverse_bits() >> (usize::BITS - bits)
        };
        if slot < n {
            let round = usize::BITS - j.leading_zeros();
            out.push((round, slot));
        }
    }
    out
}

/// `parts` minus `done` (sorted and disjoint), in the order of `parts`, which need not be sorted.
fn without(parts: &[Extent], done: &[Extent]) -> Vec<Extent> {
    parts.iter().flat_map(|e| subtract(&[*e], done)).collect()
}

/// What the write calibration of a free-space run zeroes, in order: the free parts of deleted files, then
/// the rest of the free space, each largest first, so that it writes long runs and measures the writing
/// rather than the seeks.
fn calibration_candidates(analysis: &FreeSpace) -> Vec<Extent> {
    let map = &analysis.map;
    let mut parts = merge(
        analysis
            .deleted
            .iter()
            .flat_map(|d| map.free_parts(&d.extents))
            .collect(),
    );
    let mut rest = subtract(&map.free_extents(), &parts);
    parts.sort_by_key(|e| (std::cmp::Reverse(e.len), e.offset));
    rest.sort_by_key(|e| (std::cmp::Reverse(e.len), e.offset));
    parts.into_iter().chain(rest).collect()
}

/// Plan a free-space run of `tier` on the volume `analysis` describes, with the time model of `bench`.
/// The NTFS patches are planned only with `ntfs_records`.
#[must_use]
pub fn plan(analysis: &FreeSpace, bench: &BenchResult, tier: Tier, ntfs_records: bool) -> FreePlan {
    plan_inner(analysis, bench, tier, ntfs_records, None)
}

/// [`plan`] timed with a write calibration instead of the read benchmark's throughput: what it zeroed
/// counts as covered, its time comes off the budget, and the plan fills 95% of the time left, the rest
/// going to what the budget left out, as in the whole-disk plan. The read estimate missed the time of
/// free-space runs by a factor of two either way (a slow stick, a SATA SSD; docs/07). The access time
/// per write still comes from `bench`. Not scaled by the benchmark's zones as the whole-disk plan is:
/// the benchmark measures the disk, not the volume.
#[must_use]
pub fn plan_calibrated(
    analysis: &FreeSpace,
    bench: &BenchResult,
    tier: Tier,
    ntfs_records: bool,
    calibration: Calibration,
) -> FreePlan {
    plan_inner(analysis, bench, tier, ntfs_records, Some(calibration))
}

fn plan_inner(
    analysis: &FreeSpace,
    bench: &BenchResult,
    tier: Tier,
    ntfs_records: bool,
    calibration: Option<Calibration>,
) -> FreePlan {
    let cost = match &calibration {
        Some(c) => Cost {
            bps: c.bytes_per_sec.max(1) as f64,
            ..Cost::of_bench_ordered(bench)
        },
        None => Cost::of_bench_ordered(bench),
    };
    let map = &analysis.map;
    let cluster = map.cluster_bytes;
    // After a calibration its time is spent, and an exact estimate needs room for the run's overhead.
    let budget = tier.budget().map(|b| match &calibration {
        Some(c) => (b.as_secs_f64() - c.elapsed_secs).max(0.0) * (1.0 - PLAN_MARGIN),
        None => b.as_secs_f64(),
    });
    let calibrated = calibration
        .as_ref()
        .map_or_else(Vec::new, |c| merge(c.extents.clone()));
    let fits = |secs: f64| budget.map_or(true, |b| secs <= b);

    // Stage 1: the records of deleted files.
    let (patches, left): (Vec<Scrub>, Vec<Scrub>) = analysis
        .scrubs
        .iter()
        .cloned()
        .partition(|s| ntfs_records || !s.kind.is_ntfs());
    let records = patches.iter().map(|s| u64::from(s.records)).sum();
    let records_not_planned = left.iter().map(|s| u64::from(s.records)).sum();
    let mut secs = patch_secs(&cost, &patches, map.sector_bytes.max(1));

    // Stage 2: the free parts of deleted files, newest first within each group of `rank`. The first
    // pass takes the start of every file (carving tools recognise a file by it), the second the rest
    // of the files whose type needs its whole first extent.
    let mut files: Vec<(&DeletedFile, Vec<Extent>)> = analysis
        .deleted
        .iter()
        .map(|d| (d, map.free_parts(&d.extents)))
        .filter(|(_, parts)| !parts.is_empty())
        .collect();
    let deleted_files = files.len() as u64;
    files.sort_by(|a, b| rank(a.0).cmp(&rank(b.0)).then(b.0.changed.cmp(&a.0.changed)));
    // Three passes: the first cluster of every file (where its signature is; a directory whole), then
    // its first HEAD_BYTES, then the rest of the files whose type needs its whole first extent.
    let cluster = cluster.max(1);
    let head = round_up(HEAD_BYTES, cluster);
    let starts: Vec<(usize, Vec<Extent>)> = files
        .iter()
        .map(|(d, parts)| {
            let first = if d.directory {
                parts.clone()
            } else {
                prefix(parts, cluster)
            };
            (rank(d), first)
        })
        .collect();
    let deeper: Vec<(usize, Vec<Extent>)> = files
        .iter()
        .filter(|(d, _)| !d.directory)
        .map(|(d, parts)| (rank(d), subtract(&prefix(parts, head), &prefix(parts, cluster))))
        .collect();
    let whole: Vec<(usize, Vec<Extent>)> = files
        .iter()
        .filter(|(d, _)| d.whole_extent && !d.directory)
        .map(|(d, parts)| (rank(d), subtract(parts, &prefix(parts, head))))
        .collect();
    // What the calibration zeroed is covered: a start it took whole counts, and the passes plan the
    // rest.
    let mut head_files = starts
        .iter()
        .filter(|(_, s)| !s.is_empty() && without(s, &calibrated).is_empty())
        .count() as u64;
    let trim = |list: Vec<(usize, Vec<Extent>)>| -> Vec<(usize, Vec<Extent>)> {
        list.into_iter()
            .map(|(r, e)| (r, without(&e, &calibrated)))
            .collect()
    };
    let (starts, deeper, whole) = (trim(starts), trim(deeper), trim(whole));
    // What the budget does not reach goes, in the same order, to `more_heads`.
    let mut heads: Vec<Extent> = Vec::new();
    let mut more_heads: Vec<Extent> = Vec::new();
    let mut later_starts: Vec<Vec<Extent>> = Vec::new();
    let mut covered: Vec<Extent> = calibrated.clone();
    let mut out_of_time = !fits(secs);
    for (pass, list) in [starts, deeper, whole].into_iter().enumerate() {
        let mut start = 0;
        while start < list.len() {
            let group = list[start].0;
            let end = list[start..]
                .iter()
                .position(|f| f.0 != group)
                .map_or(list.len(), |n| start + n);
            let mut chosen: Vec<Extent> = Vec::new();
            let mut later: Vec<Extent> = Vec::new();
            for (_, extents) in &list[start..end] {
                if extents.is_empty() {
                    continue;
                }
                if !out_of_time {
                    let add: f64 = extents.iter().map(|e| cost.of(e.len)).sum();
                    if fits(secs + add) {
                        secs += add;
                        chosen.extend(extents.iter().copied());
                        if pass == 0 {
                            head_files += 1;
                        }
                        continue;
                    }
                    out_of_time = true;
                }
                later.extend(extents.iter().copied());
                if pass == 0 {
                    later_starts.push(extents.clone());
                }
            }
            // One group in offset order: one sweep across the volume.
            for (list, out) in [(chosen, &mut heads), (later, &mut more_heads)] {
                let new = subtract(&merge(list), &covered);
                covered = merge(covered.into_iter().chain(new.iter().copied()).collect());
                out.extend(new);
            }
            start = end;
        }
    }

    // Stage 5: the rest of the free space; all of it in offset order when it fits, else coarse to fine.
    let free = map.free_extents();
    let free_bytes = map.free_bytes();
    let rest_free = subtract(&free, &covered);
    let whole: f64 = rest_free.iter().map(|e| cost.of(e.len)).sum();
    let mut more = Vec::new();
    let (rest, slot_bytes, complete) = if !out_of_time && fits(secs + whole) {
        secs += whole;
        (rest_free, 0, true)
    } else {
        let size = slot_size(&cost, cluster);
        let all = slots(&rest_free, size);
        let mut chosen: Vec<(u32, usize)> = Vec::new();
        let order = coarse_to_fine(all.len());
        if !out_of_time {
            for &(round, slot) in &order {
                let add: f64 = all[slot].iter().map(|e| cost.of(e.len)).sum();
                if !fits(secs + add) {
                    break;
                }
                secs += add;
                chosen.push((round, slot));
            }
        }
        more = order[chosen.len()..]
            .iter()
            .flat_map(|&(_, slot)| all[slot].iter().copied())
            .collect();
        // Round by round, each round in offset order: one sweep across the volume per round.
        let size = if chosen.is_empty() { 0 } else { size };
        chosen.sort_unstable();
        let rest = chosen
            .into_iter()
            .flat_map(|(_, slot)| all[slot].iter().copied())
            .collect();
        (rest, size, false)
    };

    let planned_free_bytes = heads
        .iter()
        .chain(&rest)
        .chain(&calibrated)
        .map(|e| e.len)
        .sum::<u64>();
    let secs = secs + calibration.as_ref().map_or(0.0, |c| c.elapsed_secs);
    let mut plan = FreePlan {
        tier,
        budget_secs: tier.budget().map(|b| b.as_secs()),
        calibration,
        records,
        records_not_planned,
        heads,
        deleted_files,
        head_files,
        rest,
        more_heads,
        later_starts,
        more,
        slot_bytes,
        free_bytes,
        planned_free_bytes,
        complete,
        estimated_secs: secs,
        label: String::new(),
        notes: Vec::new(),
        patches,
    };
    plan.label = label(complete, plan.coverage(), records > 0);
    plan.notes = notes(&plan, analysis);
    plan
}

/// The notes of a plan: what it covers, what it leaves and why.
fn notes(plan: &FreePlan, analysis: &FreeSpace) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(c) = &plan.calibration {
        notes.push(format!(
            "The plan is timed with a write calibration: {} of zeros over the largest free parts of deleted \
             files and the largest free extents in {:.1} s, {}/s in the second half of that time ({}/s over \
             all of it, the first part of a write often going to a cache); the access time per write comes \
             from the read benchmark.",
            human_size(c.bytes),
            c.elapsed_secs,
            human_size(c.bytes_per_sec),
            human_size(c.mean_bytes_per_sec)
        ));
    }
    if plan.records > 0 {
        notes.push(format!(
            "{} records of deleted files are removed first ({} sector patches in {} writes), so \
             undelete tools no longer list them.",
            plan.records,
            plan.patches.len(),
            write_runs(&plan.patches, analysis.map.sector_bytes.max(1)).len()
        ));
    }
    if plan.records_not_planned > 0 {
        notes.push(format!(
            "{} MFT records of deleted files are left as they are: the NTFS patches were turned off \
             (--no-ntfs-records). Their names and small files stay recoverable.",
            plan.records_not_planned
        ));
    }
    let slack = |list: &[Scrub]| {
        list.iter()
            .filter(|s| {
                s.records == 0
                    && matches!(
                        s.kind,
                        ScrubKind::NtfsRecordSlack(_) | ScrubKind::NtfsIndex { .. }
                    )
            })
            .count()
    };
    let planned = slack(&plan.patches);
    let found = slack(&analysis.scrubs);
    if planned > 0 {
        notes.push(format!(
            "{planned} NTFS directory index blocks and records in use are cleared of the old entries and \
             attributes their unused space still holds, names of deleted files among them."
        ));
    } else if found > 0 {
        notes.push(format!(
            "{found} NTFS directory index blocks and records in use keep old entries in their unused space, \
             names of deleted files among them: the NTFS patches were turned off (--no-ntfs-records)."
        ));
    }
    if plan.deleted_files > 0 {
        notes.push(format!(
            "The starts of {} of {} deleted files whose first clusters are still free are overwritten \
             next, directories first, then documents, archives, images, videos, audio and other files, \
             newest first: the first cluster of each (where a file's signature is), then its first 64 KiB, \
             then the rest of the text, database and container files.",
            plan.head_files, plan.deleted_files
        ));
    }
    if plan.complete {
        notes.push(format!(
            "All {} of free space is overwritten.",
            human_size(plan.free_bytes)
        ));
    } else {
        notes.push(format!(
            "About {:.0}% of the free space ({} of {}) fits the time budget{}.",
            plan.coverage() * 100.0,
            human_size(plan.planned_free_bytes),
            human_size(plan.free_bytes),
            if plan.slot_bytes > 0 {
                format!(
                    "; it is overwritten coarse to fine in slots of {}, so an early end leaves no large \
                     untouched area",
                    human_size(plan.slot_bytes)
                )
            } else {
                String::new()
            }
        ));
    }
    let left_out: Vec<&str> = [
        (!plan.more_heads.is_empty()).then_some("the parts of deleted files it did not reach"),
        (!plan.more.is_empty()).then_some("the rest of the free space, coarse to fine"),
    ]
    .into_iter()
    .flatten()
    .collect();
    if plan.budget_secs.is_some() && !left_out.is_empty() {
        notes.push(format!(
            "When the plan is done before the deadline, the run goes on until the deadline with what the \
             budget left out: {}.",
            left_out.join(", then ")
        ));
    }
    notes.extend(analysis.data_left.iter().map(|d| format!("Not reached: {d}.")));
    notes.push(
        "Flash memory (USB sticks, memory cards, SSDs) keeps spare blocks that no overwrite through the \
         filesystem reaches; only the drive's own sanitize or a full overwrite of the whole device \
         clears those."
            .to_owned(),
    );
    notes
}

/// The read-only preview of a volume: the analysis (state problems as warnings, since a mounted volume
/// is in use) and the plan of every tier.
#[derive(Debug, Clone)]
pub struct Preview {
    /// The analysis.
    pub analysis: FreeSpace,
    /// The plans of [`Tier::ALL`], in that order.
    pub plans: Vec<FreePlan>,
}

/// Analyse `volume` for the preview and plan every tier. Only reads.
///
/// # Errors
/// [`FreeError::Refused`] for a volume the overwrite does not support; [`FreeError::Device`] for a read
/// error.
pub fn preview(
    volume: &dyn BlockDevice,
    bench: &BenchResult,
    ntfs_records: bool,
) -> Result<Preview, FreeError> {
    let analysis = free::read(volume, Mode::Preview)?;
    let plans = Tier::ALL
        .iter()
        .map(|&t| plan(&analysis, bench, t, ntfs_records))
        .collect();
    Ok(Preview { analysis, plans })
}

/// What a free-space run did.
#[derive(Debug)]
pub struct FreeOutcome {
    /// The volume, as the analysis before the run found it.
    pub identity: VolumeIdentity,
    /// The plan that ran.
    pub plan: FreePlan,
    /// Records of deleted files the analysis before the run found.
    pub records_found: u64,
    /// Data on the volume that a free-space overwrite does not reach.
    pub data_left: Vec<DataLeft>,
    /// Warnings of the analysis.
    pub warnings: Vec<String>,
    /// One record per stage that started, in running order.
    pub phases: Vec<PhaseRecord>,
    /// Bytes written, patches included.
    pub bytes_written: u64,
    /// Free bytes overwritten in stages 2 and 5.
    pub free_bytes_written: u64,
    /// Free bytes stage 5 read and left alone because they held no data.
    pub free_bytes_empty: u64,
    /// Of the free bytes written or found empty, those past the plan: what the budget left out, covered
    /// in the time left when the plan was done before the deadline.
    pub free_bytes_beyond: u64,
    /// Deleted files whose starts were overwritten: the plan's, and those reached past it.
    pub head_files: u64,
    /// How stage 5 chose between writing blind and reading first; `None` when it did not choose.
    pub read_first: Option<ReadFirst>,
    /// Records of deleted files removed.
    pub records_removed: u64,
    /// Records left alone: their bytes changed after the analysis or could not be read.
    pub records_skipped: u64,
    /// Sectors the capacity probe wrote and read back; `None` when it did not run, 0 when the free space
    /// held no pair of sectors to probe.
    pub probed_sectors: Option<u64>,
    /// Seconds the run took, the check not counted.
    pub elapsed_secs: f64,
    /// How the run ended.
    pub stop: Stop,
    /// The check after the run; `None` when nothing was written.
    pub check: Option<FreeCheck>,
}

impl FreeOutcome {
    /// True when every stage was written in full.
    #[must_use]
    pub fn completed(&self) -> bool {
        matches!(self.stop, Stop::Completed)
    }

    /// Share of the free space overwritten or found empty, 0 to 1.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.plan.free_bytes == 0 {
            1.0
        } else {
            (self.free_bytes_written + self.free_bytes_empty) as f64 / self.plan.free_bytes as f64
        }
    }

    /// One sentence on what the run did.
    #[must_use]
    pub fn summary(&self) -> String {
        let empty = if self.free_bytes_empty > 0 {
            format!(
                ", found {} of it empty already",
                human_size(self.free_bytes_empty)
            )
        } else {
            String::new()
        };
        format!(
            "Overwrote {} of free space{empty} ({:.1}% of it covered) and removed {} records of deleted \
             files in {}; {}.",
            human_size(self.free_bytes_written),
            self.coverage() * 100.0,
            self.records_removed,
            human_secs(self.elapsed_secs),
            self.stop
        )
    }

    /// The label of a completed run: the plan's, unless the run went past the plan in the time left; then
    /// from what the run covered.
    fn label(&self) -> String {
        if self.plan.complete || self.free_bytes_beyond == 0 {
            return self.plan.label.clone();
        }
        let covered = self.free_bytes_written + self.free_bytes_empty >= self.plan.free_bytes;
        label(covered, self.coverage(), self.plan.records > 0)
    }

    /// Record the run in `report` (a [`RunKind::FreeSpace`](crate::report::RunKind) report of the disk
    /// that holds the volume, partition `partition`): the stages, the free-space record, the label and
    /// the notes. The label says when the run stopped early or the check failed.
    pub fn record_in(&self, report: &mut Report, partition: Option<u32>) {
        report.read_only = false;
        report.tier = Some(self.plan.tier);
        report.phases = self.phases.clone();
        report.finish();
        report.label = if !self.completed() {
            write::INTERRUPTED_LABEL.to_owned()
        } else if self.check.as_ref().is_some_and(|c| !c.passed()) {
            CHECK_FAILED_LABEL.to_owned()
        } else {
            self.label()
        };
        report.free_space = Some(FreeSpaceRecord {
            volume: self.identity.clone(),
            partition,
            free_bytes: self.plan.free_bytes,
            free_bytes_overwritten: self.free_bytes_written,
            free_bytes_empty: self.free_bytes_empty,
            records_found: self.records_found,
            records_removed: self.records_removed,
            records_skipped: self.records_skipped,
            records_not_planned: self.plan.records_not_planned,
            deleted_files: self.plan.deleted_files,
            deleted_heads: self.head_files,
            data_left: self.data_left.clone(),
            probed_sectors: self.probed_sectors,
            read_first: self.read_first.clone(),
            check: self.check.clone(),
        });
        report.warnings.extend(self.warnings.iter().cloned());
        report.notes.extend(self.plan.notes.iter().cloned());
        match self.probed_sectors {
            Some(0) => report.notes.push(
                "Capacity probe: the free space held no pair of sectors far enough apart; the device's capacity \
                 was not checked."
                    .to_owned(),
            ),
            Some(n) => report.notes.push(format!(
                "Capacity probe: {n} markers written across the volume read back before the first write; the \
                 device keeps what is written high up."
            )),
            None => {}
        }
        if let Some(r) = &self.read_first {
            report.notes.push(read_first_note(r, self.free_bytes_empty));
        }
        if self.free_bytes_beyond > 0 {
            let starts = self.head_files - self.plan.head_files;
            report.notes.push(format!(
                "The plan was done before the deadline; in the time left the run covered {} more of the free \
                 space{}.",
                human_size(self.free_bytes_beyond),
                if starts > 0 {
                    format!(", the starts of {starts} more deleted files among it")
                } else {
                    String::new()
                }
            ));
        }
        report.notes.push(self.summary());
    }
}

/// The note on the choice of stage 5 between writing blind and reading first.
fn read_first_note(r: &ReadFirst, empty: u64) -> String {
    let speeds = if r.write_bytes_per_sec > 0 {
        format!(
            "writing ran at {}/s, reading at {}/s",
            human_size(r.write_bytes_per_sec),
            human_size(r.read_bytes_per_sec)
        )
    } else {
        "the stage ended before the write speed was measured".to_owned()
    };
    let choice = if r.used {
        format!(
            "so each chunk was read first and {} that held no data were left as they were",
            human_size(empty)
        )
    } else {
        "so every chunk was written".to_owned()
    };
    format!(
        "Stage 5 sampled {} chunks of its free space and found {:.0}% of them holding no data (zeros, or \
         0xFF as erased flash reads); {speeds}, {choice}.",
        r.samples,
        r.empty_share * 100.0
    )
}

/// Label of a free-space run whose check afterwards found a difference.
pub const CHECK_FAILED_LABEL: &str = "Free-space overwrite not verified: the check after the run found a \
                                      difference (see the report). Not a sanitization of the disk";

/// Overwrite the free space of `volume` (a locked or unmounted volume, from its first byte) as `request`
/// asks, with the time model of `bench`, and check the result. The volume is analysed again first;
/// when `expected` is given (the identity the confirmed preview showed) it must match. `progress` is
/// called at the start and end of every stage and at least every [`Request::progress_interval`] in
/// between; it can stop the run.
///
/// # Errors
/// [`FreeError::Refused`] when the volume must not be overwritten or is not the one the preview showed;
/// [`FreeError::Device`] for a read error before the first write. Nothing is written in either case.
/// Errors during the run end it and are recorded in [`FreeOutcome::stop`].
pub fn run(
    volume: &mut dyn BlockDevice,
    bench: &BenchResult,
    request: &Request,
    expected: Option<&VolumeIdentity>,
    progress: &mut dyn FnMut(&Progress) -> Control,
) -> Result<FreeOutcome, FreeError> {
    let before = free::read(&*volume, Mode::Locked)?;
    if let Some(expected) = expected {
        if *expected != before.identity {
            return Err(Refusal::VolumeChanged(format!(
                "found {}, the preview showed {expected}",
                before.identity
            ))
            .into());
        }
    }
    let mut plan = plan(&before, bench, request.tier, request.ntfs_records);
    let sector = u64::from(volume.sector_bytes()).max(1);
    let allowed = merge(
        before
            .map
            .free_extents()
            .into_iter()
            .chain(
                plan.patches
                    .iter()
                    .map(|s| aligned(s.offset, u64::from(s.len), sector)),
            )
            .collect(),
    );
    let files_before = if request.check_files {
        Some(used_digest(&*volume, &allowed)?)
    } else {
        None
    };

    let mut fence = Fence {
        inner: &mut *volume,
        allowed: allowed.clone(),
    };
    let probed = if request.probe_capacity {
        let size = fence.size_bytes();
        let free = before.map.free_extents();
        let at = probe::positions(&free, size, sector, before.identity.cluster_bytes);
        match probe::run(&mut fence, &at, nonce()) {
            Probe::Passed(sectors) => sectors,
            Probe::Failed(why) => return Err(Refusal::Capacity(why).into()),
        }
    } else {
        Vec::new()
    };
    let probe_bytes: u64 = probed.iter().map(|e| e.len).sum();
    // Reading before writing can pay on flash; a hard disk pays a seek for every switch.
    let may_read_first = fence.identity().media != MediaType::Hdd;

    let start = Instant::now();
    let deadline = request.tier.budget().map(|b| start + b);
    let sum = |list: &[Extent]| list.iter().map(|e| e.len).sum::<u64>();
    // The write calibration, then the plan timed with the write speed it measured; its time counts in
    // the budget. The patches stay as planned, so the fence stays right.
    let mut stop = Stop::Completed;
    let mut calibrated: Vec<Extent> = Vec::new();
    let mut calibration_record = None;
    let calibrating = Progress {
        phase: Phase::Calibration,
        phase_number: 1,
        phase_count: plan.stages().len() + 1,
        phase_bytes_written: 0,
        phase_bytes: 0,
        items_written: 0,
        items: 0,
        bytes_written: 0,
        planned_bytes: 0,
        position: 0,
        elapsed_secs: 0.0,
        bytes_per_sec: 0,
        time_left_secs: request.tier.budget().map(|b| b.as_secs_f64()),
        resting_secs_left: None,
    };
    if request.write_calibration && progress(&calibrating) == Control::Continue {
        let started_at = Timestamp::now();
        let candidates = calibration_candidates(&before);
        let window = write::calibration_window(request.tier.budget());
        let error = match write::calibrate_over(&mut fence, &candidates, window, request.chunk_bytes) {
            Ok(Some(c)) => {
                calibrated = c.extents.clone();
                plan = plan_calibrated(&before, bench, request.tier, request.ntfs_records, c);
                None
            }
            Ok(None) => None,
            Err((e, written)) => {
                calibrated = written;
                Some(e)
            }
        };
        if !calibrated.is_empty() || error.is_some() {
            calibration_record = Some(PhaseRecord {
                name: Phase::Calibration.title().to_owned(),
                started_at,
                finished_at: Timestamp::now(),
                bytes_written: sum(&calibrated),
                bytes_read: 0,
                skipped: 0,
                completed: error.is_none(),
            });
        }
        if let Some(e) = error {
            stop = Stop::Error(e);
        }
    }
    let first = usize::from(calibration_record.is_some());
    let stages = plan.stages();
    let mut exec = Exec {
        writer: Writer::new(&mut fence, request.chunk_bytes, deadline),
        progress,
        start,
        interval: request.progress_interval,
        last_report: start,
        deadline,
        phase: Phase::DeletedRecords,
        phase_number: first,
        phase_count: stages.len() + first,
        phase_planned: 0,
        phase_done: 0,
        items_done: 0,
        items: stages.iter().map(|s| s.2).sum(),
        done: sum(&calibrated),
        planned: stages.iter().map(|s| s.1).sum::<u64>() + sum(&calibrated),
        written: probed.iter().chain(&calibrated).copied().collect(),
        empty: Vec::new(),
        read_first: None,
        patched: Vec::new(),
        removed: 0,
        skipped: 0,
    };
    let mut phases: Vec<PhaseRecord> = calibration_record.into_iter().collect();
    for (index, &(phase, bytes, _)) in stages.iter().enumerate() {
        if !matches!(stop, Stop::Completed) {
            break;
        }
        let started_at = Timestamp::now();
        let (written0, read0, skipped0) = (
            exec.writer.bytes_written,
            exec.writer.bytes_read,
            exec.writer.skipped,
        );
        exec.phase = phase;
        exec.phase_number = first + index + 1;
        exec.phase_planned = bytes;
        exec.phase_done = 0;
        let result = exec.report().and_then(|()| match phase {
            Phase::DeletedRecords => exec.patches(&plan.patches),
            Phase::DeletedHeads => exec.ranges(phase, &plan.heads),
            _ => exec.free_space(
                &plan.rest,
                may_read_first.then_some(bench.sequential_bytes_per_sec),
            ),
        });
        phases.push(PhaseRecord {
            name: phase.title().to_owned(),
            started_at,
            finished_at: Timestamp::now(),
            bytes_written: exec.writer.bytes_written - written0,
            bytes_read: exec.writer.bytes_read - read0,
            skipped: exec.writer.skipped - skipped0,
            completed: result.is_ok(),
        });
        if let Err(why) = result.and_then(|()| exec.report()) {
            stop = why;
            break;
        }
    }
    // The plan done with time left: what the budget left out, in the plan's order, until the deadline.
    let covered0 = sum(&exec.written) + sum(&exec.empty);
    for (phase, list) in [
        (Phase::DeletedHeads, &plan.more_heads),
        (Phase::FreeSpace, &plan.more),
    ] {
        let time_left = request.use_time_left && deadline.is_some_and(|d| Instant::now() < d);
        if !matches!(stop, Stop::Completed) || !time_left || list.is_empty() {
            continue;
        }
        let started_at = Timestamp::now();
        let (written0, read0, skipped0) = (
            exec.writer.bytes_written,
            exec.writer.bytes_read,
            exec.writer.skipped,
        );
        if exec.phase != phase || phases.is_empty() {
            exec.phase = phase;
            exec.phase_number += 1;
            exec.phase_count = exec.phase_count.max(exec.phase_number);
            exec.phase_planned = 0;
            exec.phase_done = 0;
        }
        let extra = sum(list);
        exec.phase_planned += extra;
        exec.planned += extra;
        exec.items += list.len();
        // Stage 5's choice holds for its slots; the parts of deleted files hold data.
        let read_first = phase == Phase::FreeSpace && exec.read_first.as_ref().is_some_and(|r| r.used);
        let result = exec.report().and_then(|()| exec.beyond(phase, list, read_first));
        let (written, read, skipped) = (
            exec.writer.bytes_written - written0,
            exec.writer.bytes_read - read0,
            exec.writer.skipped - skipped0,
        );
        match phases.last_mut() {
            Some(last) if last.name == phase.title() => {
                last.finished_at = Timestamp::now();
                last.bytes_written += written;
                last.bytes_read += read;
                last.skipped += skipped;
                last.completed &= result.is_ok();
            }
            _ => phases.push(PhaseRecord {
                name: phase.title().to_owned(),
                started_at,
                finished_at: Timestamp::now(),
                bytes_written: written,
                bytes_read: read,
                skipped,
                completed: result.is_ok(),
            }),
        }
        if let Err(why) = result.and_then(|()| exec.report()) {
            stop = why;
        }
    }
    let free_bytes_beyond = sum(&exec.written) + sum(&exec.empty) - covered0;
    let elapsed_secs = start.elapsed().as_secs_f64();
    // Each probed sector was written twice: the marker, then zeros.
    let bytes_written = exec.writer.bytes_written + 2 * probe_bytes + sum(&calibrated);
    let Exec {
        writer,
        written,
        empty,
        read_first,
        patched,
        removed,
        skipped,
        ..
    } = exec;
    drop(writer);
    drop(fence);
    let free_bytes_written = written.iter().map(|e| e.len).sum();
    let head_files = plan.head_files
        + if free_bytes_beyond > 0 {
            files_covered(&plan.later_starts, &written)
        } else {
            0
        };
    let check = (bytes_written > 0).then(|| {
        check(
            &*volume,
            &before,
            &patched,
            &written,
            files_before.map(|d| (d, allowed.as_slice())),
        )
    });
    Ok(FreeOutcome {
        identity: before.identity.clone(),
        records_found: before.records,
        data_left: before.data_left.clone(),
        warnings: before.warnings.clone(),
        plan,
        phases,
        bytes_written,
        free_bytes_written,
        free_bytes_empty: empty.iter().map(|e| e.len).sum(),
        free_bytes_beyond,
        head_files,
        read_first,
        records_removed: removed,
        records_skipped: skipped,
        probed_sectors: request.probe_capacity.then_some(probed.len() as u64),
        elapsed_secs,
        stop,
        check,
    })
}

/// Why `partition` of the system disk must not be overwritten offline, by its type, or `None` for a
/// partition that may hold data: the EFI system, BIOS boot, Microsoft reserved, Windows recovery, Linux boot
/// and Linux root partitions are refused. The device layer refuses the system's own volume as well
/// ([`crate::devices::system_volume_refusal`]). The text completes "the partition is …".
#[must_use]
pub fn system_disk_refusal(partition: &crate::fs::Partition) -> Option<&'static str> {
    match partition.type_id.to_ascii_uppercase().as_str() {
        "C12A7328-F81F-11D2-BA4B-00A0C93EC93B" | "EF" => {
            Some("the EFI system partition the computer starts from")
        }
        "21686148-6449-6E6F-744E-656564454649" => Some("the BIOS boot partition"),
        "E3C9E316-0B5C-4DB8-817D-F92DF00215AE" => Some("the Microsoft reserved partition"),
        "DE94BBA4-06D1-4D40-A16A-BFD50179D6AC" | "27" => Some("the Windows recovery partition"),
        "BC13C2FF-59E6-4262-A352-B275FD6F7172" => Some("the Linux boot partition"),
        "4F68BCE3-E8CD-4DB1-96E7-FBCAF984B709" | "B921B045-1DF0-41C3-AF44-4C6F280D3FAE" => {
            Some("a Linux root partition")
        }
        _ => None,
    }
}

/// True for the disks whose free-space runs probe the capacity first ([`Request::probe_capacity`]): USB
/// disks, removable media and cards, where sticks with counterfeit capacity are found.
#[must_use]
pub fn probes_by_default(disk: &Disk) -> bool {
    disk.removable || matches!(disk.bus, BusType::Usb | BusType::Card)
}

/// A number that differs between runs, for the markers of the capacity probe.
fn nonce() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0x5EED, |d| d.as_nanos() as u64)
}

/// The whole sectors around `len` bytes at `offset`.
fn aligned(offset: u64, len: u64, sector: u64) -> Extent {
    let start = offset / sector * sector;
    Extent {
        offset: start,
        len: round_up(offset + len, sector) - start,
    }
}

/// Digest of every byte of `volume` outside `allowed` (the free space and the patched sectors): what
/// the run must not change. Reads all of it.
fn used_digest(volume: &dyn BlockDevice, allowed: &[Extent]) -> Result<u64, BlockError> {
    let mut d = Digest::default();
    let mut buf = vec![0u8; CHECK_CHUNK as usize];
    for e in complement(allowed, volume.size_bytes()) {
        let (mut offset, end) = (e.offset, e.offset + e.len);
        while offset < end {
            let n = (end - offset).min(CHECK_CHUNK) as usize;
            volume.read_at(offset, &mut buf[..n])?;
            d.add(offset, &buf[..n]);
            offset += n as u64;
        }
    }
    Ok(d.finish())
}

/// The check after the run: the volume analysed again, the written patches and a sample of the
/// written free space read back, and with `files` (the digest before the run and the ranges it left
/// out) every byte outside the free space compared. Only reads.
fn check(
    volume: &dyn BlockDevice,
    before: &FreeSpace,
    patched: &[Scrub],
    written: &[Extent],
    files: Option<(u64, &[Extent])>,
) -> FreeCheck {
    let mut c = FreeCheck::default();
    match free::read(volume, Mode::Locked) {
        Ok(after) => {
            c.allocation_unchanged = after.map.alloc_digest == before.map.alloc_digest;
            c.live_metadata_unchanged = after.map.live_digest == before.map.live_digest;
            c.records_left = after.records;
        }
        Err(e) => c.error = Some(e.to_string()),
    }
    let sector = u64::from(volume.sector_bytes()).max(1);
    // The patches of a window read back in one go, as stage 1 read them; one by one when that fails.
    for w in windows(patched) {
        let list = &patched[w];
        let (first, last) = (&list[0], &list[list.len() - 1]);
        let span = aligned(
            first.offset,
            last.offset + u64::from(last.len) - first.offset,
            sector,
        );
        let mut buf = vec![0u8; span.len as usize];
        let whole = volume.read_at(span.offset, &mut buf).is_ok();
        for s in list {
            let ok = if whole {
                let at = (s.offset - span.offset) as usize;
                scrubbed(s, &buf[at..at + s.len as usize])
            } else {
                let one = aligned(s.offset, u64::from(s.len), sector);
                let mut buf = vec![0u8; one.len as usize];
                let at = (s.offset - one.offset) as usize;
                volume.read_at(one.offset, &mut buf).is_ok() && scrubbed(s, &buf[at..at + s.len as usize])
            };
            if ok {
                c.patches_checked += 1;
            } else {
                c.patches_failed += 1;
            }
        }
    }
    let total: u64 = written.iter().map(|e| e.len / sector).sum();
    let count = (CHECK_SECTORS as u64).min(total);
    let mut buf = vec![0u8; sector as usize];
    let (mut i, mut passed) = (0usize, 0u64);
    for k in 0..count {
        // The k-th of `count` evenly spaced sectors among the `total` written ones.
        let n = (u128::from(k) * u128::from(total) / u128::from(count)) as u64;
        while passed + written[i].len / sector <= n {
            passed += written[i].len / sector;
            i += 1;
        }
        let offset = written[i].offset + (n - passed) * sector;
        c.sectors += 1;
        match volume.read_at(offset, &mut buf) {
            Ok(()) if buf.iter().any(|&b| b != 0) => c.mismatches += 1,
            Ok(()) => {}
            Err(_) => c.read_errors += 1,
        }
    }
    if let Some((digest_before, allowed)) = files {
        c.files_unchanged = Some(used_digest(volume, allowed).ok() == Some(digest_before));
    }
    c
}

/// Lets a write through only when it lies inside `allowed`: the free clusters of the analysis and the
/// sectors of the planned patches. Anything else fails as a device error, which ends the run.
struct Fence<'a> {
    inner: &'a mut dyn BlockDevice,
    allowed: Vec<Extent>,
}

impl BlockDevice for Fence<'_> {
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
        if !covers(&self.allowed, offset, buf.len() as u64) {
            return Err(BlockError::Io {
                context: format!(
                    "refused a write of {} bytes at offset {offset}: it lies outside the free space and \
                     the planned patches",
                    buf.len()
                ),
                source: std::io::Error::other("free-space write fence"),
            });
        }
        self.inner.write_at(offset, buf)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.inner.flush()
    }
}

/// The state of one run.
struct Exec<'d, 'p> {
    writer: Writer<'d>,
    progress: &'p mut dyn FnMut(&Progress) -> Control,
    start: Instant,
    interval: Duration,
    last_report: Instant,
    deadline: Option<Instant>,
    phase: Phase,
    phase_number: usize,
    phase_count: usize,
    phase_planned: u64,
    phase_done: u64,
    items_done: usize,
    items: usize,
    done: u64,
    planned: u64,
    /// Free space written, for the read-back.
    written: Vec<Extent>,
    /// Free space read and left alone because it held no data.
    empty: Vec<Extent>,
    /// The choice of stage 5, once made.
    read_first: Option<ReadFirst>,
    /// Patches written, for the read-back.
    patched: Vec<Scrub>,
    removed: u64,
    skipped: u64,
}

impl Exec<'_, '_> {
    /// Call the progress callback with a snapshot; its answer may stop the run.
    fn report(&mut self) -> Result<(), Stop> {
        let now = Instant::now();
        self.last_report = now;
        let elapsed = now.duration_since(self.start).as_secs_f64();
        let snapshot = Progress {
            phase: self.phase,
            phase_number: self.phase_number,
            phase_count: self.phase_count,
            phase_bytes_written: self.phase_done,
            phase_bytes: self.phase_planned,
            items_written: self.items_done,
            items: self.items,
            bytes_written: self.done,
            planned_bytes: self.planned,
            position: self.writer.position,
            elapsed_secs: elapsed,
            bytes_per_sec: if elapsed > 0.0 {
                (self.writer.bytes_written as f64 / elapsed) as u64
            } else {
                0
            },
            time_left_secs: self
                .deadline
                .map(|d| d.saturating_duration_since(now).as_secs_f64()),
            resting_secs_left: None,
        };
        match (self.progress)(&snapshot) {
            Control::Continue => Ok(()),
            Control::Stop => Err(Stop::Cancelled),
        }
    }

    fn advance(&mut self, bytes: u64) -> Result<(), Stop> {
        self.phase_done += bytes;
        self.done += bytes;
        if self.last_report.elapsed() >= self.interval {
            self.report()?;
        }
        Ok(())
    }

    /// Stage 1: every patch whose bytes are still the ones it was planned for; the patches of a window
    /// read in one go, neighbouring sectors written at once.
    fn patches(&mut self, patches: &[Scrub]) -> Result<(), Stop> {
        let mut outcome = Vec::new();
        for w in windows(patches) {
            let list = &patches[w];
            let spans: Vec<(u64, usize)> = list.iter().map(|s| (s.offset, s.len as usize)).collect();
            outcome.clear();
            let result = self.writer.compare_and_write_many(
                Phase::DeletedRecords,
                &spans,
                |i, fresh| {
                    let s = &list[i];
                    if digest(fresh) == s.digest {
                        replacement(s, fresh)
                    } else {
                        None
                    }
                },
                &mut outcome,
            );
            for (s, patch) in list.iter().zip(&outcome) {
                match patch {
                    Patch::Written => {
                        self.removed += u64::from(s.records);
                        self.patched.push(s.clone());
                    }
                    Patch::Skipped => self.skipped += u64::from(s.records),
                }
                self.items_done += 1;
                self.advance(u64::from(s.len))?;
            }
            result?;
        }
        self.writer.flush(Phase::DeletedRecords)
    }

    /// Stage 2: zeros over every range, in the order given.
    fn ranges(&mut self, phase: Phase, ranges: &[Extent]) -> Result<(), Stop> {
        for e in ranges {
            let (mut offset, end) = (e.offset, e.offset + e.len);
            while offset < end {
                offset += self.chunk(phase, offset, end, false)?;
            }
            self.items_done += 1;
        }
        self.writer.flush(phase)
    }

    /// One chunk at the start of `offset..end`: zeros, or with `read_first` zeros over its pieces of
    /// [`SAMPLE_BYTES`] that hold data. Returns its length.
    fn chunk(&mut self, phase: Phase, offset: u64, end: u64, read_first: bool) -> Result<u64, Stop> {
        let (n, runs) = if read_first {
            self.writer
                .zero_unless_empty(phase, offset, end, SAMPLE_BYTES as usize)?
        } else {
            let n = self.writer.zero(phase, offset, end)?;
            (n, vec![(offset, n)])
        };
        // The chunk in order: the runs written, and the empty pieces between and around them.
        let mut at = offset;
        for (start, len) in runs.into_iter().chain([(offset + n, 0)]) {
            if start > at {
                append(&mut self.empty, at, start - at);
            }
            if len > 0 {
                append(&mut self.written, start, len);
            }
            at = start + len;
        }
        self.advance(n)?;
        Ok(n)
    }

    /// Stage 5: zeros over `rest`. With `read_bps` (the benchmark's read speed; `None` on a hard disk)
    /// and enough bytes, it samples the share of chunks that hold no data, writes blind until the write
    /// speed is measured, and then reads each chunk first when that is faster.
    fn free_space(&mut self, rest: &[Extent], read_bps: Option<u64>) -> Result<(), Stop> {
        let phase = Phase::FreeSpace;
        let total: u64 = rest.iter().map(|e| e.len).sum();
        let sample = match read_bps {
            Some(r) if total >= READ_FIRST_MIN_BYTES && r > 0 => Some((r, self.empty_share(rest))),
            _ => None,
        };
        let (written0, secs0) = (self.writer.bytes_written, self.writer.write_secs);
        let mut read_first = false;
        for e in rest {
            let (mut offset, end) = (e.offset, e.offset + e.len);
            while offset < end {
                offset += self.chunk(phase, offset, end, read_first)?;
                if let (Some((read, share)), true) = (sample, self.read_first.is_none()) {
                    let bytes = self.writer.bytes_written - written0;
                    let secs = self.writer.write_secs - secs0;
                    if bytes >= CALIBRATION_BYTES && secs > 0.0 {
                        let write = bytes as f64 / secs;
                        read_first = share > READ_FIRST_MARGIN * write / read as f64;
                        self.read_first = Some(ReadFirst {
                            samples: SAMPLES as u32,
                            empty_share: share,
                            write_bytes_per_sec: write as u64,
                            read_bytes_per_sec: read,
                            used: read_first,
                        });
                    }
                }
            }
            self.items_done += 1;
        }
        if let (Some((read, share)), true) = (sample, self.read_first.is_none()) {
            self.read_first = Some(ReadFirst {
                samples: SAMPLES as u32,
                empty_share: share,
                write_bytes_per_sec: 0,
                read_bytes_per_sec: read,
                used: false,
            });
        }
        self.writer.flush(phase)
    }

    /// Past the plan: zeros over `list` (with `read_first`, over the pieces that hold data) until the
    /// deadline, which ends it without interrupting the run.
    fn beyond(&mut self, phase: Phase, list: &[Extent], read_first: bool) -> Result<(), Stop> {
        for e in list {
            let (mut offset, end) = (e.offset, e.offset + e.len);
            while offset < end {
                match self.chunk(phase, offset, end, read_first) {
                    Ok(n) => offset += n,
                    Err(Stop::Budget) => return self.writer.flush(phase),
                    Err(why) => return Err(why),
                }
            }
            self.items_done += 1;
        }
        self.writer.flush(phase)
    }

    /// Share of [`SAMPLES`] chunks spread evenly across `rest` that hold no data; a chunk that cannot be
    /// read counts as holding data.
    fn empty_share(&mut self, rest: &[Extent]) -> f64 {
        let total: u64 = rest.iter().map(|e| e.len).sum();
        let mut empty = 0u64;
        let mut i = 0;
        let mut skipped = 0u64;
        for k in 0..SAMPLES {
            let at = (2 * k + 1) * (total / (2 * SAMPLES));
            while i < rest.len() && skipped + rest[i].len <= at {
                skipped += rest[i].len;
                i += 1;
            }
            let Some(e) = rest.get(i) else { break };
            let offset = e.offset + (at - skipped);
            let offset = offset - offset % self.writer.sector();
            let len = SAMPLE_BYTES.min(e.offset + e.len - offset);
            if self.writer.holds_no_data(offset, len as usize) == Some(true) {
                empty += 1;
            }
        }
        empty as f64 / SAMPLES as f64
    }
}

/// How many of the files `starts` (each a list of extents) lie wholly inside `written`.
fn files_covered(starts: &[Vec<Extent>], written: &[Extent]) -> u64 {
    let done = merge(written.to_vec());
    let inside = |e: &Extent| {
        let i = done.partition_point(|d| d.offset + d.len <= e.offset);
        done.get(i)
            .is_some_and(|d| d.offset <= e.offset && e.offset + e.len <= d.offset + d.len)
    };
    starts
        .iter()
        .filter(|parts| !parts.is_empty() && parts.iter().all(inside))
        .count() as u64
}

/// Add `offset..offset + len` to `list`, extending its last range when they touch.
fn append(list: &mut Vec<Extent>, offset: u64, len: u64) {
    match list.last_mut() {
        Some(last) if last.offset + last.len == offset => last.len += len,
        _ => list.push(Extent { offset, len }),
    }
}

/// A byte range of a device as a device of its own: a partition of an image file, so that the analysis
/// and the overwrite see the volume from its first byte. Every transfer is checked to stay inside it.
pub struct Slice<'a> {
    inner: &'a mut dyn BlockDevice,
    offset: u64,
    len: u64,
}

impl<'a> Slice<'a> {
    /// The `len` bytes at `offset` of `inner`.
    ///
    /// # Errors
    /// [`BlockError::Unaligned`] when they are not whole sectors of `inner`, [`BlockError::OutOfRange`]
    /// when they do not lie inside it.
    pub fn new(inner: &'a mut dyn BlockDevice, offset: u64, len: u64) -> Result<Self, BlockError> {
        let sector = inner.sector_bytes();
        let size = inner.size_bytes();
        crate::block::check_range(size, sector, offset, usize::try_from(len).unwrap_or(usize::MAX))?;
        Ok(Self { inner, offset, len })
    }
}

impl BlockDevice for Slice<'_> {
    fn size_bytes(&self) -> u64 {
        self.len
    }

    fn sector_bytes(&self) -> u32 {
        self.inner.sector_bytes()
    }

    fn identity(&self) -> Identity {
        let mut id = self.inner.identity();
        id.name = format!("{}, bytes {} to {}", id.name, self.offset, self.offset + self.len);
        id.size_bytes = self.len;
        id
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
        crate::block::check_range(self.len, self.sector_bytes(), offset, buf.len())?;
        self.inner.read_at(self.offset + offset, buf)
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
        crate::block::check_range(self.len, self.sector_bytes(), offset, buf.len())?;
        self.inner.write_at(self.offset + offset, buf)
    }

    fn flush(&mut self) -> Result<(), BlockError> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests;
