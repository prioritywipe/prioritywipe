//! PriorityWipe desktop interface. The window runs the same engine calls as the command line: it lists the
//! physical disks (or one image file, like the command line's `--image`), benchmarks and scans the
//! selected disk on a worker thread, shows the tier previews computed from the benchmark and the work
//! list of the chosen tier, and, after a typed confirmation (the image's file name, or the disk's serial
//! number), runs the plan on the same thread with a progress view, a result and a report to save.
//! Everything before the confirmation only reads.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{self, RichText};
use sp_core::bench::{self, BenchOptions, BenchResult};
use sp_core::block::{BlockDevice, FileDisk, Identity};
use sp_core::devices::{self, BusType, Disk, MediaType};
use sp_core::filetype::{FileClass, Priority};
use sp_core::fill::{self, FillOutcome, FillProgress};
use sp_core::firmware::{self, Capabilities, Recommendation};
use sp_core::freespace::{self, FreeOutcome, FreePlan, Slice};
use sp_core::fs::free::VolumeIdentity;
use sp_core::fs::{self, FsKind, Layout, Partition, Scheme};
use sp_core::identity::TablePrint;
use sp_core::plan::{self, Phase, Plan, PlanPreview, Tier};
use sp_core::report::{human_duration, human_rate, human_secs, human_size, Report, RunKind, Timestamp};
use sp_core::write::{self, Control, Progress};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

/// Sector size emulated by image files, as in the command line's `--image` mode.
const IMAGE_SECTOR_BYTES: u32 = 512;

fn main() -> eframe::Result {
    let image = image_argument(std::env::args().skip(1));
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 700.0])
            .with_min_inner_size([760.0, 480.0])
            .with_title("PriorityWipe"),
        ..Default::default()
    };
    eframe::run_native(
        "PriorityWipe",
        options,
        Box::new(move |cc| {
            let mut app = App::new(Some(cc.egui_ctx.clone()));
            match image {
                Some(path) => app.open_image(path),
                None => app.refresh(),
            }
            Ok(Box::new(app))
        }),
    )
}

/// The `--image <path>` option: start in image mode, like the command line.
fn image_argument(args: impl IntoIterator<Item = String>) -> Option<PathBuf> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--image" {
            return args.next().map(PathBuf::from);
        }
        if let Some(path) = arg.strip_prefix("--image=") {
            return Some(PathBuf::from(path));
        }
    }
    None
}

/// What the engine works on: a physical disk by its operating-system number, or an image file.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Target {
    Physical(u32),
    Image(PathBuf),
}

impl Target {
    /// Open the target for reading only, as the command line does.
    fn open(&self) -> Result<Box<dyn BlockDevice>, String> {
        match self {
            Self::Physical(number) => bench::open_physical(*number).map_err(|e| e.to_string()),
            Self::Image(path) => FileDisk::open(path, IMAGE_SECTOR_BYTES)
                .map(|image| Box::new(image) as Box<dyn BlockDevice>)
                .map_err(|e| e.to_string()),
        }
    }

    /// Open the target for writing, as `prioritywipe wipe` does: the image file read-write, or the
    /// physical disk through the engine's checked opener (system disk refused, identity re-checked with
    /// Windows and the drive, disk taken offline for the run, partition-table area compared with the
    /// fingerprint `table` of the scan).
    fn open_for_writing(&self, disk: &Disk, table: &TablePrint) -> Result<Box<dyn BlockDevice>, String> {
        match self {
            Self::Physical(_) => devices::open_for_writing(disk, table).map_err(|e| e.to_string()),
            Self::Image(path) => FileDisk::open_or_create(path, disk.size_bytes, IMAGE_SECTOR_BYTES)
                .map(|image| Box::new(image) as Box<dyn BlockDevice>)
                .map_err(|e| e.to_string()),
        }
    }
}

/// What the user types to confirm an overwrite: the image's file name, or the disk's serial number
/// (`disk N` for a device that reports none or shares it with another disk of `all`, as the slots of a
/// card reader do), as on the command line.
fn confirmation_token(target: &Target, disk: &Disk, all: &[Disk]) -> String {
    match target {
        Target::Image(path) => path.file_name().map_or_else(
            || path.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        ),
        Target::Physical(_) => devices::confirmation_token(disk, all),
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Physical(number) => write!(f, "disk {number}"),
            Self::Image(path) => write!(f, "image {}", path.display()),
        }
    }
}

/// The volume a free-space job works on: a partition of the disk, or the whole-disk filesystem.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Volume {
    /// Partition number; `None` for a filesystem without a partition table.
    partition: Option<u32>,
    offset: u64,
    len: u64,
    name: String,
}

/// The volumes of `layout` a free-space overwrite supports: the whole-disk filesystem, or every FAT,
/// exFAT and NTFS partition.
/// The volumes of the offline mode on a disk with `layout`: on the system disk (`system`) only the
/// partitions whose type may hold data; the device layer refuses the system's own volume at the start.
fn data_volumes(layout: &Layout, system: bool) -> Vec<Volume> {
    free_volumes(layout)
        .into_iter()
        .filter(|v| {
            !system
                || layout
                    .partitions
                    .iter()
                    .find(|p| Some(p.number) == v.partition)
                    .is_some_and(|p| freespace::system_disk_refusal(p).is_none())
        })
        .collect()
}

fn free_volumes(layout: &Layout) -> Vec<Volume> {
    let supported = |kind: FsKind| {
        matches!(
            kind,
            FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat | FsKind::Ntfs
        )
    };
    if let Some(fs) = &layout.whole_disk {
        return if supported(fs.kind) {
            vec![Volume {
                partition: None,
                offset: 0,
                len: layout.size_bytes,
                name: format!("whole-disk {}{}", fs.kind, label_suffix(&fs.label)),
            }]
        } else {
            Vec::new()
        };
    }
    layout
        .partitions
        .iter()
        .filter_map(|p| {
            let fs = p.filesystem.as_ref().filter(|f| supported(f.kind))?;
            Some(Volume {
                partition: Some(p.number),
                offset: p.offset,
                len: p.size_bytes.min(layout.size_bytes.saturating_sub(p.offset)),
                name: format!("partition {} ({}{})", p.number, fs.kind, label_suffix(&fs.label)),
            })
        })
        .collect()
}

/// An engine call that runs on the worker thread. Only `Run` and `FreeRun` write, and only after the
/// confirmation.
#[derive(Debug, Clone, PartialEq)]
enum Job {
    Refresh,
    Bench(Target),
    Scan(Target),
    /// The path, size and type of every file the scan of `target` locates, for the window only.
    Names(Target),
    /// The work list of `tier` from the benchmark and the scan of `target`.
    Plan {
        target: Target,
        tier: Tier,
        identity: Identity,
        bench: Box<BenchResult>,
        layout: Box<Layout>,
        priority: Priority,
    },
    /// What the drive's controller reports and the firmware path recommended for it; read-only.
    Firmware(Box<Disk>),
    /// The overwrite of `target` as `plan` says, after the confirmation; `table` is the fingerprint of
    /// the partition-table area the scan took.
    Run {
        target: Target,
        disk: Box<Disk>,
        plan: Box<Plan>,
        table: TablePrint,
        /// What the work list is rebuilt from after the write calibration; `None` runs `plan` as it is.
        calibrate: Option<Box<Replan>>,
    },
    /// The read-only analysis of a volume for the free-space overwrite, with the plan of every tier.
    FreePreview {
        target: Target,
        volume: Volume,
        bench: Box<BenchResult>,
        ntfs_records: bool,
    },
    /// The free-space overwrite of a volume, after the confirmation; `expected` is the volume the
    /// analysis showed, `table` the fingerprint of the partition-table area the scan took.
    FreeRun {
        target: Target,
        disk: Box<Disk>,
        volume: Volume,
        bench: Box<BenchResult>,
        request: freespace::Request,
        expected: Box<VolumeIdentity>,
        table: TablePrint,
    },
    /// The online free-space overwrite of the mounted volume at `root`, through its filesystem, after
    /// the confirmation; `system` when it is the running system's volume.
    FillRun {
        target: Target,
        disk: Box<Disk>,
        root: PathBuf,
        tier: Tier,
        system: bool,
        request: fill::FillRequest,
    },
}

/// The inputs of a work list, kept with a run so that it can be rebuilt once the write calibration has
/// measured the write speed.
#[derive(Debug, Clone, PartialEq)]
struct Replan {
    identity: Identity,
    bench: BenchResult,
    layout: Layout,
    priority: Priority,
}

type BenchOutcome = Result<(Identity, BenchResult), String>;
type FirmwareOutcome = Result<(Capabilities, Recommendation), String>;

/// What a job produced: a snapshot while a run is in progress, or the result of a finished job.
enum Outcome {
    Disks(Result<Vec<Disk>, String>),
    Bench(BenchOutcome),
    Scan(Result<Box<Layout>, String>),
    Names(Result<Vec<NamedFile>, String>),
    Plan(Result<Box<Plan>, String>),
    Firmware(FirmwareOutcome),
    Progress(Box<Progress>),
    /// The work list a run rebuilt after its write calibration, sent before its first phase.
    Replanned(Box<Plan>),
    Run(Result<Box<write::Outcome>, String>),
    FreePreview(Result<Box<freespace::Preview>, String>),
    FreeRun(Result<Box<FreeOutcome>, String>),
    FillRun(Result<Box<FillOutcome>, String>),
}

impl Job {
    /// Run the job to completion. `progress` is called by a run with every snapshot and can stop it;
    /// `replanned` gets the work list a run rebuilt after its write calibration. Callable without a
    /// window, which is how the tests use it.
    fn run(
        &self,
        options: &BenchOptions,
        progress: &mut dyn FnMut(&Progress) -> Control,
        replanned: &mut dyn FnMut(&Plan),
    ) -> Outcome {
        match self {
            Self::Refresh => Outcome::Disks(devices::list().map_err(|e| e.to_string())),
            Self::Bench(target) => Outcome::Bench(target.open().and_then(|device| {
                let identity = device.identity();
                // A small image gets smaller sample chunks, as on the command line.
                let options = options.clone().fitted_to(identity.size_bytes);
                bench::run_with(device.as_ref(), &options)
                    .map(|result| (identity, result))
                    .map_err(|e| e.to_string())
            })),
            Self::Scan(target) => Outcome::Scan(
                target
                    .open()
                    .and_then(|device| fs::scan(device.as_ref()).map(Box::new).map_err(|e| e.to_string())),
            ),
            Self::Names(target) => Outcome::Names(target.open().and_then(|device| {
                fs::scan_with_names(device.as_ref())
                    .map(|layout| named_files(&layout))
                    .map_err(|e| e.to_string())
            })),
            Self::Firmware(disk) => Outcome::Firmware(
                firmware::detect(disk)
                    .map(|caps| {
                        let rec = firmware::recommend(disk, &caps);
                        (caps, rec)
                    })
                    .map_err(|e| e.to_string()),
            ),
            Self::Plan {
                tier,
                identity,
                bench,
                layout,
                priority,
                ..
            } => Outcome::Plan(
                plan::build_with(identity, bench, layout, *tier, priority)
                    .map(Box::new)
                    .map_err(|e| e.to_string()),
            ),
            Self::Run {
                target,
                disk,
                plan,
                table,
                calibrate,
            } => {
                Outcome::Run(target.open_for_writing(disk, table).and_then(|mut device| {
                    // The write calibration, then the work list timed with its write speed.
                    let revised = match calibrate {
                        Some(r) => {
                            let window = write::calibration_window(plan.budget_secs.map(Duration::from_secs));
                            write::calibrate(device.as_mut(), &r.layout, window, write::DEFAULT_CHUNK_BYTES)
                                .map_err(|e| e.to_string())?
                                .map(|c| {
                                    plan::build_calibrated(
                                        &r.identity,
                                        &r.bench,
                                        &r.layout,
                                        plan.tier,
                                        &r.priority,
                                        c,
                                    )
                                    .map_err(|e| e.to_string())
                                })
                                .transpose()?
                        }
                        None => None,
                    };
                    let plan: &Plan = match &revised {
                        Some(p) => {
                            replanned(p);
                            p
                        }
                        None => plan,
                    };
                    let options = write::Options::for_plan(plan);
                    let mut outcome = write::execute(device.as_mut(), plan, &options, progress)
                        .map_err(|e| e.to_string())?;
                    // A run the Stop button ended is not read back: the user wants the disk back.
                    if !matches!(outcome.stop, write::Stop::Cancelled) && outcome.bytes_written > 0 {
                        outcome.verify(device.as_ref(), plan, write::DEFAULT_VERIFY_SECTORS);
                    }
                    Ok(Box::new(outcome))
                }))
            }
            Self::FreePreview {
                target,
                volume,
                bench,
                ntfs_records,
            } => Outcome::FreePreview(target.open().and_then(|mut device| {
                let slice =
                    Slice::new(device.as_mut(), volume.offset, volume.len).map_err(|e| e.to_string())?;
                freespace::preview(&slice, bench, *ntfs_records)
                    .map(Box::new)
                    .map_err(|e| e.to_string())
            })),
            Self::FreeRun {
                target,
                disk,
                volume,
                bench,
                request,
                expected,
                table,
            } => Outcome::FreeRun(match target {
                // Only the volume is taken out of use; the disk's other volumes stay mounted.
                Target::Physical(_) => {
                    devices::open_volume_for_writing(disk, volume.offset, volume.len, table)
                        .map_err(|e| e.to_string())
                        .and_then(|mut device| {
                            freespace::run(device.as_mut(), bench, request, Some(expected), progress)
                                .map(Box::new)
                                .map_err(|e| e.to_string())
                        })
                }
                Target::Image(_) => target.open_for_writing(disk, table).and_then(|mut device| {
                    let mut slice =
                        Slice::new(device.as_mut(), volume.offset, volume.len).map_err(|e| e.to_string())?;
                    freespace::run(&mut slice, bench, request, Some(expected), progress)
                        .map(Box::new)
                        .map_err(|e| e.to_string())
                }),
            }),
            Self::FillRun { root, request, .. } => Outcome::FillRun(
                fill::fill(root, request, &mut |p| progress(&fill_progress(p)))
                    .map(Box::new)
                    .map_err(|e| e.to_string()),
            ),
        }
    }

    /// True for the jobs that only read.
    fn reads_only(&self) -> bool {
        !matches!(
            self,
            Self::Run { .. } | Self::FreeRun { .. } | Self::FillRun { .. }
        )
    }

    /// What the job does, for the status line.
    fn describe(&self) -> String {
        match self {
            Self::Refresh => "Listing disks".to_owned(),
            Self::Bench(target) => format!("Benchmark of {target}"),
            Self::Scan(target) => format!("Scan of {target}"),
            Self::Names(target) => format!("File list of {target}"),
            Self::Firmware(disk) => format!("Firmware query of disk {}", disk.number),
            Self::Plan { target, tier, .. } => format!("Work list of the {tier} tier for {target}"),
            Self::Run { target, plan, .. } => format!("Overwrite of {target} with the {} tier", plan.tier),
            Self::FreePreview { target, volume, .. } => {
                format!("Free-space analysis of {} on {target}", volume.name)
            }
            Self::FreeRun {
                target,
                volume,
                request,
                ..
            } => format!(
                "Free-space overwrite of {} on {target} with the {} tier",
                volume.name, request.tier
            ),
            Self::FillRun { root, tier, .. } => format!(
                "Online free-space overwrite of {} with the {tier} tier",
                root.display()
            ),
        }
    }
}

/// A snapshot of a fill in the executor's form, for the progress view.
fn fill_progress(p: &FillProgress) -> Progress {
    Progress {
        phase: Phase::FreeSpace,
        phase_number: 1,
        phase_count: 1,
        phase_bytes_written: p.bytes_written,
        phase_bytes: p.target_bytes,
        items_written: p.files as usize,
        items: p.files as usize,
        bytes_written: p.bytes_written,
        planned_bytes: p.target_bytes,
        position: 0,
        elapsed_secs: p.elapsed_secs,
        bytes_per_sec: if p.elapsed_secs > 0.0 {
            (p.bytes_written as f64 / p.elapsed_secs) as u64
        } else {
            0
        },
        time_left_secs: p.time_left_secs,
        resting_secs_left: None,
    }
}

/// The folder at which the online mode works for a volume as the disk list names it: the root of a drive
/// letter (`E:` gives `E:\`), or the mount point itself.
fn volume_root(volume: &str) -> PathBuf {
    if volume.len() == 2 && volume.ends_with(':') {
        PathBuf::from(format!("{volume}\\"))
    } else {
        PathBuf::from(volume)
    }
}

