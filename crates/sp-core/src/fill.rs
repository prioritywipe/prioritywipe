//! The online free-space overwrite of a mounted volume: through its filesystem, fill files of zeros take
//! the free space until only a reserve is left, the volume is full or the deadline comes, and are then
//! deleted. It works on any filesystem the operating system writes, the volume of the running system
//! included. The filesystem places the files, so there is no order inside the free space, and what it
//! keeps for itself (reserved blocks, the NTFS MFT zone, space held for metadata) and copies of old blocks
//! (shadow copies, snapshots) stay out of reach; the offline mode ([`crate::freespace`]) has neither
//! limit but needs the volume taken out of use.
//!
//! On NTFS the names and small files of deleted files sit in free records of the master file table, which
//! a fill with large files never reaches. The MFT takeover comes first there: small files whose zeros the
//! filesystem keeps inside their records are created batch by batch, so that NTFS hands out its free
//! records one by one and writes them anew, until a batch takes about a record of free space per file:
//! the MFT then grows instead, no free record being left.
//!
//! The files live in a folder `PriorityWipe-free-space-<id>` at the volume's root with a marker file in it.
//! A guard deletes the folder however the fill ends, and [`leftovers`] finds the folders that a crash or
//! a power cut left behind; only folders with the marker are ever deleted.

use crate::report::{human_size, OnlineRecord, Report};
use crate::write::Control;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Start of the name of a fill folder; an id follows.
pub const FOLDER_PREFIX: &str = "PriorityWipe-free-space-";
/// The file that marks a fill folder as PriorityWipe's.
const MARKER: &str = "prioritywipe-fill.txt";
const MARKER_TEXT: &str = "PriorityWipe fills the free space of this volume with files of zeros and deletes them \
                           again. If this folder is still here, a run was interrupted: delete the folder, or let \
                           PriorityWipe remove it at its next start.\n";
/// Default size of one fill file: below the FAT32 limit of 4 GiB.
pub const DEFAULT_FILE_BYTES: u64 = 1 << 30;
/// Default largest single write.
pub const DEFAULT_CHUNK_BYTES: usize = 8 << 20;
/// Free bytes left on the volume of the running system unless asked otherwise, so that the system can
/// still write its page file, logs and updates during the run.
pub const SYSTEM_RESERVE_BYTES: u64 = 2 << 30;
/// Smallest allocation unit assumed; larger clusters are asked for ([`cluster_bytes`]).
const MIN_UNIT: u64 = 4096;
/// Largest allocation unit used for the whole-cluster writes.
const MAX_UNIT: u64 = 1 << 20;
/// Most files of one cluster written after the volume is full.
const TOP_UP_FILES: u64 = 1024;
/// The free space is asked for again after this many bytes, in case something else writes too.
const QUERY_EVERY: u64 = if cfg!(test) { 512 << 10 } else { 256 << 20 };
/// Bytes of zeros in each file of the MFT takeover: few enough that NTFS keeps them inside the file's
/// record of 1 KiB, enough to cover most of what a deleted file left there.
const TAKEOVER_BYTES: usize = 600;
/// Files of the MFT takeover created between two looks at the free space.
const TAKEOVER_BATCH: u64 = 256;
/// Files per folder of the MFT takeover.
const TAKEOVER_FOLDER: u64 = 4096;
/// A batch that takes more free space than this per file means that the MFT grows: half a record of 1 KiB.
/// The directory entries of a batch take about a tenth of it.
const GROWTH_PER_FILE: u64 = 512;
/// Most files the MFT takeover creates.
const TAKEOVER_MAX: u64 = 4_000_000;

/// What a fill is asked to do.
#[derive(Debug, Clone, PartialEq)]
pub struct FillRequest {
    /// Time budget; `None` without a limit.
    pub budget: Option<Duration>,
    /// Free bytes to leave on the volume.
    pub reserve_bytes: u64,
    /// Largest fill file.
    pub file_bytes: u64,
    /// Largest single write.
    pub chunk_bytes: usize,
    /// Stop after this many bytes; `None` to fill the volume.
    pub limit_bytes: Option<u64>,
    /// Take over the free MFT records first (NTFS), within half the budget.
    pub takeover: bool,
    /// Shortest interval between two progress reports.
    pub progress_interval: Duration,
}

