//! Run report: what was done, to which disk, when and with what result. One [`Report`] records a run of
//! the benchmark, the layout scan, the plan (its summary: phases, counts and estimates, not the items)
//! or a sanitization. It serializes to JSON with a versioned schema ([`SCHEMA_VERSION`]) and renders as
//! text; the Pro edition adds a signed PDF certificate on top. The `phases` list holds the passes of a
//! sanitization, recorded by the executor ([`crate::write`]) or the firmware sanitize command.

use crate::bench::BenchResult;
use crate::devices::Disk;
use crate::fs::free::{DataLeft, VolumeIdentity};
use crate::fs::{FsKind, Layout, Scheme};
use crate::plan::{Plan, PlanSummary, Tier};
use std::fmt;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

/// Version of the JSON schema this engine writes. Added fields keep the version; a field that changes
/// meaning or disappears bumps it, and [`Report::from_json`] refuses other versions.
pub const SCHEMA_VERSION: u32 = 1;

/// Label of a run that does not sanitize.
const READ_ONLY_LABEL: &str = "Read-only run: no sanitization";

const DAY_SECS: u64 = 86_400;

/// What a report records.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RunKind {
    /// Read-only benchmark.
    Bench,
    /// Read-only partition and filesystem layout scan.
    Scan,
    /// Plan preview: a dry run.
    Plan,
    /// A sanitization: the plan was executed.
    Sanitize,
    /// A free-space overwrite of one volume: its files were kept.
    #[serde(rename = "free-space")]
    FreeSpace,
}

impl RunKind {
    /// Lower-case name used in JSON.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Bench => "bench",
            Self::Scan => "scan",
            Self::Plan => "plan",
            Self::Sanitize => "sanitize",
            Self::FreeSpace => "free-space",
        }
    }

    /// How the run is called in the text report.
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Bench => "benchmark",
            Self::Scan => "layout scan",
            Self::Plan => "plan preview",
            Self::Sanitize => "sanitization",
            Self::FreeSpace => "free-space overwrite",
        }
    }
}

impl fmt::Display for RunKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.title())
    }
}

/// A point in time with one-second resolution: seconds since the Unix epoch, written and read as RFC 3339
/// in UTC (`2026-10-29T12:00:00Z`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, serde::Serialize, serde::Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Timestamp {
    unix_secs: u64,
}

impl Timestamp {
    /// The current time.
    #[must_use]
    pub fn now() -> Self {
        let unix_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        Self { unix_secs }
    }

    /// A timestamp from seconds since the Unix epoch.
    #[must_use]
    pub fn from_unix_secs(unix_secs: u64) -> Self {
        Self { unix_secs }
    }

    /// Seconds since the Unix epoch.
    #[must_use]
    pub fn unix_secs(self) -> u64 {
        self.unix_secs
    }

    /// Seconds from `earlier` to this timestamp; 0 when `earlier` is the later one.
    #[must_use]
    pub fn secs_since(self, earlier: Self) -> u64 {
        self.unix_secs.saturating_sub(earlier.unix_secs)
    }
}

impl fmt::Display for Timestamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (days, secs) = (self.unix_secs / DAY_SECS, self.unix_secs % DAY_SECS);
        let (year, month, day) = civil_from_days(days);
        write!(
            f,
            "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
            secs / 3600,
            secs % 3600 / 60,
            secs % 60
        )
    }
}

/// Text that is not a `YYYY-MM-DDTHH:MM:SSZ` timestamp from 1970 on.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("not an RFC 3339 UTC timestamp (YYYY-MM-DDTHH:MM:SSZ): {0:?}")]
pub struct TimestampError(String);

impl FromStr for Timestamp {
    type Err = TimestampError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let b = s.as_bytes();
        let bad = || TimestampError(s.to_owned());
        let fixed = [
            (4, b'-'),
            (7, b'-'),
            (10, b'T'),
            (13, b':'),
            (16, b':'),
            (19, b'Z'),
        ];
        if b.len() != 20 || fixed.iter().any(|&(i, c)| b[i] != c) {
            return Err(bad());
        }
        let num = |r: Range<usize>| -> Result<u64, TimestampError> {
            let mut value = 0u64;
            for &c in &b[r] {
                if !c.is_ascii_digit() {
                    return Err(bad());
                }
                value = value * 10 + u64::from(c - b'0');
            }
            Ok(value)
        };
        let (year, month, day) = (num(0..4)?, num(5..7)?, num(8..10)?);
        let (hour, minute, second) = (num(11..13)?, num(14..16)?, num(17..19)?);
        let in_range = year >= 1970
            && (1..=12).contains(&month)
            && (1..=31).contains(&day)
            && hour < 24
            && minute < 60
            && second < 60;
        if !in_range {
            return Err(bad());
        }
        let days = days_from_civil(year, month, day);
        if civil_from_days(days) != (year, month, day) {
            return Err(bad());
        }
        Ok(Self {
            unix_secs: days * DAY_SECS + hour * 3600 + minute * 60 + second,
        })
    }
}

impl TryFrom<String> for Timestamp {
    type Error = TimestampError;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        s.parse()
    }
}

impl From<Timestamp> for String {
    fn from(t: Timestamp) -> Self {
        t.to_string()
    }
}

/// Days since 1970-01-01 to a Gregorian date (year, month, day); Howard Hinnant's `civil_from_days`.
fn civil_from_days(days: u64) -> (u64, u64, u64) {
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    (year, month, day)
}