/// A job in flight on the worker thread.
struct Running {
    job: Job,
    started: Instant,
    rx: Receiver<Outcome>,
    /// Set by the Stop button; a run ends after its current write.
    stop: Arc<AtomicBool>,
    /// The last snapshot of a run.
    progress: Option<Box<Progress>>,
}

/// What a run did, with the report it produced.
struct RunResult {
    outcome: write::Outcome,
    report: Report,
}

/// The free-space analysis of one volume and the plans of the tier cards built from it.
struct FreeResults {
    volume: Volume,
    preview: Result<Box<freespace::Preview>, String>,
    plans: BTreeMap<Tier, FreePlan>,
}

/// What a free-space run did, with the report it produced.
struct FreeRunResult {
    outcome: FreeOutcome,
    report: Report,
}

/// What an online free-space run did, with the report it produced.
struct FillRunResult {
    outcome: FillOutcome,
    report: Report,
}

/// Engine results kept per target.
#[derive(Default)]
struct Results {
    bench: Option<BenchOutcome>,
    /// One preview per entry of `Tier::ALL`, present after a successful benchmark.
    previews: Vec<Result<PlanPreview, String>>,
    layout: Option<Result<Box<Layout>, String>>,
    /// The files the scan locates with their paths, sorted by volume and path; kept in the window only.
    names: Option<Result<Vec<NamedFile>, String>>,
    /// What the drive's controller reported and the firmware path recommended for it.
    firmware: Option<FirmwareOutcome>,
    /// The work lists built so far, per tier (custom tiers per number of minutes), for the current
    /// file-type priority; built once the benchmark and the scan exist.
    plans: BTreeMap<Tier, Result<Box<Plan>, String>>,
    /// The last run on the target.
    run: Option<RunResult>,
    /// The free-space analysis of the chosen volume.
    free: Option<FreeResults>,
    /// The last free-space run on the target.
    free_run: Option<FreeRunResult>,
    /// The last online free-space run on the target.
    fill_run: Option<FillRunResult>,
}

/// A click in the window, applied after the panel that produced it has been drawn.
enum Action {
    Refresh,
    PickImage,
    CloseImage,
    Select(Target),
    Start(Job),
    ChooseTier(Tier),
    /// The minutes of the custom tier changed.
    SetCustomMinutes(u32),
    /// Apply the typed list of extensions to overwrite first.
    SetPriority(String),
    /// Open the confirmation dialog for the chosen tier.
    Confirm,
    CancelConfirm,
    /// The dialog's confirmation matched: run the plan.
    Run,
    Stop,
    SaveReport,
    /// Switch between the whole-disk overwrite and the free-space overwrite.
    SetFreeMode(bool),
    /// Choose the volume of the free-space overwrite.
    ChooseVolume(Volume),
    /// Turn the NTFS record patch of the free-space overwrite on or off.
    SetNtfsRecords(bool),
    /// Switch the free-space overwrite between offline (the volume taken out of use) and online.
    SetOnline(bool),
    /// Choose the mounted volume of the online free-space overwrite.
    ChooseOnlineVolume(String),
}

/// Minutes of the custom tier when the window opens.
const DEFAULT_CUSTOM_MINUTES: u32 = 45;

struct App {
    ctx: Option<egui::Context>,
    /// The image file of image mode; `None` lists the physical disks.
    image: Option<PathBuf>,
    disks: Vec<Disk>,
    selected: Option<Target>,
    tier: Tier,
    results: BTreeMap<Target, Results>,
    running: Option<Running>,
    status: String,
    error: Option<String>,
    bench_options: BenchOptions,
    /// The text typed into the confirmation dialog; `Some` while the dialog is open.
    confirm: Option<String>,
    /// Minutes of the custom tier card.
    custom_minutes: u32,
    /// The file-type priority the work lists are built with.
    priority: Priority,
    /// The extension list as last applied.
    priority_text: String,
    /// Why the last typed extension list was refused.
    priority_error: Option<String>,
    /// The free-space overwrite instead of the whole-disk overwrite.
    free_mode: bool,
    /// The volume chosen for the free-space overwrite; the first supported one when `None`.
    free_choice: Option<Volume>,
    /// Apply the NTFS patches (on by default; the command line's --no-ntfs-records turns them off).
    ntfs_records: bool,
    /// The free-space overwrite through the filesystem of a mounted volume (the command line's --online).
    online: bool,
    /// The mounted volume of the online mode, as the disk list names it; the first one when `None`.
    online_choice: Option<String>,
}

impl App {
    fn new(ctx: Option<egui::Context>) -> Self {
        Self {
            ctx,
            image: None,
            disks: Vec::new(),
            selected: None,
            tier: Tier::Quick,
            results: BTreeMap::new(),
            running: None,
            status: "Ready.".to_owned(),
            error: None,
            bench_options: BenchOptions::default(),
            confirm: None,
            custom_minutes: DEFAULT_CUSTOM_MINUTES,
            priority: Priority::default(),
            priority_text: String::new(),
            priority_error: None,
            free_mode: false,
            free_choice: None,
            ntfs_records: true,
            online: false,
            online_choice: None,
        }
    }

    /// The mounted volume of the online mode on `disk`: the chosen one while it is still listed, else the
    /// first.
    fn online_volume(&self, disk: &Disk) -> Option<String> {
        self.online_choice
            .as_ref()
            .filter(|v| disk.volumes.contains(v))
            .cloned()
            .or_else(|| disk.volumes.first().cloned())
    }

    /// True when the free-space overwrite of `target` works online: asked for, on a physical disk.
    fn works_online(&self, target: &Target) -> bool {
        self.online && matches!(target, Target::Physical(_))
    }

    /// The volume of the free-space overwrite on a disk with `layout`: the chosen one while it is
    /// still listed, else the first supported one.
    fn free_volume(&self, layout: &Layout) -> Option<Volume> {
        let system = self
            .selected
            .as_ref()
            .and_then(|t| self.disk_for(t))
            .is_some_and(|d| d.is_system);
        let volumes = data_volumes(layout, system);
        self.free_choice
            .as_ref()
            .filter(|v| volumes.contains(v))
            .cloned()
            .or_else(|| volumes.into_iter().next())
    }

    /// Build the free-space plans of the tier cards from the stored analysis of `target`.
    fn rebuild_free_plans(&mut self, target: &Target) {
        let cards = self.cards();
        let ntfs_records = self.ntfs_records;
        let Some(results) = self.results.get_mut(target) else {
            return;
        };
        let (Some(Ok((_, bench))), Some(free)) = (&results.bench, &mut results.free) else {
            return;
        };
        free.plans.clear();
        if let Ok(preview) = &free.preview {
            for tier in cards {
                free.plans.insert(
                    tier,
                    freespace::plan(&preview.analysis, bench, tier, ntfs_records),
                );
            }
        }
    }

    /// The free-space plan of the chosen tier for `target`, when the analysis of the volume exists.
    fn free_plan_for(&self, target: &Target) -> Option<&FreePlan> {
        self.results.get(target)?.free.as_ref()?.plans.get(&self.tier)
    }

    /// The tier cards in the order shown: the presets with the custom tier before Full.
    fn cards(&self) -> [Tier; 5] {
        [
            Tier::Quick,
            Tier::Standard,
            Tier::Thorough,
            Tier::Custom(self.custom_minutes),
            Tier::Full,
        ]
    }

    /// The display-only estimate of `tier` for `target`: stored for the presets, computed from the
    /// benchmark for the custom tier. `None` before a successful benchmark.
    fn preview_for(&self, target: &Target, tier: Tier) -> Option<Result<PlanPreview, String>> {
        let results = self.results.get(target)?;
        match tier {
            Tier::Custom(_) => match &results.bench {
                Some(Ok((identity, bench))) => {
                    Some(plan::preview(identity, bench, tier).map_err(|e| e.to_string()))
                }
                _ => None,
            },
            _ => {
                let i = Tier::ALL.iter().position(|t| *t == tier)?;
                results.previews.get(i).cloned()
            }
        }
    }

    /// The fingerprint of the partition-table area that the scan of `target` took.
    fn table_for(&self, target: &Target) -> Option<TablePrint> {
        match &self.results.get(target)?.layout {
            Some(Ok(layout)) => Some(layout.table),
            _ => None,
        }
    }

    /// The work list of `tier` for `target`, when it was built.
    fn plan_for(&self, target: &Target, tier: Tier) -> Option<&Result<Box<Plan>, String>> {
        self.results.get(target)?.plans.get(&tier)
    }

    /// Build the work list of the chosen tier for the selected target once its benchmark and scan
    /// exist and no job runs.
    fn maybe_plan(&mut self) {
        if self.busy() {
            return;
        }
        let Some(target) = self.selected.clone() else {
            return;
        };
        let Some(results) = self.results.get(&target) else {
            return;
        };
        if results.plans.contains_key(&self.tier) {
            return;
        }
        let (Some(Ok((identity, bench))), Some(Ok(layout))) = (&results.bench, &results.layout) else {
            return;
        };
        let job = Job::Plan {
            target,
            tier: self.tier,
            identity: identity.clone(),
            bench: Box::new(bench.clone()),
            layout: layout.clone(),
            priority: self.priority.clone(),
        };
        self.start(job);
    }

    /// Run the chosen tier's plan on the selected target, or in free-space mode the free-space overwrite
    /// of the chosen volume. Only the confirmation dialog leads here, and the typed text is checked once
    /// more against the token.
    fn run(&mut self) {
        let typed = self.confirm.take().unwrap_or_default();
        let Some(target) = self.selected.clone() else {
            return;
        };
        let Some(disk) = self.disk_for(&target).cloned() else {
            return;
        };
        let online = (self.free_mode || disk.is_system) && self.works_online(&target);
        let token = if online {
            self.online_volume(&disk).unwrap_or_default()
        } else {
            confirmation_token(&target, &disk, &self.disks)
        };
        if token.is_empty() || typed.trim() != token {
            self.fail(
                "Confirmation",
                "the typed text did not match; nothing was written".to_owned(),
            );
            return;
        }
        if online {
            let root = volume_root(&token);
            let system = fill::is_system_volume(&root);
            let request = fill::FillRequest {
                reserve_bytes: if system { fill::SYSTEM_RESERVE_BYTES } else { 0 },
                takeover: fill::filesystem(&root).as_deref().is_some_and(fill::is_ntfs),
                ..fill::FillRequest::new(self.tier.budget())
            };
            self.start(Job::FillRun {
                target,
                disk: Box::new(disk),
                root,
                tier: self.tier,
                system,
                request,
            });
            return;
        }
        // The system disk shows the free-space mode only; it is never overwritten whole.
        if self.free_mode || disk.is_system {
            let free = self.results.get(&target).and_then(|r| {
                let Some(Ok((_, bench))) = &r.bench else {
                    return None;
                };
                let free = r.free.as_ref()?;
                let preview = free.preview.as_ref().ok()?;
                Some((
                    free.volume.clone(),
                    bench.clone(),
                    preview.analysis.identity.clone(),
                ))
            });
            // The partition-table area as the scan read it; the opener compares it again once the volume
            // is locked.
            let (Some((volume, bench, identity)), Some(table)) = (free, self.table_for(&target)) else {
                self.fail(
                    "Confirmation",
                    "no free-space analysis of the volume; analyse it first".to_owned(),
                );
                return;
            };
            let request = freespace::Request {
                ntfs_records: self.ntfs_records,
                // A stick with counterfeit capacity would lose its files to the overwrite.
                probe_capacity: freespace::probes_by_default(&disk),
                write_calibration: true,
                ..freespace::Request::new(self.tier)
            };
            self.start(Job::FreeRun {
                target,
                disk: Box::new(disk),
                volume,
                bench: Box::new(bench),
                request,
                expected: Box::new(identity),
                table,
            });
            return;
        }
        let (Some(Ok(plan)), Some(table)) = (
            self.plan_for(&target, self.tier).cloned(),
            self.table_for(&target),
        ) else {
            self.fail(
                "Confirmation",
                "no work list for this tier; run the benchmark and the scan first".to_owned(),
            );
            return;
        };
        // The inputs of the work list, for the one timed with the write calibration.
        let calibrate = self.results.get(&target).and_then(|r| {
            let (Some(Ok((identity, bench))), Some(Ok(layout))) = (&r.bench, &r.layout) else {
                return None;
            };
            Some(Box::new(Replan {
                identity: identity.clone(),
                bench: bench.clone(),
                layout: (**layout).clone(),
                priority: self.priority.clone(),
            }))
        });
        self.start(Job::Run {
            target,
            disk: Box::new(disk),
            plan,
            table,
            calibrate,
        });
    }

    /// Ask the running job to stop after its current write.
    fn stop(&mut self) {
        if let Some(running) = &self.running {
            running.stop.store(true, Ordering::Relaxed);
            self.status = format!("{}: stopping after the current write...", running.job.describe());
        }
    }

    /// Ask where to save the last run's report with the native dialog and write it there.
    fn save_report(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Save the report of the run")
            .set_file_name("prioritywipe-report.json")
            .add_filter("JSON report", &["json"])
            .add_filter("Text report", &["txt"])
            .save_file();
        if let Some(path) = picked {
            self.save_report_to(&path);
        }
    }

    /// Write the selected target's last report to `path`: JSON, or text for a `.txt` path.
    fn save_report_to(&mut self, path: &Path) {
        let report = self
            .selected
            .as_ref()
            .and_then(|t| self.results.get(t))
            .and_then(|r| {
                r.run
                    .as_ref()
                    .map(|r| &r.report)
                    .or_else(|| r.free_run.as_ref().map(|r| &r.report))
                    .or_else(|| r.fill_run.as_ref().map(|r| &r.report))
            });
        let Some(report) = report else {
            self.fail("Saving the report", "no run to report".to_owned());
            return;
        };
        match report.save(path) {
            Ok(format) => self.ok(format!("Report written to {} ({format}).", path.display())),
            Err(e) => self.fail("Saving the report", e.to_string()),
        }
    }

    fn busy(&self) -> bool {
        self.running.is_some()
    }

    fn target_of(&self, disk: &Disk) -> Target {
        match &self.image {
            Some(path) => Target::Image(path.clone()),
            None => Target::Physical(disk.number),
        }
    }

    fn disk_for(&self, target: &Target) -> Option<&Disk> {
        self.disks.iter().find(|d| self.target_of(d) == *target)
    }

    fn ok(&mut self, status: String) {
        self.status = status;
        self.error = None;
    }

    fn fail(&mut self, what: &str, error: String) {
        self.status = format!("{what} failed.");
        self.error = Some(error);
    }

    /// List the disks again: the physical disks on the worker thread, or the image re-opened.
    fn refresh(&mut self) {
        match self.image.clone() {
            Some(path) => self.open_image(path),
            None => self.start(Job::Refresh),
        }
    }

    /// Switch to image mode on `path`, opened read-only (the command line's `--image`).
    fn open_image(&mut self, path: PathBuf) {
        match FileDisk::open(&path, IMAGE_SECTOR_BYTES) {
            Ok(image) => {
                self.disks = vec![image_as_disk(&image)];
                self.selected = Some(Target::Image(path.clone()));
                self.image = Some(path);
                self.set_title();
                self.ok(format!(
                    "Image mode: {} ({}) opened read-only as virtual disk 0; physical disks are not listed.",
                    image.path().display(),
                    human_size(image.size_bytes())
                ));
            }
            Err(e) => self.fail(&format!("Opening image {}", path.display()), e.to_string()),
        }
    }

    /// Leave image mode and list the physical disks again.
    fn close_image(&mut self) {
        self.image = None;
        self.disks.clear();
        self.selected = None;
        self.set_title();
        self.refresh();
    }

    /// Ask for an image file with the native dialog and open it.
    fn pick_image(&mut self) {
        let picked = rfd::FileDialog::new()
            .set_title("Open a disk image (read-only)")
            .add_filter("Disk images", &["img", "raw", "bin", "dd", "vhd", "iso"])
            .add_filter("All files", &["*"])
            .pick_file();
        if let Some(path) = picked {
            self.open_image(path);
        }
    }

    fn set_title(&self) {
        if let Some(ctx) = &self.ctx {
            let title = match &self.image {
                Some(path) => format!("PriorityWipe - image {}", path.display()),
                None => "PriorityWipe".to_owned(),
            };
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
        }
    }