impl FillRequest {
    /// A fill within `budget` with no reserve, files of [`DEFAULT_FILE_BYTES`] and writes of
    /// [`DEFAULT_CHUNK_BYTES`].
    #[must_use]
    pub fn new(budget: Option<Duration>) -> Self {
        Self {
            budget,
            reserve_bytes: 0,
            file_bytes: DEFAULT_FILE_BYTES,
            chunk_bytes: DEFAULT_CHUNK_BYTES,
            limit_bytes: None,
            takeover: false,
            progress_interval: crate::write::DEFAULT_PROGRESS_INTERVAL,
        }
    }
}

/// A snapshot of the fill for the progress callback.
#[derive(Debug, Clone, PartialEq)]
pub struct FillProgress {
    /// Bytes written so far.
    pub bytes_written: u64,
    /// Bytes the fill aims at: the free space less the reserve, or the limit.
    pub target_bytes: u64,
    /// Fill files created so far.
    pub files: u64,
    /// Seconds since the start.
    pub elapsed_secs: f64,
    /// Seconds to the deadline; `None` without one.
    pub time_left_secs: Option<f64>,
}

/// Why the fill stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FillStop {
    /// The volume is full: not even a small write found space.
    Full,
    /// Only the reserve is left.
    Reserve,
    /// The deadline came.
    Budget,
    /// The byte limit of the request was reached.
    Limit,
    /// The progress callback stopped it.
    Cancelled,
}

impl std::fmt::Display for FillStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Full => "the volume was full",
            Self::Reserve => "only the reserve was left",
            Self::Budget => "the time budget ran out",
            Self::Limit => "the byte limit was reached",
            Self::Cancelled => "it was cancelled",
        })
    }
}

/// What a fill did.
#[derive(Debug, Clone, PartialEq)]
pub struct FillOutcome {
    /// The fill folder.
    pub folder: PathBuf,
    /// Free bytes of the volume before the fill.
    pub free_before: u64,
    /// Bytes the fill aimed at.
    pub target_bytes: u64,
    /// Bytes written.
    pub bytes_written: u64,
    /// Fill files written.
    pub files: u64,
    /// Small files the MFT takeover created; 0 when it did not run.
    pub takeover_files: u64,
    /// True when the MFT takeover went on until the MFT grew, so that no free record was left untaken.
    pub takeover_complete: bool,
    /// Why it stopped.
    pub stop: FillStop,
    /// Seconds the fill took, the deletion included.
    pub elapsed_secs: f64,
    /// Why the fill folder could not be deleted; `None` when it was.
    pub remove_error: Option<String>,
}

impl FillOutcome {
    /// Share of the free space before the fill that the files took, 0 to 1.
    #[must_use]
    pub fn coverage(&self) -> f64 {
        if self.free_before == 0 {
            1.0
        } else {
            (self.bytes_written as f64 / self.free_before as f64).min(1.0)
        }
    }

    /// What the run claims and what not.
    #[must_use]
    pub fn label(&self) -> String {
        let share = self.coverage() * 100.0;
        match self.stop {
            FillStop::Cancelled => crate::write::INTERRUPTED_LABEL.to_owned(),
            FillStop::Full | FillStop::Reserve => format!(
                "Online free-space overwrite: the free space filled with zeros through the filesystem ({share:.0}% \
                 of it) and released again, the files on the volume kept. The filesystem chose the places; its \
                 records of deleted files were not reached. Not a sanitization of the disk"
            ),
            FillStop::Budget | FillStop::Limit => format!(
                "Time-budgeted online free-space overwrite: about {share:.0}% of the free space filled with zeros \
                 through the filesystem and released again, the files on the volume kept. The filesystem chose \
                 the places; its records of deleted files were not reached. Not a sanitization of the disk"
            ),
        }
    }