/// The inverse of [`civil_from_days`] for dates from 1970 on.
fn days_from_civil(year: u64, month: u64, day: u64) -> u64 {
    let y = if month <= 2 { year - 1 } else { year };
    let era = y / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 };
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// What the layout scan found, condensed: the full [`Layout`] with every region is too long for a report.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScanSummary {
    /// Partitioning scheme.
    pub scheme: Scheme,
    /// GPT disk GUID or MBR disk signature; empty without a table.
    pub disk_id: String,
    /// One entry per partition, or one for a filesystem that occupies the whole device.
    pub volumes: Vec<VolumeSummary>,
    /// Regions of the partition tables and their backups.
    pub table_regions: usize,
    /// Bytes in those regions.
    pub table_bytes: u64,
    /// All located regions: partition tables and filesystem metadata.
    pub regions: usize,
    /// Coalesced extents the regions form.
    pub extents: usize,
    /// Bytes covered by the extents: what the first two phases of a sanitization overwrite.
    pub metadata_bytes: u64,
    /// Files whose content lies outside the located metadata; their first extents are the file heads
    /// of phase 3. 0 when no filesystem of the device is walked for files.
    #[serde(default)]
    pub file_heads: usize,
    /// Bytes of content in those files.
    #[serde(default)]
    pub file_bytes: u64,
    /// Files whose whole content lies inside the located metadata.
    #[serde(default)]
    pub resident_files: usize,
}

/// One volume of the scan summary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VolumeSummary {
    /// Partition number; `None` for a filesystem that occupies the whole device.
    pub partition: Option<u32>,
    /// Byte offset on the device.
    pub offset: u64,
    /// Size in bytes.
    pub size_bytes: u64,
    /// Partition type as recorded in the table; empty without a table.
    pub type_name: String,
    /// Partition name (GPT only).
    pub name: String,
    /// Filesystem found in the volume, when one is recognized.
    pub filesystem: Option<FsKind>,
    /// Volume label; empty when there is none.
    pub label: String,
    /// Metadata regions located in the volume.
    pub regions: usize,
    /// Bytes in those regions.
    pub region_bytes: u64,
}

impl From<&Layout> for ScanSummary {
    fn from(l: &Layout) -> Self {
        let count = |partition: Option<u32>| {
            l.regions_of(partition)
                .fold((0usize, 0u64), |(n, bytes), r| (n + 1, bytes + r.len))
        };
        let mut volumes = Vec::new();
        let (table_regions, table_bytes) = match &l.whole_disk {
            Some(fs) => {
                let (regions, region_bytes) = count(None);
                volumes.push(VolumeSummary {
                    partition: None,
                    offset: 0,
                    size_bytes: l.size_bytes,
                    type_name: String::new(),
                    name: String::new(),
                    filesystem: Some(fs.kind),
                    label: fs.label.clone(),
                    regions,
                    region_bytes,
                });
                (0, 0)
            }
            None => count(None),
        };
        for p in &l.partitions {
            let (regions, region_bytes) = count(Some(p.number));
            volumes.push(VolumeSummary {
                partition: Some(p.number),
                offset: p.offset,
                size_bytes: p.size_bytes,
                type_name: p.type_name.clone(),
                name: p.name.clone(),
                filesystem: p.filesystem.as_ref().map(|f| f.kind),
                label: p.filesystem.as_ref().map_or(String::new(), |f| f.label.clone()),
                regions,
                region_bytes,
            });
        }
        Self {
            scheme: l.scheme,
            disk_id: l.disk_id.clone(),
            volumes,
            table_regions,
            table_bytes,
            regions: l.regions.len(),
            extents: l.extents.len(),
            metadata_bytes: l.metadata_bytes,
            file_heads: l.file_heads.len(),
            file_bytes: l.file_bytes,
            resident_files: l.resident_files,
        }
    }
}

impl ScanSummary {
    fn render(&self, f: &mut fmt::Formatter<'_>, disk_bytes: u64) -> fmt::Result {
        let table = match (self.scheme, self.volumes.first()) {
            (Scheme::None, Some(v)) if v.partition.is_none() => {
                "none; one filesystem occupies the whole disk".to_owned()
            }
            (Scheme::None, _) => "none recognized".to_owned(),
            (scheme, _) => format!(
                "{scheme}, disk ID {}, {} partition{}",
                self.disk_id,
                self.volumes.len(),
                plural(self.volumes.len())
            ),
        };
        let share = if disk_bytes == 0 {
            0.0
        } else {
            self.metadata_bytes as f64 * 100.0 / disk_bytes as f64
        };
        writeln!(
            f,
            "Layout: partition table {table}; structures overwritten first: {} region{} in {} extent{}, {} \
             ({share:.3}% of the disk)",
            self.regions,
            plural(self.regions),
            self.extents,
            plural(self.extents),
            human_size(self.metadata_bytes)
        )?;
        if self.table_regions > 0 {
            writeln!(
                f,
                "  partition tables: {} region{}, {}",
                self.table_regions,
                plural(self.table_regions),
                human_size(self.table_bytes)
            )?;
        }
        if self.file_heads > 0 || self.resident_files > 0 {
            writeln!(
                f,
                "  file heads: {} file{} with content outside the metadata, {}; {} small file{} inside it",
                self.file_heads,
                plural(self.file_heads),
                human_size(self.file_bytes),
                self.resident_files,
                plural(self.resident_files)
            )?;
        }
        for v in &self.volumes {
            let fs = match v.filesystem {
                Some(kind) if v.label.is_empty() => kind.to_string(),
                Some(kind) => format!("{kind} \"{}\"", v.label),
                None => "no filesystem recognized".to_owned(),
            };
            match v.partition {
                None => write!(f, "  whole disk: {fs}")?,
                Some(n) => {
                    write!(f, "  partition {n}: {fs}")?;
                    if !v.type_name.is_empty() {
                        write!(f, ", type {}", v.type_name)?;
                    }
                    if !v.name.is_empty() {
                        write!(f, ", name \"{}\"", v.name)?;
                    }
                    write!(f, ", offset {}", human_size(v.offset))?;
                }
            }
            write!(
                f,
                ", size {}, {} region{}",
                human_size(v.size_bytes),
                v.regions,
                plural(v.regions)
            )?;
            if v.regions > 0 {
                write!(f, ", {}", human_size(v.region_bytes))?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

/// One phase of a sanitization run, as the executor ([`crate::write`]) records it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PhaseRecord {
    /// Name of the phase: partition tables, filesystem metadata, file heads, content stripes or
    /// remaining content.
    pub name: String,
    /// When the pass started.
    pub started_at: Timestamp,
    /// When the pass ended.
    pub finished_at: Timestamp,
    /// Bytes overwritten in the pass.
    pub bytes_written: u64,
    /// Bytes read in the pass: record patches compared before they were written, chunks checked for
    /// zeros. Absent (0) for a pass that only writes.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub bytes_read: u64,
    /// Work items the pass left alone: record patches whose bytes changed after the analysis, chunks
    /// that held zeros already. Absent (0) when there were none.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub skipped: u64,
    /// True when the pass ran to its end; false when the budget, a stop or a write error ended it, or
    /// when a firmware sanitize was not verified.
    pub completed: bool,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// The read-back check after a sanitization: sectors sampled evenly across what was written, each
/// expected to hold zeros.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct VerifyRecord {
    /// Sectors read back.
    pub sectors: usize,
    /// Bytes read back.
    pub bytes_read: u64,
    /// Sampled sectors that did not hold zeros.
    pub mismatches: usize,
    /// Device offset of the first such sector.
    pub first_mismatch: Option<u64>,
    /// Sampled sectors that could not be read.
    pub read_errors: usize,
}

impl VerifyRecord {
    /// True when every sampled sector was read and held zeros.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.mismatches == 0 && self.read_errors == 0
    }

    /// One sentence on the check, for the report and the user interfaces.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.sectors == 0 {
            return "Read-back check: nothing was written, so nothing was sampled.".to_owned();
        }
        let mut text = format!(
            "Read-back check: {} sector{} ({}) sampled evenly across the overwritten ranges",
            self.sectors,
            plural(self.sectors),
            human_size(self.bytes_read)
        );
        if self.passed() {
            text.push_str(", all zero.");
            return text;
        }
        if self.mismatches > 0 {
            text.push_str(&format!(
                "; {} not zero, the first at offset {}",
                self.mismatches,
                self.first_mismatch.unwrap_or(0)
            ));
        }
        if self.read_errors > 0 {
            text.push_str(&format!("; {} could not be read", self.read_errors));
        }
        text.push('.');
        text
    }
}

