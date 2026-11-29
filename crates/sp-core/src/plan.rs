//! Planner: the ordered work list of a sanitization. [`build`] turns the benchmark, the read-only layout
//! scan and a tier into sector-aligned write items grouped into phases, in the order of the pipeline in
//! `docs/02`: partition tables and their backups first, then filesystem metadata and its backups, then
//! the rest of the device, in full when the budget allows one complete pass or as evenly spaced stripes
//! that use up the budget. Items never overlap and are sorted by offset within a phase, except that
//! phase 3 runs in file-class priority order (see [`crate::filetype`]), sorted within each class. File heads
//! (phase 3) come between the metadata and the content whenever no complete pass fits: the first bytes
//! of every file the scan located, as much per file as the budget allows. [`preview`] is the quick
//! display-only estimate that needs no layout. Nothing here writes.

use crate::bench::BenchResult;
use crate::block::Identity;
use crate::devices::MediaType;
use crate::extent::{complement, covers, merge, round_up, subtract};
use crate::filetype::{FileClass, Priority};
use crate::fs::{self, Extent, Layout, Region};
use crate::report::{human_rate, human_size, Timestamp};
use std::fmt;
use std::str::FromStr;
use std::time::Duration;

const MIB: u64 = 1 << 20;
/// Content stripes start on this boundary, a multiple of every supported sector size, unless a content
/// range cuts them.
const STRIPE_ALIGN: u64 = MIB;
/// Bounds of the stripe length derived from the access time; the cap on the stripe count may raise it.
const MIN_STRIPE_BYTES: u64 = MIB;
const MAX_STRIPE_BYTES: u64 = 64 * MIB;
/// Most stripes in one plan, so that a work list stays a few megabytes at worst.
const MAX_STRIPES: u64 = 50_000;
/// A stripe moves at least this many access times' worth of data, so seeking stays a small share.
const STRIPE_ACCESS_FACTOR: f64 = 4.0;
/// Access time per separate write assumed when the benchmark measured no random reads.
const DEFAULT_ACCESS_SECS: f64 = 0.010;
/// Largest gap between two structures of one phase that is written through instead of skipped.
const MAX_BRIDGE_BYTES: u64 = MIB;
/// Head lengths tried for phase 3, smallest first; the whole first extent follows the last.
const HEAD_LADDER: [u64; 19] = [
    4 << 10,
    8 << 10,
    16 << 10,
    32 << 10,
    64 << 10,
    128 << 10,
    256 << 10,
    512 << 10,
    1 << 20,
    2 << 20,
    4 << 20,
    8 << 20,
    16 << 20,
    32 << 20,
    64 << 20,
    128 << 20,
    256 << 20,
    512 << 20,
    1 << 30,
];
/// Rounds of shrinking the evenly spaced subset of files when the smallest heads do not fit the budget.
const HEAD_SUBSET_ROUNDS: u32 = 10;
/// Share of a budget's time, after the write calibration, that the plan leaves unplanned. The time left
/// list fills it, so nothing is lost; without it an exact estimate ends the run a second inside its
/// plan (on a 250 GB SSD, 0.25 GB of 6.4 GB of stripes; docs/06, seventh run).
pub(crate) const PLAN_MARGIN: f64 = 0.05;

/// Start of the Full tier's label; [`full_label`] adds what the pass cannot reach.
const FULL_LABEL: &str =
    "Full overwrite: one complete pass over the disk (NIST SP 800-88 Rev. 2 Clear technique";
const FITS_LABEL: &str =
    "Time-budgeted overwrite: one complete pass is estimated to fit the budget (the Full \
                          tier, without a time limit, is the NIST SP 800-88 Rev. 2 Clear technique)";
const PARTIAL_LABEL: &str = "Time-budgeted partial overwrite: not a NIST SP 800-88 Clear";
const READ_BENCH_NOTE: &str = "Estimate from a read benchmark: write throughput is usually similar on \
                               rotational disks and may be lower on solid-state disks.";
/// The finding of docs/06 for every tier that does not cover the whole disk.
const TEXT_NOTE: &str = "Text survives partial tiers: plain text, CSV, logs, mail and source code need no header, \
                         so fragments of them can be carved from any part of the disk this tier does not reach \
                         (measured in docs/06). Only the Full tier overwrites every sector.";
const SSD_NOTE: &str =
    "Solid-state disk: a firmware sanitize command (a NIST SP 800-88 Purge technique) is the \
                        recommended path; an overwrite does not reach spare areas. The estimate is for \
                        information only.";

/// The Full tier's label, with the limits of the pass on this kind of device: the spare areas of flash
/// (NIST SP 800-88 Rev. 2, sections 3.1.1 and 4.5.2), and on a physical disk the areas an HPA or DCO hides.
/// A disk that does not say what it is may be flash (USB sticks, card readers).
fn full_label(media: MediaType, physical: bool) -> String {
    let spare = match media {
        MediaType::Ssd => Some("the spare areas of flash"),
        MediaType::Unknown if physical => Some("any spare areas of flash"),
        MediaType::Unknown | MediaType::Hdd => None,
    };
    let hidden = physical.then_some("areas hidden by an HPA or DCO");
    let limits: Vec<&str> = spare.into_iter().chain(hidden).collect();
    if limits.is_empty() {
        format!("{FULL_LABEL})")
    } else {
        format!("{FULL_LABEL}; does not reach {})", limits.join(" or "))
    }
}

/// Time budgets offered to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    /// About five minutes.
    Quick,
    /// About twenty minutes.
    Standard,
    /// About one hour.
    Thorough,
    /// A budget of the user's choice, in minutes ([`Tier::MIN_CUSTOM_MINUTES`] to
    /// [`Tier::MAX_CUSTOM_MINUTES`]).
    Custom(u32),
    /// Complete single-pass overwrite (the Clear technique of NIST SP 800-88 Rev. 2).
    Full,
}

impl Tier {
    /// The preset tiers in the order shown to the user.
    pub const ALL: [Tier; 4] = [Tier::Quick, Tier::Standard, Tier::Thorough, Tier::Full];

    /// Shortest custom budget, minutes.
    pub const MIN_CUSTOM_MINUTES: u32 = 1;

    /// Longest custom budget, minutes (one week).
    pub const MAX_CUSTOM_MINUTES: u32 = 7 * 24 * 60;

    /// A custom tier of `minutes`, clamped to the allowed range.
    #[must_use]
    pub fn custom(minutes: u32) -> Self {
        Self::Custom(minutes.clamp(Self::MIN_CUSTOM_MINUTES, Self::MAX_CUSTOM_MINUTES))
    }

    /// Time budget of the tier, or `None` for the complete pass.
    #[must_use]
    pub fn budget(self) -> Option<Duration> {
        match self {
            Self::Quick => Some(Duration::from_secs(5 * 60)),
            Self::Standard => Some(Duration::from_secs(20 * 60)),
            Self::Thorough => Some(Duration::from_secs(60 * 60)),
            Self::Custom(minutes) => Some(Duration::from_secs(u64::from(minutes) * 60)),
            Self::Full => None,
        }
    }

    /// Lower-case name used on the command line and in JSON.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Quick => "quick",
            Self::Standard => "standard",
            Self::Thorough => "thorough",
            Self::Custom(_) => "custom",
            Self::Full => "full",
        }
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Custom(minutes) => f.pad(&format!("custom ({minutes} min)")),
            _ => f.pad(self.name()),
        }
    }
}

/// A tier that is not `quick`, `standard`, `thorough`, `full` or a number of minutes.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "unknown tier `{0}`: expected quick, standard, thorough, full, or a budget in minutes such as 45 or \
     custom:45 (1 to 10080)"
)]
pub struct UnknownTier(pub String);

impl FromStr for Tier {
    type Err = UnknownTier;

    /// `quick`, `standard`, `thorough` and `full`, or a custom budget written as `45`, `45m`, `45min`,
    /// `custom:45` or `custom=45`.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s.trim();
        if let Some(t) = Tier::ALL
            .into_iter()
            .find(|t| t.name().eq_ignore_ascii_case(text))
        {
            return Ok(t);
        }
        let lower = text.to_ascii_lowercase();
        let minutes = lower
            .strip_prefix("custom:")
            .or_else(|| lower.strip_prefix("custom="))
            .unwrap_or(&lower);
        let minutes = minutes
            .strip_suffix("min")
            .or_else(|| minutes.strip_suffix('m'))
            .unwrap_or(minutes)
            .trim();
        match minutes.parse::<u32>() {
            Ok(n) if (Tier::MIN_CUSTOM_MINUTES..=Tier::MAX_CUSTOM_MINUTES).contains(&n) => {
                Ok(Tier::Custom(n))
            }
            _ => Err(UnknownTier(s.to_owned())),
        }
    }
}

/// A phase of the pipeline: what a group of work items overwrites.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Phase {
    /// Before phase 1, after the confirmation: the short write of zeros that measures the write speed
    /// the plan is timed with (see [`Calibration`]); its items are written before the plan is built.
    Calibration,
    /// Phase 1: partition tables and their backups.
    PartitionTables,
    /// Phase 2: filesystem metadata and its backups.
    Metadata,
    /// Phase 3: the first bytes of every file the scan located, planned when no complete pass fits the
    /// budget.
    FileHeads,
    /// Phase 4: evenly spaced stripes across content that the budget cannot cover in full.
    Stripes,
    /// Phase 5: all remaining content, sequentially, when the budget allows one complete pass.
    FullPass,
    /// In the time left when the plan is done before the deadline: deeper into the files, class by
    /// class in the order of phase 3, until the deadline.
    MoreHeads,
    /// In the time left after that: more content stripes, until the deadline.
    MoreStripes,
    /// Free-space overwrite, stage 1: the records of deleted files (directory entries, MFT records).
    DeletedRecords,
    /// Free-space overwrite, stage 2: the first clusters of deleted files, by type and newest first.
    DeletedHeads,
    /// Free-space overwrite, stage 3 (flash): a read scan of the free space for what still holds data.
    ReadScan,
    /// Free-space overwrite, stage 4 (flash): the free clusters the read scan found holding data.
    CarvableData,
    /// Free-space overwrite, stage 5: the rest of the free space, coarse to fine.
    FreeSpace,
}

impl Phase {
    /// Number of the phase in its pipeline, 1 to 5: the planned overwrite's or the free-space
    /// overwrite's; 0 for the write calibration before phase 1.
    #[must_use]
    pub fn number(self) -> u8 {
        match self {
            Self::Calibration => 0,
            Self::PartitionTables | Self::DeletedRecords => 1,
            Self::Metadata | Self::DeletedHeads => 2,
            Self::FileHeads | Self::MoreHeads | Self::ReadScan => 3,
            Self::Stripes | Self::MoreStripes | Self::CarvableData => 4,
            Self::FullPass | Self::FreeSpace => 5,
        }
    }

    /// Name of the phase as shown to the user.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Calibration => "write calibration",
            Self::PartitionTables => "partition tables",
            Self::Metadata => "filesystem metadata",
            Self::FileHeads => "file heads",
            Self::Stripes => "content stripes",
            Self::FullPass => "remaining content",
            Self::MoreHeads => "deeper into files",
            Self::MoreStripes => "more content stripes",
            Self::DeletedRecords => "deleted-file records",
            Self::DeletedHeads => "deleted-file starts",
            Self::ReadScan => "read scan",
            Self::CarvableData => "data found",
            Self::FreeSpace => "free space",
        }
    }
}

impl fmt::Display for Phase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.pad(self.title())
    }
}

/// One write of the work list: `len` bytes at `offset`, both multiples of the sector size.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorkItem {
    /// Byte offset on the device.
    pub offset: u64,
    /// Length in bytes.
    pub len: u64,
    /// The structures the item overwrites, for example `partition 1: boot sector, $MFT (run 1 of 2)`;
    /// empty for content.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub what: String,
}

impl WorkItem {
    /// Byte offset just past the item.
    #[must_use]
    pub fn end(&self) -> u64 {
        self.offset + self.len
    }

    /// The item's byte range.
    #[must_use]
    pub fn extent(&self) -> Extent {
        Extent {
            offset: self.offset,
            len: self.len,
        }
    }

    fn content(e: Extent) -> Self {
        Self {
            offset: e.offset,
            len: e.len,
            what: String::new(),
        }
    }
}

/// The work of one phase: its items in offset order.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PhasePlan {
    /// Which phase.
    pub phase: Phase,
    /// The writes, sorted by offset, non-overlapping.
    pub items: Vec<WorkItem>,
    /// Bytes the items cover.
    pub bytes: u64,
    /// Estimated time of the phase in seconds: transfer plus one access time per item.
    pub estimated_secs: f64,
    /// True when the phase covers everything of its kind: every located structure, or all remaining
    /// content. False when the budget cut it.
    pub complete: bool,
}

impl PhasePlan {
    fn new(phase: Phase, items: Vec<WorkItem>, complete: bool, cost: &Cost) -> Self {
        let bytes = items.iter().map(|i| i.len).sum();
        let estimated_secs = cost.of_items(&items);
        Self {
            phase,
            items,
            bytes,
            estimated_secs,
            complete,
        }
    }

    /// The phase without its items.
    #[must_use]
    pub fn summary(&self) -> PhaseSummary {
        PhaseSummary {
            phase: self.phase,
            items: self.items.len(),
            bytes: self.bytes,
            estimated_secs: self.estimated_secs,
            complete: self.complete,
        }
    }
}

/// The short write of zeros made after the confirmation and before the plan is built: what it wrote,
/// how fast, and where. The plan is timed with its write speed instead of the read benchmark's, and
/// what it zeroed counts as covered. See [`crate::write::calibrate`].
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Calibration {
    /// Bytes written.
    pub bytes: u64,
    /// Seconds from the first write to the end of the flush.
    pub elapsed_secs: f64,
    /// Write throughput the plan is timed with, bytes per second: the rate of the second half of the
    /// window, which lies past the write cache of a solid-state disk when the window is long enough;
    /// the rate of the whole window when the writes ended before its second half.
    pub bytes_per_sec: u64,
    /// Write throughput over the whole window, bytes per second.
    pub mean_bytes_per_sec: u64,
    /// What was zeroed: sector-aligned, sorted, non-overlapping.
    pub extents: Vec<Extent>,
    /// When the writes started.
    pub started_at: Timestamp,
    /// When the flush ended.
    pub finished_at: Timestamp,
}

impl Calibration {
    /// The write speed to time a plan with on a device of `size` bytes: [`Self::bytes_per_sec`] scaled
    /// down by how much slower the read benchmark found the whole device than the place the calibration
    /// wrote. A rotational disk writes its inner tracks at about half the speed of its outer ones, and a
    /// calibration over a few files near the start measures the outer ones only (disk 12: 153.5 MB/s
    /// measured at its start, 114 MB/s for the stripes spread over it; docs/06). Never scaled up: a
    /// solid-state disk reads trimmed space faster than it writes anything.
    #[must_use]
    pub fn pass_bytes_per_sec(&self, bench: &BenchResult, size: u64) -> u64 {
        let bytes: u64 = self.extents.iter().map(|e| e.len).sum();
        if bytes == 0 || size == 0 {
            return self.bytes_per_sec;
        }
        // Where the calibration wrote, as a fraction of the device: the byte-weighted mean of the
        // middles of its extents.
        let at = self
            .extents
            .iter()
            .map(|e| (e.offset as f64 + e.len as f64 / 2.0) * e.len as f64)
            .sum::<f64>()
            / bytes as f64
            / size as f64;
        let start = bench.sequential_start_bytes_per_sec as f64;
        let middle = bench.sequential_middle_bytes_per_sec as f64;
        let end = bench.sequential_end_bytes_per_sec as f64;
        let read_there = if at <= 0.5 {
            start + (middle - start) * at * 2.0
        } else {
            middle + (end - middle) * (at - 0.5) * 2.0
        };
        let pass = bench.sequential_bytes_per_sec as f64;
        if read_there <= 0.0 || pass <= 0.0 || pass >= read_there {
            return self.bytes_per_sec;
        }
        ((self.bytes_per_sec as f64 * pass / read_there) as u64).max(1)
    }