    /// One sentence on what the fill did.
    #[must_use]
    pub fn summary(&self) -> String {
        format!(
            "Filled {} of {} free ({:.1}%) with {} file{} of zeros in {:.0} s and stopped because {}; {}.",
            human_size(self.bytes_written),
            human_size(self.free_before),
            self.coverage() * 100.0,
            self.files,
            if self.files == 1 { "" } else { "s" },
            self.elapsed_secs,
            self.stop,
            match &self.remove_error {
                None => "the files were deleted again".to_owned(),
                Some(e) => format!(
                    "the fill folder could not be deleted ({e}); delete {} by hand",
                    self.folder.display()
                ),
            }
        )
    }

    /// Record the run in `report` (of kind [`RunKind::FreeSpace`](crate::report::RunKind)): the online
    /// record, the label and the notes. `system_volume` and `reserve_bytes` as the run had them.
    pub fn record_in(&self, report: &mut Report, system_volume: bool, reserve_bytes: u64) {
        report.read_only = false;
        report.finish();
        report.label = self.label();
        report.online = Some(OnlineRecord {
            path: self.folder.parent().unwrap_or(&self.folder).display().to_string(),
            system_volume,
            mft_takeover_files: self.takeover_files,
            mft_takeover_complete: self.takeover_complete,
            free_bytes: self.free_before,
            reserve_bytes,
            bytes_written: self.bytes_written,
            files: self.files,
            stop: self.stop,
            removed: self.remove_error.is_none(),
        });
        if reserve_bytes > 0 {
            report.notes.push(format!(
                "{} of the free space were left on purpose{}; what deleted files left there was not \
                 overwritten.",
                human_size(reserve_bytes),
                if system_volume {
                    ", so that the running system keeps room for its page file, logs and updates"
                } else {
                    ""
                }
            ));
        }
        if self.takeover_files > 0 {
            report.notes.push(format!(
                "MFT takeover: {} small files of zeros took over free MFT records first{}, overwriting the \
                 names and small files of deleted files kept in them.",
                self.takeover_files,
                if self.takeover_complete {
                    ", until the MFT grew: no free record was left"
                } else {
                    "; it stopped before the MFT grew, so some free records may still hold them"
                }
            ));
        }
        report.notes.push(
            "The filesystem's own records of deleted files outside free MFT records (directory entries and \
             indexes, inodes, the journal) keep their names and sizes; the offline mode (free-space with a \
             disk and partition) removes them."
                .to_owned(),
        );
        report.notes.push(
            "Copies of old blocks that the system keeps (shadow copies, restore points, snapshots) are out of \
             reach of a fill; delete them first if they may hold deleted files."
                .to_owned(),
        );
        report.notes.push(self.summary());
        if let Some(e) = &self.remove_error {
            report.warnings.push(format!(
                "The fill folder {} could not be deleted ({e}); delete it by hand to get the space back.",
                self.folder.display()
            ));
        }
    }
}

/// Errors of a fill. The fill folder is deleted before one is returned.
#[derive(Debug, thiserror::Error)]
#[error("{context}: {source}")]
pub struct FillError {
    /// What was being done.
    pub context: String,
    /// The error of the operating system.
    #[source]
    pub source: io::Error,
}

fn failed(context: impl Into<String>) -> impl FnOnce(io::Error) -> FillError {
    let context = context.into();
    move |source| FillError { context, source }
}

/// Deletes the fill folder when dropped, unless [`Guard::remove`] did.
struct Guard {
    folder: PathBuf,
    done: bool,
}

impl Guard {
    fn remove(mut self) -> io::Result<()> {
        self.done = true;
        fs::remove_dir_all(&self.folder)
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        if !self.done {
            let _ = fs::remove_dir_all(&self.folder);
        }
    }
}