/// The record of one run.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Report {
    /// JSON schema version, [`SCHEMA_VERSION`].
    pub schema: u32,
    /// Product name.
    pub product: String,
    /// Engine version.
    pub version: String,
    /// What the run was.
    pub run: RunKind,
    /// True when the run only read the disk.
    pub read_only: bool,
    /// The disk the run worked on.
    pub disk: Disk,
    /// When the run started.
    pub started_at: Timestamp,
    /// When the run ended; `None` while it runs or when it was cut short.
    pub finished_at: Option<Timestamp>,
    /// The tier chosen; `None` for a benchmark or a scan.
    pub tier: Option<Tier>,
    /// Standards label of the run: what it claims and what it does not.
    pub label: String,
    /// Benchmark result, when the run measured the disk.
    pub bench: Option<BenchResult>,
    /// Layout scan summary, when the run read the layout.
    pub scan: Option<ScanSummary>,
    /// Plan summary, when the run built the work list of a tier.
    pub plan: Option<PlanSummary>,
    /// Sanitization passes in order; empty for a read-only run.
    pub phases: Vec<PhaseRecord>,
    /// The read-back check after a sanitization; `None` when none was made.
    #[serde(default)]
    pub verification: Option<VerifyRecord>,
    /// What a free-space overwrite found and did; `None` for every other run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub free_space: Option<FreeSpaceRecord>,
    /// What an online free-space overwrite (through the filesystem of a mounted volume) did; only in
    /// reports of kind `free-space` made by one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub online: Option<OnlineRecord>,
    /// Anything unexpected that was found and worked around.
    pub warnings: Vec<String>,
    /// Caveats and remarks.
    pub notes: Vec<String>,
    /// What the report is and is not, [`crate::REPORT_NOTICE`]; empty in reports written before it existed.
    #[serde(default)]
    pub notice: String,
}

/// What an online free-space overwrite did: fill files of zeros written through the filesystem of a mounted
/// volume and deleted again.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct OnlineRecord {
    /// The folder on the volume that held the fill files.
    pub path: String,
    /// True when the volume holds the running system.
    pub system_volume: bool,
    /// Small files the MFT takeover created on NTFS to overwrite the free MFT records; 0 when it did not
    /// run.
    #[serde(default)]
    pub mft_takeover_files: u64,
    /// True when the MFT takeover went on until the MFT grew, so that no free record was left untaken.
    #[serde(default)]
    pub mft_takeover_complete: bool,
    /// Free bytes before the run.
    pub free_bytes: u64,
    /// Free bytes left on purpose.
    pub reserve_bytes: u64,
    /// Bytes the fill files took.
    pub bytes_written: u64,
    /// Fill files written.
    pub files: u64,
    /// Why the fill stopped.
    pub stop: crate::fill::FillStop,
    /// True when the fill files were deleted afterwards.
    pub removed: bool,
}

impl OnlineRecord {
    /// Share of the free space the fill files took, 0 to 1.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.free_bytes == 0 {
            1.0
        } else {
            (self.bytes_written as f64 / self.free_bytes as f64).min(1.0)
        }
    }
}

/// What a free-space overwrite found on its volume and did. Never holds the name of a deleted file.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct FreeSpaceRecord {
    /// The volume: filesystem, label, serial, cluster size.
    pub volume: VolumeIdentity,
    /// Its partition number on the disk; `None` for a filesystem without a partition table.
    pub partition: Option<u32>,
    /// Free bytes of the volume.
    pub free_bytes: u64,
    /// Free bytes overwritten.
    pub free_bytes_overwritten: u64,
    /// Free bytes read and left alone because they held no data (only zeros, or only 0xFF as erased
    /// flash reads); only when the last stage read before it wrote.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub free_bytes_empty: u64,
    /// Records of deleted files the analysis found.
    pub records_found: u64,
    /// Records removed.
    pub records_removed: u64,
    /// Records left alone because their bytes had changed since the analysis or could not be read.
    pub records_skipped: u64,
    /// Records not planned: NTFS free records while the NTFS record patch is off.
    pub records_not_planned: u64,
    /// Deleted files whose first clusters were still free.
    pub deleted_files: u64,
    /// Of those, the files whose first clusters the run planned to overwrite before the rest.
    pub deleted_heads: u64,
    /// Data on the volume that a free-space overwrite does not reach.
    pub data_left: Vec<DataLeft>,
    /// Sectors the capacity probe wrote and read back before the first write; absent when it did not run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probed_sectors: Option<u64>,
    /// How the last stage chose between writing blind and reading each chunk first; absent when it did
    /// not choose (a hard disk, or too little free space left for it).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_first: Option<ReadFirst>,
    /// The check after the run; `None` when the run wrote nothing.
    pub check: Option<FreeCheck>,
}