    /// Start `job` on the worker thread. One job runs at a time.
    fn start(&mut self, job: Job) {
        if self.busy() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let options = self.bench_options.clone();
        let worker_job = job.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = Arc::clone(&stop);
        let spawned = thread::Builder::new()
            .name("prioritywipe-engine".to_owned())
            .spawn(move || {
                let progress_tx = tx.clone();
                let progress_ctx = ctx.clone();
                let mut progress = |p: &Progress| {
                    let _ = progress_tx.send(Outcome::Progress(Box::new(p.clone())));
                    if let Some(ctx) = &progress_ctx {
                        ctx.request_repaint();
                    }
                    if worker_stop.load(Ordering::Relaxed) {
                        Control::Stop
                    } else {
                        Control::Continue
                    }
                };
                let replan_tx = tx.clone();
                let mut replanned = |p: &Plan| {
                    let _ = replan_tx.send(Outcome::Replanned(Box::new(p.clone())));
                };
                let outcome = worker_job.run(&options, &mut progress, &mut replanned);
                let _ = tx.send(outcome);
                if let Some(ctx) = ctx {
                    ctx.request_repaint();
                }
            });
        match spawned {
            Ok(_) => {
                self.ok(if job.reads_only() {
                    format!("{}, read-only...", job.describe())
                } else {
                    format!("{}...", job.describe())
                });
                self.running = Some(Running {
                    job,
                    started: Instant::now(),
                    rx,
                    stop,
                    progress: None,
                });
            }
            Err(e) => self.fail(&job.describe(), format!("could not start the engine thread: {e}")),
        }
    }

    /// Take the snapshots and the result of the running job, if there are any.
    fn poll(&mut self) {
        loop {
            let received = match &self.running {
                Some(running) => running.rx.try_recv(),
                None => return,
            };
            match received {
                Ok(Outcome::Progress(p)) => {
                    if let Some(running) = &mut self.running {
                        running.progress = Some(p);
                    }
                }
                // The run goes on with the work list it rebuilt; the progress and the report follow it.
                Ok(Outcome::Replanned(revised)) => {
                    if let Some(Running {
                        job: Job::Run { plan, .. },
                        ..
                    }) = &mut self.running
                    {
                        *plan = revised;
                    }
                }
                Ok(outcome) => {
                    if let Some(running) = self.running.take() {
                        self.apply(&running.job, outcome, running.started.elapsed());
                    }
                    return;
                }
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {
                    if let Some(running) = self.running.take() {
                        self.fail(
                            &running.job.describe(),
                            "the engine thread ended without a result".to_owned(),
                        );
                    }
                    return;
                }
            }
        }
    }

    /// Store the outcome of `job` and describe it in the status line.
    fn apply(&mut self, job: &Job, outcome: Outcome, elapsed: Duration) {
        let secs = elapsed.as_secs_f64();
        match (job, outcome) {
            (Job::Refresh, Outcome::Disks(Ok(disks))) => {
                self.disks = disks;
                if let Some(target) = &self.selected {
                    if self.disk_for(target).is_none() {
                        self.selected = None;
                    }
                }
                let n = self.disks.len();
                self.ok(if n == 0 {
                    "No physical disks found (on Windows, start PriorityWipe as administrator to see all disks)."
                        .to_owned()
                } else {
                    format!("{n} physical disk{} listed.", if n == 1 { "" } else { "s" })
                });
            }
            (Job::Refresh, Outcome::Disks(Err(e))) => self.fail("Listing disks", e),
            (Job::Bench(target), Outcome::Bench(result)) => {
                let (previews, message): (Vec<Result<PlanPreview, String>>, Result<String, String>) =
                    match &result {
                        Ok((identity, bench)) => (
                            Tier::ALL
                                .iter()
                                .map(|tier| plan::preview(identity, bench, *tier).map_err(|e| e.to_string()))
                                .collect(),
                            Ok(format!(
                                "{} finished in {secs:.1} s: pass estimate {}, {} random 4 KiB IOPS; nothing was written.",
                                job.describe(),
                                human_rate(bench.sequential_bytes_per_sec),
                                bench.random_4k_iops
                            )),
                        ),
                        Err(e) => (Vec::new(), Err(e.clone())),
                    };
                let entry = self.results.entry(target.clone()).or_default();
                entry.bench = Some(result);
                entry.previews = previews;
                match message {
                    Ok(status) => self.ok(status),
                    Err(e) => self.fail(&job.describe(), e),
                }
            }
            (Job::Scan(target), Outcome::Scan(result)) => {
                let message = match &result {
                    Ok(layout) => Ok(format!(
                        "{} finished in {secs:.1} s: {} regions, {} of metadata to overwrite first; nothing was written.",
                        job.describe(),
                        layout.regions.len(),
                        human_size(layout.metadata_bytes)
                    )),
                    Err(e) => Err(e.clone()),
                };
                self.results.entry(target.clone()).or_default().layout = Some(result);
                match message {
                    Ok(status) => self.ok(status),
                    Err(e) => self.fail(&job.describe(), e),
                }
            }
            (Job::Names(target), Outcome::Names(result)) => {
                let message = match &result {
                    Ok(files) => Ok(format!(
                        "{} finished in {secs:.1} s: {} files; the names are shown in this window only, and \
                         nothing was written.",
                        job.describe(),
                        files.len()
                    )),
                    Err(e) => Err(e.clone()),
                };
                self.results.entry(target.clone()).or_default().names = Some(result);
                match message {
                    Ok(status) => self.ok(status),
                    Err(e) => self.fail(&job.describe(), e),
                }
            }
            (
                Job::Plan {
                    target,
                    tier,
                    priority,
                    ..
                },
                Outcome::Plan(result),
            ) => {
                let message = match &result {
                    Ok(p) => Ok(format!(
                        "{} ready in {secs:.1} s: {} items, {} ({:.1}% of the disk), about {}; nothing was written.",
                        job.describe(),
                        p.items,
                        human_size(p.planned_bytes),
                        p.coverage * 100.0,
                        human_secs(p.estimated_secs)
                    )),
                    Err(e) => Err(e.clone()),
                };
                // A work list built for a priority that has changed since is dropped.
                if *priority == self.priority {
                    self.results
                        .entry(target.clone())
                        .or_default()
                        .plans
                        .insert(*tier, result);
                }
                match message {
                    Ok(status) => self.ok(status),
                    Err(e) => self.fail(&job.describe(), e),
                }
            }
            (
                Job::Run {
                    target, disk, plan, ..
                },
                Outcome::Run(result),
            ) => match result {
                Ok(outcome) => {
                    let mut report = Report::new(RunKind::Sanitize, (**disk).clone());
                    // The report is assembled after the run; it starts when the job did, opening the disk
                    // included. Rounding the elapsed time up keeps the start no later than the first phase.
                    report.started_at = Timestamp::from_unix_secs(
                        report
                            .started_at
                            .unix_secs()
                            .saturating_sub(elapsed.as_secs_f64().ceil() as u64),
                    );
                    let entry = self.results.entry(target.clone()).or_default();
                    if let Some(Ok((_, bench))) = &entry.bench {
                        report.set_bench(bench);
                    }
                    if let Some(Ok(layout)) = &entry.layout {
                        report.set_scan(layout);
                    }
                    report.set_plan(plan);
                    outcome.record_in(&mut report);
                    let status = format!(
                        "{} finished in {secs:.1} s. {}",
                        job.describe(),
                        outcome.summary(disk.size_bytes)
                    );
                    // The disk changed: the earlier results no longer describe it.
                    *entry = Results {
                        run: Some(RunResult {
                            outcome: *outcome,
                            report,
                        }),
                        ..Results::default()
                    };
                    self.ok(status);
                }
                Err(e) => self.fail(&job.describe(), e),
            },
            (Job::FreePreview { target, volume, .. }, Outcome::FreePreview(result)) => {
                let message = match &result {
                    Ok(p) => Ok(format!(
                        "{} finished in {secs:.1} s: {} free, {} records of deleted files; nothing was written.",
                        job.describe(),
                        human_size(p.analysis.map.free_bytes()),
                        p.analysis.records
                    )),
                    Err(e) => Err(e.clone()),
                };
                self.results.entry(target.clone()).or_default().free = Some(FreeResults {
                    volume: volume.clone(),
                    preview: result,
                    plans: BTreeMap::new(),
                });
                self.rebuild_free_plans(target);
                match message {
                    Ok(status) => self.ok(status),
                    Err(e) => self.fail(&job.describe(), e),
                }
            }
            (
                Job::FreeRun {
                    target, disk, volume, ..
                },
                Outcome::FreeRun(result),
            ) => match result {
                Ok(outcome) => {
                    let mut report = Report::new(RunKind::FreeSpace, (**disk).clone());
                    report.started_at = Timestamp::from_unix_secs(
                        report
                            .started_at
                            .unix_secs()
                            .saturating_sub(elapsed.as_secs_f64().ceil() as u64),
                    );
                    let entry = self.results.entry(target.clone()).or_default();
                    if let Some(Ok((_, bench))) = &entry.bench {
                        report.set_bench(bench);
                    }
                    if let Some(Ok(layout)) = &entry.layout {
                        report.set_scan(layout);
                    }
                    outcome.record_in(&mut report, volume.partition);
                    let status = format!(
                        "{} finished in {secs:.1} s. {}",
                        job.describe(),
                        outcome.summary()
                    );
                    // The free space changed: the earlier results no longer describe the disk.
                    *entry = Results {
                        free_run: Some(FreeRunResult {
                            outcome: *outcome,
                            report,
                        }),
                        ..Results::default()
                    };
                    self.ok(status);
                }
                Err(e) => self.fail(&job.describe(), e),
            },
            (
                Job::FillRun {
                    target,
                    disk,
                    tier,
                    system,
                    request,
                    ..
                },
                Outcome::FillRun(result),
            ) => match result {
                Ok(outcome) => {
                    let mut report = Report::new(RunKind::FreeSpace, (**disk).clone());
                    report.started_at = Timestamp::from_unix_secs(
                        report
                            .started_at
                            .unix_secs()
                            .saturating_sub(elapsed.as_secs_f64().ceil() as u64),
                    );
                    report.tier = Some(*tier);
                    outcome.record_in(&mut report, *system, request.reserve_bytes);
                    let status = format!(
                        "{} finished in {secs:.1} s. {}",
                        job.describe(),
                        outcome.summary()
                    );
                    self.results.entry(target.clone()).or_default().fill_run = Some(FillRunResult {
                        outcome: *outcome,
                        report,
                    });
                    self.ok(status);
                }
                Err(e) => self.fail(&job.describe(), e),
            },
            (Job::Firmware(disk), Outcome::Firmware(result)) => {
                let message = match &result {
                    Ok(_) => Ok(format!("{} finished; nothing was written.", job.describe())),
                    Err(e) => Err(e.clone()),
                };
                let target = Target::Physical(disk.number);
                self.results.entry(target).or_default().firmware = Some(result);
                match message {
                    Ok(status) => self.ok(status),
                    Err(e) => self.fail(&job.describe(), e),
                }
            }
            _ => self.fail(
                &job.describe(),
                "unexpected result from the engine thread".to_owned(),
            ),
        }
    }

    fn handle(&mut self, action: Option<Action>) {
        match action {
            None => {}
            Some(Action::Refresh) => {
                self.confirm = None;
                self.refresh();
            }
            Some(Action::PickImage) => {
                self.confirm = None;
                self.pick_image();
            }
            Some(Action::CloseImage) => {
                self.confirm = None;
                self.close_image();
            }
            Some(Action::Select(target)) => {
                self.confirm = None;
                self.selected = Some(target);
            }
            Some(Action::Start(job)) => self.start(job),
            Some(Action::ChooseTier(tier)) => {
                self.confirm = None;
                self.tier = tier;
            }
            Some(Action::SetCustomMinutes(minutes)) => {
                self.custom_minutes = minutes.clamp(Tier::MIN_CUSTOM_MINUTES, Tier::MAX_CUSTOM_MINUTES);
                if matches!(self.tier, Tier::Custom(_)) {
                    self.confirm = None;
                    self.tier = Tier::Custom(self.custom_minutes);
                }
                if let Some(target) = self.selected.clone() {
                    self.rebuild_free_plans(&target);
                }
            }
            Some(Action::SetPriority(text)) => self.set_priority(text),
            Some(Action::Confirm) => self.confirm = Some(String::new()),
            Some(Action::CancelConfirm) => self.confirm = None,
            Some(Action::Run) => self.run(),
            Some(Action::Stop) => self.stop(),
            Some(Action::SaveReport) => self.save_report(),
            Some(Action::SetFreeMode(on)) => {
                self.confirm = None;
                self.free_mode = on;
            }
            Some(Action::ChooseVolume(volume)) => {
                self.confirm = None;
                self.free_choice = Some(volume);
            }
            Some(Action::SetNtfsRecords(on)) => {
                self.confirm = None;
                self.ntfs_records = on;
                if let Some(target) = self.selected.clone() {
                    self.rebuild_free_plans(&target);
                }
            }
            Some(Action::SetOnline(on)) => {
                self.confirm = None;
                self.online = on;
            }
            Some(Action::ChooseOnlineVolume(volume)) => {
                self.confirm = None;
                self.online_choice = Some(volume);
            }
        }
    }

    /// Apply a typed extension list: on success the work lists built with the old priority are dropped
    /// and rebuilt on demand; a list that is not valid is refused and the old priority stays.
    fn set_priority(&mut self, text: String) {
        match Priority::parse(&text) {
            Ok(priority) => {
                self.priority_error = None;
                self.priority_text = text;
                if priority != self.priority {
                    self.priority = priority;
                    self.confirm = None;
                    for results in self.results.values_mut() {
                        results.plans.clear();
                    }
                    self.ok(if self.priority.custom.is_empty() {
                        "File-type order: the built-in order; the work lists are rebuilt.".to_owned()
                    } else {
                        format!(
                            "File-type order: {} first; the work lists are rebuilt.",
                            self.priority.display()
                        )
                    });
                }
            }
            Err(e) => self.priority_error = Some(e.to_string()),
        }
    }