/// Fill the free space of the volume whose root (a drive letter's root or a mount point) is `root` as
/// `request` asks, then delete the fill files. `progress` is called at least every
/// [`FillRequest::progress_interval`] and can stop the fill.
///
/// # Errors
/// [`FillError`] when the free space cannot be queried, the folder or a file cannot be created, or a
/// write fails other than for a full volume; the fill folder is deleted first.
pub fn fill(
    root: &Path,
    request: &FillRequest,
    progress: &mut dyn FnMut(&FillProgress) -> Control,
) -> Result<FillOutcome, FillError> {
    let unit = cluster_bytes(root).unwrap_or(MIN_UNIT);
    fill_with(root, request, unit, &mut || free_bytes(root), progress)
}

/// [`fill`] on a volume whose clusters hold `unit` bytes, with `free` asked for its free bytes.
fn fill_with(
    root: &Path,
    request: &FillRequest,
    unit: u64,
    free: &mut dyn FnMut() -> io::Result<u64>,
    progress: &mut dyn FnMut(&FillProgress) -> Control,
) -> Result<FillOutcome, FillError> {
    // Every write a whole number of clusters: a driver writes only the sectors a write covers, and the
    // rest of a cluster keeps what it held before (exFAT on Linux).
    let unit = unit.clamp(MIN_UNIT, MAX_UNIT).next_power_of_two() as usize;
    let start = Instant::now();
    let deadline = request.budget.map(|b| start + b);
    let free_before = free().map_err(failed(format!("the free space of {}", root.display())))?;
    let room = free_before.saturating_sub(request.reserve_bytes);
    let target = request.limit_bytes.map_or(room, |l| l.min(room));
    // Without a reserve or a limit the fill goes on until the volume is full: the free space reported
    // can leave out blocks this process may still take (the root reserve of ext4).
    let unbounded = request.reserve_bytes == 0 && request.limit_bytes.is_none();
    let stop_at = if unbounded { u64::MAX } else { target };
    let folder = root.join(format!("{FOLDER_PREFIX}{}", id()));
    fs::create_dir(&folder).map_err(failed(format!("creating {}", folder.display())))?;
    let guard = Guard {
        folder: folder.clone(),
        done: false,
    };
    // A whole cluster, synced, like every file of the fill: a cluster given to a file that is deleted
    // before its data reaches the disk keeps what it held before.
    let mut marker = MARKER_TEXT.as_bytes().to_vec();
    marker.resize(marker.len().div_ceil(unit) * unit, b'\n');
    File::create(folder.join(MARKER))
        .and_then(|mut f| f.write_all(&marker).and_then(|()| f.sync_all()))
        .map_err(failed("writing the marker file"))?;
    hide(&folder);
    let (takeover_files, takeover_complete) = if request.takeover {
        // Half the budget at most: the large files reach more of the free space.
        let until = request.budget.map(|b| start + b / 2);
        let taken = takeover(&folder.join("mft"), until, free)?;
        // The records keep what the files wrote into them. Deleted now, the files give back what
        // they took, so that the fill below overwrites it whole (on a filesystem that turned out to
        // keep small files in clusters, their tails).
        fs::remove_dir_all(folder.join("mft")).map_err(failed("deleting the files of the MFT takeover"))?;
        taken
    } else {
        (0, false)
    };

    let chunk = (request.chunk_bytes.max(unit) / unit) * unit;
    let zeros = vec![0u8; chunk];
    let file_bytes = request.file_bytes.max(chunk as u64);
    let (mut written, mut files, mut since_query) = (0u64, 0u64, 0u64);
    let mut last_report = start;
    let mut current: Option<(File, u64)> = None;
    let stop = loop {
        if written >= stop_at {
            break if request.limit_bytes.is_some_and(|l| l < room) {
                FillStop::Limit
            } else {
                FillStop::Reserve
            };
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break FillStop::Budget;
        }
        if current.as_ref().map_or(true, |c| c.1 >= file_bytes) {
            if let Some((file, _)) = current.take() {
                file.sync_all().map_err(failed("flushing a fill file"))?;
            }
            let path = folder.join(format!("fill-{files:06}.bin"));
            current = Some((
                create(&path).map_err(failed(format!("creating {}", path.display())))?,
                0,
            ));
            files += 1;
        }
        let Some((file, in_file)) = current.as_mut() else {
            continue;
        };
        let want = (stop_at - written).min(file_bytes - *in_file).min(chunk as u64) as usize;
        let n = match write_some(file, &zeros[..want]) {
            Ok(n) => n as u64,
            Err(e) if is_full(&e) => {
                // The last free clusters: smaller and smaller writes until not even one fits.
                let tail = squeeze(file, &zeros[..want.min(chunk)], unit);
                written += tail;
                break FillStop::Full;
            }
            Err(e) => return Err(failed("writing a fill file")(e)),
        };
        written += n;
        *in_file += n;
        since_query += n;
        if since_query >= QUERY_EVERY && !unbounded {
            since_query = 0;
            let now = free().map_err(failed("the free space"))?;
            if now <= request.reserve_bytes {
                break FillStop::Reserve;
            }
        }
        if last_report.elapsed() >= request.progress_interval {
            last_report = Instant::now();
            let snapshot = FillProgress {
                bytes_written: written,
                target_bytes: target.max(written),
                files,
                elapsed_secs: start.elapsed().as_secs_f64(),
                time_left_secs: deadline.map(|d| d.saturating_duration_since(last_report).as_secs_f64()),
            };
            if progress(&snapshot) == Control::Stop {
                break FillStop::Cancelled;
            }
        }
    };
    if let Some((file, _)) = current.take() {
        file.sync_all().map_err(failed("flushing a fill file"))?;
    }
    if stop == FillStop::Full {
        // A new file can find clusters the growing one no longer did (exFAT left one behind).
        let (bytes, n) = top_up(&folder, unit);
        written += bytes;
        files += n;
    }
    let remove_error = guard.remove().err().map(|e| e.to_string());
    Ok(FillOutcome {
        folder,
        free_before,
        target_bytes: target,
        bytes_written: written,
        files,
        takeover_files,
        takeover_complete,
        stop,
        elapsed_secs: start.elapsed().as_secs_f64(),
        remove_error,
    })
}