/// The choice of a free-space run's last stage between writing every chunk and reading each chunk first,
/// leaving it alone when it holds no data. Reading first pays when the share of empty chunks is larger
/// than the write speed divided by the read speed, as on flash that is mostly empty.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ReadFirst {
    /// Chunks sampled across the stage's free space.
    pub samples: u32,
    /// Share of them that held no data, 0 to 1.
    pub empty_share: f64,
    /// Write speed over the stage's first bytes, bytes per second; 0 when the stage ended before.
    pub write_bytes_per_sec: u64,
    /// Read speed of the benchmark, bytes per second.
    pub read_bytes_per_sec: u64,
    /// True when the stage read each chunk first.
    pub used: bool,
}

impl FreeSpaceRecord {
    /// Share of the free space overwritten or found empty, 0 to 1.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.free_bytes == 0 {
            1.0
        } else {
            (self.free_bytes_overwritten + self.free_bytes_empty) as f64 / self.free_bytes as f64
        }
    }
}

/// The check after a free-space overwrite: the volume analysed again, the patches and a sample of the
/// overwritten free space read back.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FreeCheck {
    /// The allocation structures (FAT copies, allocation bitmaps) are byte-identical to before the run.
    pub allocation_unchanged: bool,
    /// The metadata of the files (their directory entries, the MFT records in use) is byte-identical.
    pub live_metadata_unchanged: bool,
    /// Every byte outside the free space and the patched sectors is identical; `None` when not checked.
    pub files_unchanged: Option<bool>,
    /// Patches read back as planned.
    pub patches_checked: u64,
    /// Patches read back not as planned, or unreadable.
    pub patches_failed: u64,
    /// Sectors of the overwritten free space read back.
    pub sectors: u64,
    /// Of those, the sectors that did not hold zeros.
    pub mismatches: u64,
    /// Sectors that could not be read.
    pub read_errors: u64,
    /// Records of deleted files the analysis still finds after the run.
    pub records_left: u64,
    /// Why the volume could not be analysed after the run; `None` when it could.
    pub error: Option<String>,
}

impl FreeCheck {
    /// True when nothing outside what the run may change differs and everything read back as planned.
    #[must_use]
    pub fn passed(&self) -> bool {
        self.error.is_none()
            && self.allocation_unchanged
            && self.live_metadata_unchanged
            && self.files_unchanged != Some(false)
            && self.patches_failed == 0
            && self.mismatches == 0
            && self.read_errors == 0
    }

    /// One sentence on the check.
    #[must_use]
    pub fn summary(&self) -> String {
        if let Some(e) = &self.error {
            return format!("Check after the run: FAILED, the volume could not be analysed again: {e}.");
        }
        let mut problems = Vec::new();
        if !self.allocation_unchanged {
            problems.push("the allocation structures changed".to_owned());
        }
        if !self.live_metadata_unchanged {
            problems.push("the metadata of the files changed".to_owned());
        }
        if self.files_unchanged == Some(false) {
            problems.push("bytes outside the free space changed".to_owned());
        }
        if self.patches_failed > 0 {
            problems.push(format!(
                "{} patches did not read back as planned",
                self.patches_failed
            ));
        }
        if self.mismatches > 0 || self.read_errors > 0 {
            problems.push(format!(
                "{} of {} sampled sectors held data and {} could not be read",
                self.mismatches, self.sectors, self.read_errors
            ));
        }
        if problems.is_empty() {
            format!(
                "Check after the run: passed: allocation and file metadata unchanged{}, {} patches and {} \
                 sampled sectors read back as planned.",
                if self.files_unchanged == Some(true) {
                    ", every byte outside the free space unchanged"
                } else {
                    ""
                },
                self.patches_checked,
                self.sectors
            )
        } else {
            format!("Check after the run: FAILED: {}.", problems.join("; "))
        }
    }
}

impl Report {
    /// Start a report of `run` on `disk`: started now, read-only, nothing recorded yet.
    #[must_use]
    pub fn new(run: RunKind, disk: Disk) -> Self {
        Self {
            schema: SCHEMA_VERSION,
            product: crate::PRODUCT_NAME.to_owned(),
            version: crate::VERSION.to_owned(),
            run,
            read_only: true,
            disk,
            started_at: Timestamp::now(),
            finished_at: None,
            tier: None,
            label: READ_ONLY_LABEL.to_owned(),
            bench: None,
            scan: None,
            plan: None,
            phases: Vec::new(),
            verification: None,
            free_space: None,
            online: None,
            warnings: Vec::new(),
            notes: Vec::new(),
            notice: crate::REPORT_NOTICE.to_owned(),
        }
    }

    /// Record the benchmark result.
    pub fn set_bench(&mut self, result: &BenchResult) {
        self.bench = Some(result.clone());
    }

    /// Record the layout scan: its summary, with its warnings appended to the report's.
    pub fn set_scan(&mut self, layout: &Layout) {
        self.scan = Some(ScanSummary::from(layout));
        self.warnings.extend(layout.warnings.iter().cloned());
    }

    /// Record the plan, without its items, with its tier and standards label.
    pub fn set_plan(&mut self, plan: &Plan) {
        self.tier = Some(plan.tier);
        self.label = plan.label.clone();
        self.plan = Some(plan.summary());
    }

    /// Mark the run as finished now.
    pub fn finish(&mut self) {
        self.finished_at = Some(Timestamp::now());
    }