    /// The confirmation dialog: what the run does, and the token to type before the button works.
    fn confirm_dialog(&mut self, ctx: &egui::Context) -> Option<Action> {
        self.confirm.as_ref()?;
        let target = self.selected.clone()?;
        let disk = self.disk_for(&target)?.clone();
        if (self.free_mode || disk.is_system) && self.works_online(&target) {
            return self.online_confirm_dialog(ctx, &disk);
        }
        let token = confirmation_token(&target, &disk, &self.disks);
        let free = self
            .results
            .get(&target)
            .and_then(|r| r.free.as_ref())
            .filter(|_| self.free_mode);
        let headline = match free {
            Some(f) => format!(
                "This overwrites the free space of {} on {target}: {}.",
                f.volume.name,
                identity_line(&disk)
            ),
            None => format!("This overwrites {target}: {}.", identity_line(&disk)),
        };
        let plan_line = if free.is_some() {
            match self.free_plan_for(&target) {
                Some(p) => format!(
                    "{} tier: about {:.0}% of the free space ({} of {}) and {} records of deleted files, \
                     about {}. {}",
                    tier_title(p.tier),
                    p.coverage() * 100.0,
                    human_size(p.planned_free_bytes),
                    human_size(p.free_bytes),
                    p.records,
                    human_secs(p.estimated_secs),
                    p.label
                ),
                None => "No free-space plan for this tier.".to_owned(),
            }
        } else {
            match self.plan_for(&target, self.tier) {
                Some(Ok(p)) => format!(
                    "{} tier: {} items, {} ({:.1}% of the disk), about {}. {}",
                    tier_title(p.tier),
                    p.items,
                    human_size(p.planned_bytes),
                    p.coverage * 100.0,
                    human_secs(p.estimated_secs),
                    p.label
                ),
                _ => "No work list for this tier.".to_owned(),
            }
        };
        let free_mode = free.is_some();
        let physical = matches!(target, Target::Physical(_));
        let typed = self.confirm.as_mut()?;
        let mut action = None;
        let mut open = true;
        egui::Window::new("Confirm the overwrite")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.label(RichText::new(headline).strong());
                ui.label(plan_line);
                if free_mode {
                    ui.label(
                        "The files on the volume are kept. The records of deleted files and the free space \
                         are overwritten; what is overwritten cannot be restored.",
                    );
                } else if physical {
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        "Everything on the disk is lost. Its volumes are dismounted for the run (the disk is \
                         taken offline) and it comes back without a partition table.",
                    );
                } else {
                    ui.label("The image file's content is overwritten as planned.");
                }
                ui.add_space(4.0);
                ui.label(sp_core::CONFIRM_NOTE);
                ui.label(format!("Type {token} to confirm:"));
                ui.add(egui::TextEdit::singleline(typed).hint_text(token.as_str()));
                let ready = typed.trim() == token;
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(ready, egui::Button::new("Overwrite now"))
                        .clicked()
                    {
                        action = Some(Action::Run);
                    }
                    if ui.button("Cancel").clicked() {
                        action = Some(Action::CancelConfirm);
                    }
                });
            });
        if !open && action.is_none() {
            action = Some(Action::CancelConfirm);
        }
        action
    }

    /// The confirmation of an online run: the volume as the disk list names it is typed.
    fn online_confirm_dialog(&mut self, ctx: &egui::Context, disk: &Disk) -> Option<Action> {
        let token = self.online_volume(disk)?;
        let tier = self.tier;
        let typed = self.confirm.as_mut()?;
        let mut action = None;
        let mut open = true;
        egui::Window::new("Confirm the online overwrite")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
            .open(&mut open)
            .show(ctx, |ui| {
                ui.set_max_width(520.0);
                ui.label(
                    RichText::new(format!(
                        "This fills the free space of {token} through its filesystem: {}.",
                        identity_line(disk)
                    ))
                    .strong(),
                );
                ui.label(format!(
                    "{} tier ({}): files of zeros take the free space and are deleted again. The files on the \
                     volume are kept, and the volume stays in use; programs that write to it during the run may \
                     find it full for a moment.",
                    tier_title(tier),
                    tier_budget_text(tier)
                ));
                ui.add_space(4.0);
                ui.label(sp_core::CONFIRM_NOTE);
                ui.label(format!("Type {token} to confirm:"));
                ui.add(egui::TextEdit::singleline(typed).hint_text(token.as_str()));
                let ready = typed.trim() == token;
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.add_enabled(ready, egui::Button::new("Fill now")).clicked() {
                        action = Some(Action::Run);
                    }
                    if ui.button("Cancel").clicked() {
                        action = Some(Action::CancelConfirm);
                    }
                });
            });
        if !open && action.is_none() {
            action = Some(Action::CancelConfirm);
        }
        action
    }

    fn status_bar(&self, ctx: &egui::Context) {
        egui::TopBottomPanel::bottom("status").show(ctx, |ui| {
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                if self.busy() {
                    ui.spinner();
                }
                ui.label(self.status.as_str());
            });
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error.as_str());
                if let Some(hint) = elevation_hint(error) {
                    ui.label(hint);
                }
            }
            let mode = match &self.image {
                Some(path) => format!("image file {}", path.display()),
                None => "physical disks".to_owned(),
            };
            ui.small(
                RichText::new(format!(
                    "Mode: {mode}. Nothing is written before the typed confirmation of a run."
                ))
                .weak(),
            );
            ui.add_space(2.0);
        });
    }

    fn disk_panel(&self, ctx: &egui::Context) -> Option<Action> {
        let mut action = None;
        let busy = self.busy();
        egui::SidePanel::left("disks")
            .default_width(340.0)
            .min_width(260.0)
            .show(ctx, |ui| {
                egui::TopBottomPanel::bottom("image-controls").show_inside(ui, |ui| {
                    ui.add_space(4.0);
                    if ui
                        .add_enabled(!busy, egui::Button::new("Open image file..."))
                        .clicked()
                    {
                        action = Some(Action::PickImage);
                    }
                    match &self.image {
                        Some(path) => {
                            ui.small(path.display().to_string());
                            if ui
                                .add_enabled(!busy, egui::Button::new("Back to physical disks"))
                                .clicked()
                            {
                                action = Some(Action::CloseImage);
                            }
                        }
                        None => {
                            ui.small(
                                RichText::new(
                                    "Image mode works on a file instead of a disk, like the command line's --image.",
                                )
                                .weak(),
                            );
                        }
                    }
                    ui.add_space(4.0);
                });
                egui::CentralPanel::default().show_inside(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.heading(if self.image.is_some() { "Image" } else { "Disks" });
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui.add_enabled(!busy, egui::Button::new("Refresh")).clicked() {
                                action = Some(Action::Refresh);
                            }
                        });
                    });
                    ui.separator();
                    egui::ScrollArea::vertical()
                        .id_salt("disk-list")
                        .auto_shrink([false, true])
                        .show(ui, |ui| {
                            if self.disks.is_empty() {
                                ui.weak(if busy { "Listing..." } else { "No disks listed." });
                            }
                            for disk in &self.disks {
                                let target = self.target_of(disk);
                                let selected = self.selected.as_ref() == Some(&target);
                                let text = format!(
                                    "{}\n{}",
                                    disk_title(disk, self.image.is_some()),
                                    disk_detail(disk)
                                );
                                if ui.selectable_label(selected, text).clicked() {
                                    action = Some(Action::Select(target.clone()));
                                }
                                if disk.is_system {
                                    ui.small(
                                        RichText::new(
                                            "System disk: holds the running operating system; only its free \
                                             space can be overwritten (online, or offline on data partitions).",
                                        )
                                        .weak(),
                                    );
                                }
                                ui.add_space(2.0);
                            }
                        });
                });
            });
        action
    }

    fn main_panel(&self, ctx: &egui::Context) -> Option<Action> {
        let mut action = None;
        egui::CentralPanel::default().show(ctx, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("main")
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    let Some(target) = self.selected.clone() else {
                        ui.heading("PriorityWipe");
                        ui.label(
                            "Select a disk on the left, or open an image file to work without a real disk.",
                        );
                        ui.label(
                            "Benchmark and scan read only. The work list of a tier shows what a run would \
                             overwrite; the run itself starts after a typed confirmation.",
                        );
                        ui.add_space(8.0);
                        ui.collapsing(
                            format!("About {} {}", sp_core::PRODUCT_NAME, sp_core::VERSION),
                            |ui| {
                                ui.label(sp_core::LICENSE_NOTICE);
                                ui.add_space(4.0);
                                ui.label(
                                    "Before a run, read the Disclaimer in the README \
                                 (github.com/prioritywipe/prioritywipe): an overwrite cannot be undone, old \
                                 data can survive it, and the report is a record, not a certificate.",
                                );
                            },
                        );
                        return;
                    };
                    let Some(disk) = self.disk_for(&target) else {
                        ui.weak("The selected disk is no longer listed.");
                        return;
                    };
                    self.identity_section(ui, disk);
                    ui.separator();
                    self.engine_section(ui, &target, &mut action);
                    ui.separator();
                    self.mode_switch(ui, disk.is_system, &mut action);
                    if self.free_mode || disk.is_system {
                        self.free_section(ui, &target, &mut action);
                    } else {
                        self.tier_section(ui, &target, &mut action);
                    }
                });
        });
        action
    }

    fn identity_section(&self, ui: &mut egui::Ui, disk: &Disk) {
        ui.heading(match &self.image {
            Some(_) => "Image file (virtual disk 0)".to_owned(),
            None => format!("Disk {}: {}", disk.number, disk.model),
        });
        ui.label(RichText::new(identity_line(disk)).strong());
        ui.small(RichText::new(format!("Path {}", disk.path)).weak());
    }

    fn engine_section(&self, ui: &mut egui::Ui, target: &Target, action: &mut Option<Action>) {
        let busy = self.busy() || self.confirm.is_some();
        ui.horizontal(|ui| {
            let bench = ui
                .add_enabled(!busy, egui::Button::new("Benchmark (read-only)"))
                .on_hover_text(
                    "Reads about five seconds' worth of data at the start, middle and end of the disk, plus \
                     random 4 KiB reads. Nothing is written.",
                );
            if bench.clicked() {
                *action = Some(Action::Start(Job::Bench(target.clone())));
            }
            let scan = ui
                .add_enabled(!busy, egui::Button::new("Scan (read-only)"))
                .on_hover_text(
                    "Reads the partition table and the filesystems and lists the structures a sanitization \
                     overwrites first. Nothing is written.",
                );
            if scan.clicked() {
                *action = Some(Action::Start(Job::Scan(target.clone())));
            }
            let names = ui
                .add_enabled(!busy, egui::Button::new("File names (read-only)"))
                .on_hover_text(
                    "Lists the path, size and type of every file the scan locates, so you can check whose \
                     files are on this disk before anything is overwritten. Shown in this window only, never \
                     written to a report. Nothing is written.",
                );
            if names.clicked() {
                *action = Some(Action::Start(Job::Names(target.clone())));
            }
            if let (Target::Physical(_), Some(disk)) = (target, self.disk_for(target)) {
                let query = ui
                    .add_enabled(!busy, egui::Button::new("Firmware (read-only)"))
                    .on_hover_text(
                    "Asks the drive's controller what it supports (NVMe Identify, or ATA IDENTIFY DEVICE \
                         with the hidden-area queries) and recommends a path. Nothing is written.",
                );
                if query.clicked() {
                    *action = Some(Action::Start(Job::Firmware(Box::new(disk.clone()))));
                }
            }
            if let Some(running) = &self.running {
                ui.spinner();
                ui.label(format!(
                    "{}, read-only: {:.0} s",
                    running.job.describe(),
                    running.started.elapsed().as_secs_f32()
                ));
            }
        });
        if self.image.is_none() {
            ui.small(
                RichText::new(
                    "Physical disks: on Windows the benchmark and the scan need administrator rights; start \
                     PriorityWipe from an elevated prompt.",
                )
                .weak(),
            );
        }
        let results = self.results.get(target);
        ui.add_space(6.0);
        ui.strong("Benchmark");
        match results.and_then(|r| r.bench.as_ref()) {
            None => {
                ui.weak("Not run yet.");
            }
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Failed: {e}"));
            }
            Some(Ok((_, bench))) => bench_grid(ui, bench),
        }
        ui.add_space(6.0);
        ui.strong("Layout scan");
        match results.and_then(|r| r.layout.as_ref()) {
            None => {
                ui.weak("Not run yet.");
            }
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Failed: {e}"));
            }
            Some(Ok(layout)) => layout_section(ui, layout),
        }
        if let Some(names) = results.and_then(|r| r.names.as_ref()) {
            ui.add_space(6.0);
            ui.strong("File names");
            match names {
                Err(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("Failed: {e}"));
                }
                Ok(files) => names_section(ui, files),
            }
        }
        if let (Target::Physical(number), Some(result)) = (target, results.and_then(|r| r.firmware.as_ref()))
        {
            ui.add_space(6.0);
            ui.strong("Firmware");
            match result {
                Err(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("Failed: {e}"));
                }
                Ok((caps, rec)) => firmware_section(ui, *number, caps, rec),
            }
        }
    }

    fn tier_section(&self, ui: &mut egui::Ui, target: &Target, action: &mut Option<Action>) {
        ui.heading("How much time do you have?");
        ui.label(
            RichText::new(
                "Each card shows what one pass could cover on this disk within its budget, from the benchmark. \
                 Set your own number of minutes on the Custom card. Preview only: nothing is written.",
            )
            .weak(),
        );
        let cards = self.cards();
        let previews: Vec<Option<Result<PlanPreview, String>>> =
            cards.iter().map(|t| self.preview_for(target, *t)).collect();
        ui.add_space(4.0);
        ui.columns(cards.len(), |columns| {
            for (ui, (tier, preview)) in columns.iter_mut().zip(cards.into_iter().zip(&previews)) {
                let selected = tier == self.tier;
                let stroke = if selected {
                    egui::Stroke::new(2.0_f32, ui.visuals().selection.stroke.color)
                } else {
                    ui.visuals().widgets.noninteractive.bg_stroke
                };
                egui::Frame::group(ui.style())
                    .fill(ui.visuals().faint_bg_color)
                    .stroke(stroke)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.vertical(|ui| {
                            if ui
                                .selectable_label(selected, RichText::new(tier_title(tier)).heading())
                                .clicked()
                            {
                                *action = Some(Action::ChooseTier(tier));
                            }
                            if let Tier::Custom(minutes) = tier {
                                ui.horizontal(|ui| {
                                    let mut m = minutes;
                                    let field = ui.add(
                                        egui::DragValue::new(&mut m)
                                            .range(Tier::MIN_CUSTOM_MINUTES..=Tier::MAX_CUSTOM_MINUTES)
                                            .speed(1.0),
                                    );
                                    ui.label("minute budget");
                                    if field.changed() && m != minutes {
                                        *action = Some(Action::SetCustomMinutes(m));
                                    }
                                });
                            } else {
                                ui.label(tier_budget_text(tier));
                            }
                            ui.separator();
                            match preview {
                                None => {
                                    ui.weak("Run the benchmark to see the estimate.");
                                }
                                Some(Err(e)) => {
                                    ui.colored_label(ui.visuals().error_fg_color, e.as_str());
                                }
                                Some(Ok(p)) => {
                                    ui.label(
                                        RichText::new(format!("{:.1}% of the disk", p.coverage * 100.0))
                                            .strong(),
                                    );
                                    ui.label(format!(
                                        "{} of {}",
                                        human_size(p.covered_bytes),
                                        human_size(p.disk_size_bytes)
                                    ));
                                    ui.label(format!("about {}", human_duration(p.estimated_secs)));
                                    ui.small(if p.nist_clear {
                                        "NIST SP 800-88 Clear technique"
                                    } else {
                                        "not a NIST SP 800-88 Clear"
                                    });
                                    if p.covered_bytes < p.disk_size_bytes {
                                        ui.small(
                                            RichText::new("text fragments can stay recoverable")
                                                .color(ui.visuals().warn_fg_color),
                                        )
                                        .on_hover_text(
                                            "Plain text, CSV, logs, mail and source code need no header, so \
                                             fragments can be carved from the parts this tier does not reach \
                                             (docs/06). Only the Full tier overwrites every sector.",
                                        );
                                    }
                                    ui.small(format!(
                                        "Complete erase: about {}",
                                        human_duration(p.full_pass_secs)
                                    ));
                                }
                            }
                        });
                    });
            }
        });
        ui.add_space(6.0);
        let chosen = cards.iter().position(|t| *t == self.tier);
        if let Some(Some(Ok(p))) = chosen.map(|i| &previews[i]) {
            ui.label(p.label.as_str());
            ui.label(format!(
                "Complete erase (Full tier, one full pass over the disk): about {} at the measured {}.",
                human_duration(p.full_pass_secs),
                human_rate(p.sequential_bytes_per_sec)
            ));
            for note in &p.notes {
                ui.small(format!("- {note}"));
            }
        }
        ui.add_space(6.0);
        self.priority_section(ui, action);
        ui.add_space(6.0);
        ui.strong(format!("Work list of the {} tier", tier_title(self.tier)));
        let results = self.results.get(target);
        let measured =
            results.is_some_and(|r| matches!(r.bench, Some(Ok(_))) && matches!(r.layout, Some(Ok(_))));
        let plan = self.plan_for(target, self.tier);
        match plan {
            None if measured => {
                ui.weak("Building the work list...");
            }
            None => {
                ui.weak("Run the benchmark and the scan to see the work list.");
            }
            Some(Err(e)) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Failed: {e}"));
            }
            Some(Ok(p)) => plan_section(ui, p),
        }
        ui.add_space(6.0);
        let can_run = matches!(plan, Some(Ok(_))) && !self.busy() && self.confirm.is_none();
        ui.horizontal(|ui| {
            let button = ui
                .add_enabled(
                    can_run,
                    egui::Button::new(format!("Sanitize with the {} tier...", tier_title(self.tier))),
                )
                .on_disabled_hover_text("Run the benchmark and the scan first; the work list must exist.")
                .on_hover_text(
                    "Opens the confirmation dialog. Nothing is written before the typed confirmation.",
                );
            if button.clicked() {
                *action = Some(Action::Confirm);
            }
            ui.weak("asks for a typed confirmation before anything is written");
        });
        self.run_section(ui, target, action);
    }

    /// The progress of a run in flight, or the result of the last run on the target.
    fn run_section(&self, ui: &mut egui::Ui, target: &Target, action: &mut Option<Action>) {
        if let Some(running) = &self.running {
            if let Job::Run { target: t, plan, .. } = &running.job {
                if t == target {
                    ui.add_space(6.0);
                    ui.strong(format!("Overwriting with the {} tier", tier_title(plan.tier)));
                    progress_section(ui, plan, running.progress.as_deref());
                    ui.horizontal(|ui| {
                        if ui.button("Stop after the current write").clicked() {
                            *action = Some(Action::Stop);
                        }
                        ui.weak("A stopped run is recorded as interrupted and is not read back.");
                    });
                    return;
                }
            }
        }
        if let Some(run) = self.results.get(target).and_then(|r| r.run.as_ref()) {
            ui.add_space(6.0);
            ui.strong("Last run on this target");
            result_section(ui, run, matches!(target, Target::Physical(_)));
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!self.busy(), egui::Button::new("Save report..."))
                    .clicked()
                {
                    *action = Some(Action::SaveReport);
                }
                ui.weak("JSON, or text for a .txt name");
            });
        }
    }
}

