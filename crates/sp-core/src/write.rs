//! Executor for a confirmed plan: overwrites the work items of a [`Plan`] on a [`BlockDevice`] in running
//! order, phase by phase, with a zero-filled buffer, and records what was done as the [`PhaseRecord`]s of
//! a report. The run stops when its budget is used up, when the device reports an error (with the offset
//! of the failed write) or when the caller's progress callback asks for a stop; the records say how far
//! each phase got. Nothing here chooses the device, applies the safety rules or asks for confirmation:
//! the caller passes a device it opened for writing and a plan built for that device, and the executor
//! refuses a plan built for another. Physical disks are opened for writing by
//! [`crate::devices::open_for_writing`], on Windows only in this version.

use crate::block::{BlockDevice, BlockError};
use crate::extent::{complement, merge, subtract};
use crate::fs::{Extent, Layout};
use crate::plan::{Calibration, Phase, PhasePlan, Plan};
use crate::report::{human_rate, human_secs, human_size, PhaseRecord, Report, Timestamp, VerifyRecord};
use std::cmp::Reverse;
use std::fmt;
use std::time::{Duration, Instant};

/// Default size of the zero-filled buffer, the largest single write.
pub const DEFAULT_CHUNK_BYTES: usize = 8 << 20;
/// Default shortest interval between two progress reports inside a phase.
pub const DEFAULT_PROGRESS_INTERVAL: Duration = Duration::from_millis(250);
/// Label of a report whose run stopped before the plan was complete.
pub const INTERRUPTED_LABEL: &str =
    "Interrupted overwrite: the run stopped before the plan was complete (not a NIST SP 800-88 Clear)";
/// Label of a report whose read-back check found sectors without zeros or could not read them.
pub const VERIFY_FAILED_LABEL: &str =
    "Overwrite not verified: the read-back check found sectors that do not hold zeros or could not be read \
     (not a NIST SP 800-88 Clear)";
/// Default number of sectors the read-back check samples: about ten seconds of seeks on a rotational
/// disk, read in offset order.
pub const DEFAULT_VERIFY_SECTORS: usize = 1024;
/// Bounds of the write calibration's window for a timed tier: a twentieth of the budget, within these.
const MIN_CALIBRATION: Duration = Duration::from_secs(3);
const MAX_CALIBRATION: Duration = Duration::from_secs(15);
/// The write calibration's window without a budget (the Full tier). Its writes are part of the pass and cost
/// nothing, so it is long enough for its second half to lie past an SSD's write cache: 10 s measured 374 MB/s on
/// a 250 GB SSD that wrote the pass at 313 (docs/06, seventh run, finding 4).
const FULL_CALIBRATION: Duration = Duration::from_secs(60);

/// How long the write calibration writes for a run of `budget`: a twentieth of the budget, 3 to 15 s
/// (15 s for the Quick tier); 60 s without a budget.
#[must_use]
pub fn calibration_window(budget: Option<Duration>) -> Duration {
    budget.map_or(FULL_CALIBRATION, |b| {
        (b / 20).clamp(MIN_CALIBRATION, MAX_CALIBRATION)
    })
}

/// The write calibration: zeros over the first extents of the largest files `layout` located, largest
/// first, then over the largest stretches of content between the located structures and those files,
/// for `window` or until a tenth of the device is written, then a flush; nothing else is written. The
/// stretches matter on a disk with few live files: its files alone end the window early in a few small,
/// scattered writes, which time the seeks rather than the disk's writing (on a 4 TB USB disk with 427
/// files, 3 s and a rate 18% below the run's; docs/06, eighth run).
/// Returns what was written and the write speed measured: the rate of the second half of the window,
/// which on a solid-state disk lies past the write cache when the window is long enough, or the rate of
/// the whole window when the writes ended before its second half. `None` when the layout offers nothing
/// to write on. Made after the confirmation and before the plan is built
/// ([`crate::plan::build_calibrated`]), so that the plan is timed with the device's write speed instead
/// of the read benchmark's.
pub fn calibrate(
    device: &mut dyn BlockDevice,
    layout: &Layout,
    window: Duration,
    chunk_bytes: usize,
) -> Result<Option<Calibration>, WriteError> {
    let size = device.size_bytes();
    let mut heads: Vec<Extent> = layout
        .file_heads
        .iter()
        .map(|h| Extent {
            offset: h.offset,
            len: h.len,
        })
        .filter(|e| e.len > 0 && e.offset + e.len <= size)
        .collect();
    let mut stretches = subtract(
        &complement(&merge(layout.extents.clone()), size),
        &merge(heads.clone()),
    );
    heads.sort_by_key(|e| (Reverse(e.len), e.offset));
    stretches.sort_by_key(|e| (Reverse(e.len), e.offset));
    let candidates: Vec<Extent> = heads.into_iter().chain(stretches).collect();
    calibrate_over(device, &candidates, window, chunk_bytes).map_err(|(e, _)| e)
}

/// The write calibration over `candidates`, in their order: zeros for `window` or until a tenth of the
/// device is written, then a flush; the measurement as [`calibrate`] makes it. A write error returns
/// what was zeroed before it with the error.
pub(crate) fn calibrate_over(
    device: &mut dyn BlockDevice,
    candidates: &[Extent],
    window: Duration,
    chunk_bytes: usize,
) -> Result<Option<Calibration>, (WriteError, Vec<Extent>)> {
    let size = device.size_bytes();
    let sector = u64::from(device.sector_bytes()).max(1);
    // At most a tenth of the device: a small device keeps its run.
    let mut left = (size / 10 / sector * sector).max(sector);
    let started_at = Timestamp::now();
    let start = Instant::now();
    let half = start + window / 2;
    let mut writer = Writer::new(device, chunk_bytes, Some(start + window));
    let mut written: Vec<Extent> = Vec::new();
    let mut second_half = 0u64;
    let phase = Phase::Calibration;
    let stop = |why: Stop| match why {
        Stop::Error(e) => Some(e),
        _ => None,
    };
    'candidates: for c in candidates
        .iter()
        .filter(|c| c.len > 0 && c.offset + c.len <= size)
    {
        if left == 0 {
            break;
        }
        let (begin, end) = (c.offset, c.offset + c.len.min(left));
        let mut offset = begin;
        while offset < end {
            match writer.zero(phase, offset, end) {
                Ok(n) => {
                    offset += n;
                    left -= n;
                    if Instant::now() >= half {
                        second_half += n;
                    }
                }
                Err(why) => {
                    if offset > begin {
                        written.push(Extent {
                            offset: begin,
                            len: offset - begin,
                        });
                    }
                    if let Some(e) = stop(why) {
                        return Err((e, merge(written)));
                    }
                    break 'candidates;
                }
            }
        }
        if offset > begin {
            written.push(Extent {
                offset: begin,
                len: offset - begin,
            });
        }
    }
    let bytes = writer.bytes_written;
    if bytes == 0 {
        return Ok(None);
    }
    if let Err(why) = writer.flush(phase) {
        if let Some(e) = stop(why) {
            return Err((e, merge(written)));
        }
    }
    let finished = Instant::now();
    let elapsed = finished.duration_since(start).as_secs_f64().max(1e-3);
    let mean = (bytes as f64 / elapsed) as u64;
    let second = finished.saturating_duration_since(half).as_secs_f64();
    // The second half counts once it is long enough to mean something.
    let bytes_per_sec = if second_half > 0 && second >= MIN_CALIBRATION.as_secs_f64() / 2.0 {
        (second_half as f64 / second) as u64
    } else {
        mean
    };
    Ok(Some(Calibration {
        bytes,
        elapsed_secs: elapsed,
        bytes_per_sec: bytes_per_sec.max(1),
        mean_bytes_per_sec: mean.max(1),
        extents: merge(written),
        started_at,
        finished_at: Timestamp::now(),
    }))
}

/// How a run is carried out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Options {
    /// Largest single write in bytes; rounded down to whole sectors, at least one sector.
    pub chunk_bytes: usize,
    /// Time allowed for the whole run, counted from its start; `None` for no limit.
    pub budget: Option<Duration>,
    /// Shortest interval between two progress reports inside a phase; the start and the end of every
    /// phase are reported anyway.
    pub progress_interval: Duration,
    /// When the plan is done before the budget ends, go on with [`Plan::more`] until the deadline (the
    /// default). Off, the run ends with the plan; for runs timed with assumed speeds.
    pub use_time_left: bool,
    /// Pauses in a long run; `None` for none (the default).
    pub rest: Option<Rest>,
}

/// Pauses in a long run: after `every` of writing the device is flushed and left idle for `pause`, then
/// the run goes on where it stopped. A drive-managed SMR disk moves what its media cache holds to the
/// shingled zones while it is idle; written through without a pause, such a disk can drop to a fraction of
/// its speed after some hours. The pauses count in the run's time; a deadline cuts a pause short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rest {
    /// Writing time between two pauses.
    pub every: Duration,
    /// Length of each pause.
    pub pause: Duration,
}

/// One pause of a run, with the stretch of writing before it.
#[derive(Debug, Clone, PartialEq)]
pub struct RestRecord {
    /// Seconds from the start of the run to the start of the pause.
    pub started_secs: f64,
    /// Bytes written in the stretch before the pause.
    pub stretch_bytes: u64,
    /// Seconds the stretch before the pause took.
    pub stretch_secs: f64,
    /// Seconds the pause lasted.
    pub rest_secs: f64,
}

impl RestRecord {
    /// Write speed of the stretch before the pause, bytes per second.
    #[must_use]
    pub fn stretch_bytes_per_sec(&self) -> u64 {
        (self.stretch_bytes as f64 / self.stretch_secs.max(1e-3)) as u64
    }
}

impl Options {
    /// The plan's own budget with the default buffer and interval.
    #[must_use]
    pub fn for_plan(plan: &Plan) -> Self {
        // The calibration's time was spent inside the budget before the plan was built.
        let spent = plan.calibration.as_ref().map_or(0.0, |c| c.elapsed_secs);
        Self {
            budget: plan
                .budget_secs
                .map(|s| Duration::from_secs_f64((s as f64 - spent).max(0.0))),
            ..Self::default()
        }
    }
}

impl Default for Options {
    fn default() -> Self {
        Self {
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            budget: None,
            progress_interval: DEFAULT_PROGRESS_INTERVAL,
            use_time_left: true,
            rest: None,
        }
    }
}

/// What the progress callback decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Control {
    /// Go on.
    Continue,
    /// Stop now; the write in progress is complete, nothing more is written.
    Stop,
}