    /// Seconds from start to finish, once finished.
    #[must_use]
    pub fn duration_secs(&self) -> Option<u64> {
        self.finished_at.map(|t| t.secs_since(self.started_at))
    }

    /// The report as pretty-printed JSON.
    pub fn to_json(&self) -> Result<String, ReportError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Read a report back from its JSON; refuses other schema versions.
    pub fn from_json(text: &str) -> Result<Self, ReportError> {
        #[derive(serde::Deserialize)]
        struct Schema {
            schema: u32,
        }
        let found = serde_json::from_str::<Schema>(text)?.schema;
        if found != SCHEMA_VERSION {
            return Err(ReportError::Schema { found });
        }
        Ok(serde_json::from_str(text)?)
    }

    /// The report as readable text: the [`fmt::Display`] rendering.
    #[must_use]
    pub fn to_text(&self) -> String {
        self.to_string()
    }

    /// Write the report to `path` in the format [`ReportFormat::for_path`] picks for it: text when the
    /// extension is `txt`, JSON otherwise. Returns the format used.
    pub fn save(&self, path: &Path) -> Result<ReportFormat, ReportError> {
        let format = ReportFormat::for_path(path);
        let body = match format {
            ReportFormat::Json => self.to_json()? + "\n",
            ReportFormat::Text => self.to_text(),
        };
        std::fs::write(path, body).map_err(|source| ReportError::Io {
            context: "writing report",
            path: path.to_owned(),
            source,
        })?;
        Ok(format)
    }

    /// Read a JSON report file.
    pub fn load(path: &Path) -> Result<Self, ReportError> {
        let text = std::fs::read_to_string(path).map_err(|source| ReportError::Io {
            context: "reading report",
            path: path.to_owned(),
            source,
        })?;
        Self::from_json(&text)
    }
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "{} report (schema {}), engine {}",
            self.product, self.schema, self.version
        )?;
        let written = if self.read_only {
            " Nothing was written to the disk."
        } else {
            ""
        };
        writeln!(f, "Run: {}. {}.{written}", self.run, self.label)?;
        writeln!(f, "Started:  {}", self.started_at)?;
        match self.finished_at {
            Some(t) => writeln!(
                f,
                "Finished: {t} ({})",
                human_duration(t.secs_since(self.started_at))
            )?,
            None => writeln!(f, "Finished: not recorded")?,
        }
        let d = &self.disk;
        write!(
            f,
            "Disk {}: {}, serial {}, {}, {} {}, path {}",
            d.number,
            d.model,
            if d.serial.is_empty() { "(none)" } else { &d.serial },
            human_size(d.size_bytes),
            d.bus,
            d.media,
            d.path
        )?;
        if !d.volumes.is_empty() {
            write!(f, ", volumes {}", d.volumes.join(" "))?;
        }
        if d.removable {
            f.write_str(", removable")?;
        }
        if d.is_system {
            f.write_str(", system disk")?;
        }
        writeln!(f)?;
        if let Some(b) = &self.bench {
            writeln!(
                f,
                "Benchmark: sequential read start {}, middle {}, end {}, pass estimate {}; random 4 KiB read \
                 {} IOPS; read {} in {:.1} s (sector size {} B)",
                human_rate(b.sequential_start_bytes_per_sec),
                human_rate(b.sequential_middle_bytes_per_sec),
                human_rate(b.sequential_end_bytes_per_sec),
                human_rate(b.sequential_bytes_per_sec),
                b.random_4k_iops,
                human_size(b.bytes_read),
                b.elapsed_secs,
                b.sector_bytes
            )?;
        }
        if let Some(s) = &self.scan {
            s.render(f, d.size_bytes)?;
        }
        if let Some(tier) = self.tier {
            let budget = tier
                .budget()
                .map_or("no limit".to_owned(), |d| human_duration(d.as_secs()));
            writeln!(f, "Tier: {tier} (budget {budget})")?;
        }
        if let Some(p) = &self.plan {
            writeln!(
                f,
                "Plan: {} item{} in {} phase{}, {} ({:.1}% of the disk), estimated {}; one full pass over \
                 the disk about {}",
                p.items,
                plural(p.items),
                p.phases.len(),
                plural(p.phases.len()),
                human_size(p.planned_bytes),
                p.coverage * 100.0,
                human_secs(p.estimated_secs),
                human_duration(p.full_pass_secs)
            )?;
            for ph in &p.phases {
                writeln!(
                    f,
                    "  {} {}: {} item{}, {}, {}, {}",
                    ph.phase.number(),
                    ph.phase,
                    ph.items,
                    plural(ph.items),
                    human_size(ph.bytes),
                    human_secs(ph.estimated_secs),
                    if ph.complete { "complete" } else { "partial" }
                )?;
            }
            if let Some(c) = &p.calibration {
                writeln!(
                    f,
                    "  Write calibration before the plan: {} in {:.1} s, {} (the whole window {}); the \
                     plan is timed with it",
                    human_size(c.bytes),
                    c.elapsed_secs,
                    human_rate(c.bytes_per_sec),
                    human_rate(c.mean_bytes_per_sec)
                )?;
            }
            for ph in &p.more {
                writeln!(
                    f,
                    "  then, in the time left, {}: {} item{}, {}, up to {}",
                    ph.phase,
                    ph.items,
                    plural(ph.items),
                    human_size(ph.bytes),
                    human_secs(ph.estimated_secs)
                )?;
            }
            for note in &p.notes {
                writeln!(f, "  - {note}")?;
            }
        }
        if self.phases.is_empty() {
            writeln!(f, "Phases: none recorded (no sanitization was run)")?;
        } else {
            writeln!(f, "Phases:")?;
            for p in &self.phases {
                write!(
                    f,
                    "  {}: {} to {}, {} written",
                    p.name,
                    p.started_at,
                    p.finished_at,
                    human_size(p.bytes_written)
                )?;
                if p.bytes_read > 0 {
                    write!(f, ", {} read", human_size(p.bytes_read))?;
                }
                if p.skipped > 0 {
                    write!(f, ", {} left alone", p.skipped)?;
                }
                writeln!(f, ", {}", if p.completed { "completed" } else { "stopped early" })?;
            }
        }
        if let Some(v) = &self.verification {
            writeln!(f, "{}", v.summary())?;
        }
        if let Some(s) = &self.free_space {
            write!(f, "Volume: {}", s.volume)?;
            match s.partition {
                Some(n) => writeln!(f, ", partition {n}")?,
                None => writeln!(f)?,
            }
            if s.free_bytes_empty > 0 {
                writeln!(
                    f,
                    "Free space: {}, of it overwritten {} and found empty {} ({:.1}%)",
                    human_size(s.free_bytes),
                    human_size(s.free_bytes_overwritten),
                    human_size(s.free_bytes_empty),
                    s.coverage() * 100.0
                )?;
            } else {
                writeln!(
                    f,
                    "Free space: {}, of it overwritten {} ({:.1}%)",
                    human_size(s.free_bytes),
                    human_size(s.free_bytes_overwritten),
                    s.coverage() * 100.0
                )?;
            }
            writeln!(
                f,
                "Records of deleted files: {} found, {} removed, {} left alone, {} not planned",
                s.records_found, s.records_removed, s.records_skipped, s.records_not_planned
            )?;
            writeln!(
                f,
                "Deleted files whose start was still free: {}, of them overwritten first: {}",
                s.deleted_files, s.deleted_heads
            )?;
            let left: Vec<String> = s.data_left.iter().map(ToString::to_string).collect();
            list(f, "Not reached by a free-space overwrite", &left)?;
            if let Some(c) = &s.check {
                writeln!(f, "{}", c.summary())?;
            }
        }
        if let Some(o) = &self.online {
            writeln!(
                f,
                "Online, through the filesystem of {}{}",
                o.path,
                if o.system_volume {
                    " (the running system's volume)"
                } else {
                    ""
                }
            )?;
            writeln!(
                f,
                "Free space: {}, of it filled {} ({:.1}%) in {} files, {} left on purpose; stopped because {}; \
                 fill files {}",
                human_size(o.free_bytes),
                human_size(o.bytes_written),
                o.coverage() * 100.0,
                o.files,
                human_size(o.reserve_bytes),
                o.stop,
                if o.removed { "deleted" } else { "NOT deleted" }
            )?;
        }
        list(f, "Warnings", &self.warnings)?;
        list(f, "Notes", &self.notes)?;
        if !self.notice.is_empty() {
            writeln!(f, "{}", self.notice)?;
        }
        Ok(())
    }
}