/// The free-space overwrite: the mode switch, the volume, its analysis, the tier cards, the run.
impl App {
    fn mode_switch(&self, ui: &mut egui::Ui, system: bool, action: &mut Option<Action>) {
        let enabled = !self.busy() && self.confirm.is_none();
        let free_mode = self.free_mode || system;
        ui.horizontal(|ui| {
            ui.add_enabled_ui(enabled, |ui| {
                if ui
                    .add_enabled(
                        !system,
                        egui::SelectableLabel::new(!free_mode, "Overwrite the whole disk"),
                    )
                    .on_disabled_hover_text(
                        "The disk of the running operating system is never overwritten whole.",
                    )
                    .clicked()
                {
                    *action = Some(Action::SetFreeMode(false));
                }
                if ui
                    .selectable_label(free_mode, "Free space only (keeps your files)")
                    .on_hover_text(
                        "For a stick or disk you hand on with files on it: removes what deleted files left \
                         behind and keeps every file.",
                    )
                    .clicked()
                {
                    *action = Some(Action::SetFreeMode(true));
                }
            });
        });
    }

    fn free_section(&self, ui: &mut egui::Ui, target: &Target, action: &mut Option<Action>) {
        ui.heading("Overwrite the free space, keep the files");
        if let Target::Physical(_) = target {
            let busy = self.busy() || self.confirm.is_some();
            ui.horizontal(|ui| {
                ui.add_enabled_ui(!busy, |ui| {
                    if ui
                        .selectable_label(!self.online, "Offline: the volume taken out of use")
                        .on_hover_text(
                            "FAT, exFAT and NTFS. Removes the records of deleted files too, in the order \
                             recovery tools find things.",
                        )
                        .clicked()
                    {
                        *action = Some(Action::SetOnline(false));
                    }
                    if ui
                        .selectable_label(self.online, "Online: through the filesystem")
                        .on_hover_text(
                            "Any mounted volume, the running system's too, which stays in use. The \
                             filesystem chooses the places.",
                        )
                        .clicked()
                    {
                        *action = Some(Action::SetOnline(true));
                    }
                });
            });
            if self.online {
                if let Some(disk) = self.disk_for(target) {
                    self.online_section(ui, target, disk, action);
                }
                return;
            }
        }
        ui.label(
            RichText::new(
                "First the records of deleted files (undelete tools list deleted files from them), then where \
                 deleted files started, then the rest of the free space, within the time you choose. FAT, \
                 exFAT and NTFS volumes.",
            )
            .weak(),
        );
        if matches!(target, Target::Physical(_)) {
            ui.small(
                RichText::new(
                    "The chosen volume is taken out of use for the run (locked and dismounted); the disk's other \
                     volumes stay mounted. Close the programs and Explorer windows that use the volume first.",
                )
                .weak(),
            );
        }
        let results = self.results.get(target);
        let (Some(Ok((_, bench))), Some(Ok(layout))) = (
            results.and_then(|r| r.bench.as_ref()),
            results.and_then(|r| r.layout.as_ref()),
        ) else {
            ui.weak("Run the benchmark and the scan first.");
            self.free_run_section(ui, target, action);
            return;
        };
        let system = self.disk_for(target).is_some_and(|d| d.is_system);
        let volumes = data_volumes(layout, system);
        let Some(chosen) = self.free_volume(layout) else {
            ui.weak("No FAT, exFAT or NTFS volume on this disk.");
            self.free_run_section(ui, target, action);
            return;
        };
        let busy = self.busy() || self.confirm.is_some();
        if volumes.len() > 1 {
            ui.horizontal_wrapped(|ui| {
                ui.label("Volume:");
                for v in &volumes {
                    if ui
                        .add_enabled(!busy, egui::SelectableLabel::new(*v == chosen, v.name.as_str()))
                        .clicked()
                    {
                        *action = Some(Action::ChooseVolume(v.clone()));
                    }
                }
            });
        } else {
            ui.label(format!("Volume: {}", chosen.name));
        }
        if ui
            .add_enabled(!busy, egui::Button::new("Analyse the free space (read-only)"))
            .on_hover_text("Reads the allocation structures and the directories. Nothing is written.")
            .clicked()
        {
            *action = Some(Action::Start(Job::FreePreview {
                target: target.clone(),
                volume: chosen.clone(),
                bench: Box::new(bench.clone()),
                ntfs_records: self.ntfs_records,
            }));
        }
        let Some(free) = results
            .and_then(|r| r.free.as_ref())
            .filter(|f| f.volume == chosen)
        else {
            ui.weak("Not analysed yet.");
            self.free_run_section(ui, target, action);
            return;
        };
        let preview = match &free.preview {
            Ok(p) => p,
            Err(e) => {
                ui.colored_label(ui.visuals().error_fg_color, format!("Refused: {e}"));
                self.free_run_section(ui, target, action);
                return;
            }
        };
        let a = &preview.analysis;
        ui.label(RichText::new(a.identity.to_string()).strong());
        let deleted = free.plans.values().next().map_or(0, |p| p.deleted_files);
        ui.label(format!(
            "Free space: {} of {}. Records of deleted files: {}. Deleted files whose start is still free: {}.",
            human_size(a.map.free_bytes()),
            human_size(a.identity.bytes),
            a.records,
            deleted
        ));
        for d in &a.data_left {
            ui.small(format!("Not reached: {d}"));
        }
        for w in &a.warnings {
            ui.colored_label(ui.visuals().warn_fg_color, w.as_str());
        }
        if a.identity.fs == FsKind::Ntfs {
            let mut on = self.ntfs_records;
            if ui
                .add_enabled(
                    !busy,
                    egui::Checkbox::new(&mut on, "Also clear the NTFS records of deleted files (names and small files)"),
                )
                .on_hover_text(
                    "Empties the free MFT records and the unused space of directory indexes and records in use, \
                     where names and small files of deleted files stay. On by default since these patches passed \
                     their check under Windows chkdsk; off writes only the free clusters, like the command line's \
                     --no-ntfs-records.",
                )
                .changed()
            {
                *action = Some(Action::SetNtfsRecords(on));
            }
        }
        ui.add_space(4.0);
        let cards = self.cards();
        ui.columns(cards.len(), |columns| {
            for (ui, tier) in columns.iter_mut().zip(cards) {
                let selected = tier == self.tier;
                egui::Frame::group(ui.style())
                    .fill(ui.visuals().faint_bg_color)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if ui
                            .selectable_label(selected, RichText::new(tier_title(tier)).heading())
                            .clicked()
                        {
                            *action = Some(Action::ChooseTier(tier));
                        }
                        if let Tier::Custom(minutes) = tier {
                            let mut m = minutes;
                            let field = ui.add(
                                egui::DragValue::new(&mut m)
                                    .range(Tier::MIN_CUSTOM_MINUTES..=Tier::MAX_CUSTOM_MINUTES)
                                    .suffix(" min"),
                            );
                            if field.changed() && m != minutes {
                                *action = Some(Action::SetCustomMinutes(m));
                            }
                        } else {
                            ui.label(tier_budget_text(tier));
                        }
                        ui.separator();
                        if let Some(p) = free.plans.get(&tier) {
                            ui.label(
                                RichText::new(format!("{:.0}% of the free space", p.coverage() * 100.0))
                                    .strong(),
                            );
                            ui.label(format!("about {}", human_duration(p.estimated_secs as u64)));
                        }
                    });
            }
        });
        if let Some(p) = self.free_plan_for(target) {
            ui.label(p.label.as_str());
            for note in &p.notes {
                ui.small(format!("- {note}"));
            }
        }
        ui.add_space(6.0);
        let can_run = self.free_plan_for(target).is_some() && !busy;
        if ui
            .add_enabled(
                can_run,
                egui::Button::new(format!(
                    "Overwrite the free space with the {} tier...",
                    tier_title(self.tier)
                )),
            )
            .on_hover_text("Opens the confirmation dialog. Nothing is written before the typed confirmation.")
            .clicked()
        {
            *action = Some(Action::Confirm);
        }
        self.free_run_section(ui, target, action);
    }

    /// The online mode: a mounted volume of `disk`, the tier, and the button to the confirmation.
    fn online_section(&self, ui: &mut egui::Ui, target: &Target, disk: &Disk, action: &mut Option<Action>) {
        ui.label(
            RichText::new(
                "Files of zeros fill the free space through the filesystem and are deleted again; the volume \
                 stays in use. On NTFS small files first take over the free MFT records, where the names and \
                 small files of deleted files are kept. The filesystem's other records of deleted files keep \
                 their names; the offline mode removes those too.",
            )
            .weak(),
        );
        let Some(chosen) = self.online_volume(disk) else {
            ui.weak("No mounted volume on this disk.");
            self.fill_run_section(ui, target, action);
            return;
        };
        let busy = self.busy() || self.confirm.is_some();
        ui.horizontal_wrapped(|ui| {
            ui.label("Volume:");
            for v in &disk.volumes {
                if ui
                    .add_enabled(!busy, egui::SelectableLabel::new(*v == chosen, v.as_str()))
                    .clicked()
                {
                    *action = Some(Action::ChooseOnlineVolume(v.clone()));
                }
            }
        });
        let root = volume_root(&chosen);
        let system = fill::is_system_volume(&root);
        let filesystem = fill::filesystem(&root).unwrap_or_else(|| "filesystem unknown".to_owned());
        match fill::free_bytes(&root) {
            Ok(free) => {
                let reserve = if system { fill::SYSTEM_RESERVE_BYTES } else { 0 };
                ui.label(format!(
                    "{chosen}: {filesystem}, {} free{}; the fill takes up to {}.",
                    human_size(free),
                    if system {
                        ", the running system's volume"
                    } else {
                        ""
                    },
                    human_size(free.saturating_sub(reserve))
                ));
                if system {
                    ui.small(
                        RichText::new(format!(
                            "{} stay free so that the running system keeps room for its page file, logs and \
                             updates.",
                            human_size(reserve)
                        ))
                        .weak(),
                    );
                }
            }
            Err(e) => {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    format!("The free space of {chosen} cannot be read: {e}"),
                );
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Time:");
            for tier in self.cards() {
                if ui
                    .add_enabled(
                        !busy,
                        egui::SelectableLabel::new(
                            tier == self.tier,
                            format!("{} ({})", tier_title(tier), tier_budget_text(tier)),
                        ),
                    )
                    .clicked()
                {
                    *action = Some(Action::ChooseTier(tier));
                }
            }
        });
        if ui
            .add_enabled(
                !busy,
                egui::Button::new(format!(
                    "Fill the free space of {chosen} with the {} tier...",
                    tier_title(self.tier)
                )),
            )
            .on_hover_text("Opens the confirmation dialog. Nothing is written before the typed confirmation.")
            .clicked()
        {
            *action = Some(Action::Confirm);
        }
        self.fill_run_section(ui, target, action);
    }

    /// The progress of an online run in flight, or the result of the last one on the target.
    fn fill_run_section(&self, ui: &mut egui::Ui, target: &Target, action: &mut Option<Action>) {
        if let Some(running) = &self.running {
            if let Job::FillRun { target: t, .. } = &running.job {
                if t == target {
                    ui.add_space(6.0);
                    ui.strong(running.job.describe());
                    match running.progress.as_deref() {
                        None => {
                            ui.add(egui::ProgressBar::new(0.0).text("starting..."));
                        }
                        Some(p) => {
                            let fraction = if p.planned_bytes == 0 {
                                1.0
                            } else {
                                (p.bytes_written as f64 / p.planned_bytes as f64).min(1.0) as f32
                            };
                            ui.add(egui::ProgressBar::new(fraction).show_percentage().animate(true));
                            let time = match p.time_left_secs {
                                Some(left) => format!("{} of the budget left", human_duration(left as u64)),
                                None => format!("{} elapsed", human_duration(p.elapsed_secs as u64)),
                            };
                            ui.label(format!(
                                "Filled {} of {} in {} files, {}, {time}",
                                human_size(p.bytes_written),
                                human_size(p.planned_bytes),
                                p.items_written,
                                human_rate(p.bytes_per_sec)
                            ));
                        }
                    }
                    if ui.button("Stop and delete the fill files").clicked() {
                        *action = Some(Action::Stop);
                    }
                    return;
                }
            }
        }
        let Some(run) = self.results.get(target).and_then(|r| r.fill_run.as_ref()) else {
            return;
        };
        ui.add_space(6.0);
        ui.strong("Last online free-space run on this target");
        ui.label(run.outcome.summary());
        for note in &run.report.notes {
            ui.small(format!("- {note}"));
        }
        for w in &run.report.warnings {
            ui.colored_label(ui.visuals().warn_fg_color, w.as_str());
        }
        ui.label(format!("Label: {}", run.report.label));
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Save report..."))
                .clicked()
            {
                *action = Some(Action::SaveReport);
            }
            ui.weak("JSON, or text for a .txt name");
        });
    }

    /// The progress of a free-space run in flight, or the result of the last one on the target.
    fn free_run_section(&self, ui: &mut egui::Ui, target: &Target, action: &mut Option<Action>) {
        if let Some(running) = &self.running {
            if let Job::FreeRun { target: t, .. } = &running.job {
                if t == target {
                    ui.add_space(6.0);
                    ui.strong(running.job.describe());
                    match running.progress.as_deref() {
                        None => {
                            ui.add(egui::ProgressBar::new(0.0).text("starting..."));
                        }
                        Some(p) => {
                            let fraction = if p.planned_bytes == 0 {
                                1.0
                            } else {
                                (p.bytes_written as f64 / p.planned_bytes as f64) as f32
                            };
                            ui.add(egui::ProgressBar::new(fraction).show_percentage().animate(true));
                            let time = match p.time_left_secs {
                                Some(left) => format!("{} of the budget left", human_duration(left as u64)),
                                None => format!("{} elapsed", human_duration(p.elapsed_secs as u64)),
                            };
                            ui.label(format!(
                                "Stage {} of {}: {}; {} of {} done, {}, {time}",
                                p.phase_number,
                                p.phase_count,
                                p.phase,
                                human_size(p.bytes_written),
                                human_size(p.planned_bytes),
                                human_rate(p.bytes_per_sec)
                            ));
                        }
                    }
                    if ui.button("Stop after the current write").clicked() {
                        *action = Some(Action::Stop);
                    }
                    return;
                }
            }
        }
        let Some(run) = self.results.get(target).and_then(|r| r.free_run.as_ref()) else {
            return;
        };
        let o = &run.outcome;
        ui.add_space(6.0);
        ui.strong("Last free-space run on this target");
        let text = RichText::new(format!("Result: {}.", o.stop)).strong();
        if o.completed() {
            ui.label(text);
        } else {
            ui.colored_label(ui.visuals().warn_fg_color, text);
        }
        for r in &o.phases {
            ui.label(format!(
                "{}: {} written{}",
                r.name,
                human_size(r.bytes_written),
                if r.completed { "" } else { ", stopped early" }
            ));
        }
        ui.label(o.summary());
        if let Some(c) = &o.check {
            if c.passed() {
                ui.label(c.summary());
            } else {
                ui.colored_label(ui.visuals().warn_fg_color, c.summary());
            }
        }
        ui.label(format!("Label: {}", run.report.label));
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Save report..."))
                .clicked()
            {
                *action = Some(Action::SaveReport);
            }
            ui.weak("JSON, or text for a .txt name; never holds the names of deleted files");
        });
    }
}