/// The MFT takeover under `base`: small files of zeros, batch by batch, until a batch takes more than
/// [`GROWTH_PER_FILE`] of free space per file (the MFT grows), `until` comes or the volume is full.
/// Returns the files created and whether the MFT grew.
fn takeover(
    base: &Path,
    until: Option<Instant>,
    free: &mut dyn FnMut() -> io::Result<u64>,
) -> Result<(u64, bool), FillError> {
    let data = [0u8; TAKEOVER_BYTES];
    let mut files = 0u64;
    let mut before = free().map_err(failed("the free space"))?;
    while files < TAKEOVER_MAX {
        if until.is_some_and(|d| Instant::now() >= d) {
            return Ok((files, false));
        }
        for _ in 0..TAKEOVER_BATCH {
            let dir = base.join(format!("{:04}", files / TAKEOVER_FOLDER));
            if files % TAKEOVER_FOLDER == 0 {
                match fs::create_dir_all(&dir) {
                    Ok(()) => {}
                    Err(e) if is_full(&e) => return Ok((files, false)),
                    Err(e) => return Err(failed(format!("creating {}", dir.display()))(e)),
                }
            }
            match fs::write(dir.join(format!("m{files:07}")), data) {
                Ok(()) => files += 1,
                Err(e) if is_full(&e) => return Ok((files, false)),
                Err(e) => return Err(failed("writing a file of the MFT takeover")(e)),
            }
        }
        let now = free().map_err(failed("the free space"))?;
        if before.saturating_sub(now) > TAKEOVER_BATCH * GROWTH_PER_FILE {
            return Ok((files, true));
        }
        before = now;
    }
    Ok((files, false))
}