fn list(f: &mut fmt::Formatter<'_>, title: &str, items: &[String]) -> fmt::Result {
    if items.is_empty() {
        return Ok(());
    }
    writeln!(f, "{title}:")?;
    for item in items {
        writeln!(f, "  - {item}")?;
    }
    Ok(())
}

fn plural(n: usize) -> &'static str {
    if n == 1 {
        ""
    } else {
        "s"
    }
}

/// File format of a saved report.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReportFormat {
    /// Pretty-printed JSON, the machine-readable form; [`Report::load`] reads it back.
    Json,
    /// The text rendering.
    Text,
}

impl ReportFormat {
    /// Text for a `.txt` extension (any case), JSON for everything else.
    #[must_use]
    pub fn for_path(path: &Path) -> Self {
        match path.extension().and_then(|e| e.to_str()) {
            Some(ext) if ext.eq_ignore_ascii_case("txt") => Self::Text,
            _ => Self::Json,
        }
    }
}

impl fmt::Display for ReportFormat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Json => "JSON",
            Self::Text => "text",
        })
    }
}

/// Errors from reading and writing reports.
#[derive(Debug, thiserror::Error)]
pub enum ReportError {
    /// The file was written with another schema version.
    #[error("report schema {found} is not supported by this version (expected {SCHEMA_VERSION})")]
    Schema {
        /// The version found in the file.
        found: u32,
    },
    /// The JSON could not be produced or parsed.
    #[error("report JSON: {0}")]
    Json(#[from] serde_json::Error),
    /// The file could not be written or read.
    #[error("{context} {}: {source}", .path.display())]
    Io {
        /// What was being done.
        context: &'static str,
        /// The file.
        path: PathBuf,
        /// The underlying error.
        #[source]
        source: std::io::Error,
    },
}

/// `bytes` in decimal units with one decimal: `512.0 B`, `1.0 TB`. Shared by the text report and the
/// user interfaces.
#[must_use]
pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// `bytes_per_sec` as a rate: `150.0 MB/s`.
#[must_use]
pub fn human_rate(bytes_per_sec: u64) -> String {
    format!("{}/s", human_size(bytes_per_sec))
}

/// `secs` as `45 s`, `5 min 0 s` or `1 h 51 min`.
#[must_use]
pub fn human_duration(secs: u64) -> String {
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    match (h, m) {
        (0, 0) => format!("{s} s"),
        (0, _) => format!("{m} min {s} s"),
        _ => format!("{h} h {m} min"),
    }
}

/// An estimate in seconds: with one decimal below ten seconds (`0.3 s`), else as [`human_duration`] of
/// the rounded value.
#[must_use]
pub fn human_secs(secs: f64) -> String {
    if secs < 10.0 {
        format!("{secs:.1} s")
    } else {
        human_duration(secs.round() as u64)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::{BlockDevice, Identity, MemDisk};
    use crate::devices::{BusType, MediaType};
    use crate::fs;
    use crate::plan;

    const MIB: u64 = 1 << 20;
    const MB: u64 = 1_000_000;
    const TB: u64 = 1_000_000_000_000;
    const START: u64 = 1_793_275_200; // 2026-10-29T12:00:00Z

    fn disk() -> Disk {
        Disk {
            number: 3,
            path: "\\\\.\\PhysicalDrive3".into(),
            model: "Example 1TB".into(),
            serial: "S3-0001".into(),
            size_bytes: TB,
            bus: BusType::Usb,
            media: MediaType::Hdd,
            removable: true,
            is_system: false,
            volumes: vec!["E:".into()],
        }
    }

    fn bench(bps: u64) -> BenchResult {
        BenchResult {
            sequential_bytes_per_sec: bps,
            sequential_start_bytes_per_sec: bps + MB,
            sequential_middle_bytes_per_sec: bps,
            sequential_end_bytes_per_sec: bps - MB,
            random_4k_iops: 80,
            ordered_4k_iops: 0,
            sector_bytes: 512,
            bytes_read: 3 * MB,
            elapsed_secs: 4.5,
        }
    }

    /// A 16 MiB RAM disk with an MBR holding one NTFS-typed, still empty partition.
    fn layout() -> Layout {
        let mut dev = MemDisk::new(16 * MIB, 512).expect("geometry");
        let mut sector = [0u8; 512];
        sector[446 + 4] = 0x07;
        sector[446 + 8..446 + 12].copy_from_slice(&2048u32.to_le_bytes());
        sector[446 + 12..446 + 16].copy_from_slice(&8192u32.to_le_bytes());
        sector[510..512].copy_from_slice(&[0x55, 0xAA]);
        dev.write_at(0, &sector).expect("write the boot record");
        fs::scan(&dev).expect("scan")
    }

    /// The scanned layout stretched to the 1 TB of `disk()`: the boot record stays, the rest is content.
    fn big_layout() -> Layout {
        let mut l = layout();
        l.target = "disk 3".into();
        l.size_bytes = TB;
        l
    }

    fn full_report() -> Report {
        let mut r = Report::new(RunKind::Plan, disk());
        r.started_at = Timestamp::from_unix_secs(START);
        r.set_bench(&bench(100 * MB));
        let layout = big_layout();
        r.set_scan(&layout);
        let plan =
            plan::build(&Identity::from(&disk()), &bench(100 * MB), &layout, Tier::Quick).expect("plan");
        r.set_plan(&plan);
        r.finished_at = Some(Timestamp::from_unix_secs(START + 6));
        r
    }

    fn phase() -> PhaseRecord {
        PhaseRecord {
            name: "partition tables".into(),
            started_at: Timestamp::from_unix_secs(START),
            finished_at: Timestamp::from_unix_secs(START + 1),
            bytes_written: 66_048,
            bytes_read: 0,
            skipped: 0,
            completed: true,
        }
    }

    #[test]
    fn timestamps_render_and_parse_as_rfc3339_utc() {
        for (secs, text) in [
            (0, "1970-01-01T00:00:00Z"),
            (951_782_400, "2000-02-29T00:00:00Z"),
            (START, "2026-10-29T12:00:00Z"),
            (4_102_444_799, "2099-12-31T23:59:59Z"),
            (253_402_300_799, "9999-12-31T23:59:59Z"),
        ] {
            let t = Timestamp::from_unix_secs(secs);
            assert_eq!(t.to_string(), text);
            assert_eq!(text.parse::<Timestamp>().expect(text), t);
            assert_eq!(t.unix_secs(), secs);
        }
        for bad in [
            "",
            "2026-02-30T00:00:00Z",
            "2026-13-01T00:00:00Z",
            "2026-10-29T24:00:00Z",
            "2026-10-29 12:00:00Z",
            "2026-10-29T12:00:00+02:00",
            "1969-12-31T23:59:59Z",
            "2026-1x-29T12:00:00Z",
            "2026-10-29T12:00:éZ", // twenty bytes, but one of them starts a two-byte character
        ] {
            assert!(bad.parse::<Timestamp>().is_err(), "{bad:?}");
        }
        let (a, b) = (Timestamp::from_unix_secs(4), Timestamp::from_unix_secs(10));
        assert_eq!(b.secs_since(a), 6);
        assert_eq!(a.secs_since(b), 0);
        let now = Timestamp::now();
        assert_eq!(now.to_string().parse::<Timestamp>().expect("now"), now);
    }

    #[test]
    fn scan_summary_condenses_the_layout() {
        let l = layout();
        let s = ScanSummary::from(&l);
        assert_eq!(s.scheme, Scheme::Mbr);
        assert_eq!(s.volumes.len(), 1);
        let v = &s.volumes[0];
        assert_eq!(v.partition, Some(1));
        assert_eq!(v.offset, 2048 * 512);
        assert_eq!(v.size_bytes, 8192 * 512);
        assert_eq!(v.type_name, "NTFS or exFAT");
        assert_eq!(v.filesystem, None);
        assert_eq!((v.regions, v.region_bytes), (0, 0));
        assert!(s.table_regions >= 1, "{s:?}");
        assert_eq!(s.regions, s.table_regions);
        assert_eq!(s.table_bytes, l.metadata_bytes);
        assert_eq!((s.extents, s.metadata_bytes), (l.extents.len(), l.metadata_bytes));
    }

    #[test]
    fn report_round_trips_through_json() {
        let mut r = full_report();
        let json = r.to_json().expect("json");
        assert!(
            json.starts_with("{\n  \"schema\": 1,\n  \"product\": \"PriorityWipe\""),
            "{json}"
        );
        assert!(json.contains("\"run\": \"plan\""));
        assert!(json.contains("\"started_at\": \"2026-10-29T12:00:00Z\""));
        assert!(json.contains("\"tier\": \"quick\""));
        assert!(json.contains("\"phases\": []"));
        let back = Report::from_json(&json).expect("parse");
        assert_eq!(back, r);
        assert_eq!(back.duration_secs(), Some(6));

        r.phases.push(phase());
        r.finished_at = None;
        let back = Report::from_json(&r.to_json().expect("json")).expect("parse");
        assert_eq!(back, r);
        assert_eq!(back.duration_secs(), None);
    }

    #[test]
    fn other_schema_versions_are_refused() {
        let json = full_report()
            .to_json()
            .expect("json")
            .replacen("\"schema\": 1", "\"schema\": 2", 1);
        let err = Report::from_json(&json).expect_err("schema 2");
        assert!(matches!(err, ReportError::Schema { found: 2 }), "{err}");
        assert!(err.to_string().contains("expected 1"));
        assert!(Report::from_json("{}").is_err());
        assert!(Report::from_json("not json").is_err());
    }

    #[test]
    fn text_report_states_the_key_facts() {
        let r = full_report();
        let text = r.to_text();
        let p = r.plan.clone().expect("plan");
        assert_eq!(p.phases.len(), 2, "{p:?}");
        let plan_line = format!(
            "Plan: {} items in 2 phases, {} ({:.1}% of the disk), estimated 4 min 45 s; one full pass over \
             the disk about 2 h 46 min\n  1 partition tables: 1 item, 512.0 B, 0.0 s, complete\n  4 content \
             stripes: {} items, {}, 4 min 45 s, partial\n  then, in the time left, more content stripes: {} \
             items, {}, up to ",
            p.items,
            human_size(p.planned_bytes),
            p.coverage * 100.0,
            p.phases[1].items,
            human_size(p.phases[1].bytes),
            p.more[0].items,
            human_size(p.more[0].bytes)
        );
        assert!(text.contains(&plan_line), "missing {plan_line:?} in:\n{text}");
        assert!(text.contains("\n  - Estimate from a read benchmark"), "{text}");
        for expected in [
            "PriorityWipe report (schema 1), engine ",
            "Run: plan preview. Time-budgeted partial overwrite: not a NIST SP 800-88 Clear. Nothing was \
             written to the disk.",
            "Started:  2026-10-29T12:00:00Z",
            "Finished: 2026-10-29T12:00:06Z (6 s)",
            "Disk 3: Example 1TB, serial S3-0001, 1.0 TB, USB HDD, path \\\\.\\PhysicalDrive3, volumes E:, \
             removable",
            "Benchmark: sequential read start 101.0 MB/s, middle 100.0 MB/s, end 99.0 MB/s, pass estimate \
             100.0 MB/s; random 4 KiB read 80 IOPS; read 3.0 MB in 4.5 s (sector size 512 B)",
            "Layout: partition table MBR, disk ID ",
            "  partition tables: ",
            "  partition 1: no filesystem recognized, type NTFS or exFAT, offset 1.0 MB, size 4.2 MB, 0 regions\n",
            "Tier: quick (budget 5 min 0 s)",
            "Phases: none recorded (no sanitization was run)",
            "is outside this plan and keeps its content",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
        }
        assert!(text.ends_with('\n'));
        // The report says last what it is not; a report written before the notice existed has none.
        assert!(text.ends_with(&format!("{}\n", crate::REPORT_NOTICE)), "{text}");
        assert!(text.contains("not a certificate of erasure"));
        let mut json: serde_json::Value = serde_json::from_str(&r.to_json().expect("json")).expect("value");
        assert_eq!(json["notice"], crate::REPORT_NOTICE);
        json.as_object_mut().expect("object").remove("notice");
        let older = Report::from_json(&json.to_string()).expect("older report");
        assert!(older.notice.is_empty() && !older.to_text().contains("certificate"));

        let mut bench_only = Report::new(RunKind::Bench, disk());
        bench_only.set_bench(&bench(100 * MB));
        let text = bench_only.to_text();
        assert!(
            text.contains("Run: benchmark. Read-only run: no sanitization. Nothing was written to the disk.")
        );
        assert!(text.contains("Finished: not recorded"));
        for absent in ["Tier:", "Layout:", "Plan:", "Warnings:", "Notes:"] {
            assert!(!text.contains(absent), "{absent} in:\n{text}");
        }

        let mut with_phase = full_report();
        with_phase.read_only = false;
        with_phase.phases.push(phase());
        let text = with_phase.to_text();
        assert!(text.contains(
            "Phases:\n  partition tables: 2026-10-29T12:00:00Z to 2026-10-29T12:00:01Z, 66.0 KB written, \
             completed\n"
        ));
        assert!(!text.contains("Nothing was written"));
    }

    #[test]
    fn save_picks_the_format_by_extension() {
        let dir = std::env::temp_dir();
        let stem = format!("prioritywipe-report-test-{}", std::process::id());
        let json_path = dir.join(format!("{stem}.json"));
        let text_path = dir.join(format!("{stem}.TXT"));
        let r = full_report();
        assert_eq!(r.save(&json_path).expect("save json"), ReportFormat::Json);
        assert_eq!(r.save(&text_path).expect("save text"), ReportFormat::Text);
        assert_eq!(Report::load(&json_path).expect("load"), r);
        let json = std::fs::read_to_string(&json_path).expect("read json");
        assert!(json.ends_with("}\n"));
        let text = std::fs::read_to_string(&text_path).expect("read text");
        assert_eq!(text, r.to_text());
        assert!(Report::load(&text_path).is_err());
        let _ = std::fs::remove_file(&json_path);
        let _ = std::fs::remove_file(&text_path);

        let missing = dir.join(format!("{stem}-missing.json"));
        let err = Report::load(&missing).expect_err("missing file");
        assert!(err.to_string().starts_with("reading report "), "{err}");
        for (name, format) in [
            ("run.txt", ReportFormat::Text),
            ("run.Txt", ReportFormat::Text),
            ("run.json", ReportFormat::Json),
            ("run", ReportFormat::Json),
            ("run.txt.json", ReportFormat::Json),
        ] {
            assert_eq!(ReportFormat::for_path(Path::new(name)), format, "{name}");
        }
    }

    #[test]
    fn units_read_well() {
        assert_eq!(human_duration(45), "45 s");
        assert_eq!(human_duration(300), "5 min 0 s");
        assert_eq!(human_duration(6667), "1 h 51 min");
        assert_eq!(human_secs(0.0125), "0.0 s");
        assert_eq!(human_secs(3.06), "3.1 s");
        assert_eq!(human_secs(9.96), "10.0 s");
        assert_eq!(human_secs(10.4), "10 s");
        assert_eq!(human_secs(299.98), "5 min 0 s");
        assert_eq!(human_size(512), "512.0 B");
        assert_eq!(human_size(1_000_000_000_000), "1.0 TB");
        assert_eq!(human_rate(150_000_000), "150.0 MB/s");
    }
}