/// A snapshot of the run for the progress callback.
#[derive(Debug, Clone, PartialEq)]
pub struct Progress {
    /// The phase being written.
    pub phase: Phase,
    /// Position of that phase among the plan's phases, from 1.
    pub phase_number: usize,
    /// Number of phases in the plan.
    pub phase_count: usize,
    /// Bytes written in the phase so far.
    pub phase_bytes_written: u64,
    /// Bytes the phase holds.
    pub phase_bytes: u64,
    /// Items written in full in the run so far.
    pub items_written: usize,
    /// Items in the plan.
    pub items: usize,
    /// Bytes written in the run so far.
    pub bytes_written: u64,
    /// Bytes the plan holds.
    pub planned_bytes: u64,
    /// Device offset just past the last write.
    pub position: u64,
    /// Seconds since the run started.
    pub elapsed_secs: f64,
    /// Average throughput so far, bytes per second; the time of pauses ([`Options::rest`]) is left out.
    pub bytes_per_sec: u64,
    /// Seconds left of the budget; `None` without a limit.
    pub time_left_secs: Option<f64>,
    /// During a pause ([`Options::rest`]), the seconds left of it; `None` while writing.
    pub resting_secs_left: Option<f64>,
}

/// A write that failed, with where it happened.
#[derive(Debug, thiserror::Error)]
#[error("writing {len} bytes at offset {offset} ({phase}): {source}")]
pub struct WriteError {
    /// The phase being written.
    pub phase: Phase,
    /// Offset of the failed write.
    pub offset: u64,
    /// Length of the failed write; 0 when the flush at the end of the phase failed.
    pub len: u64,
    /// The device's error.
    #[source]
    pub source: BlockError,
}

/// Why a run ended.
#[derive(Debug)]
pub enum Stop {
    /// Every item of every phase was written.
    Completed,
    /// The budget ran out.
    Budget,
    /// The progress callback asked for the stop.
    Cancelled,
    /// A write failed; nothing after it was attempted.
    Error(WriteError),
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Completed => f.write_str("the plan was written in full"),
            Self::Budget => f.write_str("the budget ran out"),
            Self::Cancelled => f.write_str("the run was stopped on request"),
            Self::Error(e) => write!(f, "a write failed: {e}"),
        }
    }
}

/// Why a run was refused before any write.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Refusal {
    /// The plan describes another device.
    #[error(
        "the plan is for {plan} ({plan_bytes} bytes, {plan_sector}-byte sectors), not for {device} \
         ({device_bytes} bytes, {device_sector}-byte sectors); nothing was written"
    )]
    WrongDevice {
        /// Name of the device the plan was built for.
        plan: String,
        /// Capacity the plan was built for.
        plan_bytes: u64,
        /// Sector size the plan was built for.
        plan_sector: u32,
        /// Name of the device offered.
        device: String,
        /// Capacity of the device offered.
        device_bytes: u64,
        /// Sector size of the device offered.
        device_sector: u32,
    },
}

/// What a run did.
#[derive(Debug)]
pub struct Outcome {
    /// One record per phase that started, in running order.
    pub phases: Vec<PhaseRecord>,
    /// Items written in full.
    pub items_written: usize,
    /// Bytes written, [`Outcome::more_bytes`] included.
    pub bytes_written: u64,
    /// Of the bytes written, those past the plan: [`Plan::more`], written in the time the plan left.
    pub more_bytes: u64,
    /// Seconds the run took.
    pub elapsed_secs: f64,
    /// How the run ended; [`Stop::Completed`] when the plan was written in full, whether or not the time
    /// left went into more.
    pub stop: Stop,
    /// The read-back check, once [`Outcome::verify`] has run.
    pub verification: Option<VerifyRecord>,
    /// The pauses taken ([`Options::rest`]), in order.
    pub rests: Vec<RestRecord>,
}

impl Outcome {
    /// True when every item of every phase was written.
    #[must_use]
    pub fn completed(&self) -> bool {
        matches!(self.stop, Stop::Completed)
    }

    /// One sentence on what the run did, with the share of a device of `disk_bytes`.
    #[must_use]
    pub fn summary(&self, disk_bytes: u64) -> String {
        let share = if disk_bytes == 0 {
            0.0
        } else {
            self.bytes_written as f64 * 100.0 / disk_bytes as f64
        };
        let more = if self.more_bytes > 0 {
            format!(
                ", and the time left went into {} more past the plan",
                human_size(self.more_bytes)
            )
        } else {
            String::new()
        };
        format!(
            "Overwrote {} ({share:.1}% of the disk) in {} item{} over {}; {}{more}.",
            human_size(self.bytes_written),
            self.items_written,
            if self.items_written == 1 { "" } else { "s" },
            human_secs(self.elapsed_secs),
            self.stop
        )
    }

    /// One sentence on the pauses and the write speed of each stretch between them; `None` without
    /// pauses.
    #[must_use]
    pub fn rest_summary(&self) -> Option<String> {
        let last = self.rests.last()?;
        let rested: f64 = self.rests.iter().map(|r| r.rest_secs).sum();
        let mut speeds: Vec<String> = self
            .rests
            .iter()
            .map(|r| human_rate(r.stretch_bytes_per_sec()))
            .collect();
        // The stretch after the last pause, when the run wrote on after it.
        let tail_secs = self.elapsed_secs - last.started_secs - last.rest_secs;
        let before: u64 = self.rests.iter().map(|r| r.stretch_bytes).sum();
        let tail_bytes = self.bytes_written.saturating_sub(before);
        if tail_bytes > 0 && tail_secs > 0.0 {
            speeds.push(human_rate((tail_bytes as f64 / tail_secs) as u64));
        }
        Some(format!(
            "Rested {} time{} ({} in all); write speed of each stretch between the pauses: {}.",
            self.rests.len(),
            if self.rests.len() == 1 { "" } else { "s" },
            human_secs(rested),
            speeds.join(", ")
        ))
    }

    /// Read back up to `sectors` sectors of `device`, evenly spaced across the ranges this run wrote
    /// (the items of `plan` and then of [`Plan::more`] in running order, as far as
    /// [`Outcome::bytes_written`] reaches), and check that each holds zeros. A sector that cannot be read
    /// is counted, not fatal. Only reads.
    pub fn verify(&mut self, device: &dyn BlockDevice, plan: &Plan, sectors: usize) {
        let sector = u64::from(device.sector_bytes()).max(1);
        let mut written: Vec<(u64, u64)> = Vec::new();
        let mut left = self.bytes_written;
        for item in plan
            .phases
            .iter()
            .chain(plan.more.iter())
            .flat_map(|p| p.items.iter())
        {
            if left == 0 {
                break;
            }
            let len = item.len.min(left);
            written.push((item.offset, len / sector));
            left -= len;
        }
        let total: u64 = written.iter().map(|&(_, n)| n).sum();
        let count = (sectors as u64).min(total);
        let mut record = VerifyRecord {
            sectors: 0,
            bytes_read: 0,
            mismatches: 0,
            first_mismatch: None,
            read_errors: 0,
        };
        let mut buf = vec![0u8; sector as usize];
        let (mut range, mut before) = (0usize, 0u64);
        for k in 0..count {
            // The k-th of `count` evenly spaced sectors among the `total` written ones.
            let n = (u128::from(k) * u128::from(total) / u128::from(count)) as u64;
            while before + written[range].1 <= n {
                before += written[range].1;
                range += 1;
            }
            let offset = written[range].0 + (n - before) * sector;
            record.sectors += 1;
            match device.read_at(offset, &mut buf) {
                Ok(()) => {
                    record.bytes_read += sector;
                    if buf.iter().any(|&b| b != 0) {
                        record.mismatches += 1;
                        record.first_mismatch.get_or_insert(offset);
                    }
                }
                Err(_) => record.read_errors += 1,
            }
        }
        self.verification = Some(record);
    }

    /// Record the run in `report`: that it wrote, its phases, when it ended, a note on how it ended and,
    /// when it stopped before the plan was complete, [`INTERRUPTED_LABEL`] in place of the plan's label.
    /// A read-back check is recorded too; when it failed, [`VERIFY_FAILED_LABEL`] replaces the label.
    pub fn record_in(&self, report: &mut Report) {
        report.read_only = false;
        report.phases = self.phases.clone();
        report.finish();
        if !self.completed() {
            report.label = INTERRUPTED_LABEL.to_owned();
        }
        report.notes.push(self.summary(report.disk.size_bytes));
        report.notes.extend(self.rest_summary());
        if let Some(v) = &self.verification {
            if !v.passed() {
                report.label = VERIFY_FAILED_LABEL.to_owned();
            }
            report.verification = Some(v.clone());
        }
    }
}

/// Overwrite the items of `plan` on `device` with zeros, phase by phase in running order, and record
/// what was done. The device is flushed at the end of every phase. `progress` is called at the start and
/// the end of every phase and at least every [`Options::progress_interval`] in between; it can stop the
/// run. When the plan is written in full before the deadline and [`Options::use_time_left`] is on, the
/// run goes on with [`Plan::more`] until the deadline, which ends it as completed; those phases are
/// recorded too, the one the deadline cut as not completed. A [`Phase::Calibration`] phase of a plan
/// with a [`Plan::calibration`] was written before the plan was built ([`calibrate`]): it is recorded
/// from the calibration and counted, not written again. A plan built for another device is refused
/// before anything is written.
pub fn execute(
    device: &mut dyn BlockDevice,
    plan: &Plan,
    options: &Options,
    progress: &mut dyn FnMut(&Progress) -> Control,
) -> Result<Outcome, Refusal> {
    let identity = device.identity();
    if plan.disk_size_bytes != identity.size_bytes || plan.sector_bytes != device.sector_bytes() {
        return Err(Refusal::WrongDevice {
            plan: plan.target.clone(),
            plan_bytes: plan.disk_size_bytes,
            plan_sector: plan.sector_bytes,
            device: identity.name,
            device_bytes: identity.size_bytes,
            device_sector: device.sector_bytes(),
        });
    }
    let start = Instant::now();
    let mut run = Run {
        writer: Writer::new(device, options.chunk_bytes, options.budget.map(|b| start + b)),
        plan,
        progress,
        start,
        interval: options.progress_interval,
        last_report: start,
        items_written: 0,
        phase_bytes: 0,
        before_bytes: 0,
        rest: options.rest,
        stretch_start: start,
        stretch_bytes: 0,
        resting_since: None,
        resting_until: None,
        rested_secs: 0.0,
        rests: Vec::new(),
    };
    let mut phases = Vec::with_capacity(plan.phases.len());
    let mut stop = Stop::Completed;
    let mut before_secs = 0.0;
    for (index, phase) in plan.phases.iter().enumerate() {
        if phase.phase == Phase::Calibration {
            if let Some(c) = &plan.calibration {
                // Written before the plan was built: recorded and counted, not written again.
                run.phase_bytes = c.bytes;
                run.before_bytes += c.bytes;
                run.items_written += phase.items.len();
                before_secs += c.elapsed_secs;
                phases.push(PhaseRecord {
                    name: phase.phase.title().to_owned(),
                    started_at: c.started_at,
                    finished_at: c.finished_at,
                    bytes_written: c.bytes,
                    bytes_read: 0,
                    skipped: 0,
                    completed: true,
                });
                if let Err(why) = run.report(index, phase) {
                    stop = why;
                    break;
                }
                continue;
            }
        }
        let started_at = Timestamp::now();
        run.phase_bytes = 0;
        let result = run.report(index, phase).and_then(|()| run.write_phase(phase));
        phases.push(PhaseRecord {
            name: phase.phase.title().to_owned(),
            started_at,
            finished_at: Timestamp::now(),
            bytes_written: run.phase_bytes,
            bytes_read: 0,
            skipped: 0,
            completed: result.is_ok(),
        });
        let ended = result.and_then(|()| run.report(index, phase));
        if let Err(why) = ended {
            stop = why;
            break;
        }
    }
    // The plan done with time left: more, in its order, until the deadline.
    let planned_bytes = run.writer.bytes_written;
    let time_left = options.use_time_left && run.writer.deadline.is_some_and(|d| Instant::now() < d);
    if matches!(stop, Stop::Completed) && time_left {
        for (k, phase) in plan.more.iter().enumerate() {
            let index = plan.phases.len() + k;
            let started_at = Timestamp::now();
            run.phase_bytes = 0;
            let result = run.report(index, phase).and_then(|()| run.write_phase(phase));
            phases.push(PhaseRecord {
                name: phase.phase.title().to_owned(),
                started_at,
                finished_at: Timestamp::now(),
                bytes_written: run.phase_bytes,
                bytes_read: 0,
                skipped: 0,
                completed: result.is_ok(),
            });
            match result.and_then(|()| run.report(index, phase)) {
                Ok(()) => {}
                // The deadline ends the time left, not the run.
                Err(Stop::Budget) => {
                    if let Err(why) = run.writer.flush(phase.phase) {
                        stop = why;
                    }
                    break;
                }
                Err(why) => {
                    stop = why;
                    break;
                }
            }
        }
    }
    Ok(Outcome {
        phases,
        items_written: run.items_written,
        bytes_written: run.writer.bytes_written + run.before_bytes,
        more_bytes: run.writer.bytes_written - planned_bytes,
        elapsed_secs: start.elapsed().as_secs_f64() + before_secs,
        stop,
        verification: None,
        rests: run.rests,
    })
}