/// Files of one cluster (`unit` bytes) of zeros in `folder` until one cannot be written, at most
/// [`TOP_UP_FILES`]; returns the bytes and files written.
fn top_up(folder: &Path, unit: usize) -> (u64, u64) {
    let zeros = vec![0u8; unit];
    let mut files = 0;
    while files < TOP_UP_FILES {
        let written = create(&folder.join(format!("top-{files:04}.bin")))
            .and_then(|mut f| f.write_all(&zeros).and_then(|()| f.sync_all()));
        if written.is_err() {
            break;
        }
        files += 1;
    }
    (files * unit as u64, files)
}

/// One write of at most `buf`; a write that takes nothing counts as a full volume.
fn write_some(file: &mut File, buf: &[u8]) -> io::Result<usize> {
    match file.write(buf)? {
        0 => Err(io::Error::from_raw_os_error(if cfg!(windows) { 112 } else { 28 })),
        n => Ok(n),
    }
}

/// Write halves of `buf` down to one cluster (`unit` bytes) while any fits, at most `buf.len()` bytes in
/// all; returns the bytes written.
fn squeeze(file: &mut File, buf: &[u8], unit: usize) -> u64 {
    let mut written = 0;
    let mut size = buf.len() / 2;
    while size >= unit {
        let left = buf.len() - written as usize;
        if size > left {
            size /= 2;
            continue;
        }
        match write_some(file, &buf[..size]) {
            Ok(n) => written += n as u64,
            Err(_) => size /= 2,
        }
    }
    let _ = file.sync_all();
    written
}

/// True for the errors of a full volume or an exhausted quota.
fn is_full(e: &io::Error) -> bool {
    // Windows: ERROR_HANDLE_DISK_FULL, ERROR_DISK_FULL; elsewhere ENOSPC, EDQUOT.
    let full: &[i32] = if cfg!(windows) { &[39, 112] } else { &[28, 122] };
    e.raw_os_error().is_some_and(|c| full.contains(&c))
}

/// A new fill file; on Windows written through to the disk and kept out of the search index.
fn create(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_ATTRIBUTE_NOT_CONTENT_INDEXED, FILE_FLAG_WRITE_THROUGH,
        };
        options
            .custom_flags(FILE_FLAG_WRITE_THROUGH)
            .attributes(FILE_ATTRIBUTE_NOT_CONTENT_INDEXED);
    }
    options.open(path)
}

/// Hide the fill folder from Explorer and the search index (Windows); elsewhere nothing.
fn hide(folder: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            SetFileAttributesW, FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
        };
        let wide: Vec<u16> = folder.as_os_str().encode_wide().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated path that outlives the call.
        unsafe {
            SetFileAttributesW(
                wide.as_ptr(),
                FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED,
            );
        }
    }
    #[cfg(not(windows))]
    let _ = folder;
}

/// The name of the filesystem of the mounted volume that holds `path`, as the system gives it: `NTFS`,
/// `FAT32`, `exFAT` on Windows; `ext4`, `vfat`, `exfat`, `ntfs3` or `fuseblk` (ntfs-3g) on Linux.
#[must_use]
pub fn filesystem(path: &Path) -> Option<String> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::GetVolumeInformationW;
        let root = volume_root(path)?;
        let wide: Vec<u16> = std::ffi::OsStr::new(&root).encode_wide().chain(Some(0)).collect();
        let mut name = [0u16; 64];
        // SAFETY: `wide` is NUL-terminated, `name` holds as many characters as passed, and the results
        // not asked for are null.
        let ok = unsafe {
            GetVolumeInformationW(
                wide.as_ptr(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                name.as_mut_ptr(),
                name.len() as u32,
            )
        };
        if ok == 0 {
            return None;
        }
        let len = name.iter().position(|&c| c == 0).unwrap_or(name.len());
        Some(String::from_utf16_lossy(&name[..len]))
    }
    #[cfg(target_os = "linux")]
    {
        let full = path.canonicalize().ok()?;
        let mounts = fs::read_to_string("/proc/self/mounts").ok()?;
        mounts
            .lines()
            .filter_map(|line| {
                let mut parts = line.split_whitespace();
                let target = parts.nth(1)?.replace("\\040", " ");
                let kind = parts.next()?;
                full.starts_with(&target).then(|| (target.len(), kind.to_owned()))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, kind)| kind)
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = path;
        None
    }
}