/// The file-type order of phase 3 and the field for the user's own extensions.
impl App {
    fn priority_section(&self, ui: &mut egui::Ui, action: &mut Option<Action>) {
        ui.strong("File types first");
        let order: Vec<&str> = FileClass::ALL.iter().map(|c| c.title()).collect();
        ui.label(
            RichText::new(format!(
                "When no complete pass fits, the start of every file is overwritten type by type in this \
                 order, then deeper into the files in the same order: {}.",
                order.join(", ")
            ))
            .weak(),
        );
        let id = egui::Id::new("priority-extensions");
        let mut text = ui
            .data_mut(|d| d.get_temp::<String>(id))
            .unwrap_or_else(|| self.priority_text.clone());
        ui.horizontal(|ui| {
            ui.label("Your extensions first:");
            let field = ui.add(
                egui::TextEdit::singleline(&mut text)
                    .hint_text("for example pst, kdbx, dwg")
                    .desired_width(240.0),
            );
            let enter = field.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui
                .add_enabled(!self.busy(), egui::Button::new("Apply"))
                .on_disabled_hover_text("Wait for the running job to finish.")
                .clicked()
                || (enter && !self.busy())
            {
                *action = Some(Action::SetPriority(text.clone()));
            }
        });
        ui.data_mut(|d| d.insert_temp(id, text));
        if let Some(e) = &self.priority_error {
            ui.colored_label(ui.visuals().error_fg_color, e.as_str());
        } else if !self.priority.custom.is_empty() {
            ui.small(format!("Applied: {} first.", self.priority.display()));
        }
    }
}

/// The phases of a work list with their counts and estimates, the label and the notes.
fn plan_section(ui: &mut egui::Ui, p: &Plan) {
    egui::Grid::new("plan")
        .num_columns(5)
        .striped(true)
        .spacing([16.0, 2.0])
        .show(ui, |ui| {
            for header in ["Phase", "Items", "Bytes", "Est. time", "Status"] {
                ui.label(RichText::new(header).strong());
            }
            ui.end_row();
            for ph in &p.phases {
                ui.label(format!("{} {}", ph.phase.number(), ph.phase));
                ui.label(ph.items.len().to_string());
                ui.label(human_size(ph.bytes));
                ui.label(human_secs(ph.estimated_secs));
                ui.label(if ph.complete { "complete" } else { "partial" });
                ui.end_row();
            }
            ui.label(RichText::new("total").strong());
            ui.label(p.items.to_string());
            ui.label(human_size(p.planned_bytes));
            ui.label(human_secs(p.estimated_secs));
            ui.label(format!("{:.1}% of the disk", p.coverage * 100.0));
            ui.end_row();
            for ph in &p.more {
                ui.label(format!("then {}", ph.phase));
                ui.label(ph.items.len().to_string());
                ui.label(human_size(ph.bytes));
                ui.label(format!("up to {}", human_secs(ph.estimated_secs)));
                ui.label("in the time left");
                ui.end_row();
            }
        });
    if !p.file_classes.is_empty() {
        ui.add_space(4.0);
        ui.label(RichText::new("File heads by type, in the order they are overwritten").strong());
        egui::Grid::new("plan-classes")
            .num_columns(3)
            .striped(true)
            .spacing([16.0, 2.0])
            .show(ui, |ui| {
                for header in ["Type", "Files", "Overwritten"] {
                    ui.label(RichText::new(header).strong());
                }
                ui.end_row();
                for c in &p.file_classes {
                    ui.label(c.class.title());
                    ui.label(c.files.to_string());
                    ui.label(c.depth_text());
                    ui.end_row();
                }
            });
    }
    ui.label(p.label.as_str());
    for note in &p.notes {
        ui.small(format!("- {note}"));
    }
}

/// One phase of a running plan, for the progress view.
#[derive(Debug, Clone, PartialEq)]
struct PhaseRow {
    title: String,
    planned: u64,
    written: u64,
    state: &'static str,
}

/// The phases of `plan` with what the snapshot `p` says of each: the phases before the current one are
/// done, the current one is running, the rest wait. The time-left phases follow, shown only once the
/// run has reached them. Phases are told apart by kind, which runs in [`Phase`] order, so the rows
/// hold while a run is still on the work list it had before its write calibration.
fn phase_rows(plan: &Plan, p: Option<&Progress>) -> Vec<PhaseRow> {
    let current = p.map(|p| p.phase);
    let planned = plan.phases.len();
    plan.phases
        .iter()
        .chain(plan.more.iter())
        .enumerate()
        .filter(|(i, ph)| *i < planned || current.is_some_and(|c| ph.phase <= c))
        .map(|(i, ph)| {
            let (written, state) = match (p, current) {
                (Some(_), Some(c)) if ph.phase < c => (ph.bytes, "done"),
                (Some(p), Some(c)) if ph.phase == c && p.phase_bytes_written >= ph.bytes => {
                    (ph.bytes, "done")
                }
                (Some(p), Some(c)) if ph.phase == c => (p.phase_bytes_written, "running"),
                _ => (0, "waiting"),
            };
            PhaseRow {
                title: if i < planned {
                    format!("{} {}", ph.phase.number(), ph.phase)
                } else {
                    format!("{} (time left)", ph.phase)
                },
                planned: ph.bytes,
                written,
                state,
            }
        })
        .collect()
}

/// What the controller reported, the recommended path and, for an NVMe Sanitize, how to issue it.
fn firmware_section(ui: &mut egui::Ui, number: u32, caps: &Capabilities, rec: &Recommendation) {
    for line in caps.lines() {
        ui.label(line);
    }
    ui.label(RichText::new(format!("Recommended: {}", rec.text())).strong());
    if let Recommendation::NvmeSanitize { .. } = rec {
        ui.small(
            RichText::new(format!(
                "The window does not issue firmware commands in this version: run `prioritywipe sanitize {number}` \
                 from an elevated prompt, which asks for the typed serial number and checks the drive's \
                 sanitize status log afterwards."
            ))
            .weak(),
        );
    }
}

/// A snapshot of the run: the bar, the phase list, the bytes, the rate and the time left.
fn progress_section(ui: &mut egui::Ui, plan: &Plan, p: Option<&Progress>) {
    let Some(p) = p else {
        ui.add(egui::ProgressBar::new(0.0).text("starting..."));
        return;
    };
    let fraction = if p.planned_bytes == 0 {
        1.0
    } else {
        (p.bytes_written as f64 / p.planned_bytes as f64) as f32
    };
    ui.add(egui::ProgressBar::new(fraction).show_percentage().animate(true));
    egui::Grid::new("run-progress")
        .num_columns(4)
        .striped(true)
        .spacing([16.0, 2.0])
        .show(ui, |ui| {
            for header in ["Phase", "Written", "Planned", "State"] {
                ui.label(RichText::new(header).strong());
            }
            ui.end_row();
            for row in phase_rows(plan, Some(p)) {
                let title = RichText::new(row.title);
                ui.label(if row.state == "running" {
                    title.strong()
                } else {
                    title
                });
                ui.label(human_size(row.written));
                ui.label(human_size(row.planned));
                ui.label(row.state);
                ui.end_row();
            }
        });
    let time = match p.time_left_secs {
        Some(left) => format!("{} of the budget left", human_duration(left as u64)),
        None => format!("{} elapsed", human_duration(p.elapsed_secs as u64)),
    };
    ui.label(format!(
        "{} of {} written, {}, {time}",
        human_size(p.bytes_written),
        human_size(p.planned_bytes),
        human_rate(p.bytes_per_sec)
    ));
}

/// How the last run ended, what each phase wrote, the summary, the read-back check, the report's label
/// and, after a physical disk, what the operating system now shows.
fn result_section(ui: &mut egui::Ui, run: &RunResult, physical: bool) {
    let o = &run.outcome;
    let text = RichText::new(format!("Result: {}.", o.stop));
    if o.completed() {
        ui.label(text.strong());
    } else {
        ui.colored_label(ui.visuals().warn_fg_color, text.strong());
    }
    egui::Grid::new("run-phases")
        .num_columns(3)
        .striped(true)
        .spacing([16.0, 2.0])
        .show(ui, |ui| {
            for header in ["Phase", "Written", "Status"] {
                ui.label(RichText::new(header).strong());
            }
            ui.end_row();
            for r in &o.phases {
                ui.label(r.name.as_str());
                ui.label(human_size(r.bytes_written));
                ui.label(if r.completed { "completed" } else { "stopped early" });
                ui.end_row();
            }
        });
    ui.label(o.summary(run.report.disk.size_bytes));
    if let Some(v) = &o.verification {
        if v.passed() {
            ui.label(v.summary());
        } else {
            ui.colored_label(ui.visuals().warn_fg_color, v.summary());
        }
    }
    ui.label(format!("Label: {}", run.report.label));
    if physical {
        ui.label(RichText::new(AFTER_PHYSICAL_RUN).weak());
    }
}

/// What a physical disk looks like after a run, shown with its result.
const AFTER_PHYSICAL_RUN: &str = "The disk is back online. Disk Management lists it as \"Not Initialized\" \
     because its partition table was overwritten; hand it over as it is, or initialize it there (GPT) and create \
     a volume to use it again.";

/// The hint for an error that needs elevated rights, as the device layer words it.
fn elevation_hint(error: &str) -> Option<&'static str> {
    error.contains("needs elevated rights").then_some(
        "Physical disks need administrator rights: close PriorityWipe and start it again with \"Run as \
         administrator\" (right-click prioritywipe-gui.exe). Image files need no elevation.",
    )
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll();
        self.maybe_plan();
        if self.busy() {
            ctx.request_repaint_after(Duration::from_millis(250));
        }
        self.status_bar(ctx);
        let action = self.disk_panel(ctx);
        self.handle(action);
        let action = self.main_panel(ctx);
        self.handle(action);
        let action = self.confirm_dialog(ctx);
        self.handle(action);
    }
}

fn bench_grid(ui: &mut egui::Ui, b: &BenchResult) {
    egui::Grid::new("bench")
        .num_columns(2)
        .spacing([24.0, 4.0])
        .show(ui, |ui| {
            let row = |ui: &mut egui::Ui, name: &str, value: String| {
                ui.label(name);
                ui.label(RichText::new(value).strong());
                ui.end_row();
            };
            row(
                ui,
                "Sequential read, start / middle / end",
                format!(
                    "{} / {} / {}",
                    human_rate(b.sequential_start_bytes_per_sec),
                    human_rate(b.sequential_middle_bytes_per_sec),
                    human_rate(b.sequential_end_bytes_per_sec)
                ),
            );
            row(
                ui,
                "Pass estimate (conservative mean)",
                human_rate(b.sequential_bytes_per_sec),
            );
            row(ui, "Random 4 KiB reads", format!("{} IOPS", b.random_4k_iops));
            if b.ordered_4k_iops > 0 {
                row(
                    ui,
                    "4 KiB reads in ascending order",
                    format!("{} IOPS", b.ordered_4k_iops),
                );
            }
            row(
                ui,
                "Data read",
                format!(
                    "{} in {:.1} s, {} B sectors",
                    human_size(b.bytes_read),
                    b.elapsed_secs,
                    b.sector_bytes
                ),
            );
        });
}

fn layout_section(ui: &mut egui::Ui, l: &Layout) {
    ui.label(scheme_line(l));
    if !l.partitions.is_empty() {
        egui::Grid::new("partitions")
            .num_columns(6)
            .striped(true)
            .spacing([16.0, 2.0])
            .show(ui, |ui| {
                for header in ["#", "Start", "Size", "Type", "Name", "Filesystem"] {
                    ui.label(RichText::new(header).strong());
                }
                ui.end_row();
                for p in &l.partitions {
                    ui.label(p.number.to_string());
                    ui.label(human_size(p.offset));
                    ui.label(human_size(p.size_bytes));
                    ui.label(truncate(&p.type_name, 24));
                    ui.label(truncate(&p.name, 24));
                    ui.label(filesystem_text(p));
                    ui.end_row();
                }
            });
    }
    ui.add_space(4.0);
    ui.label("Structures overwritten first (read-only scan; nothing was written):");
    egui::Grid::new("regions")
        .num_columns(3)
        .striped(true)
        .spacing([16.0, 2.0])
        .show(ui, |ui| {
            for (what, count, bytes) in metadata_groups(l) {
                ui.label(what);
                ui.label(format!("{count} regions"));
                ui.label(human_size(bytes));
                ui.end_row();
            }
            ui.label(RichText::new("total, coalesced").strong());
            ui.label(format!("{} extents", l.extents.len()));
            ui.label(format!(
                "{} ({:.3}% of the disk)",
                human_size(l.metadata_bytes),
                metadata_share(l)
            ));
            ui.end_row();
        });
    if let Some(line) = file_heads_line(l) {
        ui.label(line);
    }
    for warning in &l.warnings {
        ui.colored_label(ui.visuals().warn_fg_color, format!("Warning: {warning}"));
    }
}

/// A file the scan located, as the window lists it: never written anywhere.
#[derive(Debug, Clone, PartialEq)]
struct NamedFile {
    partition: Option<u32>,
    size: u64,
    class: FileClass,
    /// Path in its volume from `/`; empty when the filesystem walk reads no names.
    path: String,
}

/// The files of a names scan, sorted by volume and path.
fn named_files(l: &Layout) -> Vec<NamedFile> {
    let mut files: Vec<NamedFile> = l
        .file_heads
        .iter()
        .map(|h| NamedFile {
            partition: h.partition,
            size: h.size,
            class: h.class,
            path: h.path.clone(),
        })
        .collect();
    files.sort_by(|a, b| (a.partition, &a.path).cmp(&(b.partition, &b.path)));
    files
}

/// The files whose path contains `filter`, ignoring case; all of them when it is empty.
fn filter_names<'a>(files: &'a [NamedFile], filter: &str) -> Vec<&'a NamedFile> {
    let needle = filter.trim().to_lowercase();
    files
        .iter()
        .filter(|f| needle.is_empty() || f.path.to_lowercase().contains(&needle))
        .collect()
}

/// The file list of a names scan: a filter and a scrolling list.
fn names_section(ui: &mut egui::Ui, files: &[NamedFile]) {
    let id = egui::Id::new("names-filter");
    let mut filter = ui.data_mut(|d| d.get_temp::<String>(id)).unwrap_or_default();
    let shown = filter_names(files, &filter);
    ui.horizontal(|ui| {
        ui.label("Filter:");
        ui.add(
            egui::TextEdit::singleline(&mut filter)
                .hint_text("part of a path, for example .pdf or Documents")
                .desired_width(240.0),
        );
        ui.weak(format!("{} of {} files", shown.len(), files.len()));
    });
    ui.data_mut(|d| d.insert_temp(id, filter));
    ui.small(
        RichText::new("Read from the filesystem; shown in this window only, never written to a report.")
            .weak(),
    );
    let row = ui.text_style_height(&egui::TextStyle::Monospace);
    egui::ScrollArea::vertical()
        .id_salt("names-list")
        .max_height(320.0)
        .auto_shrink([false, true])
        .show_rows(ui, row, shown.len(), |ui, range| {
            for f in &shown[range] {
                let volume = f.partition.map_or_else(|| "-".to_owned(), |n| n.to_string());
                let path = if f.path.is_empty() {
                    "(name not read)"
                } else {
                    f.path.as_str()
                };
                ui.monospace(format!(
                    "{:>10}  {:<14} {volume:>3}  {path}",
                    human_size(f.size),
                    f.class.title()
                ));
            }
        });
}

/// The image presented as the single virtual disk, number 0, of image mode (as the command line does).
fn image_as_disk(image: &FileDisk) -> Disk {
    Disk {
        number: 0,
        path: image.path().display().to_string(),
        model: "Image file".to_owned(),
        serial: String::new(),
        size_bytes: image.size_bytes(),
        bus: BusType::Virtual,
        media: MediaType::Unknown,
        removable: false,
        is_system: false,
        volumes: Vec::new(),
    }
}

fn disk_title(d: &Disk, image: bool) -> String {
    if image {
        format!("Virtual disk 0: {}", d.model)
    } else {
        format!("Disk {}: {}", d.number, truncate(&d.model, 30))
    }
}

fn disk_detail(d: &Disk) -> String {
    let volumes = if d.volumes.is_empty() {
        "no mounted volumes".to_owned()
    } else {
        d.volumes.join(" ")
    };
    format!(
        "{} - {} {} - {volumes}",
        human_size(d.size_bytes),
        d.bus,
        media_text(d.media)
    )
}

fn identity_line(d: &Disk) -> String {
    let serial = if d.serial.is_empty() { "(none)" } else { &d.serial };
    let volumes = if d.volumes.is_empty() {
        "no mounted volumes".to_owned()
    } else {
        format!("volumes {}", d.volumes.join(" "))
    };
    let system = if d.is_system { ", system disk" } else { "" };
    format!(
        "{}, serial {serial}, {}, {}, {}, {volumes}{system}",
        d.model,
        human_size(d.size_bytes),
        d.bus,
        media_text(d.media)
    )
}