/// What became of a patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Patch {
    /// Written.
    Written,
    /// Left alone: the bytes read just before were not what the patch was planned for, or could not be
    /// read.
    Skipped,
}

/// The writes of a run: zeros over ranges, patches checked against the bytes they replace, a flush per
/// phase. Counts what it does, keeps the position and refuses every write after the deadline. The
/// planned overwrite ([`execute`]) and the free-space overwrite both write through it.
pub(crate) struct Writer<'a> {
    device: &'a mut dyn BlockDevice,
    sector: u64,
    zeros: Vec<u8>,
    scratch: Vec<u8>,
    deadline: Option<Instant>,
    /// Bytes written.
    pub(crate) bytes_written: u64,
    /// Seconds spent in the writes of [`Writer::zero`] and [`Writer::zero_unless_empty`].
    pub(crate) write_secs: f64,
    /// Bytes read to check patches, or to find chunks that are empty already.
    pub(crate) bytes_read: u64,
    /// Patches left alone, and chunks left alone because they were empty already.
    pub(crate) skipped: u64,
    /// Device offset just past the last write.
    pub(crate) position: u64,
}

impl<'a> Writer<'a> {
    /// A writer whose largest write is `chunk_bytes` (rounded down to whole sectors, at least one) and
    /// whose writes stop at `deadline`.
    pub(crate) fn new(
        device: &'a mut dyn BlockDevice,
        chunk_bytes: usize,
        deadline: Option<Instant>,
    ) -> Self {
        let sector = device.sector_bytes().max(1) as usize;
        let chunk = (chunk_bytes / sector).max(1) * sector;
        Self {
            device,
            sector: sector as u64,
            zeros: vec![0u8; chunk],
            scratch: Vec::new(),
            deadline,
            bytes_written: 0,
            write_secs: 0.0,
            bytes_read: 0,
            skipped: 0,
            position: 0,
        }
    }

    fn check_deadline(&self) -> Result<(), Stop> {
        match self.deadline {
            Some(d) if Instant::now() >= d => Err(Stop::Budget),
            _ => Ok(()),
        }
    }

    /// Zeros over the start of `offset..end`, at most one buffer; returns the bytes written.
    pub(crate) fn zero(&mut self, phase: Phase, offset: u64, end: u64) -> Result<u64, Stop> {
        self.check_deadline()?;
        let len = (end - offset).min(self.zeros.len() as u64) as usize;
        self.put_zeros(phase, offset, len)?;
        Ok(len as u64)
    }

    /// Like [`Writer::zero`], but reads the chunk first and writes only its pieces of `piece` bytes (whole
    /// sectors) that hold data; a piece of only zeros, or only 0xFF as erased flash reads, is left alone.
    /// On flash a read costs less than a write. Neighbouring pieces with data are written at once. Returns
    /// the bytes covered and the ranges written; a chunk that cannot be read is written whole.
    pub(crate) fn zero_unless_empty(
        &mut self,
        phase: Phase,
        offset: u64,
        end: u64,
        piece: usize,
    ) -> Result<(u64, Vec<(u64, u64)>), Stop> {
        self.check_deadline()?;
        let len = (end - offset).min(self.zeros.len() as u64) as usize;
        let piece = (piece / self.sector as usize).max(1) * self.sector as usize;
        self.scratch.resize(self.zeros.len(), 0);
        let chunk = &mut self.scratch[..len];
        let mut runs: Vec<(u64, u64)> = Vec::new();
        if self.device.read_at(offset, chunk).is_ok() {
            self.bytes_read += len as u64;
            for (i, part) in chunk.chunks(piece).enumerate() {
                let at = offset + (i * piece) as u64;
                if is_empty(part) {
                    self.skipped += 1;
                    continue;
                }
                match runs.last_mut() {
                    Some(run) if run.0 + run.1 == at => run.1 += part.len() as u64,
                    _ => runs.push((at, part.len() as u64)),
                }
            }
        } else {
            runs.push((offset, len as u64));
        }
        for &(at, n) in &runs {
            self.put_zeros(phase, at, n as usize)?;
        }
        self.position = offset + len as u64;
        Ok((len as u64, runs))
    }

    /// Read the `len` bytes at `offset` (whole sectors) and say whether they hold no data; `None` when
    /// they cannot be read.
    pub(crate) fn holds_no_data(&mut self, offset: u64, len: usize) -> Option<bool> {
        self.scratch.resize(len, 0);
        let buf = &mut self.scratch[..len];
        self.device.read_at(offset, buf).ok()?;
        self.bytes_read += len as u64;
        Some(is_empty(buf))
    }

    /// The device's sector size in bytes.
    pub(crate) fn sector(&self) -> u64 {
        self.sector
    }

    fn put_zeros(&mut self, phase: Phase, offset: u64, len: usize) -> Result<(), Stop> {
        let started = Instant::now();
        put(&mut *self.device, phase, offset, &self.zeros[..len])?;
        self.write_secs += started.elapsed().as_secs_f64();
        self.bytes_written += len as u64;
        self.position = offset + len as u64;
        Ok(())
    }

    /// The compare-and-write of a patch: read the `len` bytes at `offset` (with the whole sectors
    /// around them), let `build` decide on them, and write what it returns in their place. `build`
    /// returns `None` when the bytes are not what the patch was planned for; they are left alone then,
    /// as they are when they cannot be read.
    pub(crate) fn compare_and_write(
        &mut self,
        phase: Phase,
        offset: u64,
        len: usize,
        build: impl FnOnce(&[u8]) -> Option<Vec<u8>>,
    ) -> Result<Patch, Stop> {
        self.check_deadline()?;
        let start = offset / self.sector * self.sector;
        let end = (offset + len as u64).div_ceil(self.sector) * self.sector;
        let mut span = vec![0u8; (end - start) as usize];
        if self.device.read_at(start, &mut span).is_err() {
            self.skipped += 1;
            return Ok(Patch::Skipped);
        }
        self.bytes_read += span.len() as u64;
        let at = (offset - start) as usize;
        match build(&span[at..at + len]) {
            Some(new) if new.len() == len => span[at..at + len].copy_from_slice(&new),
            _ => {
                self.skipped += 1;
                return Ok(Patch::Skipped);
            }
        }
        put(&mut *self.device, phase, start, &span)?;
        self.bytes_written += span.len() as u64;
        self.position = end;
        Ok(Patch::Written)
    }

    /// The compare-and-write of nearby patches (offset and length, sorted by offset, not overlapping) in
    /// one read: the whole sectors from the first patch to the last are read at once, `build` decides on
    /// each patch in turn (its index and the bytes as they stand), and the sectors of the patches it
    /// accepts are written, neighbouring sectors in one write. Sectors between them are never written.
    /// When the span cannot be read, each patch is tried on its own ([`Writer::compare_and_write`]).
    ///
    /// `outcome` receives what became of the patches in order, as far as the run got: when a write fails
    /// or the deadline passes between two writes, it ends with the last patch whose sectors were written
    /// (and the patches left alone before the next write), and the error is returned.
    pub(crate) fn compare_and_write_many(
        &mut self,
        phase: Phase,
        patches: &[(u64, usize)],
        mut build: impl FnMut(usize, &[u8]) -> Option<Vec<u8>>,
        outcome: &mut Vec<Patch>,
    ) -> Result<(), Stop> {
        let (Some(first), Some(last)) = (patches.first(), patches.last()) else {
            return Ok(());
        };
        self.check_deadline()?;
        let sector = self.sector;
        let start = first.0 / sector * sector;
        let end = (last.0 + last.1 as u64).div_ceil(sector) * sector;
        let mut span = vec![0u8; (end - start) as usize];
        if self.device.read_at(start, &mut span).is_err() {
            for (i, &(offset, len)) in patches.iter().enumerate() {
                outcome.push(self.compare_and_write(phase, offset, len, |fresh| build(i, fresh))?);
            }
            return Ok(());
        }
        self.bytes_read += span.len() as u64;
        // Each patch with the number of writes that must land before it counts: up to the one that holds
        // it when accepted, the ones before it when left alone.
        let mut decided: Vec<(Patch, usize)> = Vec::with_capacity(patches.len());
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for (i, &(offset, len)) in patches.iter().enumerate() {
            let at = (offset - start) as usize;
            match build(i, &span[at..at + len]) {
                Some(new) if new.len() == len => {
                    span[at..at + len].copy_from_slice(&new);
                    let (s, e) = (
                        offset / sector * sector,
                        (offset + len as u64).div_ceil(sector) * sector,
                    );
                    match runs.last_mut() {
                        Some(run) if run.1 >= s => run.1 = run.1.max(e),
                        _ => runs.push((s, e)),
                    }
                    decided.push((Patch::Written, runs.len()));
                }
                _ => decided.push((Patch::Skipped, runs.len())),
            }
        }
        let mut landed = 0;
        let mut result = Ok(());
        for &(s, e) in &runs {
            let from = (s - start) as usize;
            if let Err(why) = self
                .check_deadline()
                .and_then(|()| put(&mut *self.device, phase, s, &span[from..(e - start) as usize]))
            {
                result = Err(why);
                break;
            }
            self.bytes_written += e - s;
            self.position = e;
            landed += 1;
        }
        for (patch, needs) in decided {
            if needs > landed {
                break;
            }
            if patch == Patch::Skipped {
                self.skipped += 1;
            }
            outcome.push(patch);
        }
        result
    }