    /// The note of a plan timed with this calibration at `timed_bps` ([`Self::pass_bytes_per_sec`]).
    #[must_use]
    pub fn note(&self, timed_bps: u64) -> String {
        let how = if self.bytes_per_sec == self.mean_bytes_per_sec {
            String::new()
        } else {
            format!(
                " in the second half of that time ({} over all of it, the first part of a write often \
                 going to a cache)",
                human_rate(self.mean_bytes_per_sec)
            )
        };
        let scaled = if timed_bps < self.bytes_per_sec {
            format!(
                "; timed at {} for writes spread over the disk, which the read benchmark found {:.0}% \
                 slower as a whole than where the calibration wrote",
                human_rate(timed_bps),
                (1.0 - timed_bps as f64 / self.bytes_per_sec as f64) * 100.0
            )
        } else {
            String::new()
        };
        format!(
            "Estimate from a write calibration: {} of zeros written over the largest files and stretches of content in {:.1} s, \
             {}{how}{scaled}; the access time per write comes from the read benchmark.",
            human_size(self.bytes),
            self.elapsed_secs,
            human_rate(self.bytes_per_sec)
        )
    }
}

/// A [`PhasePlan`] without its items, for reports.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PhaseSummary {
    /// Which phase.
    pub phase: Phase,
    /// Number of writes.
    pub items: usize,
    /// Bytes the items cover.
    pub bytes: u64,
    /// Estimated time of the phase in seconds.
    pub estimated_secs: f64,
    /// True when the phase covers everything of its kind.
    pub complete: bool,
}

/// The ordered work list for one device and tier. `Plan` carries every item; [`PlanSummary`] is the same
/// record with each phase reduced to its counts, for reports.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Plan<P = PhasePlan> {
    /// Name of the device (`disk 1`, `image D:\tmp\test.img`).
    pub target: String,
    /// Operating-system disk number when the device is a physical disk; `None` for a virtual disk.
    pub disk_number: Option<u32>,
    /// Capacity of the device in bytes.
    pub disk_size_bytes: u64,
    /// Logical sector size of the device in bytes; every item is aligned to it.
    pub sector_bytes: u32,
    /// Rotational or solid-state.
    pub media: MediaType,
    /// The tier the plan is for.
    pub tier: Tier,
    /// The tier's time budget in seconds; `None` for the complete pass.
    pub budget_secs: Option<u64>,
    /// Sequential throughput assumed for every write, bytes per second (from the benchmark).
    pub sequential_bytes_per_sec: u64,
    /// Time assumed for every separate write on top of its transfer (seek and latency), seconds, from the
    /// random-read benchmark.
    pub access_secs: f64,
    /// Estimated duration of one full sequential pass over the device, seconds (rounded up).
    pub full_pass_secs: u64,
    /// The phases in the order they run; phases without work are left out.
    pub phases: Vec<P>,
    /// Number of writes in all phases.
    pub items: usize,
    /// Bytes all phases cover together.
    pub planned_bytes: u64,
    /// Share of the device the plan covers, 0.0 to 1.0.
    pub coverage: f64,
    /// Estimated running time in seconds: the sum of the phases, never more than the budget.
    pub estimated_secs: f64,
    /// True when the plan overwrites every sector of the device.
    pub complete: bool,
    /// True for the Full tier: a complete single-pass overwrite without a time limit, the Clear technique
    /// of NIST SP 800-88 Rev. 2. Whether the result is accepted is the owner's decision.
    pub nist_clear: bool,
    /// Standards label shown next to the tier.
    pub label: String,
    /// Caveats shown with the plan.
    pub notes: Vec<String>,
    /// What phase 3 covers of each file class, in priority order; empty when phase 3 is not part of
    /// the plan.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub file_classes: Vec<ClassPlan>,
    /// Extensions the user put before every built-in class, lower case without the dot.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_extensions: Vec<String>,
    /// What the run goes on with when the plan is done before the deadline, until the deadline: the
    /// estimate comes from a read benchmark, so a drive that writes faster leaves time. In order:
    /// deeper into the files, class by class as in phase 3, then more content stripes; each is estimated
    /// at up to the whole budget again. Empty when the plan has no budget or covers the whole device.
    #[serde(default = "Vec::new", skip_serializing_if = "Vec::is_empty")]
    pub more: Vec<P>,
    /// The write calibration the plan is timed with, when one was made: its writes are the plan's
    /// first phase, [`Phase::Calibration`], already written when the plan is built. `None` for a plan
    /// timed with the read benchmark (a dry run, or a run with assumed speeds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration: Option<Calibration>,
}

/// What phase 3 covers of one file class.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ClassPlan {
    /// The class.
    pub class: FileClass,
    /// Located files of the class.
    pub files: usize,
    /// Files whose first bytes the plan overwrites.
    pub covered_files: usize,
    /// Bytes planned per file from its start before the cut at its first extent; `None` for the whole
    /// first extent (the whole file when it is not fragmented).
    pub head_bytes: Option<u64>,
    /// Files of the class whose type needs the whole first extent (ZIP containers, databases, plain
    /// text, frame-synchronized media) and whose whole first extent the plan overwrites.
    #[serde(default)]
    pub whole_extent_files: usize,
}

impl ClassPlan {
    /// How far the plan reaches into the files of the class, for the user.
    #[must_use]
    pub fn depth_text(&self) -> String {
        let depth = match self.head_bytes {
            _ if self.covered_files == 0 => return "not reached".to_owned(),
            None => "whole files".to_owned(),
            Some(n) => format!("first {}", human_size(n)),
        };
        let depth = if self.covered_files == self.files {
            depth
        } else {
            format!("{depth} of {} of {} files", self.covered_files, self.files)
        };
        match self.whole_extent_files {
            0 => depth,
            _ if self.head_bytes.is_none() => depth,
            n => format!(
                "{depth}; whole files for {n} container, database and text file{}",
                plural(n)
            ),
        }
    }
}

/// A [`Plan`] with each phase reduced to its counts.
pub type PlanSummary = Plan<PhaseSummary>;

impl Plan {
    /// The plan without its items.
    #[must_use]
    pub fn summary(&self) -> PlanSummary {
        Plan {
            target: self.target.clone(),
            disk_number: self.disk_number,
            disk_size_bytes: self.disk_size_bytes,
            sector_bytes: self.sector_bytes,
            media: self.media,
            tier: self.tier,
            budget_secs: self.budget_secs,
            sequential_bytes_per_sec: self.sequential_bytes_per_sec,
            access_secs: self.access_secs,
            full_pass_secs: self.full_pass_secs,
            phases: self.phases.iter().map(PhasePlan::summary).collect(),
            items: self.items,
            planned_bytes: self.planned_bytes,
            coverage: self.coverage,
            estimated_secs: self.estimated_secs,
            complete: self.complete,
            nist_clear: self.nist_clear,
            label: self.label.clone(),
            notes: self.notes.clone(),
            file_classes: self.file_classes.clone(),
            custom_extensions: self.custom_extensions.clone(),
            more: self.more.iter().map(PhasePlan::summary).collect(),
            calibration: self.calibration.clone(),
        }
    }

    /// Every item of the plan in running order, with its phase; [`Plan::more`] is not part of it.
    pub fn work(&self) -> impl Iterator<Item = (Phase, &WorkItem)> {
        self.phases
            .iter()
            .flat_map(|p| p.items.iter().map(move |i| (p.phase, i)))
    }

    /// Every item of [`Plan::more`] in running order, with its phase.
    pub fn more_work(&self) -> impl Iterator<Item = (Phase, &WorkItem)> {
        self.more
            .iter()
            .flat_map(|p| p.items.iter().map(move |i| (p.phase, i)))
    }

    /// Bytes [`Plan::more`] holds.
    #[must_use]
    pub fn more_bytes(&self) -> u64 {
        self.more.iter().map(|p| p.bytes).sum()
    }
}

/// Display-only estimate for one device and tier: no work list, nothing written.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct PlanPreview {
    /// Name of the device the estimate refers to (`disk 1`, `image D:\tmp\test.img`).
    pub target: String,
    /// Operating-system disk number when the device is a physical disk; `None` for a virtual disk.
    pub disk_number: Option<u32>,
    /// Capacity of the device in bytes.
    pub disk_size_bytes: u64,
    /// Rotational or solid-state.
    pub media: MediaType,
    /// The tier the estimate is for.
    pub tier: Tier,
    /// Sequential throughput assumed for the pass, bytes per second (from the benchmark).
    pub sequential_bytes_per_sec: u64,
    /// Estimated duration of one full sequential pass over the device, seconds (rounded up).
    pub full_pass_secs: u64,
    /// The tier's time budget in seconds; `None` for the complete pass.
    pub budget_secs: Option<u64>,
    /// Estimated running time: the budget, or the full pass when that is shorter.
    pub estimated_secs: u64,
    /// Bytes one sequential pass could cover within the budget.
    pub covered_bytes: u64,
    /// Share of the device one sequential pass could cover within the budget, 0.0 to 1.0.
    pub coverage: f64,
    /// True when the tier is a complete single-pass overwrite (the Clear technique of NIST SP 800-88
    /// Rev. 2).
    pub nist_clear: bool,
    /// Standards label shown next to the tier.
    pub label: String,
    /// Caveats shown with the estimate.
    pub notes: Vec<String>,
}

/// Errors from the planner.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanError {
    /// The device holds the running operating system.
    #[error("{target} holds the running operating system and is never selectable")]
    SystemDisk {
        /// Name of the device.
        target: String,
    },
    /// The operating system reported no capacity.
    #[error("{target}: capacity unknown, so no pass can be estimated")]
    UnknownSize {
        /// Name of the device.
        target: String,
    },
    /// The benchmark measured no throughput.
    #[error("{target}: the benchmark measured no throughput, so no pass can be estimated")]
    NoThroughput {
        /// Name of the device.
        target: String,
    },
    /// The layout scan describes another device or capacity.
    #[error(
        "{target}: the layout scan describes {layout} ({layout_bytes} bytes), not this device \
         ({size_bytes} bytes)"
    )]
    WrongLayout {
        /// Name of the device.
        target: String,
        /// Name of the device the layout was scanned from.
        layout: String,
        /// Capacity recorded in the layout.
        layout_bytes: u64,
        /// Capacity of the device.
        size_bytes: u64,
    },
}

/// Estimate what one sequential pass over the device `target` could cover within the budget of `tier` at
/// the throughput measured by `bench`. Refuses the system disk. Display only: nothing is written.
pub fn preview(target: &Identity, bench: &BenchResult, tier: Tier) -> Result<PlanPreview, PlanError> {
    let name = || target.name.clone();
    if target.is_system {
        return Err(PlanError::SystemDisk { target: name() });
    }
    let size = target.size_bytes;
    if size == 0 {
        return Err(PlanError::UnknownSize { target: name() });
    }
    let bps = bench.sequential_bytes_per_sec;
    if bps == 0 {
        return Err(PlanError::NoThroughput { target: name() });
    }
    let full_pass_secs = size.div_ceil(bps);
    let budget_secs = tier.budget().map(|d| d.as_secs());
    let (covered_bytes, estimated_secs) = match budget_secs {
        Some(budget) => (bps.saturating_mul(budget).min(size), budget.min(full_pass_secs)),
        None => (size, full_pass_secs),
    };
    let coverage = covered_bytes as f64 / size as f64;
    let nist_clear = tier == Tier::Full;
    let label = if nist_clear {
        full_label(target.media, target.disk_number.is_some())
    } else {
        PARTIAL_LABEL.to_owned()
    };
    let mut notes = vec![READ_BENCH_NOTE.to_owned()];
    if !nist_clear && covered_bytes == size {
        notes.push("One complete pass fits within this budget.".to_owned());
    }
    if covered_bytes < size {
        notes.push(TEXT_NOTE.to_owned());
    }
    if target.media == MediaType::Ssd {
        notes.push(SSD_NOTE.to_owned());
    }
    Ok(PlanPreview {
        target: name(),
        disk_number: target.disk_number,
        disk_size_bytes: size,
        media: target.media,
        tier,
        sequential_bytes_per_sec: bps,
        full_pass_secs,
        budget_secs,
        estimated_secs,
        covered_bytes,
        coverage,
        nist_clear,
        label,
        notes,
    })
}

/// Build the work list for `tier` on `target` from the benchmark and the layout scan of the same device.
///
/// Partition tables come first, then filesystem metadata, each as coalesced extents sorted by offset;
/// a gap between two structures that costs less to write than a separate access is written through. A
/// phase that does not fit the remaining budget keeps its smallest structures. The rest of the device
/// follows as one sequential pass when it fits; otherwise the file heads come next, as much of every
/// located file as the budget allows (see [`HEAD_LADDER`]), and then evenly spaced content stripes use
/// up the budget. Refuses the system disk. Nothing is written.
pub fn build(target: &Identity, bench: &BenchResult, layout: &Layout, tier: Tier) -> Result<Plan, PlanError> {
    build_with(target, bench, layout, tier, &Priority::default())
}

/// [`build`] with the user's file-type priority: phase 3 overwrites the first bytes of the files with
/// the extensions of `priority` first, then those of every built-in class in the order of
/// [`FileClass::ALL`], and then goes deeper into the files class by class in the same order.
pub fn build_with(
    target: &Identity,
    bench: &BenchResult,
    layout: &Layout,
    tier: Tier,
    priority: &Priority,
) -> Result<Plan, PlanError> {
    build_inner(target, bench, layout, tier, priority, None)
}

/// [`build_with`] timed with a write calibration instead of the read benchmark's throughput: the
/// calibration's writes become the plan's first phase (already written), its elapsed time comes off
/// the budget, and every later item lies outside what it zeroed. The access time per write still comes
/// from `bench`.
pub fn build_calibrated(
    target: &Identity,
    bench: &BenchResult,
    layout: &Layout,
    tier: Tier,
    priority: &Priority,
    calibration: Calibration,
) -> Result<Plan, PlanError> {
    build_inner(target, bench, layout, tier, priority, Some(calibration))
}