fn media_text(media: MediaType) -> &'static str {
    match media {
        MediaType::Hdd => "HDD",
        MediaType::Ssd => "SSD",
        MediaType::Unknown => "media type unknown",
    }
}

fn tier_title(tier: Tier) -> &'static str {
    match tier {
        Tier::Quick => "Quick",
        Tier::Standard => "Standard",
        Tier::Thorough => "Thorough",
        Tier::Custom(_) => "Custom",
        Tier::Full => "Full",
    }
}

fn tier_budget_text(tier: Tier) -> String {
    match tier.budget() {
        Some(budget) => format!("{} minute budget", budget.as_secs() / 60),
        None => "complete pass, no time limit".to_owned(),
    }
}

fn scheme_line(l: &Layout) -> String {
    match (l.scheme, &l.whole_disk) {
        (Scheme::None, Some(fs)) => format!(
            "Partition table: none; the whole disk holds one {} volume{}",
            fs.kind,
            label_suffix(&fs.label)
        ),
        (Scheme::None, None) => "Partition table: none recognized".to_owned(),
        (scheme, _) => format!(
            "Partition table: {scheme}, disk ID {}, {} partition{}",
            l.disk_id,
            l.partitions.len(),
            if l.partitions.len() == 1 { "" } else { "s" }
        ),
    }
}

fn label_suffix(label: &str) -> String {
    if label.is_empty() {
        String::new()
    } else {
        format!(" \"{label}\"")
    }
}

fn filesystem_text(p: &Partition) -> String {
    match &p.filesystem {
        Some(fs) => {
            let unit = if fs.block_bytes == 0 {
                String::new()
            } else {
                format!(", {} B units", fs.block_bytes)
            };
            format!("{}{}{unit}", fs.kind, label_suffix(&fs.label))
        }
        None => "(not recognized)".to_owned(),
    }
}

/// Located regions grouped by partition: description, count and bytes, partition tables first.
fn metadata_groups(l: &Layout) -> Vec<(String, usize, u64)> {
    let mut groups: BTreeMap<Option<u32>, (usize, u64)> = BTreeMap::new();
    for r in &l.regions {
        let e = groups.entry(r.partition).or_default();
        e.0 += 1;
        e.1 += r.len;
    }
    groups
        .into_iter()
        .map(|(partition, (count, bytes))| {
            let what = match partition {
                None => match &l.whole_disk {
                    Some(fs) => format!("whole-disk {}", fs.kind),
                    None => "partition tables".to_owned(),
                },
                Some(n) => {
                    let kind = l
                        .partitions
                        .iter()
                        .find(|p| p.number == n)
                        .and_then(|p| p.filesystem.as_ref())
                        .map_or("?".to_owned(), |f| f.kind.to_string());
                    format!("partition {n} ({kind})")
                }
            };
            (what, count, bytes)
        })
        .collect()
}

/// Share of the disk, in percent, taken by the located metadata.
fn metadata_share(l: &Layout) -> f64 {
    if l.size_bytes == 0 {
        0.0
    } else {
        l.metadata_bytes as f64 * 100.0 / l.size_bytes as f64
    }
}