    /// Flush the device at the end of `phase`.
    pub(crate) fn flush(&mut self, phase: Phase) -> Result<(), Stop> {
        let offset = self.position;
        self.device.flush().map_err(|source| {
            Stop::Error(WriteError {
                phase,
                offset,
                len: 0,
                source,
            })
        })
    }
}

/// True when `bytes` hold no data: only zeros, or only 0xFF as erased flash reads.
pub(crate) fn is_empty(bytes: &[u8]) -> bool {
    bytes.iter().all(|&b| b == 0) || bytes.iter().all(|&b| b == 0xFF)
}

/// One write; when it fails, the device is flushed and the error says where.
fn put(device: &mut dyn BlockDevice, phase: Phase, offset: u64, data: &[u8]) -> Result<(), Stop> {
    device.write_at(offset, data).map_err(|source| {
        let _ = device.flush();
        Stop::Error(WriteError {
            phase,
            offset,
            len: data.len() as u64,
            source,
        })
    })
}

/// The state of one run.
struct Run<'a> {
    writer: Writer<'a>,
    plan: &'a Plan,
    progress: &'a mut dyn FnMut(&Progress) -> Control,
    start: Instant,
    interval: Duration,
    last_report: Instant,
    items_written: usize,
    phase_bytes: u64,
    /// Bytes written before the run by the calibration, counted with the run's.
    before_bytes: u64,
    rest: Option<Rest>,
    /// Start of the stretch of writing since the last pause, and the bytes written before it.
    stretch_start: Instant,
    stretch_bytes: u64,
    /// During a pause, when it began and when it ends.
    resting_since: Option<Instant>,
    resting_until: Option<Instant>,
    /// Seconds of the pauses that have ended.
    rested_secs: f64,
    rests: Vec<RestRecord>,
}