fn build_inner(
    target: &Identity,
    bench: &BenchResult,
    layout: &Layout,
    tier: Tier,
    priority: &Priority,
    calibration: Option<Calibration>,
) -> Result<Plan, PlanError> {
    let name = || target.name.clone();
    if target.is_system {
        return Err(PlanError::SystemDisk { target: name() });
    }
    let size = target.size_bytes;
    if size == 0 {
        return Err(PlanError::UnknownSize { target: name() });
    }
    if layout.size_bytes != size {
        return Err(PlanError::WrongLayout {
            target: name(),
            layout: layout.target.clone(),
            layout_bytes: layout.size_bytes,
            size_bytes: size,
        });
    }
    let bps = calibration.as_ref().map_or(bench.sequential_bytes_per_sec, |c| {
        c.pass_bytes_per_sec(bench, size)
    });
    if bps == 0 {
        return Err(PlanError::NoThroughput { target: name() });
    }
    let cost = Cost {
        bps: bps as f64,
        ..Cost::of_bench(bench)
    };
    let bridge_bytes = ((cost.access_secs * cost.bps) as u64).min(MAX_BRIDGE_BYTES);
    let budget_secs = tier.budget().map(|d| d.as_secs());
    let mut time_left = budget_secs.map_or(f64::INFINITY, |s| s as f64);
    let mut phases: Vec<PhasePlan> = Vec::new();
    let mut notes = Vec::new();
    let mut covered: Vec<Extent> = Vec::new();
    let mut file_classes: Vec<ClassPlan> = Vec::new();
    // The calibration's writes: the first phase, already written, its time spent.
    if let Some(c) = &calibration {
        let items: Vec<WorkItem> = merge(c.extents.clone())
            .into_iter()
            .map(|e| WorkItem {
                offset: e.offset,
                len: e.len,
                what: "write calibration".to_owned(),
            })
            .collect();
        if !items.is_empty() {
            covered = items.iter().map(WorkItem::extent).collect();
            let mut planned = PhasePlan::new(Phase::Calibration, items, true, &cost);
            planned.estimated_secs = c.elapsed_secs;
            phases.push(planned);
        }
        time_left = (time_left - c.elapsed_secs).max(0.0);
    }
    time_left *= 1.0 - PLAN_MARGIN;
    for (phase, region_phase) in [
        (Phase::PartitionTables, fs::Phase::PartitionTable),
        (Phase::Metadata, fs::Phase::Metadata),
    ] {
        let located = structure_items(layout, region_phase, &covered, bridge_bytes);
        if located.is_empty() {
            continue;
        }
        let total = located.len();
        let (items, complete) = fit(located, time_left, &cost);
        if !complete {
            notes.push(format!(
                "The {phase} phase does not fit in the budget: the {} smallest of its {total} structures \
                 are kept.",
                items.len()
            ));
        }
        if items.is_empty() {
            continue;
        }
        covered = merge(
            covered
                .iter()
                .copied()
                .chain(items.iter().map(WorkItem::extent))
                .collect(),
        );
        let planned = PhasePlan::new(phase, items, complete, &cost);
        time_left = (time_left - planned.estimated_secs).max(0.0);
        phases.push(planned);
    }
    let content = complement(&covered, size);
    let content_bytes: u64 = content.iter().map(|e| e.len).sum();
    let mut more: Vec<PhasePlan> = Vec::new();
    if content_bytes > 0 {
        let whole: Vec<WorkItem> = content.iter().map(|e| WorkItem::content(*e)).collect();
        if cost.of_items(&whole) <= time_left {
            phases.push(PhasePlan::new(Phase::FullPass, whole, true, &cost));
        } else {
            let total = layout.file_heads.len();
            let groups = HeadGroups::new(layout, priority, bridge_bytes);
            let mut depths = vec![Depth::None; groups.groups.len()];
            if total == 0 {
                notes.push(
                    "File heads (phase 3): none located by the scan (not every filesystem is walked for \
                     files); the content stripes stand in for them."
                        .to_owned(),
                );
            } else {
                let heads = head_items(&groups, &covered, time_left, &cost);
                file_classes = heads.classes;
                depths = heads.depths;
                if heads.items.is_empty() {
                    let all_zeroed = layout
                        .file_heads
                        .iter()
                        .all(|h| covers(&covered, h.offset, h.len));
                    notes.push(if all_zeroed {
                        "File heads: the write calibration already zeroed the first extent of every \
                         located file."
                            .to_owned()
                    } else {
                        "File heads: no time left in the budget after the partition tables and \
                         filesystem metadata."
                            .to_owned()
                    });
                } else {
                    notes.push(head_note(&file_classes, heads.items.len()));
                    covered = merge(
                        covered
                            .iter()
                            .copied()
                            .chain(heads.items.iter().map(WorkItem::extent))
                            .collect(),
                    );
                    let complete = file_classes.iter().all(|c| c.covered_files == c.files);
                    let planned = PhasePlan::new(Phase::FileHeads, heads.items, complete, &cost);
                    time_left = (time_left - planned.estimated_secs).max(0.0);
                    phases.push(planned);
                }
            }
            let content = complement(&covered, size);
            let content_bytes: u64 = content.iter().map(|e| e.len).sum();
            let items = stripes(&content, time_left, &cost, u64::from(layout.sector_bytes));
            if items.is_empty() {
                notes.push(
                    "The budget leaves no time for content after the partition tables and filesystem \
                     metadata."
                        .to_owned(),
                );
            } else {
                let largest = items.iter().map(|i| i.len).max().unwrap_or(0);
                notes.push(format!(
                    "Content stripes: {} evenly spaced writes of up to {} across {} of content.",
                    items.len(),
                    human_size(largest),
                    human_size(content_bytes)
                ));
                phases.push(PhasePlan::new(Phase::Stripes, items, false, &cost));
            }
            // The time left when the plan is done before the deadline: the estimate comes from a read
            // benchmark, and a drive that writes faster leaves time. Deeper into the files in the order
            // of phase 3, then more stripes, each list estimated at up to the whole budget again.
            if let Some(budget) = budget_secs {
                let cap = budget as f64;
                let mut done = merge(
                    covered
                        .iter()
                        .copied()
                        .chain(phases.iter().flat_map(|p| p.items.iter().map(WorkItem::extent)))
                        .collect(),
                );
                let deeper = more_head_items(&groups, &depths, &done, &cost, cap);
                if !deeper.is_empty() {
                    done = merge(
                        done.iter()
                            .copied()
                            .chain(deeper.iter().map(WorkItem::extent))
                            .collect(),
                    );
                    more.push(PhasePlan::new(Phase::MoreHeads, deeper, false, &cost));
                }
                let rest = complement(&done, size);
                let items = stripes(&rest, cap, &cost, u64::from(layout.sector_bytes));
                if !items.is_empty() {
                    more.push(PhasePlan::new(Phase::MoreStripes, items, false, &cost));
                }
                if !more.is_empty() {
                    notes.push(format!(
                        "When the plan is done before the deadline, the run goes on until the deadline: {}; \
                         the report records what was reached.",
                        more.iter()
                            .map(|p| format!(
                                "{} ({} in {} writes)",
                                p.phase,
                                human_size(p.bytes),
                                p.items.len()
                            ))
                            .collect::<Vec<_>>()
                            .join(", then ")
                    ));
                }
            }
        }
    }
    let items = phases.iter().map(|p| p.items.len()).sum();
    let planned_bytes = phases.iter().map(|p| p.bytes).sum::<u64>();
    let estimated_secs = phases.iter().map(|p| p.estimated_secs).sum::<f64>();
    let coverage = planned_bytes as f64 / size as f64;
    let complete = planned_bytes == size;
    let nist_clear = tier == Tier::Full;
    let label = if nist_clear {
        full_label(target.media, target.disk_number.is_some())
    } else if complete {
        FITS_LABEL.to_owned()
    } else {
        PARTIAL_LABEL.to_owned()
    };
    let mut all_notes = vec![calibration
        .as_ref()
        .map_or_else(|| READ_BENCH_NOTE.to_owned(), |c| c.note(bps))];
    if complete && !nist_clear {
        all_notes.push(
            "One complete pass is estimated to fit the budget. The run stops when the budget ends, so \
             slower writing than estimated leaves the pass partial; the report records the coverage \
             reached."
                .to_owned(),
        );
    }
    if !complete {
        all_notes.push(format!(
            "{} ({:.1}% of the disk) is outside this plan and keeps its content; only the Full tier \
             overwrites every sector.",
            human_size(size - planned_bytes),
            (1.0 - coverage) * 100.0
        ));
        let whole_total = layout.file_heads.iter().filter(|h| h.whole_extent).count();
        let whole_done: usize = file_classes.iter().map(|c| c.whole_extent_files).sum();
        if whole_total > whole_done {
            all_notes.push(format!(
                "{} of {whole_total} text, database and container files are not overwritten whole; parts of \
                 their content past the planned bytes stay readable to carving tools.",
                whole_total - whole_done
            ));
        }
        all_notes.push(TEXT_NOTE.to_owned());
    }
    all_notes.append(&mut notes);
    if target.media == MediaType::Ssd {
        all_notes.push(SSD_NOTE.to_owned());
    }
    if nist_clear && target.disk_number.is_some() {
        all_notes.push(
            "Host-protected and device-configuration-overlay areas, if the disk has them, are not reset \
             in this version."
                .to_owned(),
        );
    }
    Ok(Plan {
        target: name(),
        disk_number: target.disk_number,
        disk_size_bytes: size,
        sector_bytes: layout.sector_bytes,
        media: target.media,
        tier,
        budget_secs,
        sequential_bytes_per_sec: bps,
        access_secs: cost.access_secs,
        full_pass_secs: size.div_ceil(bps),
        phases,
        items,
        planned_bytes,
        coverage,
        estimated_secs,
        complete,
        nist_clear,
        label,
        notes: all_notes,
        file_classes,
        custom_extensions: priority.custom.clone(),
        more,
        calibration,
    })
}

/// The note that says what phase 3 covers, class by class.
fn head_note(classes: &[ClassPlan], writes: usize) -> String {
    let parts: Vec<String> = classes
        .iter()
        .map(|c| format!("{} ({} files): {}", c.class, c.files, c.depth_text()))
        .collect();
    format!(
        "File heads in priority order, in {writes} writes: the first bytes of every file class by class, \
         then deeper into the files in the same order. {}.",
        parts.join("; ")
    )
}

/// The time model: transfer at the sequential rate plus one access per separate write.
pub(crate) struct Cost {
    pub(crate) bps: f64,
    pub(crate) access_secs: f64,
}

impl Cost {
    /// The time model of `bench`: its pass throughput, and 1 / its random IOPS as the access time of a
    /// separate write ([`DEFAULT_ACCESS_SECS`] when it measured none).
    pub(crate) fn of_bench(bench: &BenchResult) -> Self {
        Self {
            bps: bench.sequential_bytes_per_sec.max(1) as f64,
            access_secs: if bench.random_4k_iops > 0 {
                1.0 / f64::from(bench.random_4k_iops)
            } else {
                DEFAULT_ACCESS_SECS
            },
        }
    }

    /// [`Cost::of_bench`] for writes made in offset order: 1 / the ordered IOPS as the access time when the
    /// benchmark measured them and they are faster than its random reads.
    pub(crate) fn of_bench_ordered(bench: &BenchResult) -> Self {
        let cost = Self::of_bench(bench);
        if bench.ordered_4k_iops > bench.random_4k_iops {
            Self {
                access_secs: 1.0 / f64::from(bench.ordered_4k_iops),
                ..cost
            }
        } else {
            cost
        }
    }

    pub(crate) fn of(&self, len: u64) -> f64 {
        len as f64 / self.bps + self.access_secs
    }

    fn of_items(&self, items: &[WorkItem]) -> f64 {
        items.iter().map(|i| self.of(i.len)).sum()
    }
}

/// The regions of `phase` coalesced into items (gaps of at most `bridge_bytes` written through), minus
/// what earlier phases already cover, each named after the structures it holds.
fn structure_items(
    layout: &Layout,
    phase: fs::Phase,
    covered: &[Extent],
    bridge_bytes: u64,
) -> Vec<WorkItem> {
    let mut regions: Vec<&Region> = layout.regions.iter().filter(|r| r.phase == phase).collect();
    regions.sort_by_key(|r| (r.offset, r.len));
    let extents = merge(
        regions
            .iter()
            .map(|r| Extent {
                offset: r.offset,
                len: r.len,
            })
            .collect(),
    );
    subtract(&bridge(extents, bridge_bytes), covered)
        .into_iter()
        .map(|e| WorkItem {
            offset: e.offset,
            len: e.len,
            what: describe(&regions, e),
        })
        .collect()
}

/// The structures of `regions` (sorted by offset) that overlap `e`, grouped by partition:
/// `boot record (MBR)`, `partition 1: boot sector, $MFT (run 1 of 2); partition 2: boot sector`.
fn describe(regions: &[&Region], e: Extent) -> String {
    let mut out = String::new();
    let mut group: Option<Option<u32>> = None;
    let mut names: Vec<String> = Vec::new();
    for r in regions
        .iter()
        .filter(|r| r.offset < e.offset + e.len && r.end() > e.offset)
    {
        if group != Some(r.partition) {
            if !out.is_empty() {
                out.push_str("; ");
            }
            if let Some(n) = r.partition {
                out.push_str(&format!("partition {n}: "));
            }
            group = Some(r.partition);
            names.clear();
        }
        let name = r.to_string();
        if names.contains(&name) {
            continue;
        }
        if !names.is_empty() {
            out.push_str(", ");
        }
        out.push_str(&name);
        names.push(name);
    }
    out
}

/// Keep `items` whole when they fit `time_left`; otherwise keep the smallest ones that do, in offset
/// order, and report the cut.
fn fit(mut items: Vec<WorkItem>, time_left: f64, cost: &Cost) -> (Vec<WorkItem>, bool) {
    if cost.of_items(&items) <= time_left {
        return (items, true);
    }
    items.sort_by_key(|i| (i.len, i.offset));
    let mut kept = Vec::new();
    let mut used = 0.0;
    for item in items {
        let c = cost.of(item.len);
        if used + c > time_left {
            break;
        }
        used += c;
        kept.push(item);
    }
    kept.sort_by_key(|i| i.offset);
    (kept, false)
}

/// Phase 3 as planned: the writes and what they cover.
struct HeadPlan {
    /// The writes in running order: class by class in priority order, sorted by offset within a class.
    items: Vec<WorkItem>,
    /// What the writes cover of each class that has files, in priority order.
    classes: Vec<ClassPlan>,
    /// The depth reached per group of [`HeadGroups`], for the time-left list ([`more_head_items`]).
    depths: Vec<Depth>,
}

/// The file heads of a layout grouped for phase 3: two groups per class, group `2 * rank` for the files
/// whose first bytes are what matters and group `2 * rank + 1` for the files whose type needs the whole
/// first extent ([`fs::FileHead::whole_extent`]).
struct HeadGroups<'a> {
    heads: &'a [fs::FileHead],
    sector: u64,
    /// Allocation unit per partition (`None` for a filesystem without partition table).
    units: Vec<(Option<u32>, u64)>,
    groups: Vec<Vec<usize>>,
    /// The ranks (class positions) that have files, in priority order.
    ranks: Vec<usize>,
    /// Heads closer together than this are written through.
    bridge_bytes: u64,
}

impl<'a> HeadGroups<'a> {
    fn new(layout: &'a Layout, priority: &Priority, bridge_bytes: u64) -> Self {
        let heads = &layout.file_heads;
        let units = layout
            .partitions
            .iter()
            .map(|p| {
                (
                    Some(p.number),
                    p.filesystem.as_ref().map_or(0, |f| u64::from(f.block_bytes)),
                )
            })
            .chain(layout.whole_disk.iter().map(|f| (None, u64::from(f.block_bytes))))
            .collect();
        let mut groups: Vec<Vec<usize>> = vec![Vec::new(); FileClass::ALL.len() * 2];
        for (i, h) in heads.iter().enumerate() {
            let rank = priority.class_of(&h.ext, h.class).rank();
            groups[rank * 2 + usize::from(h.whole_extent)].push(i);
        }
        let ranks = (0..FileClass::ALL.len())
            .filter(|&r| !groups[r * 2].is_empty() || !groups[r * 2 + 1].is_empty())
            .collect();
        Self {
            heads,
            sector: u64::from(layout.sector_bytes),
            units,
            groups,
            ranks,
            bridge_bytes,
        }
    }

    /// The allocation unit of `partition`, at least a sector.
    fn unit(&self, partition: Option<u32>) -> u64 {
        self.units
            .iter()
            .find(|(p, _)| *p == partition)
            .map_or(self.sector, |(_, u)| (*u).max(self.sector))
    }