/// The file heads the scan located, for the layout summary; `None` when no filesystem was walked.
fn file_heads_line(l: &Layout) -> Option<String> {
    if l.file_heads.is_empty() && l.resident_files == 0 {
        return None;
    }
    Some(format!(
        "File heads: {} files with content outside the metadata ({} of content); {} small files inside \
         it.",
        l.file_heads.len(),
        human_size(l.file_bytes),
        l.resident_files
    ))
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_owned()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(3)).collect();
        out.push_str("...");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FILL: u8 = 0xA5;

    fn run_job(app: &App, job: &Job) -> Outcome {
        job.run(&app.bench_options, &mut |_| Control::Continue, &mut |_| {})
    }

    /// Run the window's worker until it is idle, polling as the window would.
    fn wait_idle(app: &mut App) {
        let deadline = Instant::now() + Duration::from_secs(60);
        while app.busy() && Instant::now() < deadline {
            app.poll();
            thread::sleep(Duration::from_millis(5));
        }
        assert!(!app.busy(), "the engine thread did not finish in time");
    }

    /// An image app whose target has a benchmark and a scan applied.
    fn measured_app(image: &TempImage) -> (App, Target) {
        let mut app = image_app(image);
        let target = Target::Image(image.0.clone());
        for job in [Job::Bench(target.clone()), Job::Scan(target.clone())] {
            let outcome = run_job(&app, &job);
            app.apply(&job, outcome, Duration::from_millis(10));
        }
        assert!(app.error.is_none(), "{:?}", app.error);
        (app, target)
    }

    /// Image file in the temporary directory, deleted when dropped.
    struct TempImage(PathBuf);

    impl TempImage {
        fn create(tag: &str, size_bytes: u64) -> Self {
            let path =
                std::env::temp_dir().join(format!("prioritywipe-gui-test-{}-{tag}.img", std::process::id()));
            let _ = std::fs::remove_file(&path);
            drop(FileDisk::open_or_create(&path, size_bytes, IMAGE_SECTOR_BYTES).expect("create image"));
            Self(path)
        }
    }

    impl Drop for TempImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    /// Small chunks and short samples so a benchmark on a 32 MiB image takes well under a second.
    fn fast_options() -> BenchOptions {
        BenchOptions {
            chunk_bytes: 4 << 20,
            sequential_sample_time: Duration::from_millis(50),
            random_sample_time: Duration::from_millis(50),
            ordered_sample_time: Duration::from_millis(50),
        }
    }

    fn image_app(image: &TempImage) -> App {
        let mut app = App::new(None);
        app.bench_options = fast_options();
        app.open_image(image.0.clone());
        app
    }

    #[test]
    fn image_mode_lists_the_image_as_virtual_disk_0() {
        let image = TempImage::create("list", 32 << 20);
        let app = image_app(&image);
        assert!(app.error.is_none(), "{:?}", app.error);
        assert_eq!(app.image.as_deref(), Some(image.0.as_path()));
        assert_eq!(app.disks.len(), 1);
        let d = &app.disks[0];
        assert_eq!(
            (d.number, d.bus, d.size_bytes, d.is_system),
            (0, BusType::Virtual, 32 << 20, false)
        );
        assert_eq!(app.selected, Some(Target::Image(image.0.clone())));
        assert!(app.status.starts_with("Image mode"), "{}", app.status);
        assert!(identity_line(d).starts_with("Image file, serial (none), 33.6 MB"));
    }

    #[test]
    fn a_missing_image_is_reported_not_opened() {
        let mut app = App::new(None);
        app.open_image(PathBuf::from("no-such-directory/prioritywipe-missing.img"));
        assert!(app.error.is_some());
        assert!(app.image.is_none());
        assert!(app.disks.is_empty());
        assert!(app.status.ends_with("failed."), "{}", app.status);
    }

    #[test]
    fn custom_minutes_and_priority_drive_the_work_lists() {
        let image = TempImage::create("custom", 32 << 20);
        let mut app = image_app(&image);
        let target = Target::Image(image.0.clone());
        let job = Job::Bench(target.clone());
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(300));
        let preview = app
            .preview_for(&target, Tier::Custom(45))
            .expect("benchmark ran")
            .expect("preview ok");
        assert_eq!(preview.budget_secs, Some(45 * 60));
        assert!(preview.full_pass_secs > 0);

        app.handle(Some(Action::ChooseTier(Tier::Custom(app.custom_minutes))));
        app.handle(Some(Action::SetCustomMinutes(90)));
        assert_eq!(app.tier, Tier::Custom(90));
        assert_eq!(app.cards()[3], Tier::Custom(90));
        app.handle(Some(Action::SetCustomMinutes(0)));
        assert_eq!(app.tier, Tier::Custom(Tier::MIN_CUSTOM_MINUTES));

        app.results
            .entry(target.clone())
            .or_default()
            .plans
            .insert(Tier::Quick, Err("stale".into()));
        app.handle(Some(Action::SetPriority("pst, *.KDBX".into())));
        assert_eq!(app.priority.custom, ["pst", "kdbx"]);
        assert!(app.results[&target].plans.is_empty());
        app.handle(Some(Action::SetPriority("a/b".into())));
        assert!(app.priority_error.is_some());
        assert_eq!(app.priority.custom, ["pst", "kdbx"]);
    }

    #[test]
    fn benchmark_outcome_fills_the_tier_previews() {
        let image = TempImage::create("bench", 32 << 20);
        let mut app = image_app(&image);
        let target = Target::Image(image.0.clone());
        let job = Job::Bench(target.clone());
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(300));
        assert!(app.error.is_none(), "{:?}", app.error);
        let results = app.results.get(&target).expect("results stored");
        let (identity, bench) = results
            .bench
            .as_ref()
            .expect("bench ran")
            .as_ref()
            .expect("bench ok");
        assert_eq!(identity.size_bytes, 32 << 20);
        assert!(bench.sequential_bytes_per_sec > 0);
        assert_eq!(results.previews.len(), Tier::ALL.len());
        for (tier, preview) in Tier::ALL.iter().zip(&results.previews) {
            let p = preview.as_ref().expect("preview ok");
            assert_eq!(p.tier, *tier);
            assert!((0.0..=1.0).contains(&p.coverage));
            assert_eq!(p.nist_clear, *tier == Tier::Full);
        }
        assert!(app.status.starts_with("Benchmark of image"), "{}", app.status);
    }

    #[test]
    fn scan_of_an_empty_image_finds_no_partition_table() {
        let image = TempImage::create("scan", 32 << 20);
        let mut app = image_app(&image);
        let target = Target::Image(image.0.clone());
        let job = Job::Scan(target.clone());
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(10));
        let layout = app.results[&target]
            .layout
            .as_ref()
            .expect("scan ran")
            .as_ref()
            .expect("scan ok");
        assert_eq!(layout.scheme, Scheme::None);
        assert!(layout.partitions.is_empty());
        assert_eq!(scheme_line(layout), "Partition table: none recognized");
        assert!(metadata_groups(layout).is_empty());
        assert_eq!(metadata_share(layout), 0.0);
        assert!(app.status.starts_with("Scan of image"), "{}", app.status);
    }

    #[test]
    fn the_file_list_names_the_files_and_keeps_them_in_the_window() {
        let image = fat16_image("names");
        let mut app = image_app(&image);
        let target = Target::Image(image.0.clone());
        let job = Job::Names(target.clone());
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(10));
        assert!(app.error.is_none(), "{:?}", app.error);
        let files = app.results[&target]
            .names
            .as_ref()
            .expect("names ran")
            .as_ref()
            .expect("names ok");
        // The deleted D.OLD is not a file of the volume.
        assert_eq!(
            files,
            &[NamedFile {
                partition: None,
                size: 5000,
                class: FileClass::Documents,
                path: "/A.TXT".into()
            }]
        );
        assert!(
            app.status
                .contains("1 files; the names are shown in this window only"),
            "{}",
            app.status
        );
        // The ordinary scan of the same image keeps no names.
        let job = Job::Scan(target.clone());
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(10));
        let Some(Ok(layout)) = &app.results[&target].layout else {
            panic!("scan failed")
        };
        assert!(layout.file_heads.iter().all(|h| h.path.is_empty()));

        let file = |path: &str| NamedFile {
            partition: Some(1),
            size: 1,
            class: FileClass::Other,
            path: path.into(),
        };
        let list = [file("/Docs/Tax.PDF"), file("/Photos/a.jpg"), file("/docs.txt")];
        let paths = |filter: &str| -> Vec<&str> {
            filter_names(&list, filter)
                .into_iter()
                .map(|f| f.path.as_str())
                .collect()
        };
        assert_eq!(paths(""), ["/Docs/Tax.PDF", "/Photos/a.jpg", "/docs.txt"]);
        assert_eq!(paths(" docs"), ["/Docs/Tax.PDF", "/docs.txt"]);
        assert_eq!(paths(".pdf"), ["/Docs/Tax.PDF"]);
    }

    #[test]
    fn jobs_run_on_the_worker_thread_and_are_collected_by_poll() {
        let image = TempImage::create("thread", 32 << 20);
        let mut app = image_app(&image);
        let target = Target::Image(image.0.clone());
        app.start(Job::Scan(target.clone()));
        assert!(app.busy());
        app.start(Job::Bench(target.clone()));
        let deadline = Instant::now() + Duration::from_secs(30);
        while app.busy() && Instant::now() < deadline {
            app.poll();
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!app.busy(), "the scan did not finish in time");
        assert!(app.results[&target].layout.as_ref().is_some_and(Result::is_ok));
        assert!(app.results[&target].bench.is_none());
        assert!(app.status.starts_with("Scan of image"), "{}", app.status);
    }

    #[test]
    fn image_argument_is_parsed_like_the_command_line() {
        let args = |v: &[&str]| image_argument(v.iter().map(|s| (*s).to_owned()));
        assert_eq!(args(&["--image", "D:/x.img"]), Some(PathBuf::from("D:/x.img")));
        assert_eq!(args(&["--image=x.img"]), Some(PathBuf::from("x.img")));
        assert_eq!(args(&[]), None);
        assert_eq!(args(&["--image"]), None);
    }

    #[test]
    fn text_helpers_read_well() {
        assert_eq!(human_duration(45), "45 s");
        assert_eq!(human_duration(300), "5 min 0 s");
        assert_eq!(human_duration(6667), "1 h 51 min");
        assert_eq!(human_size(1_000_000_000_000), "1.0 TB");
        assert_eq!(human_rate(150_000_000), "150.0 MB/s");
        assert_eq!(tier_budget_text(Tier::Quick), "5 minute budget");
        assert_eq!(tier_budget_text(Tier::Full), "complete pass, no time limit");
        assert_eq!(Target::Physical(2).to_string(), "disk 2");
    }

    #[test]
    fn the_work_list_is_built_once_benchmark_and_scan_exist() {
        let image = TempImage::create("plan", 32 << 20);
        let (mut app, target) = measured_app(&image);
        app.tier = Tier::Full;
        assert!(app.plan_for(&target, Tier::Full).is_none());
        app.maybe_plan();
        assert!(app.busy(), "the plan job should run on the worker");
        wait_idle(&mut app);
        let plan = app
            .plan_for(&target, Tier::Full)
            .expect("plan built")
            .as_ref()
            .expect("plan ok");
        assert!(plan.complete && plan.nist_clear);
        assert_eq!(plan.planned_bytes, 32 << 20);
        assert!(
            app.status.starts_with("Work list of the full tier"),
            "{}",
            app.status
        );
        // Nothing to do while the list exists; another tier gets its own list.
        app.maybe_plan();
        assert!(!app.busy());
        app.tier = Tier::Quick;
        app.maybe_plan();
        wait_idle(&mut app);
        assert!(app.plan_for(&target, Tier::Quick).is_some_and(Result::is_ok));
        assert!(app.plan_for(&target, Tier::Full).is_some_and(Result::is_ok));
    }

    #[test]
    fn the_confirmation_token_is_the_file_name_or_the_serial() {
        let image = TempImage::create("token", 32 << 20);
        let app = image_app(&image);
        let target = Target::Image(image.0.clone());
        let name = image.0.file_name().expect("name").to_string_lossy().into_owned();
        assert_eq!(confirmation_token(&target, &app.disks[0], &app.disks), name);
        let mut disk = app.disks[0].clone();
        disk.number = 3;
        disk.serial = "WD-ABC123".into();
        let mut other = disk.clone();
        other.number = 4;
        other.serial = "WD-XYZ789".into();
        let all = [disk.clone(), other.clone()];
        assert_eq!(confirmation_token(&Target::Physical(3), &disk, &all), "WD-ABC123");
        // Another slot of the same card reader reports the same serial.
        other.serial = disk.serial.clone();
        let all = [disk.clone(), other];
        assert_eq!(confirmation_token(&Target::Physical(3), &disk, &all), "disk 3");
        disk.serial.clear();
        assert_eq!(confirmation_token(&Target::Physical(3), &disk, &[]), "disk 3");
    }

    #[test]
    fn a_run_needs_the_matching_confirmation() {
        let image = TempImage::create("mismatch", 32 << 20);
        let (mut app, target) = measured_app(&image);
        app.tier = Tier::Full;
        app.maybe_plan();
        wait_idle(&mut app);
        app.handle(Some(Action::Confirm));
        assert_eq!(app.confirm.as_deref(), Some(""));
        app.confirm = Some("not the name".into());
        app.handle(Some(Action::Run));
        assert!(!app.busy());
        assert!(app.confirm.is_none());
        assert!(
            app.error.as_deref().is_some_and(|e| e.contains("did not match")),
            "{:?}",
            app.error
        );
        assert!(app.results[&target].run.is_none());
    }

    #[test]
    fn the_progress_view_lists_every_phase() {
        let image = TempImage::create("phases", 32 << 20);
        let (mut app, target) = measured_app(&image);
        app.tier = Tier::Full;
        app.maybe_plan();
        wait_idle(&mut app);
        let Some(Ok(plan)) = app.results[&target].plans.get(&Tier::Full) else {
            panic!("no Full plan")
        };
        let waiting = phase_rows(plan, None);
        assert_eq!(waiting.len(), plan.phases.len());
        assert!(waiting.iter().all(|r| r.state == "waiting" && r.written == 0));
        let last = plan.phases.len();
        let snapshot = Progress {
            phase: plan.phases[last - 1].phase,
            phase_number: last,
            phase_count: last,
            phase_bytes_written: 4096,
            phase_bytes: plan.phases[last - 1].bytes,
            items_written: 0,
            items: plan.items,
            bytes_written: 0,
            planned_bytes: plan.planned_bytes,
            position: 0,
            elapsed_secs: 1.0,
            bytes_per_sec: 0,
            time_left_secs: None,
            resting_secs_left: None,
        };
        let rows = phase_rows(plan, Some(&snapshot));
        assert_eq!(rows[last - 1].state, "running");
        assert_eq!(rows[last - 1].written, 4096);
        assert!(rows[..last - 1]
            .iter()
            .all(|r| r.state == "done" && r.written == r.planned));
    }

    #[test]
    fn a_small_image_gets_a_benchmark() {
        // 32 MiB cannot hold three default chunks of 64 MiB; the window shrinks them like the command line.
        let image = TempImage::create("small", 32 << 20);
        let options = BenchOptions {
            sequential_sample_time: Duration::from_millis(50),
            random_sample_time: Duration::from_millis(50),
            ordered_sample_time: Duration::from_millis(50),
            ..BenchOptions::default()
        };
        let job = Job::Bench(Target::Image(image.0.clone()));
        let Outcome::Bench(result) = job.run(&options, &mut |_| Control::Continue, &mut |_| {}) else {
            panic!("not a benchmark outcome")
        };
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn the_firmware_result_is_kept_per_disk() {
        let mut app = App::new(None);
        let disk = Disk {
            number: 7,
            path: "\\\\.\\PhysicalDrive7".into(),
            model: "Example SSD".into(),
            serial: "S7".into(),
            size_bytes: 1 << 40,
            bus: BusType::Sata,
            media: MediaType::Ssd,
            removable: false,
            is_system: false,
            volumes: Vec::new(),
        };
        let caps = Capabilities {
            note: Some("no controller data".into()),
            ..Capabilities::default()
        };
        let rec = firmware::recommend(&disk, &caps);
        let job = Job::Firmware(Box::new(disk));
        assert!(job.reads_only());
        app.apply(&job, Outcome::Firmware(Ok((caps, rec))), Duration::from_millis(5));
        assert!(app.error.is_none(), "{:?}", app.error);
        let kept = app.results[&Target::Physical(7)].firmware.as_ref().expect("kept");
        let Ok((caps, Recommendation::BootableOrVendor { .. })) = kept else {
            panic!("{kept:?}")
        };
        assert!(caps.lines().iter().any(|l| l == "Note: no controller data"));
        assert!(
            app.status.contains("Firmware query of disk 7 finished"),
            "{}",
            app.status
        );
    }

    #[test]
    fn an_access_error_gets_the_elevation_hint() {
        let denied =
            "opening \\\\.\\PhysicalDrive3 for writing needs elevated rights: run PriorityWipe as administrator";
        assert!(elevation_hint(denied).is_some_and(|h| h.contains("Run as administrator")));
        assert!(elevation_hint("disk 3 does not exist").is_none());
    }

    #[test]
    fn the_report_of_a_run_starts_when_the_run_did() {
        let image = TempImage::create("start", 32 << 20);
        let (mut app, target) = measured_app(&image);
        app.tier = Tier::Full;
        app.maybe_plan();
        wait_idle(&mut app);
        let plan = match app.results[&target].plans.get(&Tier::Full) {
            Some(Ok(plan)) => plan.clone(),
            other => panic!("no Full plan: {other:?}"),
        };
        let job = Job::Run {
            target: target.clone(),
            disk: Box::new(app.disks[0].clone()),
            plan,
            table: TablePrint::default(),
            calibrate: None,
        };
        let outcome = run_job(&app, &job);
        // As if the run had taken ten minutes.
        app.apply(&job, outcome, Duration::from_secs(600));
        let report = &app.results[&target].run.as_ref().expect("run result").report;
        let first = report.phases.first().expect("phase record");
        assert!(report.started_at <= first.started_at);
        assert!(report.duration_secs().expect("finished") >= 600);
    }

    #[test]
    fn a_confirmed_run_overwrites_the_image_and_fills_the_report() {
        let image = TempImage::create("run", 32 << 20);
        {
            let mut file = FileDisk::open_or_create(&image.0, 32 << 20, IMAGE_SECTOR_BYTES).expect("open");
            file.write_at(0, &vec![FILL; 32 << 20]).expect("fill");
            file.flush().expect("flush");
        }
        let (mut app, target) = measured_app(&image);
        app.tier = Tier::Full;
        app.maybe_plan();
        wait_idle(&mut app);
        app.handle(Some(Action::Confirm));
        app.confirm = Some(format!(
            " {} \n",
            confirmation_token(&target, &app.disks[0], &app.disks)
        ));
        app.handle(Some(Action::Run));
        assert!(app.busy(), "the run should be on the worker");
        assert!(matches!(
            app.running.as_ref().map(|r| &r.job),
            Some(Job::Run { .. })
        ));
        wait_idle(&mut app);
        assert!(app.error.is_none(), "{:?}", app.error);
        let results = &app.results[&target];
        let run = results.run.as_ref().expect("run result");
        assert!(run.outcome.completed(), "{:?}", run.outcome.stop);
        assert_eq!(run.outcome.bytes_written, 32 << 20);
        // The write calibration (a tenth of the image), then the rest in one pass; the report carries
        // the plan rebuilt after the calibration.
        assert_eq!(run.outcome.phases.len(), 2);
        assert_eq!(run.outcome.phases[0].name, "write calibration");
        assert_eq!(run.outcome.phases[0].bytes_written, (32 << 20) / 10 / 512 * 512);
        assert_eq!(run.report.run, RunKind::Sanitize);
        assert!(!run.report.read_only);
        assert_eq!(run.report.phases.len(), 2);
        assert!(run.report.plan.is_some() && run.report.bench.is_some() && run.report.scan.is_some());
        let plan = run.report.plan.as_ref().expect("plan");
        assert!(plan.calibration.is_some());
        assert_eq!(plan.phases[0].phase, Phase::Calibration);
        assert!(
            run.report.label.starts_with("Full overwrite"),
            "{}",
            run.report.label
        );
        assert!(results.bench.is_none() && results.layout.is_none());
        assert!(results.plans.is_empty());
        assert!(
            app.status.contains("the plan was written in full"),
            "{}",
            app.status
        );
        assert!(std::fs::read(&image.0).expect("read").iter().all(|&b| b == 0));

        let report_path = image.0.with_extension("report.txt");
        app.save_report_to(&report_path);
        let text = std::fs::read_to_string(&report_path).expect("report written");
        let _ = std::fs::remove_file(&report_path);
        assert!(text.contains("Run: sanitization."), "{text}");
        assert!(text.contains("remaining content: "), "{text}");
        assert!(app.status.starts_with("Report written to"), "{}", app.status);
    }

    /// Cluster `c` of the volume of [`fat16_image`].
    fn cluster(c: usize) -> usize {
        52_224 + (c - 2) * 1024
    }

    /// A new image holding a FAT16 volume of 8 MiB with 1 KiB clusters, written by hand: the file A.TXT
    /// of 5000 bytes at clusters 10 to 14 and the deleted D.OLD whose 3000 bytes still sit at clusters 60
    /// to 62.
    fn fat16_image(tag: &str) -> TempImage {
        let image = TempImage::create(tag, 8 << 20);
        let mut v = vec![0u8; 8 << 20];
        let put = |v: &mut Vec<u8>, at: usize, bytes: &[u8]| v[at..at + bytes.len()].copy_from_slice(bytes);
        put(&mut v, 0, &[0xEB, 0x3C, 0x90]);
        put(&mut v, 3, b"MSWIN4.1");
        put(&mut v, 11, &512u16.to_le_bytes());
        v[13] = 2;
        put(&mut v, 14, &4u16.to_le_bytes());
        v[16] = 2;
        put(&mut v, 17, &512u16.to_le_bytes());
        put(&mut v, 19, &16_384u16.to_le_bytes());
        v[21] = 0xF8;
        put(&mut v, 22, &33u16.to_le_bytes());
        v[36] = 0x80;
        v[38] = 0x29;
        put(&mut v, 39, &0x1234_5678u32.to_le_bytes());
        put(&mut v, 43, b"GUITEST    ");
        put(&mut v, 54, b"FAT16   ");
        put(&mut v, 510, &[0x55, 0xAA]);
        for fat in [4 * 512, 37 * 512] {
            put(&mut v, fat, &[0xF8, 0xFF, 0xFF, 0xFF]);
            for c in 10..14u16 {
                put(&mut v, fat + 2 * usize::from(c), &(c + 1).to_le_bytes());
            }
            put(&mut v, fat + 2 * 14, &0xFFFFu16.to_le_bytes());
        }
        let entry = |name: &[u8; 11], first: u16, size: u32| {
            let mut e = [0u8; 32];
            e[..11].copy_from_slice(name);
            e[11] = 0x20;
            e[26..28].copy_from_slice(&first.to_le_bytes());
            e[28..32].copy_from_slice(&size.to_le_bytes());
            e
        };
        put(&mut v, 70 * 512, &entry(b"A       TXT", 10, 5000));
        put(&mut v, 70 * 512 + 32, &entry(b"\xE5       OLD", 60, 3000));
        put(&mut v, cluster(10), &[b'A'; 5000]);
        put(&mut v, cluster(60), &[b'D'; 3000]);
        std::fs::write(&image.0, &v).expect("write the image");
        image
    }

    // The free space of a folder is queried on Windows and Linux only (`free_bytes`).
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn an_online_run_fills_and_deletes_its_files_and_fills_the_report() {
        let root = std::env::temp_dir().join(format!("prioritywipe-gui-online-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("folder");
        let disk = Disk {
            number: 7,
            path: root.display().to_string(),
            model: "Stick".into(),
            serial: "S7".into(),
            size_bytes: 1 << 30,
            bus: BusType::Usb,
            media: MediaType::Ssd,
            removable: true,
            is_system: false,
            volumes: vec![root.display().to_string()],
        };
        let mut app = App::new(None);
        app.disks = vec![disk.clone()];
        let target = Target::Physical(7);
        app.handle(Some(Action::Select(target.clone())));
        app.handle(Some(Action::SetFreeMode(true)));
        app.handle(Some(Action::SetOnline(true)));
        assert!(app.works_online(&target));
        assert_eq!(app.online_volume(&disk), Some(root.display().to_string()));
        // The job as the confirmed run starts it, with a byte limit so that the test never fills the volume
        // it runs on.
        let job = Job::FillRun {
            target: target.clone(),
            disk: Box::new(disk),
            root: root.clone(),
            tier: Tier::Quick,
            system: false,
            request: fill::FillRequest {
                limit_bytes: Some(2 << 20),
                ..fill::FillRequest::new(Tier::Quick.budget())
            },
        };
        assert!(!job.reads_only());
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(10));
        assert!(app.error.is_none(), "{:?}", app.error);
        let run = app.results[&target].fill_run.as_ref().expect("online result");
        assert_eq!(run.outcome.bytes_written, 2 << 20);
        assert_eq!(run.report.run, RunKind::FreeSpace);
        assert!(run.report.online.as_ref().is_some_and(|o| o.removed));
        assert!(run
            .report
            .label
            .starts_with("Time-budgeted online free-space overwrite"));
        assert!(fill::leftovers(&root).is_empty());
        let report_path = root.join("report.json");
        app.save_report_to(&report_path);
        let saved = Report::load(&report_path).expect("report written");
        assert!(saved.online.is_some());
        std::fs::remove_dir_all(&root).expect("cleanup");
    }

    #[test]
    fn the_system_disk_offers_its_free_space_only() {
        let system = Disk {
            number: 0,
            path: "PhysicalDrive0".into(),
            model: "System".into(),
            serial: "S0".into(),
            size_bytes: 1 << 40,
            bus: BusType::Nvme,
            media: MediaType::Ssd,
            removable: false,
            is_system: true,
            volumes: vec!["C:".into()],
        };
        let mut app = App::new(None);
        app.disks = vec![system];
        let target = Target::Physical(0);
        app.handle(Some(Action::Select(target.clone())));
        assert_eq!(app.selected, Some(target.clone()));
        // Typed confirmation with the whole-disk mode chosen: the free-space path is taken, which has no
        // analysis yet, so nothing starts.
        app.handle(Some(Action::Confirm));
        app.confirm = Some("S0".into());
        app.handle(Some(Action::Run));
        assert!(app.running.is_none());
        assert!(
            app.error
                .as_deref()
                .is_some_and(|e| e.contains("analyse it first")),
            "{:?}",
            app.error
        );
        // Online, the volume as listed is the token; a wrong one starts nothing.
        app.handle(Some(Action::SetOnline(true)));
        app.handle(Some(Action::Confirm));
        app.confirm = Some("S0".into());
        app.handle(Some(Action::Run));
        assert!(app.running.is_none());
        assert!(
            app.error.as_deref().is_some_and(|e| e.contains("did not match")),
            "{:?}",
            app.error
        );
        assert_eq!(volume_root("C:"), PathBuf::from("C:\\"));
        assert_eq!(volume_root("/media/stick"), PathBuf::from("/media/stick"));
    }

    #[test]
    fn a_confirmed_free_space_run_keeps_the_file_and_fills_the_report() {
        let image = fat16_image("free");
        let (mut app, target) = measured_app(&image);
        app.handle(Some(Action::SetFreeMode(true)));
        app.tier = Tier::Full;
        let layout = match &app.results[&target].layout {
            Some(Ok(layout)) => layout.clone(),
            _ => panic!("no scan"),
        };
        let volume = app.free_volume(&layout).expect("one FAT volume");
        assert_eq!(volume.partition, None);
        let bench = match &app.results[&target].bench {
            Some(Ok((_, bench))) => bench.clone(),
            _ => panic!("no benchmark"),
        };
        let job = Job::FreePreview {
            target: target.clone(),
            volume,
            bench: Box::new(bench),
            ntfs_records: false,
        };
        let outcome = run_job(&app, &job);
        app.apply(&job, outcome, Duration::from_millis(10));
        assert!(app.error.is_none(), "{:?}", app.error);
        let plan = app.free_plan_for(&target).expect("plans for the cards");
        assert!(plan.complete && plan.records == 1, "{plan:?}");
        app.handle(Some(Action::Confirm));
        app.confirm = Some(confirmation_token(&target, &app.disks[0], &app.disks));
        app.handle(Some(Action::Run));
        assert!(matches!(
            app.running.as_ref().map(|r| &r.job),
            Some(Job::FreeRun { .. })
        ));
        wait_idle(&mut app);
        assert!(app.error.is_none(), "{:?}", app.error);
        let run = app.results[&target].free_run.as_ref().expect("free-space result");
        assert!(run.outcome.completed(), "{}", run.outcome.stop);
        assert!(run.outcome.check.as_ref().is_some_and(|c| c.passed()));
        assert_eq!(run.report.run, RunKind::FreeSpace);
        assert!(
            run.report.label.starts_with("Free-space overwrite, complete"),
            "{}",
            run.report.label
        );
        let bytes = std::fs::read(&image.0).expect("read");
        assert!(bytes[cluster(10)..cluster(10) + 5000].iter().all(|&b| b == b'A'));
        assert!(bytes[cluster(60)..cluster(63)].iter().all(|&b| b == 0));
        assert!(bytes[70 * 512 + 33..70 * 512 + 64].iter().all(|&b| b == 0));
        let report_path = image.0.with_extension("free.json");
        app.save_report_to(&report_path);
        let saved = Report::load(&report_path).expect("report written");
        let _ = std::fs::remove_file(&report_path);
        assert!(saved.free_space.is_some());
    }
}