impl Run<'_> {
    /// Write every item of `phase`, then flush. With [`Options::rest`], a pause comes before a write
    /// once the stretch since the last one is long enough and has written something, so that a run
    /// neither starts nor ends with a pause.
    fn write_phase(&mut self, phase: &PhasePlan) -> Result<(), Stop> {
        for item in &phase.items {
            let mut offset = item.offset;
            let end = item.end();
            while offset < end {
                if let Some(rest) = self.rest {
                    // Never before the first write of a stretch.
                    if self.writer.bytes_written > self.stretch_bytes
                        && self.stretch_start.elapsed() >= rest.every
                    {
                        self.take_rest(phase, rest)?;
                    }
                }
                let written = self.writer.zero(phase.phase, offset, end)?;
                offset += written;
                self.phase_bytes += written;
                if self.last_report.elapsed() >= self.interval {
                    self.report_inside(phase)?;
                }
            }
            self.items_written += 1;
        }
        self.writer.flush(phase.phase)
    }

    /// A pause: flush, then idle until `rest.pause` has passed or the deadline comes, reporting progress
    /// about once a second so that the callback can stop the run during the pause too.
    fn take_rest(&mut self, phase: &PhasePlan, rest: Rest) -> Result<(), Stop> {
        self.writer.flush(phase.phase)?;
        let began = Instant::now();
        let until = self
            .writer
            .deadline
            .map_or(began + rest.pause, |d| d.min(began + rest.pause));
        let mut record = RestRecord {
            started_secs: began.duration_since(self.start).as_secs_f64(),
            stretch_bytes: self.writer.bytes_written - self.stretch_bytes,
            stretch_secs: began.duration_since(self.stretch_start).as_secs_f64(),
            rest_secs: 0.0,
        };
        self.resting_since = Some(began);
        self.resting_until = Some(until);
        let mut result = Ok(());
        while Instant::now() < until {
            result = self.report_inside(phase);
            if result.is_err() {
                break;
            }
            std::thread::sleep(
                until
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_secs(1)),
            );
        }
        self.resting_since = None;
        self.resting_until = None;
        record.rest_secs = began.elapsed().as_secs_f64();
        self.rested_secs += record.rest_secs;
        self.rests.push(record);
        self.stretch_start = Instant::now();
        self.stretch_bytes = self.writer.bytes_written;
        result
    }

    /// A progress report inside a phase; the phase number is looked up from the plan (its phases, then
    /// its time-left list).
    fn report_inside(&mut self, phase: &PhasePlan) -> Result<(), Stop> {
        let index = self
            .plan
            .phases
            .iter()
            .chain(self.plan.more.iter())
            .position(|p| p.phase == phase.phase)
            .unwrap_or(0);
        self.report(index, phase)
    }

    /// Call the progress callback with a snapshot; its answer may stop the run. Past the plan (an `index`
    /// into [`Plan::more`]), the counts grow by the time-left phases reached so far.
    fn report(&mut self, index: usize, phase: &PhasePlan) -> Result<(), Stop> {
        let now = Instant::now();
        self.last_report = now;
        let elapsed = now.duration_since(self.start).as_secs_f64();
        let resting = self
            .resting_since
            .map_or(0.0, |s| now.duration_since(s).as_secs_f64());
        let writing = elapsed - self.rested_secs - resting;
        let more = &self.plan.more[..(index + 1).saturating_sub(self.plan.phases.len())];
        let snapshot = Progress {
            phase: phase.phase,
            phase_number: index + 1,
            phase_count: self.plan.phases.len().max(index + 1),
            phase_bytes_written: self.phase_bytes,
            phase_bytes: phase.bytes,
            items_written: self.items_written,
            items: self.plan.items + more.iter().map(|p| p.items.len()).sum::<usize>(),
            bytes_written: self.writer.bytes_written + self.before_bytes,
            planned_bytes: self.plan.planned_bytes + more.iter().map(|p| p.bytes).sum::<u64>(),
            position: self.writer.position,
            elapsed_secs: elapsed,
            bytes_per_sec: if writing > 0.0 {
                (self.writer.bytes_written as f64 / writing) as u64
            } else {
                0
            },
            time_left_secs: self
                .writer
                .deadline
                .map(|d| d.saturating_duration_since(now).as_secs_f64()),
            resting_secs_left: self
                .resting_until
                .map(|u| u.saturating_duration_since(now).as_secs_f64()),
        };
        match (self.progress)(&snapshot) {
            Control::Continue => Ok(()),
            Control::Stop => Err(Stop::Cancelled),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::BenchResult;
    use crate::block::{FileDisk, MemDisk, TempImage};
    use crate::devices::{BusType, Disk, MediaType};
    use crate::fs::fixtures::{self, Fat, Image};
    use crate::fs::{self};
    use crate::plan::{self, Tier, WorkItem};
    use crate::report::RunKind;

    const MIB: u64 = 1 << 20;
    const FILL: u8 = 0xA5;

    /// A RAM disk holding `FILL` in every byte.
    fn filled(size: u64, sector: u32) -> MemDisk {
        let mut disk = MemDisk::new(size, sector).expect("disk");
        disk.write_at(0, &vec![FILL; size as usize]).expect("fill");
        disk
    }

    /// A plan of `phases`, each a list of `(offset, len)` items, for a device of `size` bytes.
    fn plan_of(size: u64, sector: u32, phases: &[(Phase, &[(u64, u64)])]) -> Plan {
        let phases: Vec<PhasePlan> = phases
            .iter()
            .map(|(phase, ranges)| {
                let items: Vec<WorkItem> = ranges
                    .iter()
                    .map(|&(offset, len)| WorkItem {
                        offset,
                        len,
                        what: String::new(),
                    })
                    .collect();
                PhasePlan {
                    phase: *phase,
                    bytes: items.iter().map(|i| i.len).sum(),
                    items,
                    estimated_secs: 0.0,
                    complete: true,
                }
            })
            .collect();
        let planned_bytes = phases.iter().map(|p| p.bytes).sum();
        Plan {
            target: "RAM disk".into(),
            disk_number: None,
            disk_size_bytes: size,
            sector_bytes: sector,
            media: MediaType::Unknown,
            tier: Tier::Quick,
            budget_secs: Some(300),
            sequential_bytes_per_sec: 100_000_000,
            access_secs: 0.01,
            full_pass_secs: size.div_ceil(100_000_000),
            items: phases.iter().map(|p| p.items.len()).sum(),
            phases,
            planned_bytes,
            coverage: planned_bytes as f64 / size as f64,
            estimated_secs: 0.0,
            complete: planned_bytes == size,
            nist_clear: false,
            label: "test plan".into(),
            notes: Vec::new(),
            file_classes: Vec::new(),
            custom_extensions: Vec::new(),
            more: Vec::new(),
            calibration: None,
        }
    }

    /// `plan` with `more` as its time-left list, each entry a phase of `(offset, len)` items.
    fn with_more(mut plan: Plan, more: &[(Phase, &[(u64, u64)])]) -> Plan {
        plan.more = plan_of(plan.disk_size_bytes, plan.sector_bytes, more).phases;
        plan
    }

    /// The bytes of a device of `size` bytes holding `FILL` everywhere but in `ranges`.
    fn expected(size: u64, ranges: &[(u64, u64)]) -> Vec<u8> {
        let mut bytes = vec![FILL; size as usize];
        for &(offset, len) in ranges {
            bytes[offset as usize..(offset + len) as usize].fill(0);
        }
        bytes
    }

    fn options(chunk_bytes: usize, budget: Option<Duration>) -> Options {
        Options {
            chunk_bytes,
            budget,
            progress_interval: Duration::ZERO,
            use_time_left: true,
            rest: None,
        }
    }

    fn go(device: &mut dyn BlockDevice, plan: &Plan, options: &Options) -> Outcome {
        execute(device, plan, options, &mut |_| Control::Continue).expect("plan built for the device")
    }

    fn bench(bps: u64) -> BenchResult {
        BenchResult {
            sequential_bytes_per_sec: bps,
            sequential_start_bytes_per_sec: bps,
            sequential_middle_bytes_per_sec: bps,
            sequential_end_bytes_per_sec: bps,
            random_4k_iops: 80,
            ordered_4k_iops: 0,
            sector_bytes: 512,
            bytes_read: 0,
            elapsed_secs: 0.0,
        }
    }

    fn disk_record(size_bytes: u64) -> Disk {
        Disk {
            number: 0,
            path: "memory".into(),
            model: "RAM disk".into(),
            serial: String::new(),
            size_bytes,
            bus: BusType::Usb,
            media: MediaType::Unknown,
            removable: false,
            is_system: false,
            volumes: Vec::new(),
        }
    }

    /// A RAM disk whose writes fail from `fail_from` on.
    struct Failing {
        inner: MemDisk,
        fail_from: u64,
    }

    impl BlockDevice for Failing {
        fn size_bytes(&self) -> u64 {
            self.inner.size_bytes()
        }

        fn sector_bytes(&self) -> u32 {
            self.inner.sector_bytes()
        }

        fn identity(&self) -> crate::block::Identity {
            self.inner.identity()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            self.inner.read_at(offset, buf)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            if offset >= self.fail_from {
                return Err(BlockError::Io {
                    context: format!("write {} bytes at offset {offset}", buf.len()),
                    source: std::io::Error::other("simulated device error"),
                });
            }
            self.inner.write_at(offset, buf)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.inner.flush()
        }
    }

    /// A device that reports success but drops the writes from `drop_from` on, like a failing disk
    /// that acknowledges writes it never stores.
    struct Dropping {
        inner: MemDisk,
        drop_from: u64,
    }

    impl BlockDevice for Dropping {
        fn size_bytes(&self) -> u64 {
            self.inner.size_bytes()
        }

        fn sector_bytes(&self) -> u32 {
            self.inner.sector_bytes()
        }

        fn identity(&self) -> crate::block::Identity {
            self.inner.identity()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            self.inner.read_at(offset, buf)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            if offset >= self.drop_from {
                return Ok(());
            }
            self.inner.write_at(offset, buf)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.inner.flush()
        }
    }

    #[test]
    fn the_read_back_check_samples_what_was_written() {
        let size = 8 * MIB;
        let ranges = [(MIB, MIB), (4 * MIB, 2 * MIB)];
        let plan = plan_of(
            size,
            512,
            &[(Phase::Metadata, &ranges[..1]), (Phase::Stripes, &ranges[1..])],
        );
        let mut disk = filled(size, 512);
        let mut outcome = go(&mut disk, &plan, &options(64 * 1024, None));
        outcome.verify(&disk, &plan, 100);
        let v = outcome.verification.clone().expect("checked");
        assert_eq!(v.sectors, 100);
        assert_eq!(v.bytes_read, 100 * 512);
        assert!(v.passed(), "{v:?}");
        assert!(v.summary().ends_with("all zero."), "{}", v.summary());
        // More samples than written sectors: each written sector once.
        outcome.verify(&disk, &plan, 1 << 20);
        assert_eq!(outcome.verification.as_ref().map(|v| v.sectors), Some(6144));

        let mut report = Report::new(RunKind::Sanitize, disk_record(size));
        report.label = "plan label".to_owned();
        outcome.record_in(&mut report);
        assert_eq!(report.label, "plan label");
        assert!(report.verification.as_ref().is_some_and(VerifyRecord::passed));
        assert!(report.to_text().contains("Read-back check: 6144 sectors"));
    }

    #[test]
    fn the_read_back_check_finds_dropped_writes() {
        let size = 8 * MIB;
        let ranges = [(0, 8 * MIB)];
        let plan = plan_of(size, 512, &[(Phase::FullPass, &ranges)]);
        let mut disk = Dropping {
            inner: filled(size, 512),
            drop_from: 6 * MIB,
        };
        let mut outcome = go(&mut disk, &plan, &options(MIB as usize, None));
        assert!(outcome.completed(), "the device acknowledged every write");
        outcome.verify(&disk, &plan, 64);
        let v = outcome.verification.clone().expect("checked");
        assert_eq!(v.sectors, 64);
        assert_eq!(v.mismatches, 16, "the last quarter was dropped: {v:?}");
        assert_eq!(v.first_mismatch, Some(6 * MIB));
        assert!(!v.passed());
        let mut report = Report::new(RunKind::Sanitize, disk_record(size));
        outcome.record_in(&mut report);
        assert_eq!(report.label, VERIFY_FAILED_LABEL);
        assert!(report
            .to_text()
            .contains("16 not zero, the first at offset 6291456"));
    }

    #[test]
    fn writes_exactly_the_planned_ranges() {
        let size = 8 * MIB;
        let ranges = [
            (4096, 8192),
            (MIB, 4096),
            (2 * MIB, 65_536),
            (3 * MIB, MIB),
            (5 * MIB, 512),
        ];
        let plan = plan_of(
            size,
            512,
            &[
                (Phase::Metadata, &ranges[..2]),
                (Phase::FileHeads, &ranges[2..3]),
                (Phase::Stripes, &ranges[3..]),
            ],
        );
        let mut disk = filled(size, 512);
        let outcome = go(&mut disk, &plan, &options(64 * 1024, None));
        assert!(outcome.completed(), "{:?}", outcome.stop);
        assert_eq!(disk.contents(), &expected(size, &ranges)[..]);
        assert_eq!(outcome.items_written, 5);
        assert_eq!(outcome.bytes_written, 8192 + 4096 + 65_536 + MIB + 512);
        let names: Vec<&str> = outcome.phases.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["filesystem metadata", "file heads", "content stripes"]);
        assert!(outcome.phases.iter().all(|p| p.completed));
        assert_eq!(outcome.phases[0].bytes_written, 8192 + 4096);
        assert_eq!(outcome.phases[2].bytes_written, MIB + 512);
        assert!(outcome.phases[0].finished_at.unix_secs() >= outcome.phases[0].started_at.unix_secs());
        assert!(
            outcome
                .summary(size)
                .starts_with("Overwrote 1.1 MB (13.4% of the disk) in 5 items over "),
            "{}",
            outcome.summary(size)
        );
        assert!(outcome.summary(size).ends_with("; the plan was written in full."));
    }

    #[test]
    fn a_full_plan_from_a_scanned_image_overwrites_every_sector() {
        let size = 8 * MIB;
        let mut img = Image::new(size as usize);
        fixtures::mbr(&mut img, &[(0x06, 2048, 12288)]);
        fixtures::fat(
            &mut img,
            MIB as usize,
            6 * MIB as usize,
            &Fat {
                bits: 16,
                bps: 512,
                spc: 4,
                reserved: 4,
                fats: 2,
                root_entries: 512,
                root_chain: &[],
                label: "VOLUME",
                files: &[],
            },
        );
        img.bytes[2 * MIB as usize..].fill(FILL);
        let mut disk = img.disk(512);
        let layout = fs::scan(&disk).expect("scan");
        let plan = plan::build(&disk.identity(), &bench(100_000_000), &layout, Tier::Full).expect("plan");
        let outcome = go(&mut disk, &plan, &options(MIB as usize, None));
        assert!(outcome.completed(), "{:?}", outcome.stop);
        assert_eq!(outcome.bytes_written, size);
        assert_eq!(outcome.items_written, plan.items);
        assert!(disk.contents().iter().all(|&b| b == 0));
        let names: Vec<&str> = outcome.phases.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["partition tables", "filesystem metadata", "remaining content"]
        );
    }

    #[test]
    fn the_budget_stops_the_run() {
        let size = 64 * MIB;
        let plan = plan_of(size, 512, &[(Phase::FullPass, &[(0, size)])]);
        let mut disk = filled(size, 512);
        let outcome = go(&mut disk, &plan, &options(64 * 1024, Some(Duration::ZERO)));
        assert!(matches!(outcome.stop, Stop::Budget), "{:?}", outcome.stop);
        assert_eq!((outcome.bytes_written, outcome.items_written), (0, 0));
        assert_eq!(outcome.phases.len(), 1);
        assert!(!outcome.phases[0].completed);
        assert_eq!(outcome.phases[0].bytes_written, 0);
        assert!(disk.contents().iter().all(|&b| b == FILL));

        // 50 ms is time for some, not all, of the 1,024 writes of 64 KiB, each of which takes 1 ms or more.
        let mut disk = Slow(disk);
        let outcome = go(
            &mut disk,
            &plan,
            &options(64 * 1024, Some(Duration::from_millis(50))),
        );
        assert!(matches!(outcome.stop, Stop::Budget), "{:?}", outcome.stop);
        assert!(
            outcome.bytes_written > 0 && outcome.bytes_written < size,
            "{}",
            outcome.bytes_written
        );
        assert_eq!(outcome.bytes_written % 65_536, 0);
        assert_eq!(outcome.items_written, 0);
        assert!(!outcome.phases[0].completed);
        assert_eq!(outcome.phases[0].bytes_written, outcome.bytes_written);
        let written = outcome.bytes_written as usize;
        assert!(disk.0.contents()[..written].iter().all(|&b| b == 0));
        assert!(disk.0.contents()[written..].iter().all(|&b| b == FILL));
        assert!(outcome.summary(size).contains("; the budget ran out."));
    }

    /// A RAM disk whose every write takes at least a millisecond, as a drive's would, so that a test with a
    /// budget does not depend on how fast the machine copies memory (a fast one wrote 64 MiB in 3 ms).
    struct Slow(MemDisk);

    impl BlockDevice for Slow {
        fn size_bytes(&self) -> u64 {
            self.0.size_bytes()
        }

        fn sector_bytes(&self) -> u32 {
            self.0.sector_bytes()
        }

        fn identity(&self) -> crate::block::Identity {
            self.0.identity()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            self.0.read_at(offset, buf)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            std::thread::sleep(Duration::from_millis(1));
            self.0.write_at(offset, buf)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.0.flush()
        }
    }

    /// A layout of `size` bytes with `heads` as the first extents of its files and no located
    /// structures, as the write calibration reads it.
    fn layout_of(size: u64, heads: &[(u64, u64)]) -> Layout {
        Layout {
            target: "RAM disk".into(),
            size_bytes: size,
            sector_bytes: 512,
            scheme: fs::Scheme::Mbr,
            disk_id: String::new(),
            partitions: Vec::new(),
            whole_disk: None,
            regions: Vec::new(),
            extents: Vec::new(),
            metadata_bytes: 0,
            file_heads: heads
                .iter()
                .map(|&(offset, len)| fs::FileHead {
                    offset,
                    len,
                    size: len,
                    partition: Some(1),
                    ..fs::FileHead::default()
                })
                .collect(),
            file_bytes: heads.iter().map(|&(_, len)| len).sum(),
            resident_files: 0,
            warnings: Vec::new(),
            table: crate::identity::TablePrint::default(),
        }
    }

    #[test]
    fn the_calibration_zeros_the_largest_files_first_and_measures_the_write_speed() {
        let size = 64 * MIB;
        let mut disk = filled(size, 512);
        // Three files, 3.5 MiB in all, under the tenth of the device the calibration may write: the
        // largest is written first, then the next, within a window a RAM disk never fills; when the
        // files run out, the largest stretch of content between them (from 40.5 MiB to the end) up to
        // the tenth.
        let layout = layout_of(size, &[(MIB, MIB), (20 * MIB, 2 * MIB), (40 * MIB, MIB / 2)]);
        let c = calibrate(&mut disk, &layout, Duration::from_secs(10), MIB as usize)
            .expect("writes")
            .expect("something to write on");
        let tenth = size / 10 / 512 * 512;
        assert_eq!(c.bytes, tenth);
        let past_files = tenth - 7 * MIB / 2;
        assert_eq!(
            c.extents,
            [
                Extent {
                    offset: MIB,
                    len: MIB
                },
                Extent {
                    offset: 20 * MIB,
                    len: 2 * MIB
                },
                Extent {
                    offset: 40 * MIB,
                    len: MIB / 2 + past_files
                }
            ]
        );
        assert!(c.bytes_per_sec >= 1 && c.mean_bytes_per_sec >= 1 && c.elapsed_secs > 0.0);
        // Over in well under the window, so the whole window's rate is the one used.
        assert_eq!(c.bytes_per_sec, c.mean_bytes_per_sec);
        assert!(c.started_at <= c.finished_at);
        let mut bytes = vec![0u8; size as usize];
        disk.read_at(0, &mut bytes).expect("read");
        assert_eq!(
            bytes,
            expected(
                size,
                &[(MIB, MIB), (20 * MIB, 2 * MIB), (40 * MIB, MIB / 2 + past_files)]
            )
        );
        assert_eq!(
            calibration_window(Some(Duration::from_secs(300))),
            Duration::from_secs(15)
        );
        assert_eq!(
            calibration_window(Some(Duration::from_secs(60))),
            Duration::from_secs(3)
        );
        assert_eq!(
            calibration_window(Some(Duration::from_secs(3600))),
            Duration::from_secs(15)
        );
        assert_eq!(calibration_window(None), Duration::from_secs(60));

        // Without located files, the content between the located structures (here all of the
        // device), and no more than a tenth of the device.
        let mut blank = filled(size, 512);
        let c = calibrate(
            &mut blank,
            &layout_of(size, &[]),
            Duration::from_secs(10),
            MIB as usize,
        )
        .expect("writes")
        .expect("something to write on");
        assert_eq!(c.bytes, tenth);
        assert_eq!(
            c.extents,
            [Extent {
                offset: 0,
                len: tenth
            }]
        );
        // The stretches leave the located structures alone: with the first 8 MiB a structure and one
        // file at 10 MiB, the file, then the content after it; nothing before 10 MiB.
        let mut structured = filled(size, 512);
        let mut layout_s = layout_of(size, &[(10 * MIB, MIB)]);
        layout_s.extents = vec![Extent {
            offset: 0,
            len: 8 * MIB,
        }];
        let c = calibrate(&mut structured, &layout_s, Duration::from_secs(10), MIB as usize)
            .expect("writes")
            .expect("something to write on");
        assert_eq!(
            c.extents,
            [Extent {
                offset: 10 * MIB,
                len: tenth
            }]
        );
        let mut bytes = vec![0u8; size as usize];
        structured.read_at(0, &mut bytes).expect("read");
        assert_eq!(bytes, expected(size, &[(10 * MIB, tenth)]));
        // A large file is cut at the tenth too.
        let mut big = filled(size, 512);
        let c = calibrate(
            &mut big,
            &layout_of(size, &[(MIB, 32 * MIB)]),
            Duration::from_secs(10),
            MIB as usize,
        )
        .expect("writes")
        .expect("something to write on");
        assert_eq!(
            c.extents,
            [Extent {
                offset: MIB,
                len: tenth
            }]
        );

        // A write error ends it with the error.
        let mut failing = Failing {
            inner: filled(size, 512),
            fail_from: 21 * MIB,
        };
        let err = calibrate(&mut failing, &layout, Duration::from_secs(10), MIB as usize)
            .expect_err("the device fails");
        assert_eq!((err.phase, err.offset), (Phase::Calibration, 21 * MIB));
    }

    #[test]
    fn a_calibration_phase_is_recorded_and_counted_but_not_written_again() {
        let size = 16 * MIB;
        let mut disk = filled(size, 512);
        // The calibration says it zeroed 1 MiB at 2 MiB; the device still holds FILL there, which
        // shows that the executor does not write it again.
        let mut plan = plan_of(
            size,
            512,
            &[
                (Phase::Calibration, &[(2 * MIB, MIB)]),
                (Phase::PartitionTables, &[(0, 4096)]),
                (Phase::Stripes, &[(8 * MIB, MIB)]),
            ],
        );
        plan.calibration = Some(Calibration {
            bytes: MIB,
            elapsed_secs: 12.0,
            bytes_per_sec: 100_000_000,
            mean_bytes_per_sec: 120_000_000,
            extents: vec![Extent {
                offset: 2 * MIB,
                len: MIB,
            }],
            started_at: Timestamp::from_unix_secs(1_700_000_000),
            finished_at: Timestamp::from_unix_secs(1_700_000_012),
        });
        let for_plan = Options::for_plan(&plan);
        // The calibration's 12 s came off the 300 s budget.
        assert_eq!(for_plan.budget, Some(Duration::from_secs(288)));
        let mut snapshots = Vec::new();
        let outcome = execute(&mut disk, &plan, &options(MIB as usize, None), &mut |p| {
            snapshots.push(p.clone());
            Control::Continue
        })
        .expect("plan built for the device");
        assert!(outcome.completed(), "{:?}", outcome.stop);
        assert_eq!(outcome.phases.len(), 3);
        let first = &outcome.phases[0];
        assert_eq!(first.name, "write calibration");
        assert!(first.completed);
        assert_eq!(first.bytes_written, MIB);
        assert_eq!(first.started_at, Timestamp::from_unix_secs(1_700_000_000));
        assert_eq!(outcome.bytes_written, MIB + 4096 + MIB);
        assert_eq!(outcome.items_written, 3);
        assert!(outcome.elapsed_secs >= 12.0);
        assert_eq!(outcome.more_bytes, 0);
        let mut bytes = vec![0u8; size as usize];
        disk.read_at(0, &mut bytes).expect("read");
        assert_eq!(bytes, expected(size, &[(0, 4096), (8 * MIB, MIB)]));
        // The snapshots count the calibration's bytes as written from the start.
        assert!(snapshots
            .iter()
            .all(|p| p.bytes_written >= MIB && p.planned_bytes == 2 * MIB + 4096));
        assert_eq!(snapshots[0].phase, Phase::Calibration);
        // The read-back check samples the calibration's range as well as the run's, and the device
        // still holds FILL there.
        let mut checked = outcome;
        checked.verify(&disk, &plan, 64);
        let v = checked.verification.as_ref().expect("verified");
        assert!(v.mismatches > 0 && v.first_mismatch.is_some_and(|o| (2 * MIB..3 * MIB).contains(&o)));
    }

    #[test]
    fn the_time_left_goes_into_more_until_the_deadline() {
        let size = 64 * MIB;
        let plan = with_more(
            plan_of(size, 512, &[(Phase::Metadata, &[(0, 4096)])]),
            &[
                (Phase::MoreHeads, &[(MIB, MIB), (4 * MIB, MIB)]),
                (Phase::MoreStripes, &[(8 * MIB, 56 * MIB)]),
            ],
        );
        // Time enough for everything: the plan and both time-left phases are written and recorded.
        let mut disk = filled(size, 512);
        let mut snapshots: Vec<Progress> = Vec::new();
        let outcome = execute(
            &mut disk,
            &plan,
            &options(MIB as usize, Some(Duration::from_secs(60))),
            &mut |p| {
                snapshots.push(p.clone());
                Control::Continue
            },
        )
        .expect("plan built for the device");
        assert!(outcome.completed(), "{:?}", outcome.stop);
        assert_eq!(outcome.bytes_written, 4096 + 58 * MIB);
        assert_eq!(outcome.more_bytes, 58 * MIB);
        assert_eq!(outcome.items_written, 4);
        let names: Vec<&str> = outcome.phases.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(
            names,
            ["filesystem metadata", "deeper into files", "more content stripes"]
        );
        assert!(outcome.phases.iter().all(|p| p.completed));
        assert_eq!(
            disk.contents(),
            expected(
                size,
                &[(0, 4096), (MIB, MIB), (4 * MIB, MIB), (8 * MIB, 56 * MIB)]
            )
        );
        assert!(outcome.summary(size).ends_with(
            "the plan was written in full, and the time left went into 60.8 MB more past the plan."
        ));
        // The snapshots count the time-left phases as they are reached.
        let last = snapshots.last().expect("snapshots");
        assert_eq!(
            (last.phase, last.phase_number, last.phase_count),
            (Phase::MoreStripes, 3, 3)
        );
        assert_eq!((last.items, last.planned_bytes), (4, 4096 + 58 * MIB));
        assert!(snapshots
            .iter()
            .filter(|p| p.phase == Phase::Metadata)
            .all(|p| p.phase_count == 1 && p.planned_bytes == 4096));
        let mut outcome = outcome;
        outcome.verify(&disk, &plan, 64);
        let v = outcome.verification.as_ref().expect("verified");
        assert!(v.passed() && v.sectors == 64, "{v:?}");

        // The time-left switch off: the run ends with the plan however much time is left.
        let mut disk = filled(size, 512);
        let mut off = options(MIB as usize, Some(Duration::from_secs(60)));
        off.use_time_left = false;
        let outcome = go(&mut disk, &plan, &off);
        assert!(outcome.completed() && outcome.more_bytes == 0 && outcome.phases.len() == 1);
        assert_eq!(disk.contents(), expected(size, &[(0, 4096)]));
        assert!(outcome.summary(size).ends_with("the plan was written in full."));

        // Without a budget there is no time left to use.
        let unlimited = Plan {
            budget_secs: None,
            ..plan.clone()
        };
        let mut disk = filled(size, 512);
        let outcome = go(&mut disk, &unlimited, &options(MIB as usize, None));
        assert!(outcome.completed() && outcome.more_bytes == 0 && outcome.phases.len() == 1);
    }

    #[test]
    fn the_deadline_ends_the_time_left_as_completed() {
        let size = 64 * MIB;
        let plan = with_more(
            plan_of(size, 512, &[(Phase::Metadata, &[(0, 4096)])]),
            &[(Phase::MoreStripes, &[(MIB, 63 * MIB)])],
        );
        let mut disk = Slow(filled(size, 512));
        let outcome = go(
            &mut disk,
            &plan,
            &options(64 * 1024, Some(Duration::from_millis(50))),
        );
        // 50 ms is time for the 4 KiB plan and some, not all, of the 63 MiB past it (in 64 KiB writes of
        // 1 ms or more each).
        assert!(outcome.completed(), "{:?}", outcome.stop);
        assert_eq!(outcome.items_written, 1);
        assert!(
            outcome.more_bytes > 0 && outcome.more_bytes < 63 * MIB,
            "{}",
            outcome.more_bytes
        );
        assert_eq!(outcome.more_bytes % 65_536, 0);
        assert_eq!(outcome.bytes_written, 4096 + outcome.more_bytes);
        assert_eq!(outcome.phases.len(), 2);
        assert!(outcome.phases[0].completed && !outcome.phases[1].completed);
        assert_eq!(outcome.phases[1].bytes_written, outcome.more_bytes);
        let written = (MIB + outcome.more_bytes) as usize;
        let c = disk.0.contents();
        assert!(c[..4096].iter().all(|&b| b == 0));
        assert!(c[MIB as usize..written].iter().all(|&b| b == 0));
        assert!(c[written..].iter().all(|&b| b == FILL));
        assert!(outcome
            .summary(size)
            .contains("the plan was written in full, and the time left went into"));
        let mut report = Report::new(RunKind::Sanitize, disk_record(size));
        report.set_plan(&plan);
        outcome.record_in(&mut report);
        assert_eq!(report.label, "test plan");
        assert_eq!(report.phases.len(), 2);
    }

    #[test]
    fn a_failed_write_is_reported_with_its_offset() {
        let size = 8 * MIB;
        let plan = plan_of(
            size,
            512,
            &[
                (Phase::Metadata, &[(0, 4096)]),
                (Phase::Stripes, &[(MIB, MIB), (3 * MIB, MIB), (5 * MIB, MIB)]),
            ],
        );
        let mut disk = Failing {
            inner: filled(size, 512),
            fail_from: 3 * MIB,
        };
        let outcome = go(&mut disk, &plan, &options(64 * 1024, None));
        match &outcome.stop {
            Stop::Error(e) => {
                assert_eq!((e.phase, e.offset, e.len), (Phase::Stripes, 3 * MIB, 65_536));
                assert!(matches!(e.source, BlockError::Io { .. }), "{:?}", e.source);
                assert_eq!(
                    e.to_string(),
                    "writing 65536 bytes at offset 3145728 (content stripes): write 65536 bytes at offset \
                     3145728: simulated device error"
                );
            }
            other => panic!("expected a write error, got {other:?}"),
        }
        assert_eq!(outcome.items_written, 2);
        assert_eq!(outcome.bytes_written, 4096 + MIB);
        assert_eq!(outcome.phases.len(), 2);
        assert!(outcome.phases[0].completed && !outcome.phases[1].completed);
        assert_eq!(outcome.phases[1].bytes_written, MIB);
        assert_eq!(
            disk.inner.contents(),
            &expected(size, &[(0, 4096), (MIB, MIB)])[..]
        );
        assert!(outcome
            .summary(size)
            .contains("; a write failed: writing 65536 bytes at offset 3145728"));
    }

    #[test]
    fn the_callback_can_stop_the_run() {
        let size = 4 * MIB;
        let plan = plan_of(
            size,
            512,
            &[
                (Phase::Metadata, &[(0, 4096)]),
                (Phase::Stripes, &[(MIB, MIB), (3 * MIB, MIB)]),
            ],
        );
        let mut disk = filled(size, 512);
        let mut calls = 0usize;
        let outcome = execute(&mut disk, &plan, &options(64 * 1024, None), &mut |p| {
            calls += 1;
            // Start, one chunk and end of the metadata phase, then the start of the stripes phase.
            if calls == 4 {
                assert_eq!(
                    (p.phase, p.phase_number, p.phase_bytes_written),
                    (Phase::Stripes, 2, 0)
                );
                Control::Stop
            } else {
                Control::Continue
            }
        })
        .expect("plan built for the device");
        assert!(matches!(outcome.stop, Stop::Cancelled), "{:?}", outcome.stop);
        assert_eq!(outcome.phases.len(), 2);
        assert!(outcome.phases[0].completed && !outcome.phases[1].completed);
        assert_eq!(outcome.bytes_written, 4096);
        assert_eq!(disk.contents(), &expected(size, &[(0, 4096)])[..]);
        assert!(outcome
            .summary(size)
            .contains("; the run was stopped on request."));
    }

    #[test]
    fn rests_pause_between_stretches_and_are_recorded() {
        let size = 4 * MIB;
        let plan = plan_of(size, 512, &[(Phase::Stripes, &[(0, MIB), (2 * MIB, MIB)])]);
        let mut disk = filled(size, 512);
        let mut opts = options(256 * 1024, None);
        // A pause before every write but the first: 7 of them, never one after the last write.
        opts.rest = Some(Rest {
            every: Duration::ZERO,
            pause: Duration::from_millis(5),
        });
        let mut resting = 0usize;
        let outcome = execute(&mut disk, &plan, &opts, &mut |p| {
            if p.resting_secs_left.is_some() {
                resting += 1;
            }
            Control::Continue
        })
        .expect("plan built for the device");
        assert!(outcome.completed());
        assert_eq!(disk.contents(), &expected(size, &[(0, MIB), (2 * MIB, MIB)])[..]);
        assert_eq!(outcome.rests.len(), 7);
        assert!(resting >= 7, "{resting}");
        assert!(outcome.rests.iter().all(|r| r.rest_secs >= 0.005));
        assert!(outcome.rests.iter().all(|r| r.stretch_bytes == 256 * 1024));
        let summary = outcome.rest_summary().expect("rested");
        assert!(summary.starts_with("Rested 7 times ("), "{summary}");
        // Seven stretches before the pauses and the one after the last.
        assert_eq!(summary.matches("/s").count(), 8, "{summary}");
        assert!(go(&mut filled(size, 512), &plan, &options(256 * 1024, None))
            .rest_summary()
            .is_none());
    }

    #[test]
    fn the_callback_can_stop_the_run_during_a_rest() {
        let size = 4 * MIB;
        let plan = plan_of(size, 512, &[(Phase::Stripes, &[(0, MIB)])]);
        let mut disk = filled(size, 512);
        let mut opts = options(256 * 1024, None);
        opts.rest = Some(Rest {
            every: Duration::ZERO,
            pause: Duration::from_secs(3600),
        });
        let outcome = execute(&mut disk, &plan, &opts, &mut |p| {
            if p.resting_secs_left.is_some() {
                Control::Stop
            } else {
                Control::Continue
            }
        })
        .expect("plan built for the device");
        assert!(matches!(outcome.stop, Stop::Cancelled), "{:?}", outcome.stop);
        assert_eq!(outcome.bytes_written, 256 * 1024);
        assert_eq!(outcome.rests.len(), 1);
        assert!(outcome.rests[0].rest_secs < 60.0);
    }

    #[test]
    fn progress_snapshots_are_consistent() {
        let size = 4 * MIB;
        let plan = plan_of(
            size,
            512,
            &[
                (Phase::Metadata, &[(0, 4096)]),
                (Phase::Stripes, &[(MIB, 2 * MIB)]),
            ],
        );
        let mut disk = filled(size, 512);
        let mut snapshots: Vec<Progress> = Vec::new();
        let outcome = execute(
            &mut disk,
            &plan,
            &options(256 * 1024, Some(Duration::from_secs(60))),
            &mut |p| {
                snapshots.push(p.clone());
                Control::Continue
            },
        )
        .expect("plan built for the device");
        assert!(outcome.completed());
        // Start and end of each phase plus one report per chunk: one in the metadata phase, eight in
        // the stripes phase.
        assert_eq!(snapshots.len(), 2 + 1 + 2 + 8, "{snapshots:?}");
        assert!(snapshots
            .windows(2)
            .all(|w| w[0].bytes_written <= w[1].bytes_written));
        assert!(snapshots
            .iter()
            .all(|p| p.items == 2 && p.planned_bytes == 4096 + 2 * MIB));
        assert!(snapshots
            .iter()
            .all(|p| p.phase_count == 2 && (1..=2).contains(&p.phase_number)));
        assert!(snapshots
            .iter()
            .all(|p| p.time_left_secs.is_some_and(|t| t <= 60.0)));
        let first = &snapshots[0];
        assert_eq!(
            (first.phase, first.bytes_written, first.position),
            (Phase::Metadata, 0, 0)
        );
        let last = snapshots.last().expect("snapshots");
        assert_eq!(
            (
                last.phase,
                last.phase_bytes_written,
                last.bytes_written,
                last.position,
                last.items_written
            ),
            (Phase::Stripes, 2 * MIB, 4096 + 2 * MIB, 3 * MIB, 2)
        );
        assert!(last.elapsed_secs >= 0.0);
    }

    #[test]
    fn a_read_only_image_refuses_the_first_write() {
        let temp = TempImage::new("write-read-only");
        drop(FileDisk::open_or_create(&temp.0, 2 * MIB, 512).expect("create"));
        let mut image = FileDisk::open(&temp.0, 512).expect("open read-only");
        let plan = plan_of(2 * MIB, 512, &[(Phase::Metadata, &[(4096, 4096)])]);
        let plan = Plan {
            target: image.identity().name,
            ..plan
        };
        let outcome = go(&mut image, &plan, &options(4096, None));
        match &outcome.stop {
            Stop::Error(e) => {
                assert_eq!((e.phase, e.offset, e.len), (Phase::Metadata, 4096, 4096));
                assert!(matches!(e.source, BlockError::ReadOnly { .. }), "{:?}", e.source);
            }
            other => panic!("expected a write error, got {other:?}"),
        }
        assert_eq!(outcome.bytes_written, 0);
    }

    #[test]
    fn a_writable_image_is_overwritten_where_planned() {
        let temp = TempImage::new("write-image");
        let size = 2 * MIB;
        let mut image = FileDisk::open_or_create(&temp.0, size, 512).expect("create");
        image.write_at(0, &vec![FILL; size as usize]).expect("fill");
        let plan = Plan {
            target: image.identity().name,
            ..plan_of(
                size,
                512,
                &[
                    (Phase::Metadata, &[(4096, 8192)]),
                    (Phase::FullPass, &[(MIB, MIB)]),
                ],
            )
        };
        let outcome = go(&mut image, &plan, &options(64 * 1024, None));
        assert!(outcome.completed(), "{:?}", outcome.stop);
        let mut back = vec![0u8; size as usize];
        image.read_at(0, &mut back).expect("read back");
        assert_eq!(back, expected(size, &[(4096, 8192), (MIB, MIB)]));
    }

    #[test]
    fn a_plan_for_another_device_is_refused() {
        let plan = plan_of(16 * MIB, 512, &[(Phase::FullPass, &[(0, 16 * MIB)])]);
        let mut disk = filled(8 * MIB, 512);
        let err = execute(&mut disk, &plan, &options(4096, None), &mut |_| Control::Continue)
            .expect_err("size mismatch");
        assert_eq!(
            err,
            Refusal::WrongDevice {
                plan: "RAM disk".into(),
                plan_bytes: 16 * MIB,
                plan_sector: 512,
                device: "RAM disk".into(),
                device_bytes: 8 * MIB,
                device_sector: 512,
            }
        );
        assert!(err.to_string().ends_with("nothing was written"));
        assert!(disk.contents().iter().all(|&b| b == FILL));
        let mut disk = filled(16 * MIB, 4096);
        let err = execute(&mut disk, &plan, &options(4096, None), &mut |_| Control::Continue)
            .expect_err("sector mismatch");
        assert!(matches!(
            err,
            Refusal::WrongDevice {
                device_sector: 4096,
                ..
            }
        ));
    }

    #[test]
    fn options_follow_the_plan() {
        let plan = plan_of(MIB, 512, &[]);
        let o = Options::for_plan(&plan);
        assert_eq!(o.budget, Some(Duration::from_secs(300)));
        assert_eq!(o.chunk_bytes, DEFAULT_CHUNK_BYTES);
        assert_eq!(o.progress_interval, DEFAULT_PROGRESS_INTERVAL);
        let full = Plan {
            budget_secs: None,
            ..plan
        };
        assert_eq!(Options::for_plan(&full).budget, None);
        let mut disk = filled(MIB, 512);
        let outcome = go(&mut disk, &full, &Options::for_plan(&full));
        assert!(outcome.completed() && outcome.phases.is_empty() && outcome.bytes_written == 0);
    }

    #[test]
    fn the_outcome_is_recorded_in_the_report() {
        let size = 4 * MIB;
        let plan = plan_of(size, 512, &[(Phase::FullPass, &[(0, size)])]);
        let mut disk = filled(size, 512);
        let outcome = go(&mut disk, &plan, &options(64 * 1024, Some(Duration::ZERO)));
        let mut report = Report::new(RunKind::Sanitize, disk_record(size));
        report.set_plan(&plan);
        outcome.record_in(&mut report);
        assert!(!report.read_only);
        assert!(report.finished_at.is_some());
        assert_eq!(report.label, INTERRUPTED_LABEL);
        assert_eq!(report.phases.len(), 1);
        assert_eq!(
            report.notes.last().map(String::as_str),
            Some(outcome.summary(size).as_str())
        );
        let text = report.to_text();
        assert!(
            text.contains("Run: sanitization. Interrupted overwrite"),
            "{text}"
        );
        assert!(text.contains("remaining content: "), "{text}");
        assert!(text.contains(", 0.0 B written, stopped early"), "{text}");
        assert!(text.contains("the budget ran out"), "{text}");
        let back = Report::from_json(&report.to_json().expect("json")).expect("parses");
        assert_eq!(back, report);

        let outcome = go(&mut disk, &plan, &options(MIB as usize, None));
        let mut report = Report::new(RunKind::Sanitize, disk_record(size));
        report.set_plan(&plan);
        outcome.record_in(&mut report);
        assert_eq!(report.label, "test plan");
        assert!(
            report.to_text().contains("4.2 MB written, completed"),
            "{}",
            report.to_text()
        );
    }

    #[test]
    fn patches_are_written_only_over_the_bytes_they_were_planned_for() {
        let mut disk = filled(64 * 1024, 512);
        let mut writer = Writer::new(&mut disk, 4096, None);
        // 200 bytes across the end of sector 2: sectors 2 and 3 are read and written back whole.
        let wrote = writer
            .compare_and_write(Phase::Metadata, 1400, 200, |old| {
                (old.iter().all(|&b| b == FILL)).then(|| vec![0x11; 200])
            })
            .expect("write");
        assert_eq!(wrote, Patch::Written);
        // The same check now fails: the bytes changed, so the second patch is left alone.
        let wrote = writer
            .compare_and_write(Phase::Metadata, 1400, 200, |old| {
                (old.iter().all(|&b| b == FILL)).then(|| vec![0x22; 200])
            })
            .expect("write");
        assert_eq!(wrote, Patch::Skipped);
        // A replacement of the wrong length is never written.
        let wrote = writer
            .compare_and_write(Phase::Metadata, 4096, 512, |_| Some(vec![0; 100]))
            .expect("write");
        assert_eq!(wrote, Patch::Skipped);
        assert_eq!(
            (
                writer.bytes_written,
                writer.bytes_read,
                writer.skipped,
                writer.position
            ),
            (1024, 1024 + 1024 + 512, 2, 2048)
        );
        let mut want = vec![FILL; 64 * 1024];
        want[1400..1600].fill(0x11);
        assert_eq!(disk.contents(), want.as_slice());
    }

    /// A RAM disk that counts its reads and writes.
    struct Counting {
        inner: MemDisk,
        reads: std::cell::Cell<usize>,
        writes: Vec<(u64, usize)>,
    }

    impl BlockDevice for Counting {
        fn size_bytes(&self) -> u64 {
            self.inner.size_bytes()
        }

        fn sector_bytes(&self) -> u32 {
            self.inner.sector_bytes()
        }

        fn identity(&self) -> crate::block::Identity {
            self.inner.identity()
        }

        fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<(), BlockError> {
            self.reads.set(self.reads.get() + 1);
            self.inner.read_at(offset, buf)
        }

        fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), BlockError> {
            self.writes.push((offset, buf.len()));
            self.inner.write_at(offset, buf)
        }

        fn flush(&mut self) -> Result<(), BlockError> {
            self.inner.flush()
        }
    }

    /// Patches in sectors 2, 3, 4 (the third left alone) and 8 of a 512-byte-sector disk.
    const NEARBY: [(u64, usize); 4] = [(1024, 512), (1536, 512), (2148, 50), (4096, 512)];

    fn all_but_the_third(i: usize, old: &[u8]) -> Option<Vec<u8>> {
        (i != 2 && old.iter().all(|&b| b == FILL)).then(|| vec![0x11; old.len()])
    }

    #[test]
    fn nearby_patches_are_read_once_and_neighbouring_sectors_written_at_once() {
        let mut disk = Counting {
            inner: filled(64 * 1024, 512),
            reads: std::cell::Cell::new(0),
            writes: Vec::new(),
        };
        let mut writer = Writer::new(&mut disk, 4096, None);
        let mut outcome = Vec::new();
        writer
            .compare_and_write_many(Phase::Metadata, &NEARBY, all_but_the_third, &mut outcome)
            .expect("write");
        use Patch::{Skipped, Written};
        assert_eq!(outcome, [Written, Written, Skipped, Written]);
        assert_eq!(
            (
                writer.bytes_written,
                writer.bytes_read,
                writer.skipped,
                writer.position
            ),
            (1536, 3584, 1, 4608)
        );
        // One read of sectors 2 to 8; sectors 2 and 3 in one write, sector 8 in another, 4 to 7 never.
        assert_eq!(disk.reads.get(), 1);
        assert_eq!(disk.writes, [(1024, 1024), (4096, 512)]);
        let mut want = vec![FILL; 64 * 1024];
        want[1024..2048].fill(0x11);
        want[4096..4608].fill(0x11);
        assert_eq!(disk.inner.contents(), want.as_slice());
    }

    #[test]
    fn a_failed_write_among_nearby_patches_counts_only_what_landed() {
        let mut failing = Failing {
            inner: filled(64 * 1024, 512),
            fail_from: 4096,
        };
        let mut writer = Writer::new(&mut failing, 4096, None);
        let mut outcome = Vec::new();
        let result = writer.compare_and_write_many(Phase::Metadata, &NEARBY, all_but_the_third, &mut outcome);
        match result {
            Err(Stop::Error(e)) => assert_eq!((e.offset, e.len), (4096, 512)),
            other => panic!("expected a write error, got {other:?}"),
        }
        // The first write landed; the patch left alone before the failed one still counts.
        assert_eq!(outcome, [Patch::Written, Patch::Written, Patch::Skipped]);
        assert_eq!((writer.bytes_written, writer.skipped), (1024, 1));
        // Past the deadline nothing is read or written.
        let mut writer = Writer::new(&mut failing, 4096, Some(Instant::now()));
        outcome.clear();
        assert!(matches!(
            writer.compare_and_write_many(Phase::Metadata, &NEARBY, all_but_the_third, &mut outcome),
            Err(Stop::Budget)
        ));
        assert!(outcome.is_empty());
    }

    #[test]
    fn pieces_that_are_empty_already_are_not_written_again() {
        const K: u64 = 1024;
        let mut disk = filled(512 * K, 512);
        disk.write_at(64 * K, &[0; 128 * 1024]).expect("zeros");
        disk.write_at(256 * K, &[0xFF; 64 * 1024]).expect("erased");
        let mut writer = Writer::new(&mut disk, 256 * 1024, None);
        let mut offset = 0;
        let mut written = Vec::new();
        while offset < 512 * K {
            let (len, runs) = writer
                .zero_unless_empty(Phase::FullPass, offset, 512 * K, 64 * 1024)
                .expect("write");
            written.extend(runs);
            offset += len;
        }
        // Each chunk of 256 KiB read once; its pieces with data written, neighbours together.
        assert_eq!(written, [(0, 64 * K), (192 * K, 64 * K), (320 * K, 192 * K)]);
        assert_eq!(
            (writer.bytes_written, writer.bytes_read, writer.skipped),
            (320 * K, 512 * K, 3)
        );
        // The erased piece stays 0xFF; everything else is zeros now.
        let mut want = expected(512 * K, &[(0, 512 * K)]);
        want[256 * 1024..320 * 1024].fill(0xFF);
        assert_eq!(disk.contents(), want.as_slice());
    }

    #[test]
    fn the_writer_stops_at_the_deadline_and_reports_failed_writes() {
        let mut disk = filled(64 * 1024, 512);
        let mut writer = Writer::new(&mut disk, 4096, Some(Instant::now()));
        assert!(matches!(writer.zero(Phase::FullPass, 0, 4096), Err(Stop::Budget)));
        assert!(matches!(
            writer.compare_and_write(Phase::Metadata, 0, 512, |_| Some(vec![0; 512])),
            Err(Stop::Budget)
        ));
        assert_eq!(writer.bytes_written, 0);
        let mut failing = Failing {
            inner: filled(64 * 1024, 512),
            fail_from: 8192,
        };
        let mut writer = Writer::new(&mut failing, 4096, None);
        assert_eq!(writer.zero(Phase::FullPass, 4096, 16_384).expect("write"), 4096);
        match writer.zero(Phase::FullPass, 8192, 16_384) {
            Err(Stop::Error(e)) => assert_eq!((e.phase, e.offset, e.len), (Phase::FullPass, 8192, 4096)),
            other => panic!("expected a write error, got {other:?}"),
        }
    }
}