    /// The first `depth` bytes of head `h` (at least one allocation unit, whole sectors, at most the first
    /// extent), or the whole first extent for `None`.
    fn span(&self, h: &fs::FileHead, depth: Option<u64>) -> Extent {
        Extent {
            offset: h.offset,
            len: match depth {
                Some(n) => h.len.min(round_up(n.max(self.unit(h.partition)), self.sector)),
                None => h.len,
            },
        }
    }

    /// The extents group `g` covers at `depth`.
    fn extents(&self, g: usize, depth: Depth) -> Vec<Extent> {
        let files = &self.groups[g];
        match depth {
            Depth::None => Vec::new(),
            Depth::Subset(fraction) => files
                .iter()
                .enumerate()
                .filter(|&(k, _)| chosen(k, fraction))
                .map(|(_, &i)| self.span(&self.heads[i], Some(HEAD_LADDER[0])))
                .collect(),
            Depth::Head(n) => files
                .iter()
                .map(|&i| self.span(&self.heads[i], Some(n)))
                .collect(),
            Depth::Whole => files.iter().map(|&i| self.span(&self.heads[i], None)).collect(),
        }
    }

    /// The items for one depth per group, class by class in rank order, each class minus `covered` and
    /// everything before it. One write per file (or per bridged run of files), so going deeper costs no
    /// extra seek.
    fn build(&self, depths: &[Depth], covered: &[Extent]) -> Vec<WorkItem> {
        let mut done: Vec<Extent> = covered.to_vec();
        let mut items: Vec<WorkItem> = Vec::new();
        for &r in &self.ranks {
            let mut extents: Vec<Extent> = Vec::new();
            for g in [r * 2, r * 2 + 1] {
                extents.extend(self.extents(g, depths[g]));
            }
            let fresh = fresh_heads(merge(extents), self.bridge_bytes, &done);
            if fresh.is_empty() {
                continue;
            }
            done = merge(done.iter().copied().chain(fresh.iter().copied()).collect());
            let label = FileClass::ALL[r].title();
            items.extend(fresh.into_iter().map(|e| WorkItem {
                offset: e.offset,
                len: e.len,
                what: label.to_owned(),
            }));
        }
        items
    }

    /// The groups in the order phase 3 goes deeper: the files whose type needs the whole first extent,
    /// class by class, then every other file class by class.
    fn deeper_order(&self) -> impl Iterator<Item = usize> + '_ {
        self.ranks
            .iter()
            .map(|&r| r * 2 + 1)
            .chain(self.ranks.iter().map(|&r| r * 2))
    }
}

/// Whether file `k` of a group is in the evenly spaced subset of share `fraction`.
fn chosen(k: usize, fraction: f64) -> bool {
    ((k + 1) as f64 * fraction).floor() > (k as f64 * fraction).floor()
}

/// The builder of the time-left list past phase 3: the slices between one depth and the next, group by
/// group, each minus everything written before, until the items are estimated at `cap_secs`.
struct Deeper<'a> {
    groups: &'a HeadGroups<'a>,
    cost: &'a Cost,
    cap_secs: f64,
    depths: Vec<Depth>,
    done: Vec<Extent>,
    items: Vec<WorkItem>,
    used: f64,
}

impl Deeper<'_> {
    /// Take group `g` to depth `d`, item by item while the cap allows; false once the cap is reached
    /// (the list then ends with the item that reached it).
    fn to(&mut self, g: usize, d: Depth) -> bool {
        self.depths[g] = d;
        let extents = self.groups.extents(g, d);
        let fresh = fresh_heads(merge(extents), self.groups.bridge_bytes, &self.done);
        if fresh.is_empty() {
            return true;
        }
        let label = FileClass::ALL[g / 2].title();
        let mut taken: Vec<Extent> = Vec::new();
        for e in fresh {
            if self.used >= self.cap_secs {
                break;
            }
            self.used += self.cost.of(e.len);
            taken.push(e);
            self.items.push(WorkItem {
                offset: e.offset,
                len: e.len,
                what: label.to_owned(),
            });
        }
        // The slices taken are disjoint from `done` and from each other: one merge for the lot.
        self.done = merge(self.done.iter().copied().chain(taken).collect());
        self.used < self.cap_secs
    }
}

/// What the time left goes to past phase 3, in running order: first the smallest head of every file of
/// the classes phase 3 did not reach whole (an evenly spaced subset becomes every file), then deeper
/// into the files group by group in the order of phase 3's deeper step, one rung of [`HEAD_LADDER`] at
/// a time up to the whole first extent. Each item is the slice between two depths of one file (or a
/// bridged run), minus `covered`; the list stops once it is estimated at `cap_secs`.
fn more_head_items(
    groups: &HeadGroups,
    depths: &[Depth],
    covered: &[Extent],
    cost: &Cost,
    cap_secs: f64,
) -> Vec<WorkItem> {
    let smallest = HEAD_LADDER[0];
    let mut deeper = Deeper {
        groups,
        cost,
        cap_secs,
        depths: depths.to_vec(),
        done: merge(covered.to_vec()),
        items: Vec::new(),
        used: 0.0,
    };
    for &r in &groups.ranks {
        for g in [r * 2, r * 2 + 1] {
            if groups.groups[g].is_empty() || matches!(deeper.depths[g], Depth::Head(_) | Depth::Whole) {
                continue;
            }
            if !deeper.to(g, Depth::Head(smallest)) {
                return deeper.items;
            }
        }
    }
    for g in groups.deeper_order() {
        if groups.groups[g].is_empty() {
            continue;
        }
        loop {
            let next = match deeper.depths[g] {
                Depth::Whole => break,
                Depth::Head(n) => HEAD_LADDER
                    .iter()
                    .copied()
                    .find(|&s| s > n)
                    .map_or(Depth::Whole, Depth::Head),
                Depth::None | Depth::Subset(_) => Depth::Head(smallest),
            };
            if !deeper.to(g, next) {
                return deeper.items;
            }
        }
    }
    deeper.items
}

/// How far phase 3 goes into the files of one class.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Depth {
    /// Not reached.
    None,
    /// The first bytes of an evenly spaced share (0 to 1) of the files.
    Subset(f64),
    /// The first `n` bytes of every file (at least one allocation unit).
    Head(u64),
    /// The whole first extent of every file.
    Whole,
}