/// True for the names [`filesystem`] gives NTFS: `NTFS`, `ntfs3`, and `fuseblk`, which is mostly
/// ntfs-3g (on any other filesystem the MFT takeover stops after its first batch).
#[must_use]
pub fn is_ntfs(name: &str) -> bool {
    matches!(name.to_ascii_lowercase().as_str(), "ntfs" | "ntfs3" | "fuseblk")
}

/// True when `path` lies on the volume of the running system.
#[must_use]
pub fn is_system_volume(path: &Path) -> bool {
    #[cfg(windows)]
    {
        let system =
            std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        match (volume_root(path), volume_root(&system)) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(&b),
            _ => false,
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (fs::metadata(path), fs::metadata("/")) {
            (Ok(a), Ok(b)) => a.dev() == b.dev(),
            _ => false,
        }
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = path;
        false
    }
}

/// The root of the volume that holds `path`, such as `C:\` or a mounted folder (Windows).
#[cfg(windows)]
fn volume_root(path: &Path) -> Option<String> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetVolumePathNameW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut out = vec![0u16; 1024];
    // SAFETY: `wide` is NUL-terminated and `out` holds as many characters as its length says.
    let ok = unsafe { GetVolumePathNameW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32) };
    if ok == 0 {
        return None;
    }
    let len = out.iter().position(|&c| c == 0).unwrap_or(out.len());
    Some(String::from_utf16_lossy(&out[..len]))
}

/// An id that differs between runs: the process id and the time.
fn id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{:x}-{:x}", std::process::id(), nanos & 0xFFFF_FFFF_FFFF)
}

/// The allocation unit (cluster or block) of the volume that holds `path`, in bytes.
///
/// # Errors
/// The error of the operating system; [`io::ErrorKind::Unsupported`] where there is no query yet.
#[cfg(windows)]
pub fn cluster_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceW;
    let root = volume_root(path).ok_or_else(io::Error::last_os_error)?;
    let wide: Vec<u16> = std::ffi::OsStr::new(&root).encode_wide().chain(Some(0)).collect();
    let (mut per_cluster, mut sector, mut free, mut total) = (0u32, 0u32, 0u32, 0u32);
    // SAFETY: `wide` is NUL-terminated and the four results are valid places.
    let ok = unsafe {
        GetDiskFreeSpaceW(
            wide.as_ptr(),
            &mut per_cluster,
            &mut sector,
            &mut free,
            &mut total,
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(u64::from(per_cluster) * u64::from(sector))
    }
}

/// The allocation unit (cluster or block) of the volume that holds `path`, in bytes.
///
/// # Errors
/// The error of the operating system; [`io::ErrorKind::Unsupported`] where there is no query yet.
#[cfg(target_os = "linux")]
pub fn cluster_bytes(path: &Path) -> io::Result<u64> {
    statvfs(path).map(|st| {
        #[allow(clippy::unnecessary_cast)]
        let unit = st.f_bsize as u64;
        unit
    })
}

/// The allocation unit (cluster or block) of the volume that holds `path`, in bytes.
///
/// # Errors
/// The error of the operating system; [`io::ErrorKind::Unsupported`] where there is no query yet.
#[cfg(not(any(windows, target_os = "linux")))]
pub fn cluster_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the cluster size of a mounted volume cannot be queried on this system yet",
    ))
}

#[cfg(target_os = "linux")]
fn statvfs(path: &Path) -> io::Result<libc::statvfs> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: an all-zero statvfs is a valid value for the call to fill.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a NUL-terminated path and `st` a valid place for the result.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(st)
}