/// The file heads of `layout` minus `covered`, class by class in priority order (the user's
/// extensions in `priority` first, then [`FileClass::ALL`]). The smallest head of [`HEAD_LADDER`] (at
/// least one allocation unit) of every file of each class is planned in turn; when that does not fit
/// `time_left`, an evenly spaced subset of the class where the budget runs out and nothing of the
/// classes after it. Only when the first bytes of every class fit do the files go deeper: first the
/// files whose type needs the whole first extent ([`fs::FileHead::whole_extent`]), class by class, then
/// every other file class by class, each to the largest head length of the ladder, or the whole first
/// extent, that still fits. The
/// writes run class by class, each file in one write; heads closer together than `bridge_bytes` are
/// written through.
fn head_items(groups: &HeadGroups, covered: &[Extent], time_left: f64, cost: &Cost) -> HeadPlan {
    let ranks = &groups.ranks;
    let smallest = HEAD_LADDER[0];
    let build = |depths: &[Depth]| groups.build(depths, covered);
    let fits = |depths: &[Depth]| cost.of_items(&build(depths)) <= time_left;
    let set = |depths: &mut [Depth], r: usize, d: Depth| {
        depths[r * 2] = d;
        depths[r * 2 + 1] = d;
    };
    let mut depths = vec![Depth::None; groups.groups.len()];
    // The first bytes of every class in priority order.
    let mut headers_complete = true;
    for &r in ranks {
        set(&mut depths, r, Depth::Head(smallest));
        if fits(&depths) {
            continue;
        }
        headers_complete = false;
        let total = cost.of_items(&build(&depths)).max(f64::MIN_POSITIVE);
        let before = {
            let mut d = depths.clone();
            set(&mut d, r, Depth::None);
            cost.of_items(&build(&d))
        };
        let mut fraction = ((time_left - before) / (total - before).max(f64::MIN_POSITIVE)).clamp(0.0, 1.0);
        set(&mut depths, r, Depth::None);
        for _ in 0..HEAD_SUBSET_ROUNDS {
            if fraction <= 0.0 {
                break;
            }
            let mut d = depths.clone();
            set(&mut d, r, Depth::Subset(fraction));
            if fits(&d) {
                depths = d;
                break;
            }
            fraction *= 0.8;
        }
        break;
    }
    // Deeper: first the files whose type needs the whole first extent, class by class, then every other
    // file class by class; each group gets the largest step of the ladder (then the whole first extent)
    // that fits, found by bisection since the cost grows with the step.
    if headers_complete {
        let steps: Vec<Depth> = HEAD_LADDER[1..]
            .iter()
            .map(|&n| Depth::Head(n))
            .chain(std::iter::once(Depth::Whole))
            .collect();
        for g in groups.deeper_order() {
            if groups.groups[g].is_empty() {
                continue;
            }
            let (mut lo, mut hi) = (0usize, steps.len());
            while lo < hi {
                let mid = (lo + hi) / 2;
                let mut d = depths.clone();
                d[g] = steps[mid];
                if fits(&d) {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            if lo > 0 {
                depths[g] = steps[lo - 1];
            }
        }
    }
    let items = build(&depths);
    let groups = &groups.groups;
    let covered_of = |g: usize| match depths[g] {
        Depth::None => 0,
        Depth::Subset(fraction) => (0..groups[g].len()).filter(|&k| chosen(k, fraction)).count(),
        Depth::Head(_) | Depth::Whole => groups[g].len(),
    };
    let classes = ranks
        .iter()
        .map(|&r| {
            let (plain, whole) = (r * 2, r * 2 + 1);
            // The depth shown for the class is that of its ordinary files, when it has any.
            let shown = if groups[plain].is_empty() { whole } else { plain };
            let head_bytes = match depths[shown] {
                Depth::None | Depth::Subset(_) => Some(smallest),
                Depth::Head(n) => Some(n),
                Depth::Whole => None,
            };
            ClassPlan {
                class: FileClass::ALL[r],
                files: groups[plain].len() + groups[whole].len(),
                covered_files: covered_of(plain) + covered_of(whole),
                head_bytes,
                whole_extent_files: if depths[whole] == Depth::Whole {
                    groups[whole].len()
                } else {
                    0
                },
            }
        })
        .collect();
    HeadPlan {
        items,
        classes,
        depths,
    }
}

/// Evenly spaced stripes over `content` (sorted, disjoint, `sector`-aligned) that use up `time_left`:
/// the stripe length keeps the access time a small share of each write, the count is capped, and
/// stripes are aligned to [`STRIPE_ALIGN`] where a range allows it and to `sector` always.
fn stripes(content: &[Extent], time_left: f64, cost: &Cost, sector: u64) -> Vec<WorkItem> {
    let total: u64 = content.iter().map(|e| e.len).sum();
    if total == 0 || time_left <= 0.0 {
        return Vec::new();
    }
    let per_access = (cost.bps * cost.access_secs * STRIPE_ACCESS_FACTOR) as u64;
    let mut stripe = round_up(per_access, MIB).clamp(MIN_STRIPE_BYTES, MAX_STRIPE_BYTES);
    let count = |stripe: u64| (time_left / cost.of(stripe)).floor() as u64;
    let mut n = count(stripe);
    if n > MAX_STRIPES {
        let budget_bytes = (time_left * cost.bps).min(total as f64) as u64;
        stripe = round_up(budget_bytes / MAX_STRIPES, MIB).max(stripe);
        n = count(stripe);
    }
    let n = n.min(total.div_ceil(stripe));
    if n == 0 {
        return Vec::new();
    }
    let period = total as f64 / n as f64;
    // Positions along the content are kept on sector boundaries, so that a stripe cut by the end of a
    // range stays sector-aligned in its next range too.
    let aligned = |v: u64| v / sector * sector;
    let mut items: Vec<WorkItem> = Vec::new();
    let mut range = 0usize;
    let mut range_start = 0u64;
    for i in 0..n {
        let v_start = aligned((i as f64 * period) as u64);
        let v_limit = if i + 1 < n {
            aligned(((i + 1) as f64 * period) as u64)
        } else {
            total
        };
        let v_end = v_start.saturating_add(stripe).min(v_limit).min(total);
        let mut v = v_start;
        while v < v_end {
            while range_start + content[range].len <= v {
                range_start += content[range].len;
                range += 1;
            }
            let r = content[range];
            let range_end = r.offset + r.len;
            let floor = items.last().map_or(r.offset, |p| p.end().max(r.offset));
            let start = ((r.offset + (v - range_start)) / STRIPE_ALIGN * STRIPE_ALIGN).max(floor);
            let end = start.saturating_add(v_end - v).min(range_end);
            if end > start {
                items.push(WorkItem::content(Extent {
                    offset: start,
                    len: end - start,
                }));
            }
            v = v_end.min(range_start + r.len);
        }
    }
    let mut total_cost = cost.of_items(&items);
    while total_cost > time_left {
        match items.pop() {
            Some(last) => total_cost -= cost.of(last.len),
            None => break,
        }
    }
    items
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// Join consecutive `extents` (sorted and disjoint) whose gap is at most `gap` bytes.
fn bridge(extents: Vec<Extent>, gap: u64) -> Vec<Extent> {
    let mut out: Vec<Extent> = Vec::with_capacity(extents.len());
    for e in extents {
        match out.last_mut() {
            Some(last) if e.offset - (last.offset + last.len) <= gap => {
                last.len = e.offset + e.len - last.offset;
            }
            _ => out.push(e),
        }
    }
    out
}

/// The writes for `heads` (sorted and disjoint): bridged over gaps of at most `gap` bytes, minus `done`,
/// keeping only the pieces that hold some of the heads. A gap between two heads already written, by the
/// write calibration for instance, is left alone instead of being written on its own.
fn fresh_heads(heads: Vec<Extent>, gap: u64, done: &[Extent]) -> Vec<Extent> {
    let pieces = subtract(&bridge(heads.clone(), gap), done);
    let mut i = 0;
    pieces
        .into_iter()
        .filter(|e| {
            while i < heads.len() && heads[i].offset + heads[i].len <= e.offset {
                i += 1;
            }
            i < heads.len() && heads[i].offset < e.offset + e.len
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bench::BenchOptions;
    use crate::block::{BlockDevice, FileDisk, TempImage};
    use crate::devices::{BusType, Disk};
    use crate::fs::fixtures::{self, Fat, Image};
    use crate::fs::{FileHead, Filesystem, FsKind, Partition, RegionKind, Scheme};
    use crate::identity::TablePrint;

    const TB: u64 = 1_000_000_000_000;
    const MB: u64 = 1_000_000;
    const GIB: u64 = 1 << 30;

    fn disk(size_bytes: u64, media: MediaType, is_system: bool) -> Identity {
        Identity::from(&Disk {
            number: 3,
            path: "\\\\.\\PhysicalDrive3".into(),
            model: "Example".into(),
            serial: "S3".into(),
            size_bytes,
            bus: BusType::Usb,
            media,
            removable: false,
            is_system,
            volumes: Vec::new(),
        })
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

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-9
    }

    fn ext(offset: u64, len: u64) -> Extent {
        Extent { offset, len }
    }

    fn region(offset: u64, len: u64, kind: RegionKind, detail: &str, partition: Option<u32>) -> Region {
        Region {
            offset,
            len,
            phase: kind.phase(),
            kind,
            detail: detail.to_owned(),
            partition,
        }
    }

    /// A layout of `size` bytes with `sector`-byte sectors holding `regions`, as a scan would record it.
    fn layout_with(size: u64, sector: u32, mut regions: Vec<Region>) -> Layout {
        regions.sort_by_key(|r| (r.offset, r.len));
        let extents = fs::coalesce(&regions);
        Layout {
            target: "disk 3".into(),
            size_bytes: size,
            sector_bytes: sector,
            scheme: Scheme::Mbr,
            disk_id: "CAFE1234".into(),
            partitions: Vec::new(),
            whole_disk: None,
            metadata_bytes: extents.iter().map(|e| e.len).sum(),
            extents,
            regions,
            file_heads: Vec::new(),
            file_bytes: 0,
            resident_files: 0,
            warnings: Vec::new(),
            table: TablePrint::default(),
        }
    }

    fn head(offset: u64, len: u64, size: u64, partition: Option<u32>) -> FileHead {
        FileHead {
            offset,
            len,
            size,
            partition,
            ..FileHead::default()
        }
    }

    /// `layout` with `heads` as its file heads, sorted as the scan sorts them.
    fn with_heads(mut layout: Layout, mut heads: Vec<FileHead>) -> Layout {
        heads.sort_by_key(|h| (h.offset, h.len));
        layout.file_bytes = heads.iter().map(|h| h.size).sum();
        layout.file_heads = heads;
        layout
    }

    /// An MBR disk of `size` bytes (at least 8 GiB) with one NTFS-like partition from 1 MiB to the end:
    /// boot sector, `$MFT` and `$Bitmap` next to each other, backup boot sector in the last sectors.
    fn ntfs_like(size: u64, sector: u32) -> Layout {
        let s = u64::from(sector);
        layout_with(
            size,
            sector,
            vec![
                region(0, s, RegionKind::BootRecord, "MBR", None),
                region(MIB, 4096, RegionKind::BootSector, "", Some(1)),
                region(MIB + 3 * GIB, 256 * MIB, RegionKind::Mft, "run 1 of 1", Some(1)),
                region(
                    MIB + 3 * GIB + 256 * MIB,
                    32 * MIB,
                    RegionKind::Bitmap,
                    "",
                    Some(1),
                ),
                region(size - 4096, 4096, RegionKind::BackupBootSector, "", Some(1)),
            ],
        )
    }

    /// Every invariant a work list must hold.
    #[track_caller]
    fn check(p: &Plan) {
        let sector = u64::from(p.sector_bytes);
        let mut all: Vec<(u64, u64)> = Vec::new();
        for (i, phase) in p.phases.iter().enumerate() {
            if i > 0 {
                assert!(p.phases[i - 1].phase < phase.phase, "phases out of order");
            }
            assert!(!phase.items.is_empty(), "empty phase {:?}", phase.phase);
            assert_eq!(phase.bytes, phase.items.iter().map(|i| i.len).sum::<u64>());
            // File heads run group by group (first bytes, then deeper, by class); every other phase,
            // and each group of file heads, is sorted by offset.
            for w in phase.items.windows(2) {
                if phase.phase != Phase::FileHeads || w[0].what == w[1].what {
                    assert!(w[0].end() <= w[1].offset, "items overlap or are unsorted: {w:?}");
                }
            }
            for item in &phase.items {
                assert!(item.len > 0);
                assert_eq!(item.offset % sector, 0, "{item:?}");
                assert_eq!(item.len % sector, 0, "{item:?}");
                assert!(item.end() <= p.disk_size_bytes, "{item:?}");
                let named = matches!(
                    phase.phase,
                    Phase::Calibration | Phase::PartitionTables | Phase::Metadata | Phase::FileHeads
                );
                assert_eq!(!item.what.is_empty(), named, "{item:?}");
                all.push((item.offset, item.end()));
            }
        }
        all.sort_unstable();
        for w in all.windows(2) {
            assert!(w[0].1 <= w[1].0, "items of different phases overlap: {w:?}");
        }
        assert_eq!(p.items, all.len());
        assert_eq!(p.planned_bytes, all.iter().map(|(s, e)| e - s).sum::<u64>());
        // The time-left list: only with a budget and a partial plan, phases in order, aligned items that
        // overlap neither the plan nor each other, each phase estimated at no more than the budget.
        if p.budget_secs.is_none() || p.complete {
            assert!(p.more.is_empty(), "{:?}", p.more);
        }
        let mut with_more = all;
        for (i, phase) in p.more.iter().enumerate() {
            if i > 0 {
                assert!(p.more[i - 1].phase < phase.phase, "time-left phases out of order");
            }
            assert!(matches!(phase.phase, Phase::MoreHeads | Phase::MoreStripes));
            assert!(!phase.items.is_empty() && !phase.complete);
            assert_eq!(phase.bytes, phase.items.iter().map(|i| i.len).sum::<u64>());
            // At most the budget again, plus the one item that reached it.
            let largest = phase
                .items
                .iter()
                .map(|i| i.len as f64 / p.sequential_bytes_per_sec as f64 + p.access_secs)
                .fold(0.0, f64::max);
            assert!(
                phase.estimated_secs <= p.budget_secs.unwrap_or(0) as f64 + largest + 1e-6,
                "{} s of more in a {:?} s budget",
                phase.estimated_secs,
                p.budget_secs
            );
            for item in &phase.items {
                assert!(item.len > 0);
                assert_eq!(item.offset % sector, 0, "{item:?}");
                assert_eq!(item.len % sector, 0, "{item:?}");
                assert!(item.end() <= p.disk_size_bytes, "{item:?}");
                assert_eq!(!item.what.is_empty(), phase.phase == Phase::MoreHeads, "{item:?}");
                with_more.push((item.offset, item.end()));
            }
        }
        with_more.sort_unstable();
        for w in with_more.windows(2) {
            assert!(
                w[0].1 <= w[1].0,
                "time-left items overlap the plan or each other: {w:?}"
            );
        }
        assert!(close(
            p.coverage,
            p.planned_bytes as f64 / p.disk_size_bytes as f64
        ));
        assert_eq!(p.complete, p.planned_bytes == p.disk_size_bytes);
        assert_eq!(p.nist_clear, p.tier == Tier::Full);
        let total: f64 = p.phases.iter().map(|ph| ph.estimated_secs).sum();
        assert!(close(p.estimated_secs, total));
        if let Some(budget) = p.budget_secs {
            assert!(
                p.estimated_secs <= budget as f64 + 1e-6,
                "{} > {budget}",
                p.estimated_secs
            );
        }
        assert!(p.notes[0].starts_with(if p.calibration.is_some() {
            "Estimate from a write calibration"
        } else {
            "Estimate from a read benchmark"
        }));
    }

    fn phase(p: &Plan, which: Phase) -> &PhasePlan {
        p.phases
            .iter()
            .find(|ph| ph.phase == which)
            .unwrap_or_else(|| panic!("no {which} phase in {:?}", p.phases))
    }

    #[test]
    fn full_tier_covers_every_sector_once() {
        let layout = ntfs_like(TB, 512);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Full,
        )
        .expect("plan");
        check(&p);
        assert!(p.complete && p.nist_clear);
        assert_eq!(p.planned_bytes, TB);
        assert_eq!(p.budget_secs, None);
        assert_eq!(p.full_pass_secs, 10_000);
        assert_eq!(p.label, full_label(p.media, p.disk_number.is_some()));
        let kinds: Vec<Phase> = p.phases.iter().map(|ph| ph.phase).collect();
        assert_eq!(kinds, [Phase::PartitionTables, Phase::Metadata, Phase::FullPass]);
        let tables = phase(&p, Phase::PartitionTables);
        assert_eq!(tables.items.len(), 1);
        assert_eq!((tables.items[0].offset, tables.items[0].len), (0, 512));
        assert_eq!(tables.items[0].what, "boot record (MBR)");
        assert!(tables.complete);
        let meta = phase(&p, Phase::Metadata);
        let names: Vec<&str> = meta.items.iter().map(|i| i.what.as_str()).collect();
        assert_eq!(
            names,
            [
                "partition 1: boot sector",
                "partition 1: $MFT (run 1 of 1), bitmap",
                "partition 1: backup boot sector"
            ]
        );
        assert_eq!(meta.bytes, 4096 + 288 * MIB + 4096);
        assert!(close(meta.estimated_secs, meta.bytes as f64 / 1e8 + 3.0 / 80.0));
        let rest = phase(&p, Phase::FullPass);
        assert!(rest.complete);
        assert_eq!(rest.items.len(), 3);
        assert_eq!((rest.items[0].offset, rest.items[0].len), (512, MIB - 512));
        assert_eq!(rest.items[1].offset, MIB + 4096);
        assert_eq!(rest.items[2].end(), TB - 4096);
        assert!(
            p.estimated_secs > 10_000.0 && p.estimated_secs < 10_001.0,
            "{}",
            p.estimated_secs
        );
        assert!(p.notes.iter().any(|n| n.contains("Host-protected")));
        assert!(!p.notes.iter().any(|n| n.contains("outside this plan")));
    }

    #[test]
    fn quick_tier_on_a_large_disk_makes_stripes() {
        let layout = ntfs_like(TB, 512);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        assert!(!p.complete && !p.nist_clear);
        assert_eq!(p.label, PARTIAL_LABEL);
        assert_eq!(p.budget_secs, Some(300));
        let kinds: Vec<Phase> = p.phases.iter().map(|ph| ph.phase).collect();
        assert_eq!(kinds, [Phase::PartitionTables, Phase::Metadata, Phase::Stripes]);
        assert!(phase(&p, Phase::Metadata).complete);
        let stripes = phase(&p, Phase::Stripes);
        assert!(!stripes.complete);
        // Access time 12.5 ms at 100 MB/s: 5 MiB stripes, each about 65 ms, so about 4400 of them in the
        // 285 s planned (the margin leaves 15 s of the budget to the time-left list).
        assert!(
            stripes.items.iter().all(|i| i.len <= 5 * MIB),
            "{:?}",
            stripes.items.iter().map(|i| i.len).max()
        );
        assert!(
            stripes.items.len() > 4250 && stripes.items.len() < 4450,
            "{}",
            stripes.items.len()
        );
        let range_starts = [512, MIB + 4096, MIB + 3 * GIB + 288 * MIB];
        assert!(stripes
            .items
            .iter()
            .all(|i| i.offset % MIB == 0 || range_starts.contains(&i.offset)));
        assert!(stripes.items[0].offset < GIB);
        assert!(stripes.items.last().expect("stripes").end() > TB - GIB);
        assert!(
            p.estimated_secs > 284.0 && p.estimated_secs <= 285.0,
            "{}",
            p.estimated_secs
        );
        assert!(p.coverage > 0.023 && p.coverage < 0.025, "{}", p.coverage);
        let meta = phase(&p, Phase::Metadata);
        for s in &stripes.items {
            for m in &meta.items {
                assert!(
                    s.end() <= m.offset || s.offset >= m.end(),
                    "stripe {s:?} inside {m:?}"
                );
            }
        }
        assert!(p.notes.iter().any(|n| n.contains("outside this plan")));
        assert!(p
            .notes
            .iter()
            .any(|n| n.starts_with("File heads (phase 3): none located")));
        assert!(p.notes.iter().any(|n| n.starts_with("Content stripes: ")));
        assert!(!p.notes.iter().any(|n| n.contains("Host-protected")));
    }

    #[test]
    fn quick_tier_plans_file_heads_before_the_stripes() {
        // 10,000 files with contiguous 8 MiB first extents, 100 MiB apart from 4 GiB on.
        let heads: Vec<FileHead> = (0..10_000u64)
            .map(|i| head(4 * GIB + i * 100 * MIB, 8 * MIB, 20 * MIB, Some(1)))
            .collect();
        let layout = with_heads(ntfs_like(2 * TB, 512), heads);
        let p = build(
            &disk(2 * TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let kinds: Vec<Phase> = p.phases.iter().map(|ph| ph.phase).collect();
        assert_eq!(
            kinds,
            [
                Phase::PartitionTables,
                Phase::Metadata,
                Phase::FileHeads,
                Phase::Stripes
            ]
        );
        // At 100 MB/s with 12.5 ms per access, 2 MiB per file would cost 335 s and 1 MiB costs 230 s.
        let heads = phase(&p, Phase::FileHeads);
        assert!(heads.complete);
        assert_eq!(heads.items.len(), 10_000);
        assert_eq!(heads.bytes, 10_000 * MIB);
        assert!(heads
            .items
            .iter()
            .all(|i| i.len == MIB && i.what == "other files" && (i.offset - 4 * GIB) % (100 * MIB) == 0));
        assert!(
            (heads.estimated_secs - 229.86).abs() < 0.01,
            "{}",
            heads.estimated_secs
        );
        let expected = format!("other files (10000 files): first {}.", human_size(MIB));
        assert!(
            p.notes
                .iter()
                .any(|n| n.starts_with("File heads in priority order, in 10000 writes")
                    && n.ends_with(&expected)),
            "{:?}",
            p.notes
        );
        assert_eq!(p.file_classes.len(), 1);
        assert_eq!(p.file_classes[0].covered_files, 10_000);
        assert_eq!(p.file_classes[0].head_bytes, Some(MIB));
        let stripes = phase(&p, Phase::Stripes);
        assert!(
            stripes.estimated_secs > 50.0 && stripes.estimated_secs < 56.0,
            "{}",
            stripes.estimated_secs
        );
        assert!(p.estimated_secs <= 300.0);
        assert!(p.notes.iter().any(|n| n.contains("outside this plan")));
    }

    #[test]
    fn file_heads_beyond_the_budget_keep_an_evenly_spaced_subset() {
        // 100,000 small files 5 MiB apart: 4 KiB each would cost 1254 s, so about a fifth of them fit.
        let heads: Vec<FileHead> = (0..100_000u64)
            .map(|i| head(4 * GIB + i * 5 * MIB, 4096, 3000, Some(1)))
            .collect();
        let layout = with_heads(ntfs_like(TB, 512), heads);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let heads = phase(&p, Phase::FileHeads);
        assert!(!heads.complete);
        assert!(
            heads.items.len() > 15_000 && heads.items.len() < 24_000,
            "{}",
            heads.items.len()
        );
        assert!(heads.items.iter().all(|i| i.len == 4096));
        assert!(heads.items[0].offset < 4 * GIB + 50 * MIB);
        assert!(heads.items.last().expect("items").offset > 4 * GIB + 99_000 * 5 * MIB);
        let part = format!("other files (100000 files): first {} of ", human_size(4096));
        assert!(
            p.notes
                .iter()
                .any(|n| n.contains(&part) && n.ends_with(" of 100000 files.")),
            "{:?}",
            p.notes
        );
        assert_eq!(p.file_classes[0].covered_files, heads.items.len());
        assert!(p.estimated_secs <= 300.0);
    }

    #[test]
    fn neighbouring_file_heads_are_written_through() {
        let heads = vec![
            head(2 * GIB, 4096, 4000, Some(1)),
            head(2 * GIB + 8192, 4096, 4000, Some(1)),
            head(2 * GIB + 200 * 1024, 4096, 3000, Some(1)),
            head(10 * GIB, 65_536, 100_000, Some(1)),
        ];
        let layout = with_heads(ntfs_like(TB, 512), heads);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let heads = phase(&p, Phase::FileHeads);
        let items: Vec<(u64, u64)> = heads.items.iter().map(|i| (i.offset, i.len)).collect();
        assert_eq!(items, [(2 * GIB, 204 * 1024), (10 * GIB, 65_536)]);
        assert!(heads.complete);
        assert!(
            p.notes
                .iter()
                .any(|n| n.starts_with("File heads in priority order, in 2 writes")
                    && n.ends_with("other files (4 files): whole files.")),
            "{:?}",
            p.notes
        );
        let stripes = phase(&p, Phase::Stripes);
        assert!(stripes
            .items
            .iter()
            .all(|s| s.end() <= 2 * GIB || s.offset >= 2 * GIB + 204 * 1024));
    }

    #[test]
    fn a_larger_allocation_unit_bounds_the_smallest_head() {
        // A volume with 64 KiB clusters and 4,000 files with 1 MiB first extents, 10 MiB apart, on a 1 MB/s
        // disk: 78 ms per file at one cluster each, so not every file fits the quick budget.
        let size = 64 * GIB;
        let mut layout = with_heads(
            layout_with(
                size,
                512,
                vec![region(0, 512, RegionKind::BootRecord, "MBR", None)],
            ),
            (0..4_000u64)
                .map(|i| head(GIB + i * 10 * MIB, MIB, 5 * MIB, Some(1)))
                .collect(),
        );
        layout.partitions.push(Partition {
            number: 1,
            offset: MIB,
            size_bytes: size - MIB,
            type_id: "07".into(),
            type_name: "NTFS or exFAT".into(),
            name: String::new(),
            logical: false,
            filesystem: Some(Filesystem {
                kind: FsKind::ExFat,
                label: String::new(),
                id: String::new(),
                block_bytes: 65_536,
                size_bytes: size - MIB,
            }),
        });
        let p = build(
            &disk(size, MediaType::Hdd, false),
            &bench(MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let heads = phase(&p, Phase::FileHeads);
        assert!(!heads.complete);
        assert!(
            heads.items.iter().all(|i| i.len == 65_536),
            "{:?}",
            heads.items.first()
        );
        assert!(
            heads.items.len() > 3_000 && heads.items.len() < 3_900,
            "{}",
            heads.items.len()
        );
        assert!(
            p.notes
                .iter()
                .any(|n| n.contains("other files (4000 files): first ") && n.ends_with(" of 4000 files.")),
            "{:?}",
            p.notes
        );
        assert!(p.estimated_secs <= 300.0);
    }

    #[test]
    fn file_classes_are_planned_in_priority_order() {
        // 3,000 videos, 3,000 documents and 3,000 files with a user extension, interleaved 10 MiB apart,
        // each with a 2 MiB first extent, on a 100 MB/s disk with 12.5 ms per access: the first bytes of
        // all 9,000 fit the quick budget, and the user's extension and then the documents go deeper.
        let mut heads: Vec<FileHead> = Vec::new();
        for i in 0..9_000u64 {
            let (ext, class) = match i % 3 {
                0 => ("mkv", FileClass::Videos),
                1 => ("docx", FileClass::Documents),
                _ => ("dwg", FileClass::Other),
            };
            heads.push(FileHead {
                ext: ext.into(),
                class,
                ..head(4 * GIB + i * 10 * MIB, 2 * MIB, 2 * MIB, Some(1))
            });
        }
        let layout = with_heads(ntfs_like(2 * TB, 512), heads);
        let priority = Priority::parse("dwg").expect("valid");
        let p = build_with(
            &disk(2 * TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
            &priority,
        )
        .expect("plan");
        check(&p);
        assert_eq!(p.custom_extensions, ["dwg"]);
        let classes: Vec<FileClass> = p.file_classes.iter().map(|c| c.class).collect();
        assert_eq!(
            classes,
            [FileClass::Custom, FileClass::Documents, FileClass::Videos]
        );
        assert!(p
            .file_classes
            .iter()
            .all(|c| c.files == 3_000 && c.covered_files == 3_000));
        let depth = |c: &ClassPlan| c.head_bytes.unwrap_or(u64::MAX);
        assert!(depth(&p.file_classes[0]) >= depth(&p.file_classes[1]));
        assert!(depth(&p.file_classes[1]) >= depth(&p.file_classes[2]));
        assert!(
            depth(&p.file_classes[0]) > depth(&p.file_classes[2]),
            "{:?}",
            p.file_classes
        );
        // The writes run class by class in priority order.
        let heads = phase(&p, Phase::FileHeads);
        let order: Vec<&str> = heads.items.iter().map(|i| i.what.as_str()).collect();
        let first_doc = order.iter().position(|w| *w == "documents").expect("documents");
        let first_video = order.iter().position(|w| *w == "videos").expect("videos");
        assert!(order[..first_doc].iter().all(|w| *w == "your extensions"));
        assert!(order[first_doc..first_video].iter().all(|w| *w == "documents"));
        assert!(order[first_video..].iter().all(|w| *w == "videos"));
        assert!(p.estimated_secs <= 300.0);
    }

    #[test]
    fn whole_extent_types_go_whole_before_other_files_go_deeper() {
        // 3,000 PDF documents, 3,000 MPEG videos (frame-synchronized: whole extent) and 3,000 Matroska
        // videos, 10 MiB apart, each with a 4 MiB first extent, on a 100 MB/s disk with 12.5 ms per access.
        // The first bytes of all 9,000 take about 113 s of the quick budget; the MPEG files then go whole
        // (12.6 GB) although videos rank after documents; the PDFs go deeper next and the Matroska files
        // get what is left.
        let heads: Vec<FileHead> = (0..9_000u64)
            .map(|i| {
                let (ext, class) = match i % 3 {
                    0 => ("pdf", FileClass::Documents),
                    1 => ("mpg", FileClass::Videos),
                    _ => ("mkv", FileClass::Videos),
                };
                FileHead {
                    ext: ext.into(),
                    class,
                    whole_extent: crate::filetype::needs_whole_extent(ext),
                    ..head(4 * GIB + i * 10 * MIB, 4 * MIB, 4 * MIB, Some(1))
                }
            })
            .collect();
        let layout = with_heads(ntfs_like(2 * TB, 512), heads);
        let p = build(
            &disk(2 * TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let [documents, videos] = &p.file_classes[..] else {
            panic!("{:?}", p.file_classes)
        };
        assert_eq!(
            (documents.class, videos.class),
            (FileClass::Documents, FileClass::Videos)
        );
        assert_eq!(videos.files, 6_000);
        assert_eq!(videos.covered_files, 6_000);
        assert_eq!(videos.whole_extent_files, 3_000, "{videos:?}");
        assert_eq!(documents.whole_extent_files, 0);
        let pdf = documents.head_bytes.expect("PDFs are not whole");
        assert!(pdf > 4 << 10 && pdf < 4 * MIB, "{documents:?}");
        let mkv = videos.head_bytes.expect("Matroska files are not whole");
        assert!(mkv <= pdf, "{videos:?}");
        assert!(
            videos.depth_text().contains("whole files for 3000"),
            "{}",
            videos.depth_text()
        );
        assert!(p.estimated_secs <= 300.0);
    }

    #[test]
    fn partial_tiers_warn_that_text_survives() {
        // 20,000 CSV files 10 MiB apart with 8 MiB first extents: five minutes cover their first bytes but
        // cannot take them whole (167 GB), and the plan says so.
        let heads: Vec<FileHead> = (0..20_000u64)
            .map(|i| FileHead {
                ext: "csv".into(),
                class: FileClass::Documents,
                whole_extent: true,
                ..head(4 * GIB + i * 10 * MIB, 8 * MIB, 8 * MIB, Some(1))
            })
            .collect();
        let layout = with_heads(ntfs_like(TB, 512), heads);
        let target = disk(TB, MediaType::Hdd, false);
        let p = build(&target, &bench(100 * MB), &layout, Tier::Quick).expect("plan");
        check(&p);
        assert!(p.notes.iter().any(|n| n == TEXT_NOTE), "{:?}", p.notes);
        assert!(
            p.notes
                .iter()
                .any(|n| n.starts_with("20000 of 20000 text, database and container files")),
            "{:?}",
            p.notes
        );
        let preview = preview(&target, &bench(100 * MB), Tier::Quick).expect("preview");
        assert!(preview.notes.iter().any(|n| n == TEXT_NOTE));
        let full = build(&target, &bench(100 * MB), &layout, Tier::Full).expect("plan");
        assert!(!full.notes.iter().any(|n| n == TEXT_NOTE));
        let full_preview = super::preview(&target, &bench(100 * MB), Tier::Full).expect("preview");
        assert!(!full_preview.notes.iter().any(|n| n == TEXT_NOTE));
    }

    #[test]
    fn a_short_budget_covers_the_first_classes_only() {
        // 20,000 documents and 20,000 videos 5 MiB apart: at 12.5 ms per write, only about 24,000 first
        // bytes fit five minutes, so every document and part of the videos.
        let heads: Vec<FileHead> = (0..40_000u64)
            .map(|i| {
                let video = i % 2 == 0;
                FileHead {
                    ext: if video { "mp4" } else { "pdf" }.into(),
                    class: if video {
                        FileClass::Videos
                    } else {
                        FileClass::Documents
                    },
                    ..head(4 * GIB + i * 5 * MIB, 4096, 3000, Some(1))
                }
            })
            .collect();
        let layout = with_heads(ntfs_like(TB, 512), heads);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let docs = &p.file_classes[0];
        let videos = &p.file_classes[1];
        assert_eq!((docs.class, docs.covered_files), (FileClass::Documents, 20_000));
        assert_eq!(videos.class, FileClass::Videos);
        assert!(
            videos.covered_files > 0 && videos.covered_files < 20_000,
            "{videos:?}"
        );
        assert!(!phase(&p, Phase::FileHeads).complete);
    }

    #[test]
    fn custom_tiers_parse_and_budget() {
        assert_eq!("45".parse::<Tier>(), Ok(Tier::Custom(45)));
        assert_eq!("45m".parse::<Tier>(), Ok(Tier::Custom(45)));
        assert_eq!("90min".parse::<Tier>(), Ok(Tier::Custom(90)));
        assert_eq!("custom:30".parse::<Tier>(), Ok(Tier::Custom(30)));
        assert_eq!("Custom=7".parse::<Tier>(), Ok(Tier::Custom(7)));
        assert_eq!("Quick".parse::<Tier>(), Ok(Tier::Quick));
        assert!("0".parse::<Tier>().is_err());
        assert!("10081".parse::<Tier>().is_err());
        assert!("custom".parse::<Tier>().is_err());
        assert_eq!(Tier::Custom(45).budget(), Some(Duration::from_secs(2700)));
        assert_eq!(Tier::custom(0), Tier::Custom(1));
        assert_eq!(Tier::custom(1_000_000), Tier::Custom(Tier::MAX_CUSTOM_MINUTES));
        assert_eq!(Tier::Custom(45).to_string(), "custom (45 min)");
        let json = serde_json::to_string(&Tier::Custom(45)).expect("json");
        assert_eq!(json, r#"{"custom":45}"#);
        assert_eq!(
            serde_json::from_str::<Tier>(&json).expect("parse"),
            Tier::Custom(45)
        );
        assert_eq!(serde_json::to_string(&Tier::Quick).expect("json"), r#""quick""#);
        let layout = ntfs_like(TB, 512);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Custom(10),
        )
        .expect("plan");
        check(&p);
        assert_eq!(p.budget_secs, Some(600));
        assert!(p.estimated_secs <= 600.0 && p.estimated_secs > 300.0);
        assert!(!p.nist_clear);
    }

    #[test]
    fn thorough_tier_on_a_large_disk_covers_more() {
        let layout = ntfs_like(TB, 512);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Thorough,
        )
        .expect("plan");
        check(&p);
        // About 40,000 stripes of 7 MiB: the count cap raised the stripe from 5 MiB.
        assert!(p.coverage > 0.28 && p.coverage < 0.30, "{}", p.coverage);
        // The margin leaves 5% of the budget unplanned.
        assert!(p.estimated_secs > 3419.0 && p.estimated_secs <= 3420.0);
        let stripes = phase(&p, Phase::Stripes);
        assert!(
            stripes.items.len() < MAX_STRIPES as usize,
            "{}",
            stripes.items.len()
        );
        assert_eq!(stripes.items.iter().map(|i| i.len).max(), Some(7 * MIB));
    }

    #[test]
    fn small_gaps_between_structures_are_written_through() {
        let size = 8 * GIB;
        let layout = layout_with(
            size,
            512,
            vec![
                region(0, 512, RegionKind::BootRecord, "MBR", None),
                region(MIB, 4096, RegionKind::BootSector, "", Some(1)),
                region(MIB + 16 * 1024, 64 * 1024, RegionKind::Mft, "", Some(1)),
                region(MIB + 2 * MIB, 4096, RegionKind::Bitmap, "", Some(1)),
            ],
        );
        // 12 KiB between the boot sector and the table is cheaper than an access; 2 MiB is not.
        let p = build(
            &disk(size, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Full,
        )
        .expect("plan");
        check(&p);
        let meta = phase(&p, Phase::Metadata);
        let items: Vec<(u64, u64, &str)> = meta
            .items
            .iter()
            .map(|i| (i.offset, i.len, i.what.as_str()))
            .collect();
        assert_eq!(
            items,
            [
                (MIB, 80 * 1024, "partition 1: boot sector, $MFT"),
                (3 * MIB, 4096, "partition 1: bitmap")
            ]
        );
        // A solid-state access time of 10 us bridges only about 30 KB at 3 GB/s: still enough here.
        let mut fast = bench(3_000 * MB);
        fast.random_4k_iops = 100_000;
        let p = build(&disk(size, MediaType::Ssd, false), &fast, &layout, Tier::Full).expect("plan");
        check(&p);
        assert_eq!(phase(&p, Phase::Metadata).items.len(), 2);
    }

    #[test]
    fn small_disk_fits_a_time_tier() {
        let size = 64 * MIB;
        let layout = with_heads(
            layout_with(
                size,
                512,
                vec![
                    region(0, 512, RegionKind::BootRecord, "MBR", None),
                    region(MIB, 4096, RegionKind::BootSector, "", Some(1)),
                    region(size - 4096, 4096, RegionKind::BackupBootSector, "", Some(1)),
                ],
            ),
            vec![head(2 * MIB, 4096, 4096, Some(1))],
        );
        let p = build(
            &disk(size, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Standard,
        )
        .expect("plan");
        check(&p);
        assert!(p.complete && !p.nist_clear);
        assert_eq!(p.label, FITS_LABEL);
        let kinds: Vec<Phase> = p.phases.iter().map(|ph| ph.phase).collect();
        assert_eq!(kinds, [Phase::PartitionTables, Phase::Metadata, Phase::FullPass]);
        assert!(p.estimated_secs < 2.0, "{}", p.estimated_secs);
        assert!(p.notes.iter().any(|n| n.contains("stops when the budget ends")));
        assert!(!p.notes.iter().any(|n| n.contains("File heads")));
    }

    #[test]
    fn small_disk_with_a_slow_drive_gets_contiguous_stripes() {
        let size = 16 * MIB;
        let layout = layout_with(
            size,
            512,
            vec![region(0, 512, RegionKind::BootRecord, "MBR", None)],
        );
        // 30 KB/s: a full pass takes 559 s, so the quick tier plans 1 MiB stripes about 35 s each.
        let p = build(
            &disk(size, MediaType::Hdd, false),
            &bench(30_000),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        assert!(!p.complete);
        let stripes = phase(&p, Phase::Stripes);
        assert_eq!(stripes.items.len(), 8, "{:?}", stripes.items);
        assert_eq!((stripes.items[0].offset, stripes.items[0].len), (512, MIB));
        assert!(stripes.items[1..]
            .iter()
            .all(|i| i.offset % MIB == 0 && i.len == MIB));
        assert!(p.estimated_secs <= 300.0);
    }

    #[test]
    fn metadata_that_exceeds_the_budget_keeps_the_smallest_structures() {
        let size = 8 * GIB;
        let layout = layout_with(
            size,
            512,
            vec![
                region(0, 512, RegionKind::BootRecord, "MBR", None),
                region(MIB, 4096, RegionKind::BootSector, "", Some(1)),
                region(2 * MIB, 2 * GIB, RegionKind::Mft, "", Some(1)),
                region(3 * GIB, 64 * MIB, RegionKind::LogFile, "", Some(1)),
                region(4 * GIB, 512 * MIB, RegionKind::Bitmap, "", Some(1)),
                region(size - 4096, 4096, RegionKind::BackupBootSector, "", Some(1)),
            ],
        );
        // 1 MB/s: the quick budget moves 300 MB, so the 2 GiB and 512 MiB structures cannot fit.
        let p = build(
            &disk(size, MediaType::Hdd, false),
            &bench(MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        let meta = phase(&p, Phase::Metadata);
        assert!(!meta.complete);
        let names: Vec<&str> = meta.items.iter().map(|i| i.what.as_str()).collect();
        assert_eq!(
            names,
            [
                "partition 1: boot sector",
                "partition 1: $LogFile",
                "partition 1: backup boot sector"
            ]
        );
        assert!(p.notes.iter().any(|n| n == "The filesystem metadata phase does not fit in the budget: the 3 smallest of its 5 structures are kept."), "{:?}", p.notes);
        let stripes = phase(&p, Phase::Stripes);
        assert!(stripes.bytes > 0);
        assert!(p.estimated_secs <= 300.0);
    }

    #[test]
    fn a_budget_too_small_for_any_structure_plans_nothing() {
        let size = 64 * MIB;
        let layout = layout_with(
            size,
            512,
            vec![region(0, 512, RegionKind::BootRecord, "MBR", None)],
        );
        let p = build(
            &disk(size, MediaType::Hdd, false),
            &bench(1),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        assert!(p.phases.is_empty());
        assert_eq!((p.items, p.planned_bytes), (0, 0));
        assert!(
            p.notes.iter().any(|n| n.contains("no time for content")),
            "{:?}",
            p.notes
        );
        assert!(
            p.notes
                .iter()
                .any(|n| n.contains("the 0 smallest of its 1 structures")),
            "{:?}",
            p.notes
        );
    }

    #[test]
    fn stripe_count_is_capped_on_fast_disks() {
        let layout = ntfs_like(100 * TB, 512);
        let mut fast = bench(3_000 * MB);
        fast.random_4k_iops = 100_000;
        let p = build(
            &disk(100 * TB, MediaType::Ssd, false),
            &fast,
            &layout,
            Tier::Thorough,
        )
        .expect("plan");
        check(&p);
        let stripes = phase(&p, Phase::Stripes);
        assert!(
            stripes.items.len() <= MAX_STRIPES as usize + 1,
            "{}",
            stripes.items.len()
        );
        assert!(
            stripes.items.len() > MAX_STRIPES as usize / 2,
            "{}",
            stripes.items.len()
        );
        let large = stripes.items.iter().filter(|i| i.len > MAX_STRIPE_BYTES).count();
        assert!(
            large + 4 >= stripes.items.len(),
            "{large} of {}",
            stripes.items.len()
        );
        assert!(p.estimated_secs <= 3600.0);
        assert!(p.notes.iter().any(|n| n.contains("Purge")));
    }

    #[test]
    fn four_kib_sectors_align_every_item() {
        let layout = with_heads(
            ntfs_like(TB, 4096),
            (0..500u64)
                .map(|i| head(4 * GIB + i * 64 * MIB, 32 * 4096, 200_000, Some(1)))
                .collect(),
        );
        for tier in Tier::ALL {
            let p = build(&disk(TB, MediaType::Hdd, false), &bench(100 * MB), &layout, tier).expect("plan");
            check(&p);
            assert_eq!(p.sector_bytes, 4096);
            assert!(p.work().all(|(_, i)| i.offset % 4096 == 0 && i.len % 4096 == 0));
            assert_eq!(
                p.phases.iter().any(|ph| ph.phase == Phase::FileHeads),
                tier != Tier::Full
            );
        }
    }

    #[test]
    fn scan_of_a_fixture_image_names_the_items() {
        let mut img = Image::new(32 * MIB as usize);
        fixtures::mbr(&mut img, &[(0x06, 2048, 40960)]);
        fixtures::fat(
            &mut img,
            MIB as usize,
            20 * MIB as usize,
            &Fat {
                bits: 16,
                bps: 512,
                spc: 4,
                reserved: 4,
                fats: 2,
                root_entries: 512,
                root_chain: &[],
                label: "PLANFAT",
                files: &[],
            },
        );
        let dev = img.disk(512);
        let layout = fs::scan(&dev).expect("scan");
        let p = build(&dev.identity(), &bench(100 * MB), &layout, Tier::Full).expect("plan");
        check(&p);
        assert_eq!(p.target, "RAM disk");
        assert!(p.complete);
        assert_eq!(
            phase(&p, Phase::PartitionTables).items[0].what,
            "boot record (MBR)"
        );
        let meta = phase(&p, Phase::Metadata);
        assert!(
            meta.items.iter().all(|i| i.what.starts_with("partition 1: ")),
            "{:?}",
            meta.items
        );
        assert!(
            meta.items.iter().any(|i| i.what.contains("FAT")),
            "{:?}",
            meta.items
        );
        assert_eq!(meta.bytes, layout.regions_of(Some(1)).map(|r| r.len).sum::<u64>());
        let quick = build(&dev.identity(), &bench(100 * MB), &layout, Tier::Quick).expect("plan");
        check(&quick);
        assert!(quick.complete);
    }

    #[test]
    fn plan_on_an_image_file_with_a_real_benchmark() {
        let img = TempImage::new("plan-build");
        let image = FileDisk::open_or_create(&img.0, 16 << 20, 512).expect("image");
        let options = BenchOptions {
            chunk_bytes: 1 << 20,
            sequential_sample_time: Duration::from_millis(20),
            random_sample_time: Duration::from_millis(20),
            ordered_sample_time: Duration::from_millis(20),
        };
        let measured = crate::bench::run_with(&image, &options).expect("benchmark");
        let layout = fs::scan(&image).expect("scan");
        let p = build(&image.identity(), &measured, &layout, Tier::Quick).expect("plan");
        check(&p);
        assert!(p.target.starts_with("image "), "{}", p.target);
        assert_eq!(p.disk_number, None);
        assert!(p.complete);
        assert_eq!(p.phases.len(), 1);
        assert_eq!(p.phases[0].phase, Phase::FullPass);
        assert_eq!(
            (p.phases[0].items[0].offset, p.phases[0].items[0].len),
            (0, 16 << 20)
        );
    }

    #[test]
    fn refuses_system_disk_and_mismatched_inputs() {
        let layout = ntfs_like(TB, 512);
        let hdd = MediaType::Hdd;
        assert_eq!(
            build(&disk(TB, hdd, true), &bench(100 * MB), &layout, Tier::Quick),
            Err(PlanError::SystemDisk {
                target: "disk 3".into()
            })
        );
        assert_eq!(
            build(&disk(0, hdd, false), &bench(100 * MB), &layout, Tier::Quick),
            Err(PlanError::UnknownSize {
                target: "disk 3".into()
            })
        );
        assert_eq!(
            build(&disk(TB, hdd, false), &bench(0), &layout, Tier::Full),
            Err(PlanError::NoThroughput {
                target: "disk 3".into()
            })
        );
        let err = build(&disk(2 * TB, hdd, false), &bench(100 * MB), &layout, Tier::Full).expect_err("size");
        assert_eq!(
            err,
            PlanError::WrongLayout {
                target: "disk 3".into(),
                layout: "disk 3".into(),
                layout_bytes: TB,
                size_bytes: 2 * TB
            }
        );
        assert_eq!(
            err.to_string(),
            "disk 3: the layout scan describes disk 3 (1000000000000 bytes), not this device (2000000000000 bytes)"
        );
    }

    #[test]
    fn plan_serializes_and_summarizes() {
        let layout = ntfs_like(TB, 512);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        let json = serde_json::to_string(&p).expect("serializes");
        assert!(json.contains("\"phase\":\"partition-tables\""));
        assert!(json.contains("\"what\":\"boot record (MBR)\""));
        assert!(json.contains("\"phase\":\"stripes\""));
        assert!(json.contains("\"tier\":\"quick\""));
        assert!(json.contains("\"budget_secs\":300"));
        let back: Plan = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, p);
        let stripe = &phase(&p, Phase::Stripes).items[0];
        let item_json = serde_json::to_string(stripe).expect("serializes");
        assert!(!item_json.contains("what"), "{item_json}");
        let back: WorkItem = serde_json::from_str(&item_json).expect("parses");
        assert_eq!(back, *stripe);

        let s = p.summary();
        assert_eq!(s.phases.len(), p.phases.len());
        for (a, b) in s.phases.iter().zip(&p.phases) {
            assert_eq!(a.phase, b.phase);
            assert_eq!(a.items, b.items.len());
            assert_eq!((a.bytes, a.complete), (b.bytes, b.complete));
            assert!(close(a.estimated_secs, b.estimated_secs));
        }
        assert_eq!(
            (s.items, s.planned_bytes, s.tier),
            (p.items, p.planned_bytes, p.tier)
        );
        assert_eq!(s.notes, p.notes);
        let json = serde_json::to_string(&s).expect("serializes");
        assert!(json.contains("\"items\":1,"));
        let back: PlanSummary = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, s);
        assert_eq!(p.work().count(), p.items);
        assert_eq!(
            p.work().next().map(|(ph, i)| (ph, i.offset)),
            Some((Phase::PartitionTables, 0))
        );
    }

    #[test]
    fn range_helpers() {
        let merged = merge(vec![
            ext(10, 5),
            ext(0, 4),
            ext(4, 2),
            ext(20, 0),
            ext(12, 1),
            ext(30, 2),
        ]);
        assert_eq!(merged, [ext(0, 6), ext(10, 5), ext(30, 2)]);
        assert_eq!(
            subtract(&[ext(0, 100)], &[ext(10, 10), ext(50, 10), ext(95, 10)]),
            [ext(0, 10), ext(20, 30), ext(60, 35)]
        );
        assert_eq!(
            subtract(&[ext(0, 10), ext(20, 10)], &[ext(5, 20)]),
            [ext(0, 5), ext(25, 5)]
        );
        assert_eq!(subtract(&[ext(0, 10)], &[ext(0, 10)]), []);
        assert_eq!(subtract(&[ext(0, 10)], &[]), [ext(0, 10)]);
        assert_eq!(complement(&[], 100), [ext(0, 100)]);
        assert_eq!(complement(&[ext(0, 10), ext(90, 10)], 100), [ext(10, 80)]);
        assert_eq!(complement(&[ext(0, 100)], 100), []);
        assert_eq!(round_up(5_000_000, MIB), 5 * MIB);
        assert_eq!(round_up(MIB, MIB), MIB);
        assert_eq!(round_up(0, MIB), 0);
        assert_eq!(
            bridge(vec![ext(0, 10), ext(12, 5), ext(30, 5), ext(36, 1)], 2),
            [ext(0, 17), ext(30, 7)]
        );
        assert_eq!(bridge(vec![ext(0, 10), ext(12, 5)], 1), [ext(0, 10), ext(12, 5)]);
        assert_eq!(bridge(Vec::new(), 2), []);
        // Heads at 0, 12 and 30 bridged into 0..17 and 30..35; with both bridged heads written, only the
        // gap 10..12 is left of the first run and holds no head: not written (disk 12, 2026-11-17).
        let heads = vec![ext(0, 10), ext(12, 5), ext(30, 5)];
        assert_eq!(
            fresh_heads(heads.clone(), 2, &[ext(0, 10), ext(12, 5)]),
            [ext(30, 5)]
        );
        assert_eq!(
            fresh_heads(heads.clone(), 2, &[ext(0, 5)]),
            [ext(5, 12), ext(30, 5)]
        );
        assert_eq!(fresh_heads(heads, 2, &[]), [ext(0, 17), ext(30, 5)]);
    }

    #[test]
    fn a_calibration_at_the_fast_start_of_a_disk_is_scaled_to_the_whole_disk() {
        // Disk 12 (docs/06): the read benchmark found 152.4, 153.6 and 78.7 MB/s at the start, middle and
        // end, 116.3 MB/s for a pass; the calibration wrote 2.3 GB near the start at 153.5 MB/s.
        let size = 4_000_787_025_920;
        let zoned = BenchResult {
            sequential_bytes_per_sec: 116_300_000,
            sequential_start_bytes_per_sec: 152_400_000,
            sequential_middle_bytes_per_sec: 153_600_000,
            sequential_end_bytes_per_sec: 78_700_000,
            ..bench(0)
        };
        let calibration = |offset: u64| Calibration {
            bytes: 2_300_000_000,
            elapsed_secs: 15.2,
            bytes_per_sec: 153_500_000,
            mean_bytes_per_sec: 152_500_000,
            extents: vec![ext(offset, 2_300_000_000)],
            started_at: Timestamp::from_unix_secs(1_700_000_000),
            finished_at: Timestamp::from_unix_secs(1_700_000_015),
        };
        let near_start = calibration(17 * MIB);
        let timed = near_start.pass_bytes_per_sec(&zoned, size);
        // 153.5 * 116.3 / 152.4 = 117.1 MB/s.
        assert!((117_000_000..117_300_000).contains(&timed), "{timed}");
        let note = near_start.note(timed);
        assert!(
            note.contains("timed at 117.1 MB/s for writes spread over the disk") && note.contains("24%"),
            "{note}"
        );
        // Written at the slow end, the whole disk is faster than that place: never scaled up.
        let near_end = calibration(size - 3_000_000_000);
        assert_eq!(near_end.pass_bytes_per_sec(&zoned, size), 153_500_000);
        // A flat benchmark (a solid-state disk) leaves the rate as measured, and the note says nothing more.
        assert_eq!(near_start.pass_bytes_per_sec(&bench(400 * MB), size), 153_500_000);
        assert!(!near_start.note(153_500_000).contains("timed at"));

        // The plan is timed with the scaled rate; a calibration that zeroed every file says so instead of
        // claiming the budget had no time for them.
        let layout = with_heads(
            ntfs_like(size, 512),
            vec![
                head(8 * GIB, 64 * MIB, 64 * MIB, Some(1)),
                head(9 * GIB, MIB, MIB, Some(1)),
            ],
        );
        let covering = Calibration {
            extents: vec![ext(8 * GIB, 2 * GIB)],
            bytes: 2 * GIB,
            ..calibration(0)
        };
        let p = build_calibrated(
            &disk(size, MediaType::Hdd, false),
            &zoned,
            &layout,
            Tier::Quick,
            &Priority::default(),
            covering,
        )
        .expect("plan");
        check(&p);
        assert!(p.sequential_bytes_per_sec < 153_500_000 && p.sequential_bytes_per_sec > 110_000_000);
        assert!(p.phases.iter().all(|ph| ph.phase != Phase::FileHeads));
        assert!(
            p.notes
                .iter()
                .any(|n| n.contains("the write calibration already zeroed the first extent of every")),
            "{:?}",
            p.notes
        );
    }

    #[test]
    fn a_write_calibration_times_the_plan_and_counts_as_written() {
        // The same files as the time-left test; the calibration zeroed the first 4 GiB of the disk's
        // largest files in 15 s at 300 MB/s (400 MB/s over the whole window), against a read benchmark
        // of 100 MB/s.
        let mut heads = Vec::new();
        let mut at = 2 * GIB;
        for i in 0..3100u64 {
            let (len, ext, class) = match i % 31 {
                0 => (256 * MIB, "zip", FileClass::Archives),
                1..=10 => (64 * MIB, "jpg", FileClass::Images),
                _ => (64 << 10, "txt", FileClass::Documents),
            };
            heads.push(FileHead {
                ext: ext.to_owned(),
                class,
                whole_extent: crate::filetype::needs_whole_extent(ext),
                ..head(at, len, len, Some(1))
            });
            at += len + 16 * MIB;
        }
        let layout = with_heads(ntfs_like(TB, 512), heads);
        let zeroed: Vec<Extent> = layout
            .file_heads
            .iter()
            .filter(|h| h.len == 256 * MIB)
            .take(16)
            .map(|h| ext(h.offset, h.len))
            .collect();
        let calibration = Calibration {
            bytes: 16 * 256 * MIB,
            elapsed_secs: 15.0,
            bytes_per_sec: 300 * MB,
            mean_bytes_per_sec: 400 * MB,
            extents: zeroed.clone(),
            started_at: Timestamp::from_unix_secs(1_700_000_000),
            finished_at: Timestamp::from_unix_secs(1_700_000_015),
        };
        let target = disk(TB, MediaType::Hdd, false);
        let p = build_calibrated(
            &target,
            &bench(100 * MB),
            &layout,
            Tier::Quick,
            &Priority::default(),
            calibration.clone(),
        )
        .expect("plan");
        check(&p);
        // The calibration is the first phase, already written, its time spent.
        let first = &p.phases[0];
        assert_eq!(first.phase, Phase::Calibration);
        assert_eq!(first.bytes, 16 * 256 * MIB);
        assert!(close(first.estimated_secs, 15.0));
        assert!(first.complete);
        assert_eq!(
            first.items.iter().map(WorkItem::extent).collect::<Vec<_>>(),
            merge(zeroed.clone())
        );
        assert_eq!(p.sequential_bytes_per_sec, 300 * MB);
        assert_eq!(p.full_pass_secs, TB.div_ceil(300 * MB));
        // The calibration's 15 s, then 95% of the 285 s left: the margin stays for the time-left list.
        assert!(
            p.estimated_secs <= 15.0 + 0.95 * 285.0 + 1e-6 && p.estimated_secs > 270.0,
            "{}",
            p.estimated_secs
        );
        assert!(
            p.notes[0].starts_with("Estimate from a write calibration"),
            "{}",
            p.notes[0]
        );
        assert!(p.notes[0].contains("300.0 MB/s"), "{}", p.notes[0]);
        // No later item touches what the calibration zeroed (check() asserts that phases never
        // overlap); the deeper list does not either.
        for item in p.more_work().map(|(_, i)| i) {
            assert!(
                zeroed
                    .iter()
                    .all(|z| item.end() <= z.offset || z.offset + z.len <= item.offset),
                "{item:?} overlaps the calibration"
            );
        }
        // Timed with the write speed: a plan at 300 MB/s reaches further than one at 100 MB/s.
        let slower = build(&target, &bench(100 * MB), &layout, Tier::Quick).expect("plan");
        assert!(p.planned_bytes > slower.planned_bytes);
        assert_eq!(p.calibration.as_ref(), Some(&calibration));
        let s = p.summary();
        assert_eq!(s.calibration, Some(calibration.clone()));
        assert_eq!(s.phases[0].phase, Phase::Calibration);
        let json = serde_json::to_string(&p).expect("serializes");
        assert!(json.contains("\"phase\":\"calibration\""));
        let back: Plan = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, p);
        // The Full tier: the calibration, the structures, then everything else in one pass.
        let full = build_calibrated(
            &target,
            &bench(100 * MB),
            &layout,
            Tier::Full,
            &Priority::default(),
            calibration,
        )
        .expect("plan");
        check(&full);
        assert!(full.complete && full.nist_clear);
        assert_eq!(
            full.phases.iter().map(|ph| ph.phase).collect::<Vec<_>>(),
            [
                Phase::Calibration,
                Phase::PartitionTables,
                Phase::Metadata,
                Phase::FullPass
            ]
        );
        // A plan from the read benchmark carries no calibration.
        assert!(slower.calibration.is_none());
        assert!(slower.notes[0].starts_with("Estimate from a read benchmark"));
    }

    #[test]
    fn the_time_left_goes_deeper_into_the_files_then_into_stripes() {
        // 2,000 documents of 64 KiB, 100 archives of 256 MiB and 1,000 images of 64 MiB on a 1 TB disk
        // at 100 MB/s with 80 seeks a second: Quick covers the documents whole and the first bytes of
        // the rest, not the archives (26.8 GB) and images (67 GB) whole.
        let mut heads = Vec::new();
        let mut at = 2 * GIB;
        for i in 0..3100u64 {
            let (len, ext, class) = match i % 31 {
                0 => (256 * MIB, "zip", FileClass::Archives),
                1..=10 => (64 * MIB, "jpg", FileClass::Images),
                _ => (64 << 10, "txt", FileClass::Documents),
            };
            heads.push(FileHead {
                ext: ext.to_owned(),
                class,
                whole_extent: crate::filetype::needs_whole_extent(ext),
                ..head(at, len, len, Some(1))
            });
            at += len + 16 * MIB;
        }
        let layout = with_heads(ntfs_like(TB, 512), heads);
        let p = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Quick,
        )
        .expect("plan");
        check(&p);
        assert!(!p.complete);
        let kinds: Vec<Phase> = p.more.iter().map(|m| m.phase).collect();
        assert_eq!(kinds, [Phase::MoreHeads, Phase::MoreStripes]);
        let deeper = &p.more[0];
        // Deeper goes past what the plan reached: every item starts at or after a planned head's end
        // and lies inside a file's first extent.
        let planned_heads = phase(&p, Phase::FileHeads);
        for item in &deeper.items {
            let file = layout
                .file_heads
                .iter()
                .find(|h| h.offset <= item.offset && item.end() <= h.offset + h.len)
                .unwrap_or_else(|| panic!("{item:?} is not inside a file"));
            let planned = planned_heads
                .items
                .iter()
                .find(|i| i.offset == file.offset)
                .map_or(file.offset, WorkItem::end);
            assert!(
                item.offset >= planned,
                "{item:?} overlaps the planned head of {file:?}"
            );
        }
        // The archives (the whole-extent class first, then the rest) come before the images.
        let first_image = deeper
            .items
            .iter()
            .position(|i| i.what == FileClass::Images.title())
            .expect("images get deeper too");
        assert!(deeper.items[..first_image]
            .iter()
            .all(|i| i.what == FileClass::Archives.title()));
        // Estimated at a budget's worth (plus the item that reached it), and the stripes at no more than
        // one.
        assert!(
            deeper.estimated_secs >= 300.0 && deeper.estimated_secs < 310.0,
            "{}",
            deeper.estimated_secs
        );
        assert!(p.more[1].estimated_secs <= 300.0);
        assert!(p.more[1].items.iter().all(|i| i.what.is_empty()));
        assert!(p
            .notes
            .iter()
            .any(|n| n.starts_with("When the plan is done before the deadline")
                && n.contains("deeper into files")));
        // The summary carries the list without its items, and JSON round-trips it.
        let s = p.summary();
        assert_eq!(s.more.len(), 2);
        assert_eq!(
            (s.more[0].items, s.more[0].bytes),
            (deeper.items.len(), deeper.bytes)
        );
        let json = serde_json::to_string(&p).expect("serializes");
        assert!(json.contains("\"phase\":\"more-heads\""));
        let back: Plan = serde_json::from_str(&json).expect("parses");
        assert_eq!(back, p);
        assert_eq!(
            p.more_work().count(),
            p.more.iter().map(|m| m.items.len()).sum::<usize>()
        );
        assert_eq!(p.more_bytes(), p.more.iter().map(|m| m.bytes).sum::<u64>());

        // The Full tier and a plan that fits its budget have no time-left list.
        let full = build(
            &disk(TB, MediaType::Hdd, false),
            &bench(100 * MB),
            &layout,
            Tier::Full,
        )
        .expect("plan");
        assert!(full.more.is_empty());
        let small = ntfs_like(8 * GIB, 512);
        let fits = build(
            &disk(8 * GIB, MediaType::Hdd, false),
            &bench(100 * MB),
            &small,
            Tier::Quick,
        )
        .expect("plan");
        assert!(fits.complete && fits.more.is_empty());
    }

    #[test]
    fn phases_number_and_name() {
        let numbers: Vec<u8> = [
            Phase::PartitionTables,
            Phase::Metadata,
            Phase::FileHeads,
            Phase::Stripes,
            Phase::FullPass,
        ]
        .iter()
        .map(|p| p.number())
        .collect();
        assert_eq!(numbers, [1, 2, 3, 4, 5]);
        assert_eq!(Phase::Metadata.to_string(), "filesystem metadata");
        assert_eq!(format!("{:<20}|", Phase::Stripes), "content stripes     |");
        assert!(Phase::PartitionTables < Phase::FullPass);
        assert_eq!(
            serde_json::to_string(&Phase::FullPass).expect("serializes"),
            "\"full-pass\""
        );
    }

    #[test]
    fn quick_tier_on_a_large_disk_is_partial() {
        let p = preview(&disk(TB, MediaType::Hdd, false), &bench(100 * MB), Tier::Quick).expect("preview");
        assert_eq!(p.target, "disk 3");
        assert_eq!(p.disk_number, Some(3));
        assert_eq!(p.full_pass_secs, 10_000);
        assert_eq!(p.budget_secs, Some(300));
        assert_eq!(p.estimated_secs, 300);
        assert_eq!(p.covered_bytes, 30_000 * MB);
        assert!(close(p.coverage, 0.03), "{}", p.coverage);
        assert!(!p.nist_clear);
        assert!(p.label.contains("not a NIST SP 800-88 Clear"));
        assert_eq!(p.notes.len(), 2);
        assert_eq!(p.notes[1], TEXT_NOTE);
    }

    #[test]
    fn thorough_tier_covers_more() {
        let p = preview(&disk(TB, MediaType::Hdd, false), &bench(150 * MB), Tier::Thorough).expect("preview");
        assert_eq!(p.budget_secs, Some(3600));
        assert_eq!(p.covered_bytes, 540_000 * MB);
        assert!(close(p.coverage, 0.54), "{}", p.coverage);
        assert_eq!(p.full_pass_secs, 6667);
    }

    #[test]
    fn full_tier_is_a_complete_pass() {
        let p = preview(&disk(TB, MediaType::Hdd, false), &bench(100 * MB), Tier::Full).expect("preview");
        assert_eq!(p.budget_secs, None);
        assert_eq!(p.estimated_secs, 10_000);
        assert_eq!(p.covered_bytes, TB);
        assert!(close(p.coverage, 1.0));
        assert!(p.nist_clear);
        assert!(p.label.contains("NIST SP 800-88 Rev. 2 Clear technique"));
    }

    #[test]
    fn the_full_label_names_what_the_pass_cannot_reach() {
        let hdd = full_label(MediaType::Hdd, true);
        assert!(
            hdd.ends_with(
                "(NIST SP 800-88 Rev. 2 Clear technique; does not reach areas hidden by an HPA or DCO)"
            ),
            "{hdd}"
        );
        let ssd = full_label(MediaType::Ssd, true);
        assert!(
            ssd.ends_with("does not reach the spare areas of flash or areas hidden by an HPA or DCO)"),
            "{ssd}"
        );
        let stick = full_label(MediaType::Unknown, true);
        assert!(stick.contains("any spare areas of flash"), "{stick}");
        let image = full_label(MediaType::Unknown, false);
        assert!(image.ends_with("Clear technique)"), "{image}");
        for media in [MediaType::Hdd, MediaType::Ssd] {
            let d = disk(TB, media, false);
            let p = preview(&d, &bench(100 * MB), Tier::Full).expect("preview");
            assert_eq!(p.label, full_label(media, true));
        }
    }

    #[test]
    fn small_disk_finishes_before_the_budget() {
        let p = preview(
            &disk(10_000 * MB, MediaType::Hdd, false),
            &bench(100 * MB),
            Tier::Standard,
        )
        .expect("preview");
        assert_eq!(p.full_pass_secs, 100);
        assert_eq!(p.estimated_secs, 100);
        assert_eq!(p.covered_bytes, 10_000 * MB);
        assert!(close(p.coverage, 1.0));
        assert!(!p.nist_clear);
        assert!(p.notes.iter().any(|n| n.contains("fits within this budget")));
    }

    #[test]
    fn solid_state_disk_gets_a_purge_note() {
        let p = preview(&disk(TB, MediaType::Ssd, false), &bench(500 * MB), Tier::Quick).expect("preview");
        assert!(p.notes.iter().any(|n| n.contains("Purge")));
    }

    #[test]
    fn preview_refuses_system_disk_and_bad_inputs() {
        let hdd = MediaType::Hdd;
        assert_eq!(
            preview(&disk(TB, hdd, true), &bench(100 * MB), Tier::Quick),
            Err(PlanError::SystemDisk {
                target: "disk 3".into()
            })
        );
        assert_eq!(
            preview(&disk(0, hdd, false), &bench(100 * MB), Tier::Quick),
            Err(PlanError::UnknownSize {
                target: "disk 3".into()
            })
        );
        assert_eq!(
            preview(&disk(TB, hdd, false), &bench(0), Tier::Full),
            Err(PlanError::NoThroughput {
                target: "disk 3".into()
            })
        );
        assert_eq!(
            PlanError::SystemDisk {
                target: "disk 3".into()
            }
            .to_string(),
            "disk 3 holds the running operating system and is never selectable"
        );
    }

    #[test]
    fn preview_on_an_image_file() {
        let img = TempImage::new("plan");
        let image = FileDisk::open_or_create(&img.0, 16 << 20, 512).expect("image");
        let options = BenchOptions {
            chunk_bytes: 1 << 20,
            sequential_sample_time: Duration::from_millis(20),
            random_sample_time: Duration::from_millis(20),
            ordered_sample_time: Duration::from_millis(20),
        };
        let measured = crate::bench::run_with(&image, &options).expect("benchmark");
        let p = preview(&image.identity(), &measured, Tier::Quick).expect("preview");
        assert!(p.target.starts_with("image "), "{}", p.target);
        assert_eq!(p.disk_number, None);
        assert_eq!(p.disk_size_bytes, 16 << 20);
        assert_eq!(p.media, MediaType::Unknown);
        assert!(close(p.coverage, 1.0), "{}", p.coverage);
        assert!(p.notes.iter().any(|n| n.contains("fits within this budget")));
        assert!(!p.nist_clear);
    }

    #[test]
    fn tier_names_parse_and_budgets_match() {
        assert_eq!("quick".parse::<Tier>(), Ok(Tier::Quick));
        assert_eq!(" Standard ".parse::<Tier>(), Ok(Tier::Standard));
        assert_eq!("THOROUGH".parse::<Tier>(), Ok(Tier::Thorough));
        assert_eq!("full".parse::<Tier>(), Ok(Tier::Full));
        assert_eq!("fast".parse::<Tier>(), Err(UnknownTier("fast".into())));
        for t in Tier::ALL {
            assert_eq!(t.to_string().parse::<Tier>(), Ok(t));
        }
        assert_eq!(Tier::Quick.budget(), Some(Duration::from_secs(300)));
        assert_eq!(Tier::Standard.budget(), Some(Duration::from_secs(1200)));
        assert_eq!(Tier::Thorough.budget(), Some(Duration::from_secs(3600)));
        assert_eq!(Tier::Full.budget(), None);
    }

    #[test]
    fn preview_serializes_to_json() {
        let p = preview(&disk(TB, MediaType::Hdd, false), &bench(100 * MB), Tier::Quick).expect("preview");
        let json = serde_json::to_string(&p).expect("serializes");
        assert!(json.contains("\"tier\":\"quick\""));
        assert!(json.contains("\"coverage\":0.03"));
        assert!(json.contains("\"budget_secs\":300"));
        assert!(json.contains("\"disk_number\":3"));
        assert!(json.contains("\"target\":\"disk 3\""));
    }
}