/// Free bytes available to this process on the volume that holds `path`.
///
/// # Errors
/// The error of the operating system; [`io::ErrorKind::Unsupported`] where there is no query yet.
#[cfg(windows)]
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    // SAFETY: `wide` is NUL-terminated and `available` is a valid place for the result; the other two
    // results are not asked for.
    let ok = unsafe {
        GetDiskFreeSpaceExW(
            wide.as_ptr(),
            &mut available,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(available)
    }
}

/// Free bytes available to this process on the volume that holds `path`.
///
/// # Errors
/// The error of the operating system; [`io::ErrorKind::Unsupported`] where there is no query yet.
#[cfg(target_os = "linux")]
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    let st = statvfs(path)?;
    #[allow(clippy::unnecessary_cast)]
    Ok(st.f_bavail as u64 * st.f_frsize as u64)
}

/// Free bytes available to this process on the volume that holds `path`.
///
/// # Errors
/// The error of the operating system; [`io::ErrorKind::Unsupported`] where there is no query yet.
#[cfg(not(any(windows, target_os = "linux")))]
pub fn free_bytes(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the free space of a mounted volume cannot be queried on this system yet",
    ))
}

/// Tell the drive that the free space of the volume at `root` holds nothing (TRIM), so that a flash drive
/// may erase the blocks the fill files took and the older copies its controller kept. On Linux the
/// filesystem's FITRIM, which returns the bytes reported; on Windows the system's retrim of the volume
/// (`defrag <volume> /L`), which returns no count. NTFS on Windows already reports the blocks of deleted
/// files unless that is switched off.
///
/// # Errors
/// The error of the system: no rights (administrator, root), or a filesystem or drive without TRIM.
pub fn trim(root: &Path) -> io::Result<Option<u64>> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        /// `struct fstrim_range` of `<linux/fs.h>`.
        #[repr(C)]
        struct FstrimRange {
            start: u64,
            len: u64,
            minlen: u64,
        }
        /// `FITRIM`: `_IOWR('X', 121, struct fstrim_range)`.
        const FITRIM: u32 = 0xC018_5879;
        let dir = File::open(root)?;
        let mut range = FstrimRange {
            start: 0,
            len: u64::MAX,
            minlen: 0,
        };
        // SAFETY: `dir` is an open descriptor and `range` a valid fstrim_range that the call updates.
        if unsafe { libc::ioctl(dir.as_raw_fd(), FITRIM as _, &mut range) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Some(range.len))
    }
    #[cfg(windows)]
    {
        let volume = volume_root(root).ok_or_else(io::Error::last_os_error)?;
        let target = volume.trim_end_matches('\\');
        let out = std::process::Command::new("defrag.exe")
            .args([target, "/L"])
            .output()?;
        if out.status.success() {
            Ok(None)
        } else {
            Err(io::Error::other(format!(
                "defrag {target} /L ended with {} (it needs administrator rights)",
                out.status
            )))
        }
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        let _ = root;
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "TRIM through the filesystem is not available on this system yet",
        ))
    }
}

/// Fill folders that an interrupted run left at the root `root`: folders named [`FOLDER_PREFIX`]… that
/// hold the marker file.
#[must_use]
pub fn leftovers(root: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(FOLDER_PREFIX))
        .map(|e| e.path())
        .filter(|p| p.is_dir() && p.join(MARKER).is_file())
        .collect();
    found.sort();
    found
}

/// Delete the fill folders [`leftovers`] finds at `root`; returns how many.
///
/// # Errors
/// The first folder that cannot be deleted.
pub fn remove_leftovers(root: &Path) -> Result<usize, FillError> {
    let found = leftovers(root);
    for folder in &found {
        fs::remove_dir_all(folder).map_err(failed(format!("deleting {}", folder.display())))?;
    }
    Ok(found.len())
}

#[cfg(test)]
mod tests;
