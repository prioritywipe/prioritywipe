//! PriorityWipe command-line interface: list disks, benchmark a disk (read-only), scan its partition and
//! filesystem layout (read-only), build the work list of a tier (dry run) and, for image files, run a
//! confirmed plan. With `--image <path>` every command works on an image file instead of the physical
//! disks, for development and testing; with `--report <path>` every command also writes a run report.

use clap::{Parser, Subcommand};
use sp_core::bench::{self, BenchError, BenchOptions, BenchResult};
use sp_core::block::{BlockDevice, FileDisk, Identity};
use sp_core::devices::{self, BusType, Disk, MediaType};
use sp_core::filetype::{FileClass, Priority};
use sp_core::fill::{self, FillProgress, FillStop};
use sp_core::firmware;
use sp_core::freespace::{self, FreeOutcome, FreePlan, Slice};
use sp_core::fs::{self, FsKind, Layout, Scheme};
use sp_core::plan::{self, Plan, PlanError, Tier};
use sp_core::report::{human_duration, human_rate, human_secs, human_size, Report, RunKind};
use sp_core::write::{self, Control, Outcome, Progress};
use std::collections::BTreeMap;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Once;
use std::time::Duration;

/// Set by Ctrl+C during a run: the executor stops after the write in progress, the disk is brought
/// back online and the report is written.
static INTERRUPT: AtomicBool = AtomicBool::new(false);

/// Sector size emulated by image files.
const IMAGE_SECTOR_BYTES: u32 = 512;

const MIB: u64 = 1 << 20;
/// Length of each pause of `wipe --rest-every` without `--rest-for`, in minutes.
const DEFAULT_REST_MINUTES: u64 = 15;

/// What `--version` prints after the program name: the version and the licence and warranty notice.
static LONG_VERSION: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| format!("{}\n{}", sp_core::VERSION, sp_core::LICENSE_NOTICE));

#[derive(Parser)]
#[command(
    name = "prioritywipe",
    version,
    long_version = LONG_VERSION.as_str(),
    about = "PriorityWipe: time-budgeted media sanitization for your own drives"
)]
struct Cli {
    /// Print machine-readable JSON instead of text.
    #[arg(long, global = true)]
    json: bool,
    /// Work on an image file instead of the physical disks (development and testing). A missing file is
    /// created zero-filled with the size given by --image-size.
    #[arg(long, global = true, value_name = "PATH")]
    image: Option<PathBuf>,
    /// Size in MiB of a new image file created by --image.
    #[arg(long, global = true, default_value_t = 256, value_name = "MIB")]
    image_size: u64,
    /// With --image: plan as if the image were a device with this sequential throughput in MiB/s
    /// instead of the measured one. Lets a small test image stand in for a large disk whose complete
    /// pass does not fit the tier's budget (verification runs); the writes themselves run at full speed.
    #[arg(long, global = true, value_name = "MIB_S")]
    assume_throughput: Option<f64>,
    /// With --image: plan as if the image answered this many random 4 KiB operations per second.
    #[arg(long, global = true, value_name = "IOPS")]
    assume_iops: Option<u32>,
    /// File extensions whose files `plan` and `wipe` overwrite before every built-in type, for example
    /// "pst,kdbx,dwg" (a dot or *. in front is accepted). Built-in order after them: documents,
    /// archives, images, videos, audio, other files.
    #[arg(long, global = true, value_name = "EXTS")]
    priority_ext: Option<String>,
    /// Also write a report of the run to PATH: JSON, or text when PATH ends with .txt.
    #[arg(long, global = true, value_name = "PATH")]
    report: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// List physical disks (read-only), or the image given by --image.
    List,
    /// Measure a disk's read throughput: read-only, about five seconds, needs administrator rights.
    Bench {
        /// Disk number as shown by `list` (not needed with --image).
        disk: Option<u32>,
    },
    /// Read a disk's partition table and filesystems and list the structures a sanitization overwrites
    /// first. Read-only; on Windows needs administrator rights for physical disks.
    Scan {
        /// Disk number as shown by `list` (not needed with --image).
        disk: Option<u32>,
        /// Also list every located region with its offset and length.
        #[arg(long)]
        regions: bool,
        /// Also list every located file head: the offset and length of the file's first extent and
        /// the file's size.
        #[arg(long)]
        files: bool,
        /// Also list the full path, size and type of every located file, so you can see whose files a
        /// wipe would destroy. On the screen only: never in --json output or a --report file.
        #[arg(long)]
        names: bool,
    },
    /// Benchmark and scan a disk (read-only) and show the work list of a tier: what gets overwritten, in
    /// which order, and the estimated time. Dry run only: nothing is written.
    Plan {
        /// Disk number as shown by `list` (not needed with --image).
        disk: Option<u32>,
        /// Time budget: quick (5 min), standard (20 min), thorough (60 min), full (complete pass), or your
        /// own number of minutes such as 45 or custom:45 (1 to 10080).
        #[arg(long, default_value = "quick")]
        tier: Tier,
        /// Only print the plan (always the case in this version).
        #[arg(long)]
        dry_run: bool,
        /// Also list every planned write with its offset, length, phase and the structures it covers.
        #[arg(long)]
        items: bool,
    },
    /// Overwrite a disk or an image file as a tier plans it: read-only benchmark and scan, the work list,
    /// the typed confirmation (the disk's serial number, or the image's file name), then the writes with
    /// progress and a result. A physical disk is taken offline for the run; the system disk is refused.
    /// On Windows needs administrator rights for physical disks.
    Wipe {
        /// Disk number as shown by `list` (not needed with --image).
        disk: Option<u32>,
        /// Time budget: quick (5 min), standard (20 min), thorough (60 min), full (complete pass), or your
        /// own number of minutes such as 45 or custom:45 (1 to 10080).
        #[arg(long, default_value = "quick")]
        tier: Tier,
        /// Show the work list and stop: nothing is written.
        #[arg(long)]
        dry_run: bool,
        /// Full tier only: pause after this many minutes of writing, so that a drive-managed SMR disk
        /// can move its media cache to the shingled zones and keep its speed (for example 120).
        #[arg(long, value_name = "MINUTES", value_parser = clap::value_parser!(u64).range(1..=10080))]
        rest_every: Option<u64>,
        /// Length of each pause in minutes, with --rest-every (default 15).
        #[arg(long, value_name = "MINUTES", requires = "rest_every",
              value_parser = clap::value_parser!(u64).range(1..=1440))]
        rest_for: Option<u64>,
    },
    /// Overwrite the free space of one volume and keep its files: first the records of deleted files,
    /// then the first clusters of deleted files, then the rest of the free space, within the tier's
    /// time. FAT, exFAT and NTFS volumes of image files (--image) and of disks other than the system
    /// disk; the typed confirmation is the image's file name or the disk's serial number. With --online,
    /// any mounted volume through its filesystem instead, the running system's included.
    FreeSpace {
        /// Disk number as shown by `list` (not needed with --image).
        disk: Option<u32>,
        /// Partition number as shown by `scan`; not needed when the disk holds one supported volume.
        #[arg(long)]
        partition: Option<u32>,
        /// Time budget: quick (5 min), standard (20 min), thorough (60 min), full (all free space), or your
        /// own number of minutes such as 45 or custom:45 (1 to 10080).
        #[arg(long, default_value = "quick")]
        tier: Tier,
        /// Show the analysis and the plan and stop: nothing is written.
        #[arg(long)]
        dry_run: bool,
        /// Also list the deleted files found, with their names: on the screen only, never in a report.
        #[arg(long)]
        list_deleted: bool,
        /// Also compare every byte outside the free space before and after the run (reads all used space
        /// twice).
        #[arg(long)]
        check_files: bool,
        /// Leave out the NTFS patches, which by default empty the free MFT records that still hold names
        /// and small files of deleted files and clear the old entries in the unused space of directory
        /// indexes and records in use: only the free clusters are then written on NTFS.
        #[arg(long)]
        no_ntfs_records: bool,
        /// Before the first write, check that the device keeps what is written high up in the volume,
        /// which a stick with counterfeit capacity does not (always done for USB disks, removable media
        /// and cards).
        #[arg(long)]
        probe_capacity: bool,
        /// Work online instead, through the filesystem of the mounted volume that holds PATH (a drive
        /// such as E:\ or a mount point; the running system's volume too): files of zeros fill its free
        /// space and are deleted again. The filesystem chooses the places, and the names of deleted files
        /// in its records stay; the offline mode (a disk and --partition) also removes those. The typed
        /// confirmation is PATH as given.
        #[arg(
            long,
            value_name = "PATH",
            conflicts_with_all = ["disk", "partition", "list_deleted", "check_files", "no_ntfs_records", "probe_capacity"]
        )]
        online: Option<PathBuf>,
        /// With --online: free space to leave, such as 500M or 2G (default 2G on the running system's
        /// volume, nothing elsewhere).
        #[arg(
            long,
            value_name = "SIZE",
            requires = "online",
            conflicts_with_all = ["disk", "partition", "list_deleted", "check_files", "no_ntfs_records", "probe_capacity"]
        )]
        reserve: Option<String>,
        /// With --online: afterwards tell the drive that the free space holds nothing (TRIM), so that an
        /// SSD or a stick may erase the blocks; needs administrator rights (root on Linux).
        #[arg(
            long,
            requires = "online",
            conflicts_with_all = ["disk", "partition", "list_deleted", "check_files", "no_ntfs_records", "probe_capacity"]
        )]
        trim: bool,
    },
    /// Show what a drive's firmware can do and the recommended path: an NVMe sanitize, a bootable or
    /// vendor tool, or the Full overwrite. Read-only; on Windows needs administrator rights.
    Firmware {
        /// Disk number as shown by `list`.
        disk: u32,
    },
    /// Run the drive's own NVMe sanitize (block erase, or crypto erase where the drive offers only that)
    /// and read its status log, after a typed confirmation of the serial number. Windows, NVMe data disks
    /// only.
    Sanitize {
        /// Disk number as shown by `list`.
        disk: u32,
        /// Show what would be done and stop.
        #[arg(long)]
        dry_run: bool,
        /// Longest time the drive is given, in minutes.
        #[arg(long, default_value_t = 60)]
        timeout_min: u32,
    },
}

/// What a command works on: a physical disk by number, or the image file named by `--image`.
#[derive(Debug)]
enum Target {
    Physical(Disk),
    Image(FileDisk),
}

impl Target {
    /// Disk record for the table and the JSON output; synthesized for an image.
    fn disk(&self) -> Disk {
        match self {
            Self::Physical(d) => d.clone(),
            Self::Image(image) => image_as_disk(image),
        }
    }

    fn identity(&self) -> Identity {
        match self {
            Self::Physical(d) => Identity::from(d),
            Self::Image(image) => image.identity(),
        }
    }

    /// Read-only benchmark of the target. An image smaller than the three default sample chunks is
    /// sampled with chunks of a third of its size, so small test images still get a benchmark.
    fn bench(&self) -> Result<BenchResult, BenchError> {
        match self {
            Self::Physical(d) => bench::run(d.number),
            Self::Image(image) => {
                let mut options = BenchOptions::default().fitted_to(image.size_bytes());
                if cfg!(test) {
                    // The command tests do not care about the numbers; keep them fast.
                    options.sequential_sample_time = std::time::Duration::from_millis(20);
                    options.random_sample_time = std::time::Duration::from_millis(20);
                }
                bench::run_with(image, &options)
            }
        }
    }

    /// Read-only layout scan of the target.
    fn scan(&self) -> anyhow::Result<Layout> {
        self.scan_names(false)
    }

    /// Read-only layout scan of the target; with `names`, the files' paths too
    /// ([`fs::scan_with_names`]).
    fn scan_names(&self, names: bool) -> anyhow::Result<Layout> {
        let run = if names { fs::scan_with_names } else { fs::scan };
        Ok(match self {
            Self::Physical(d) => run(bench::open_physical(d.number)?.as_ref())?,
            Self::Image(image) => run(image)?,
        })
    }
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    match cli.command {
        Command::List => {
            let disks = match &cli.image {
                Some(path) => vec![image_as_disk(&open_image(path, cli.image_size)?)],
                None => devices::list()?,
            };
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&disks)?);
            } else {
                print_table(&disks);
                if let Some(path) = &cli.image {
                    println!(
                        "Image mode: {} is shown as virtual disk 0; physical disks are not listed.",
                        path.display()
                    );
                }
            }
            Ok(())
        }
        Command::Bench { disk } => {
            let target = select_target(&cli, disk)?;
            let mut report = Report::new(RunKind::Bench, target.disk());
            if !cli.json {
                print_identity(&target);
                println!("Read-only benchmark, about five seconds; nothing is written.");
            }
            let result = measure(&cli, &target)?;
            report.set_bench(&result);
            if cli.json {
                let out = serde_json::json!({ "disk": target.disk(), "bench": result });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print_bench(&result);
            }
            write_report(&cli, report)
        }
        Command::Scan {
            disk,
            regions,
            files,
            names,
        } => {
            if names && cli.json {
                anyhow::bail!(
                    "--names lists file names on the screen only; it cannot be combined with --json"
                );
            }
            let target = select_target(&cli, disk)?;
            let mut report = Report::new(RunKind::Scan, target.disk());
            if !cli.json {
                print_identity(&target);
            }
            let layout = target.scan_names(names)?;
            report.set_scan(&layout);
            if cli.json {
                let out = serde_json::json!({ "disk": target.disk(), "layout": layout });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print_layout(&layout, regions, files);
                if names {
                    print_names(&layout);
                }
            }
            write_report(&cli, report)
        }
        Command::Plan {
            disk,
            tier,
            dry_run,
            items,
        } => {
            let target = select_target(&cli, disk)?;
            let identity = target.identity();
            if identity.is_system {
                return Err(PlanError::SystemDisk {
                    target: identity.name,
                }
                .into());
            }
            if !cli.json {
                print_identity(&target);
            }
            check_drive(&target, cli.json)?;
            if !cli.json {
                if !dry_run {
                    println!("Note: `plan` is always a dry run in this version.");
                }
                println!(
                    "Read-only benchmark, about five seconds, then a read-only layout scan; nothing is \
                     written."
                );
            }
            let mut report = Report::new(RunKind::Plan, target.disk());
            let result = measure(&cli, &target)?;
            let layout = target.scan()?;
            let plan = plan::build_with(&identity, &result, &layout, tier, &priority(&cli)?)?;
            report.set_bench(&result);
            report.set_scan(&layout);
            report.set_plan(&plan);
            if cli.json {
                let out = serde_json::json!({ "disk": target.disk(), "bench": result, "plan": plan });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print_bench(&result);
                print_partitions(&layout);
                print_warnings(&layout.warnings);
                print_plan(&plan, items);
                println!("Dry run: nothing was written.");
            }
            write_report(&cli, report)
        }
        Command::Wipe {
            disk,
            tier,
            dry_run,
            rest_every,
            rest_for,
        } => {
            let rest = rest_every.map(|every| write::Rest {
                every: Duration::from_secs(every * 60),
                pause: Duration::from_secs(rest_for.unwrap_or(DEFAULT_REST_MINUTES) * 60),
            });
            let code = wipe(
                &cli,
                disk,
                tier,
                rest,
                dry_run,
                &mut io::stdin().lock(),
                &INTERRUPT,
            )?;
            if code != 0 {
                let _ = io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::FreeSpace {
            disk,
            partition,
            tier,
            dry_run,
            list_deleted,
            check_files,
            no_ntfs_records,
            probe_capacity,
            ref online,
            ref reserve,
            trim,
        } => {
            if let Some(path) = online {
                let code = free_space_online(
                    &cli,
                    path,
                    &OnlineOptions {
                        tier,
                        reserve: reserve.as_deref(),
                        dry_run,
                        trim,
                    },
                    &mut io::stdin().lock(),
                    &INTERRUPT,
                )?;
                if code != 0 {
                    let _ = io::stdout().flush();
                    std::process::exit(code);
                }
                return Ok(());
            }
            let options = FreeOptions {
                partition,
                tier,
                dry_run,
                list_deleted,
                check_files,
                ntfs_records: !no_ntfs_records,
                probe_capacity,
            };
            let code = free_space(&cli, disk, &options, &mut io::stdin().lock(), &INTERRUPT)?;
            if code != 0 {
                let _ = io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
        Command::Firmware { disk } => {
            let d = firmware_target(&cli, disk)?;
            let caps = firmware::detect(&d)?;
            let rec = firmware::recommend(&d, &caps);
            if cli.json {
                let out = serde_json::json!({ "disk": d, "capabilities": caps, "recommendation": rec });
                println!("{}", serde_json::to_string_pretty(&out)?);
            } else {
                print_identity(&Target::Physical(d.clone()));
                print_capabilities(&caps);
                println!("Recommended: {}", rec.text());
                println!("Read-only: nothing was written.");
            }
            Ok(())
        }
        Command::Sanitize {
            disk,
            dry_run,
            timeout_min,
        } => {
            let code = sanitize(&cli, disk, dry_run, timeout_min, &mut io::stdin().lock())?;
            if code != 0 {
                let _ = io::stdout().flush();
                std::process::exit(code);
            }
            Ok(())
        }
    }
}

/// The physical disk a firmware command works on; image files and the system disk are refused.
fn firmware_target(cli: &Cli, number: u32) -> anyhow::Result<Disk> {
    if cli.image.is_some() {
        anyhow::bail!("image files have no firmware; firmware commands work on physical disks only");
    }
    let d = find_disk(number)?;
    if d.is_system {
        anyhow::bail!(
            "refused: disk {} holds the running operating system and is never selectable. No changes were \
             made.",
            d.number
        );
    }
    Ok(d)
}

fn print_capabilities(caps: &firmware::Capabilities) {
    for (i, line) in caps.lines().iter().enumerate() {
        let indent = if i == 0 { "" } else { "  " };
        println!("{indent}{line}");
    }
}

/// The `sanitize` command: detection, the recommended path, the typed serial, the firmware command and
/// the status-log check. Returns the exit code: 0 when the log confirms the sanitize (or after a dry
/// run), 1 when the run was not confirmed or the log does not confirm it.
fn sanitize(
    cli: &Cli,
    disk: u32,
    dry_run: bool,
    timeout_min: u32,
    input: &mut dyn BufRead,
) -> anyhow::Result<i32> {
    let d = firmware_target(cli, disk)?;
    let caps = firmware::detect(&d)?;
    let rec = firmware::recommend(&d, &caps);
    let target = Target::Physical(d.clone());
    print_identity(&target);
    check_drive(&target, false)?;
    print_capabilities(&caps);
    let firmware::Recommendation::NvmeSanitize { method } = rec else {
        anyhow::bail!(
            "no firmware sanitize PriorityWipe can issue for disk {}: {} No changes were made.",
            d.number,
            rec.text()
        );
    };
    println!(
        "Plan: NVMe sanitize with {method} of the whole drive, up to {timeout_min} min, then the drive's \
         sanitize status log is read; only a log that reports success names the Purge technique."
    );
    if method == firmware::Method::CryptoErase {
        println!("Note: {}.", firmware::CRYPTO_CONDITIONS);
    }
    if dry_run {
        println!("Dry run: nothing was sent to the drive.");
        return Ok(0);
    }
    // The partition-table area as the drive is confirmed, compared again once the disk is offline.
    let table = target.scan()?.table;
    let token = confirmation_token(&d);
    eprintln!("{}", sp_core::CONFIRM_NOTE);
    eprintln!(
        "This erases everything on disk {}: {}, serial {}, {}. Type {token} to confirm, or anything else to \
         cancel:",
        d.number,
        d.model,
        if d.serial.is_empty() { "(none)" } else { &d.serial },
        human_size(d.size_bytes)
    );
    if !confirmed(&token, input)? {
        eprintln!("Cancelled: nothing was sent to the drive.");
        return Ok(1);
    }
    let mut report = Report::new(RunKind::Sanitize, d.clone());
    eprintln!(
        "Taking disk {} offline and sending the sanitize command; this can take minutes.",
        d.number
    );
    let started_at = sp_core::report::Timestamp::now();
    let outcome = firmware::sanitize(&d, method, timeout_min.saturating_mul(60), &table)?;
    report.read_only = false;
    report.label = outcome.label();
    report.phases.push(sp_core::report::PhaseRecord {
        name: format!("firmware sanitize ({method})"),
        started_at,
        finished_at: sp_core::report::Timestamp::now(),
        bytes_written: 0,
        bytes_read: 0,
        skipped: 0,
        completed: outcome.verified(),
    });
    let state = outcome
        .log
        .map_or("the sanitize status log could not be read".to_owned(), |l| {
            l.state.to_string()
        });
    report.notes.push(format!(
        "NVMe sanitize with {method} returned after {}; sanitize status log: {state}. The drive erases in its \
         own firmware, so no bytes are counted as written by PriorityWipe.",
        human_duration(outcome.elapsed_secs)
    ));
    println!("Result: {state}.");
    println!("Label: {}", report.label);
    write_report(cli, report)?;
    Ok(if outcome.verified() { 0 } else { 1 })
}

/// The `wipe` command: the read-only benchmark and scan, the work list of `tier` and then, unless
/// `dry_run`, the typed confirmation read from `input` (the disk's serial number, or the image's file
/// name) and the overwrite through the engine's executor, with a progress line on stderr and the result
/// on stdout. A physical disk is taken offline for the run and brought back online after it. From the
/// confirmation on, Ctrl+C sets `stop` instead of ending the process; the run then stops after the write
/// in progress and still brings the disk back online and writes the report. After a run that was not
/// stopped that way, a sample of the written sectors is read back. Returns the process exit code: 0
/// when the plan was written in full or the budget ended the run (or after a dry run), 1 when the run
/// was not confirmed, stopped on request or by a write error, or failed the read-back check. The
/// system disk is refused before any device is opened for writing.
fn wipe(
    cli: &Cli,
    disk: Option<u32>,
    tier: Tier,
    rest: Option<write::Rest>,
    dry_run: bool,
    input: &mut dyn BufRead,
    stop: &AtomicBool,
) -> anyhow::Result<i32> {
    if rest.is_some() && tier != Tier::Full {
        anyhow::bail!(
            "refused: --rest-every is for the Full tier only; a timed tier would spend its budget resting. \
             No changes were made."
        );
    }
    let target = select_target(cli, disk)?;
    if let Target::Physical(d) = &target {
        if d.is_system {
            anyhow::bail!(
                "refused: disk {} holds the running operating system and is never selectable. No changes \
                 were made.",
                d.number
            );
        }
    }
    let identity = target.identity();
    if !cli.json {
        print_identity(&target);
    }
    check_drive(&target, cli.json)?;
    if !cli.json {
        println!(
            "Read-only benchmark, about five seconds, then a read-only layout scan; nothing is written \
             before the confirmation."
        );
    }
    let mut report = Report::new(
        if dry_run { RunKind::Plan } else { RunKind::Sanitize },
        target.disk(),
    );
    let result = measure(cli, &target)?;
    let layout = target.scan()?;
    let priority = priority(cli)?;
    let plan = plan::build_with(&identity, &result, &layout, tier, &priority)?;
    report.set_bench(&result);
    report.set_scan(&layout);
    report.set_plan(&plan);
    // With assumed speeds the run is a simulation: no write calibration, and it ends with the plan,
    // not at the deadline.
    let assumed = cli.assume_throughput.is_some() || cli.assume_iops.is_some();
    let window = write::calibration_window(plan.budget_secs.map(Duration::from_secs));
    if !cli.json {
        print_bench(&result);
        print_partitions(&layout);
        print_warnings(&layout.warnings);
        print_plan(&plan, false);
        if !dry_run && !assumed {
            println!(
                "After the confirmation, a write calibration of up to {} s (zeros over the largest files, \
                 then the largest stretches of content, counted in the budget) measures the write speed, and the work list is timed again with it.",
                window.as_secs()
            );
        }
        if let Some(r) = rest {
            println!(
                "Pauses: after every {} of writing the disk is flushed and left idle for {}; they add to the \
                 run's time.",
                human_duration(r.every.as_secs()),
                human_duration(r.pause.as_secs())
            );
        }
    }
    if dry_run {
        if cli.json {
            let out =
                serde_json::json!({ "disk": target.disk(), "bench": result, "plan": plan, "dry_run": true });
            println!("{}", serde_json::to_string_pretty(&out)?);
        } else {
            println!("Dry run: nothing was written.");
        }
        write_report(cli, report)?;
        return Ok(0);
    }
    let size = identity.size_bytes;
    let (token, prompt) = match &target {
        Target::Image(image) => {
            let path = image.path();
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let prompt = format!(
                "This overwrites {} ({}) as planned above. Type the file name {name} to confirm, or \
                 anything else to cancel:",
                path.display(),
                human_size(size)
            );
            (name, prompt)
        }
        Target::Physical(d) => {
            let token = confirmation_token(d);
            let volumes = if d.volumes.is_empty() {
                String::new()
            } else {
                format!(", volumes {}", d.volumes.join(" "))
            };
            let prompt = format!(
                "This overwrites disk {}: {}, serial {}, {}, {} {}{volumes}. Everything on it is lost. \
                 Type {token} to confirm, or anything else to cancel:",
                d.number,
                d.model,
                if d.serial.is_empty() { "(none)" } else { &d.serial },
                human_size(d.size_bytes),
                d.bus,
                d.media
            );
            (token, prompt)
        }
    };
    eprintln!("{}", sp_core::CONFIRM_NOTE);
    eprintln!("{prompt}");
    if !confirmed(&token, input)? {
        eprintln!("Cancelled: nothing was written.");
        return Ok(1);
    }
    arm_interrupt();
    let physical = match &target {
        Target::Physical(d) => Some(d.number),
        Target::Image(_) => None,
    };
    let mut device: Box<dyn BlockDevice> = match target {
        Target::Image(image) => {
            let path = image.path().to_path_buf();
            drop(image);
            Box::new(FileDisk::open_or_create(&path, size, IMAGE_SECTOR_BYTES)?)
        }
        Target::Physical(d) => {
            if cfg!(windows) {
                eprintln!("Taking disk {} offline and opening it for writing.", d.number);
            } else {
                eprintln!(
                    "Unmounting the filesystems of disk {} and opening it exclusively for writing.",
                    d.number
                );
            }
            devices::open_for_writing(&d, &layout.table)?
        }
    };
    let plan = if assumed {
        plan
    } else {
        eprintln!(
            "Write calibration: zeros over the largest files, then the largest stretches of content, for up \
             to {} s, to time the work list with the measured write speed.",
            window.as_secs()
        );
        match write::calibrate(device.as_mut(), &layout, window, write::DEFAULT_CHUNK_BYTES)? {
            Some(calibration) => {
                eprintln!(
                    "Write calibration: {} in {:.1} s, {} ({} over the whole window).",
                    human_size(calibration.bytes),
                    calibration.elapsed_secs,
                    human_rate(calibration.bytes_per_sec),
                    human_rate(calibration.mean_bytes_per_sec)
                );
                let plan = plan::build_calibrated(&identity, &result, &layout, tier, &priority, calibration)?;
                report.set_plan(&plan);
                if !cli.json {
                    println!("Work list timed with the write calibration:");
                    print_plan(&plan, false);
                }
                plan
            }
            None => {
                eprintln!("Write calibration: nothing to write on; the work list keeps the read estimate.");
                plan
            }
        }
    };
    let mut options = write::Options::for_plan(&plan);
    options.use_time_left = !assumed;
    options.rest = rest;
    let mut line = ProgressLine::default();
    let mut outcome = write::execute(device.as_mut(), &plan, &options, &mut |p| {
        line.show(p);
        if stop.load(Ordering::SeqCst) {
            Control::Stop
        } else {
            Control::Continue
        }
    })?;
    line.finish();
    if !stop.load(Ordering::SeqCst) && outcome.bytes_written > 0 {
        eprintln!(
            "Reading back up to {} sectors sampled across the overwritten ranges.",
            write::DEFAULT_VERIFY_SECTORS
        );
        outcome.verify(device.as_ref(), &plan, write::DEFAULT_VERIFY_SECTORS);
    }
    drop(device);
    if let Some(number) = physical {
        if cfg!(windows) {
            eprintln!("Disk {number} is back online; the operating system will show it as not initialized.");
        } else {
            eprintln!(
                "Disk {number} is closed and its partition table was read again; it has no partitions now."
            );
        }
    }
    outcome.record_in(&mut report);
    if cli.json {
        let out = serde_json::json!({
            "disk": report.disk,
            "plan": plan.summary(),
            "run": {
                "completed": outcome.completed(),
                "stop": outcome.stop.to_string(),
                "items_written": outcome.items_written,
                "bytes_written": outcome.bytes_written,
                "elapsed_secs": outcome.elapsed_secs,
                "phases": outcome.phases,
                "verification": report.verification,
                "label": report.label,
            },
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print_outcome(&outcome, &report.label, size);
    }
    write_report(cli, report)?;
    let verified = outcome.verification.as_ref().map_or(true, |v| v.passed());
    Ok(match outcome.stop {
        write::Stop::Completed | write::Stop::Budget if verified => 0,
        _ => 1,
    })
}

/// The options of `free-space`.
struct FreeOptions {
    partition: Option<u32>,
    tier: Tier,
    dry_run: bool,
    list_deleted: bool,
    check_files: bool,
    ntfs_records: bool,
    probe_capacity: bool,
}

/// The volume a free-space run works on.
#[derive(Debug)]
struct Volume {
    /// Partition number; `None` for a filesystem without a partition table.
    partition: Option<u32>,
    offset: u64,
    len: u64,
    name: String,
}

/// The volume of `layout` that `free-space` works on: partition `partition`, the whole-disk filesystem,
/// or the one FAT, exFAT or NTFS partition.
fn choose_volume(layout: &Layout, partition: Option<u32>) -> anyhow::Result<Volume> {
    let volume = |p: &fs::Partition| Volume {
        partition: Some(p.number),
        offset: p.offset,
        len: p.size_bytes.min(layout.size_bytes.saturating_sub(p.offset)),
        name: volume_name(layout, Some(p.number)),
    };
    let supported: Vec<&fs::Partition> = layout
        .partitions
        .iter()
        .filter(|p| {
            p.filesystem.as_ref().is_some_and(|f| {
                matches!(
                    f.kind,
                    FsKind::Fat12 | FsKind::Fat16 | FsKind::Fat32 | FsKind::ExFat | FsKind::Ntfs
                )
            })
        })
        .collect();
    let names = |ps: &[&fs::Partition], join: &str| {
        ps.iter()
            .map(|p| volume_name(layout, Some(p.number)))
            .collect::<Vec<_>>()
            .join(join)
    };
    if let Some(n) = partition {
        let p = layout
            .partitions
            .iter()
            .find(|p| p.number == n)
            .ok_or_else(|| anyhow::anyhow!("partition {n} not found; `scan` lists the partitions"))?;
        if !supported.iter().any(|s| s.number == n) {
            // An easy number to get wrong: Disk Management does not show the Microsoft reserved partition
            // that Windows puts first on a GPT disk.
            let (found, online) = match &p.filesystem {
                Some(f) => (
                    f.kind.to_string(),
                    " (--online works through any mounted filesystem)",
                ),
                None => ("no recognized filesystem".to_owned(), ""),
            };
            let here = if supported.is_empty() {
                "and this disk holds none".to_owned()
            } else {
                format!("here {}", names(&supported, " or "))
            };
            anyhow::bail!(
                "partition {n} ({}) holds {found}; the free-space overwrite works on FAT, exFAT and NTFS \
                 volumes, {here}{online}. No changes were made.",
                p.type_name
            );
        }
        return Ok(volume(p));
    }
    if layout.whole_disk.is_some() {
        return Ok(Volume {
            partition: None,
            offset: 0,
            len: layout.size_bytes,
            name: volume_name(layout, None),
        });
    }
    match supported.as_slice() {
        [p] => Ok(volume(p)),
        [] => anyhow::bail!("no FAT, exFAT or NTFS volume found on this disk. No changes were made."),
        many => anyhow::bail!(
            "this disk holds {} FAT, exFAT or NTFS volumes ({}); choose one with --partition N",
            many.len(),
            names(many, ", ")
        ),
    }
}

/// `free-space`: the read-only benchmark, scan and analysis, the plan of every tier, the typed
/// confirmation (the image's file name), then the run with progress, the check afterwards and the
/// report. Ctrl+C stops after the write in progress and still writes the report. Image files only in
/// this version. Returns the exit code: 0 after a dry run, or when the plan was written (or the budget
/// ended the run) and the check passed; 1 when the run was not confirmed, stopped early or the check
/// failed.
fn free_space(
    cli: &Cli,
    disk: Option<u32>,
    o: &FreeOptions,
    input: &mut dyn BufRead,
    stop: &AtomicBool,
) -> anyhow::Result<i32> {
    let mut target = select_target(cli, disk)?;
    if let Target::Physical(d) = &target {
        if d.is_system && o.partition.is_none() {
            anyhow::bail!(
                "disk {} holds the running operating system: name one of its data partitions with \
                 --partition (the system's own volume and its boot, reserved and recovery partitions are \
                 refused), or work through the filesystem with --online. No changes were made.",
                d.number
            );
        }
    }
    if !cli.json {
        print_identity(&target);
    }
    check_drive(&target, cli.json)?;
    if !cli.json {
        println!(
            "Read-only benchmark, about five seconds, then a read-only scan and analysis; nothing is \
             written before the confirmation."
        );
    }
    let bench = measure(cli, &target)?;
    let layout = target.scan()?;
    let volume = choose_volume(&layout, o.partition)?;
    if let Target::Physical(d) = &target {
        let why = if !d.is_system {
            None
        } else if let Some(p) = layout
            .partitions
            .iter()
            .find(|p| Some(p.number) == volume.partition)
        {
            freespace::system_disk_refusal(p)
                .map(str::to_owned)
                .or_else(|| devices::system_volume_refusal(d, volume.offset, volume.len))
        } else {
            Some("the whole disk".to_owned())
        };
        if let Some(why) = why {
            anyhow::bail!(
                "refused: {} of disk {} is {why}; on the disk of the running operating system only data \
                 partitions are overwritten offline. No changes were made.",
                volume.name,
                d.number
            );
        }
    }
    // A mounted volume is read for the preview only: its state problems are warnings here and are
    // checked again once the volume is locked.
    let preview = match &mut target {
        Target::Image(image) => freespace::preview(
            &Slice::new(image, volume.offset, volume.len)?,
            &bench,
            o.ntfs_records,
        )?,
        Target::Physical(d) => {
            let mut device = bench::open_physical(d.number)?;
            freespace::preview(
                &Slice::new(device.as_mut(), volume.offset, volume.len)?,
                &bench,
                o.ntfs_records,
            )?
        }
    };
    let plan = freespace::plan(&preview.analysis, &bench, o.tier, o.ntfs_records);
    let mut report = Report::new(
        if o.dry_run {
            RunKind::Plan
        } else {
            RunKind::FreeSpace
        },
        target.disk(),
    );
    report.set_bench(&bench);
    report.set_scan(&layout);
    if !cli.json {
        print_bench(&bench);
        print_partitions(&layout);
        print_free_preview(&volume, &preview, &plan, o.list_deleted);
    }
    if o.dry_run {
        if cli.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&free_preview_json(&volume, &preview, &plan))?
            );
        } else {
            println!("Dry run: nothing was written.");
        }
        report.tier = Some(o.tier);
        report.label = plan.label.clone();
        report.notes.push(format!(
            "Volume {}: {} free, {} records of deleted files found.",
            preview.analysis.identity,
            human_size(preview.analysis.map.free_bytes()),
            preview.analysis.records
        ));
        report.notes.extend(plan.notes.iter().cloned());
        report.warnings.extend(preview.analysis.warnings.iter().cloned());
        write_report(cli, report)?;
        return Ok(0);
    }
    // With assumed speeds the run does what the assumed disk would: no write calibration.
    let assumed = cli.assume_throughput.is_some() || cli.assume_iops.is_some();
    if !cli.json && !assumed {
        println!(
            "After the confirmation, a write calibration of up to {} s (zeros over the largest free parts of \
             deleted files, then the largest free extents, counted in the budget and in the coverage) measures \
             the write speed, and the plan is timed again with it.",
            write::calibration_window(o.tier.budget()).as_secs()
        );
    }
    let free = human_size(preview.analysis.map.free_bytes());
    let (token, prompt) = match &target {
        Target::Image(image) => {
            let path = image.path();
            let name = path.file_name().map_or_else(
                || path.display().to_string(),
                |n| n.to_string_lossy().into_owned(),
            );
            let prompt = format!(
                "This overwrites the free space of {} in {} ({free} free) as planned above; the files on it \
                 are kept. Type the file name {name} to confirm, or anything else to cancel:",
                volume.name,
                path.display()
            );
            (name, prompt)
        }
        Target::Physical(d) => {
            let token = confirmation_token(d);
            let prompt = format!(
                "This overwrites the free space of {} on disk {}: {}, serial {}, {} ({free} free) as planned \
                 above; the files on it are kept, and the volume is taken out of use for the run. Type \
                 {token} to confirm, or anything else to cancel:",
                volume.name,
                d.number,
                d.model,
                if d.serial.is_empty() { "(none)" } else { &d.serial },
                human_size(d.size_bytes)
            );
            (token, prompt)
        }
    };
    eprintln!("{}", sp_core::CONFIRM_NOTE);
    eprintln!("{prompt}");
    if !confirmed(&token, input)? {
        eprintln!("Cancelled: nothing was written.");
        return Ok(1);
    }
    arm_interrupt();
    let mut image_file: FileDisk;
    let mut slice: Slice<'_>;
    let mut locked: Box<dyn BlockDevice>;
    let physical = match &target {
        Target::Physical(d) => Some(d.number),
        Target::Image(_) => None,
    };
    let probe_capacity = o.probe_capacity
        || match &target {
            Target::Physical(d) => freespace::probes_by_default(d),
            Target::Image(_) => false,
        };
    let device: &mut dyn BlockDevice = match target {
        Target::Image(image) => {
            let path = image.path().to_path_buf();
            let size = image.size_bytes();
            drop(image);
            image_file = FileDisk::open_or_create(&path, size, IMAGE_SECTOR_BYTES)?;
            slice = Slice::new(&mut image_file, volume.offset, volume.len)?;
            &mut slice
        }
        Target::Physical(d) => {
            if cfg!(windows) {
                eprintln!("Locking and dismounting {} of disk {}.", volume.name, d.number);
            } else {
                eprintln!(
                    "Unmounting {} of disk {} and opening it exclusively.",
                    volume.name, d.number
                );
            }
            locked = devices::open_volume_for_writing(&d, volume.offset, volume.len, &layout.table)?;
            locked.as_mut()
        }
    };
    let request = freespace::Request {
        ntfs_records: o.ntfs_records,
        check_files: o.check_files,
        probe_capacity,
        // Planned as a slower disk, the run does what that disk would do in the budget.
        use_time_left: !assumed,
        write_calibration: !assumed,
        ..freespace::Request::new(o.tier)
    };
    if probe_capacity {
        eprintln!("Checking that the device keeps what is written high up (capacity probe).");
    }
    if o.check_files {
        let used = volume.len.saturating_sub(preview.analysis.map.free_bytes());
        eprintln!(
            "Reading every byte outside the free space for the file check: {}, about {} now and again \
             after the run, outside the time budget.",
            human_size(used),
            human_secs(used as f64 / bench.sequential_bytes_per_sec.max(1) as f64)
        );
    }
    let mut line = ProgressLine::default();
    let outcome = freespace::run(
        device,
        &bench,
        &request,
        Some(&preview.analysis.identity),
        &mut |p| {
            line.show(p);
            if stop.load(Ordering::SeqCst) {
                Control::Stop
            } else {
                Control::Continue
            }
        },
    )?;
    line.finish();
    if let Some(number) = physical {
        if cfg!(windows) {
            eprintln!(
                "The volume of disk {number} is unlocked; Windows mounts it again when it is next used."
            );
        } else {
            eprintln!("The partition of disk {number} stays unmounted; mount it again, or unplug and replug the stick.");
        }
    }
    outcome.record_in(&mut report, volume.partition);
    if cli.json {
        let out = serde_json::json!({
            "disk": report.disk,
            "volume": outcome.identity,
            "run": {
                "completed": outcome.completed(),
                "stop": outcome.stop.to_string(),
                "bytes_written": outcome.bytes_written,
                "elapsed_secs": outcome.elapsed_secs,
                "phases": outcome.phases,
                "free_space": report.free_space,
                "label": report.label,
            },
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        print_free_outcome(&outcome, &report.label);
    }
    write_report(cli, report)?;
    let passed = outcome.check.as_ref().map_or(true, |c| c.passed());
    Ok(match outcome.stop {
        write::Stop::Completed | write::Stop::Budget if passed => 0,
        _ => 1,
    })
}

/// The options of `free-space --online`.
struct OnlineOptions<'a> {
    tier: Tier,
    reserve: Option<&'a str>,
    dry_run: bool,
    trim: bool,
}

/// `free-space --online`: fill the free space of the mounted volume that holds `path` through its
/// filesystem with files of zeros and delete them again, after the typed confirmation of `path`.
fn free_space_online(
    cli: &Cli,
    path: &Path,
    o: &OnlineOptions<'_>,
    input: &mut dyn BufRead,
    stop: &AtomicBool,
) -> anyhow::Result<i32> {
    let (tier, reserve, dry_run) = (o.tier, o.reserve, o.dry_run);
    if cli.image.is_some() {
        anyhow::bail!(
            "--online works through a mounted volume; for an image file leave it out. No changes were made."
        );
    }
    if !path.is_dir() {
        anyhow::bail!(
            "{} is not a folder of a mounted volume. No changes were made.",
            path.display()
        );
    }
    let system = fill::is_system_volume(path);
    let filesystem = fill::filesystem(path);
    let ntfs = filesystem.as_deref().is_some_and(fill::is_ntfs);
    let reserve = match reserve {
        Some(text) => parse_size(text)?,
        None if system => fill::SYSTEM_RESERVE_BYTES,
        None => 0,
    };
    let free = fill::free_bytes(path)
        .map_err(|e| anyhow::anyhow!("the free space of {} cannot be read: {e}", path.display()))?;
    let fills = free.saturating_sub(reserve);
    let budget = match tier.budget() {
        Some(b) => format!("within {}", human_duration(b.as_secs())),
        None => "without a time limit".to_owned(),
    };
    if cli.json && dry_run {
        let out = serde_json::json!({
            "path": path.display().to_string(),
            "system_volume": system,
            "free_bytes": free,
            "reserve_bytes": reserve,
            "fill_bytes": fills,
            "tier": tier.to_string(),
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(0);
    }
    println!(
        "Volume of {}{}: {}, {} free.",
        path.display(),
        if system {
            " (the running system's volume)"
        } else {
            ""
        },
        filesystem.as_deref().unwrap_or("filesystem unknown"),
        human_size(free)
    );
    if ntfs {
        println!(
            "NTFS: small files of zeros first take over the free MFT records, where the names and small files \
             of deleted files are kept."
        );
    }
    println!(
        "Online free-space overwrite, {tier} tier ({budget}): files of zeros fill up to {} in a hidden \
         folder {}… there, leaving {} free, and are deleted again; the files on the volume are kept. The \
         filesystem chooses the places, and the names of deleted files in its records stay (the offline mode \
         removes them).",
        human_size(fills),
        fill::FOLDER_PREFIX,
        human_size(reserve)
    );
    if dry_run {
        return Ok(0);
    }
    let removed = fill::remove_leftovers(path)?;
    if removed > 0 {
        eprintln!(
            "Deleted {removed} fill folder{} that an interrupted run left in {}.",
            if removed == 1 { "" } else { "s" },
            path.display()
        );
    }
    let token = path.display().to_string();
    eprintln!("{}", sp_core::CONFIRM_NOTE);
    eprintln!("Type {token} to confirm, or anything else to cancel:");
    if !confirmed(&token, input)? {
        eprintln!("Cancelled: nothing was written.");
        return Ok(1);
    }
    arm_interrupt();
    let request = fill::FillRequest {
        reserve_bytes: reserve,
        takeover: ntfs,
        ..fill::FillRequest::new(tier.budget())
    };
    let mut shown = 0;
    let outcome = fill::fill(path, &request, &mut |p| {
        show_fill(p, &mut shown);
        if stop.load(Ordering::SeqCst) {
            Control::Stop
        } else {
            Control::Continue
        }
    })?;
    if shown > 0 {
        eprintln!();
    }
    let mut report = Report::new(RunKind::FreeSpace, disk_of_volume(path, system));
    report.tier = Some(tier);
    outcome.record_in(&mut report, system, reserve);
    if o.trim {
        eprintln!("Telling the drive that the free space holds nothing (TRIM).");
        match fill::trim(path) {
            Ok(Some(bytes)) => report.notes.push(format!(
                "TRIM: the filesystem reported {} of free space to the drive as unused.",
                human_size(bytes)
            )),
            Ok(None) => report.notes.push(
                "TRIM: the free space was reported to the drive as unused (the system's retrim).".to_owned(),
            ),
            Err(e) => report.warnings.push(format!("TRIM failed: {e}.")),
        }
    }
    if cli.json {
        let out = serde_json::json!({
            "disk": report.disk,
            "online": report.online,
            "summary": outcome.summary(),
            "label": report.label,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
    } else {
        println!("{}", outcome.summary());
        for line in report
            .notes
            .iter()
            .chain(&report.warnings)
            .filter(|n| n.starts_with("TRIM"))
        {
            println!("{line}");
        }
        println!("Label: {}", report.label);
    }
    write_report(cli, report)?;
    Ok(match outcome.stop {
        FillStop::Cancelled => 1,
        _ if outcome.remove_error.is_some() => 1,
        _ => 0,
    })
}

/// The progress of a fill on one line of stderr, rewritten in place; `width` is the longest line so far.
fn show_fill(p: &FillProgress, width: &mut usize) {
    let share = if p.target_bytes == 0 {
        100.0
    } else {
        p.bytes_written as f64 * 100.0 / p.target_bytes as f64
    };
    let time = match p.time_left_secs {
        Some(left) => format!("{} left", human_duration(left as u64)),
        None => format!("{} elapsed", human_duration(p.elapsed_secs as u64)),
    };
    let rate = if p.elapsed_secs > 0.0 {
        (p.bytes_written as f64 / p.elapsed_secs) as u64
    } else {
        0
    };
    let text = format!(
        "  filled {} of {} ({share:.1}%) in {} files, {}, {time}",
        human_size(p.bytes_written),
        human_size(p.target_bytes),
        p.files,
        human_rate(rate)
    );
    *width = (*width).max(text.len());
    eprint!("\r{text:<w$}", w = *width);
    let _ = io::stderr().flush();
}

/// The disk that holds the mounted volume of `path`, for the report; a record of the volume itself when
/// the disks cannot be listed or none holds it.
fn disk_of_volume(path: &Path, system: bool) -> Disk {
    let full = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let text = full.display().to_string();
    // Windows lists drive letters ("E:"), Linux mount points; the longest that holds the path wins.
    let holds = |volume: &str| {
        let volume = volume.trim_end_matches(['\\', '/']);
        let text = text.trim_start_matches(r"\\?\");
        if cfg!(windows) {
            text.len() >= volume.len() && text[..volume.len()].eq_ignore_ascii_case(volume)
        } else {
            text == volume || text.starts_with(&format!("{volume}/")) || volume.is_empty()
        }
    };
    let found = devices::list().ok().and_then(|disks| {
        disks
            .into_iter()
            .filter_map(|d| {
                let best = d.volumes.iter().filter(|v| holds(v)).map(String::len).max()?;
                Some((best, d))
            })
            .max_by_key(|(len, _)| *len)
            .map(|(_, d)| d)
    });
    found.unwrap_or_else(|| Disk {
        number: 0,
        path: text.clone(),
        model: "Mounted volume".to_owned(),
        serial: String::new(),
        size_bytes: 0,
        bus: BusType::Other,
        media: MediaType::Unknown,
        removable: false,
        is_system: system,
        volumes: vec![text],
    })
}

/// A size such as 2G, 500M, 64K or 1048576 (bytes); the suffixes are binary.
fn parse_size(text: &str) -> anyhow::Result<u64> {
    let t = text.trim();
    let upper = t.to_ascii_uppercase();
    let digits = upper.trim_end_matches(['B', 'I']);
    let (number, shift) = match digits.chars().last() {
        Some('K') => (&digits[..digits.len() - 1], 10),
        Some('M') => (&digits[..digits.len() - 1], 20),
        Some('G') => (&digits[..digits.len() - 1], 30),
        Some('T') => (&digits[..digits.len() - 1], 40),
        _ => (digits, 0),
    };
    number
        .trim()
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(1 << shift))
        .ok_or_else(|| anyhow::anyhow!("{t} is not a size such as 500M or 2G"))
}

/// The analysis of a volume and the plan of every tier, as text.
fn print_free_preview(volume: &Volume, preview: &freespace::Preview, plan: &FreePlan, list_deleted: bool) {
    let a = &preview.analysis;
    println!("Volume: {} ({})", a.identity, volume.name);
    println!(
        "Free space: {} of {}",
        human_size(a.map.free_bytes()),
        human_size(a.identity.bytes)
    );
    println!(
        "Records of deleted files: {} found in {} sectors; deleted files whose first clusters are still \
         free: {}",
        a.records,
        a.scrubs.len(),
        plan.deleted_files
    );
    if !a.data_left.is_empty() {
        println!("Not reached by a free-space overwrite:");
        for d in &a.data_left {
            println!("  - {d}");
        }
    }
    print_warnings(&a.warnings);
    println!(
        "  {:<10} {:>12} {:>8} {:>12}",
        "Tier", "Free space", "Share", "Est. time"
    );
    for p in &preview.plans {
        println!(
            "  {:<10} {:>12} {:>7.1}% {:>12}",
            p.tier.to_string(),
            human_size(p.planned_free_bytes),
            p.coverage() * 100.0,
            human_secs(p.estimated_secs)
        );
    }
    let budget = plan.budget_secs.map_or("no limit".to_owned(), human_duration);
    println!("Tier {} (budget {budget}): {}", plan.tier, plan.label);
    for note in &plan.notes {
        println!("  - {note}");
    }
    if list_deleted {
        println!("Deleted files found (shown here only, never written to a report):");
        if a.deleted.is_empty() {
            println!("  none");
        }
        for d in &a.deleted {
            println!(
                "  {:<40} {:>10}  {}{}",
                truncate(&d.name, 40),
                human_size(d.size),
                if d.directory { "directory" } else { d.class.title() },
                if d.extents.is_empty() {
                    ", content in the record"
                } else {
                    ""
                }
            );
        }
    }
}

/// The analysis of a volume and the plan of every tier, as JSON (deleted files as counts only).
fn free_preview_json(volume: &Volume, preview: &freespace::Preview, plan: &FreePlan) -> serde_json::Value {
    let a = &preview.analysis;
    let tiers: Vec<serde_json::Value> = preview
        .plans
        .iter()
        .map(|p| {
            serde_json::json!({
                "tier": p.tier,
                "free_bytes_planned": p.planned_free_bytes,
                "coverage": p.coverage(),
                "estimated_secs": p.estimated_secs,
                "complete": p.complete,
            })
        })
        .collect();
    serde_json::json!({
        "volume": a.identity,
        "partition": volume.partition,
        "free_bytes": a.map.free_bytes(),
        "records_found": a.records,
        "deleted_files": plan.deleted_files,
        "data_left": a.data_left,
        "warnings": a.warnings,
        "tiers": tiers,
        "plan": { "tier": plan.tier, "label": plan.label, "notes": plan.notes },
        "dry_run": true,
    })
}

/// The result of a free-space run: how it ended, what each stage wrote, the summary, the check and the
/// label of the report.
fn print_free_outcome(outcome: &FreeOutcome, label: &str) {
    if let Some(c) = &outcome.plan.calibration {
        println!(
            "Write calibration: {} in {:.1} s, {} ({} over the whole window); the plan was timed with it: \
             about {:.0}% of the free space in {}.",
            human_size(c.bytes),
            c.elapsed_secs,
            human_rate(c.bytes_per_sec),
            human_rate(c.mean_bytes_per_sec),
            outcome.plan.coverage() * 100.0,
            human_secs(outcome.plan.estimated_secs)
        );
    }
    println!("Result: {}.", outcome.stop);
    println!("  {:<24} {:>10}  Status", "Stage", "Written");
    for r in &outcome.phases {
        println!(
            "  {:<24} {:>10}  {}",
            r.name,
            human_size(r.bytes_written),
            if r.completed { "completed" } else { "stopped early" }
        );
    }
    println!("{}", outcome.summary());
    if outcome.records_skipped > 0 {
        println!(
            "{} records of deleted files were left alone: their sectors changed after the analysis.",
            outcome.records_skipped
        );
    }
    if let Some(c) = &outcome.check {
        println!("{}", c.summary());
    }
    println!("Label: {label}");
}

/// From now on, Ctrl+C sets [`INTERRUPT`] instead of ending the process; installed once.
fn arm_interrupt() {
    static ARMED: Once = Once::new();
    ARMED.call_once(|| {
        let installed = ctrlc::set_handler(|| {
            if !INTERRUPT.swap(true, Ordering::SeqCst) {
                eprintln!(
                    "\nStopping after the current write; the disk is brought back online and the report \
                     is written."
                );
            }
        });
        if let Err(e) = installed {
            eprintln!("Ctrl+C cannot stop the run cleanly here ({e}); let it finish.");
        }
    });
}

/// What the user types to confirm the overwrite of a physical disk: its serial number, or `disk N` for a
/// device that reports none or shares it with another disk listed now (the slots of a card reader), and
/// when the disks cannot be listed again.
fn confirmation_token(disk: &Disk) -> String {
    match devices::list() {
        Ok(all) => devices::confirmation_token(disk, &all),
        Err(_) => format!("disk {}", disk.number),
    }
}

/// Read one line from `input` and compare it, trimmed, with `name`.
fn confirmed(name: &str, input: &mut dyn BufRead) -> io::Result<bool> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(line.trim() == name)
}

/// One line on stderr, rewritten in place, with the state of the run.
#[derive(Default)]
struct ProgressLine {
    width: usize,
    shown: bool,
}

impl ProgressLine {
    fn show(&mut self, p: &Progress) {
        let share = if p.planned_bytes == 0 {
            100.0
        } else {
            p.bytes_written as f64 * 100.0 / p.planned_bytes as f64
        };
        let time = match (p.resting_secs_left, p.time_left_secs) {
            (Some(rest), _) => format!(
                "pausing, {} of the pause left",
                human_duration(rest.ceil() as u64)
            ),
            (None, Some(left)) => format!("{} left", human_duration(left as u64)),
            (None, None) => format!("{} elapsed", human_duration(p.elapsed_secs as u64)),
        };
        let text = format!(
            "  {}/{} {:<20} {} of {} ({share:.1}%), {}, {time}",
            p.phase_number,
            p.phase_count,
            p.phase,
            human_size(p.bytes_written),
            human_size(p.planned_bytes),
            human_rate(p.bytes_per_sec)
        );
        self.width = self.width.max(text.len());
        eprint!("\r{text:<width$}", width = self.width);
        let _ = io::stderr().flush();
        self.shown = true;
    }

    fn finish(&self) {
        if self.shown {
            eprintln!();
        }
    }
}

/// The result of a run: how it ended, what each phase wrote, the summary and the label of the report.
fn print_outcome(outcome: &Outcome, label: &str, disk_bytes: u64) {
    println!("Result: {}.", outcome.stop);
    println!("  {:<24} {:>10}  Status", "Phase", "Written");
    for r in &outcome.phases {
        println!(
            "  {:<24} {:>10}  {}",
            r.name,
            human_size(r.bytes_written),
            if r.completed { "completed" } else { "stopped early" }
        );
    }
    println!("{}", outcome.summary(disk_bytes));
    if let Some(rests) = outcome.rest_summary() {
        println!("{rests}");
    }
    if let Some(v) = &outcome.verification {
        println!("{}", v.summary());
    }
    println!("Label: {label}");
}

/// Resolve the target of `bench`, `plan` and `wipe`: the image when `--image` is given (its only disk
/// number is 0), otherwise the physical disk `number`.
fn select_target(cli: &Cli, number: Option<u32>) -> anyhow::Result<Target> {
    match (&cli.image, number) {
        (Some(path), None | Some(0)) => Ok(Target::Image(open_image(path, cli.image_size)?)),
        (Some(_), Some(n)) => {
            anyhow::bail!("with --image the only disk is the image itself, number 0 (got {n})")
        }
        (None, Some(n)) => find_disk(n).map(Target::Physical),
        (None, None) => anyhow::bail!(
            "disk number required: run `prioritywipe list` to see the disk numbers, or pass --image <path>"
        ),
    }
}

/// The file-type priority from --priority-ext; the built-in order alone when it is not given.
fn priority(cli: &Cli) -> anyhow::Result<Priority> {
    Ok(match &cli.priority_ext {
        Some(list) => Priority::parse(list)?,
        None => Priority::default(),
    })
}

/// The read-only benchmark of the target, with the throughput and IOPS replaced by --assume-throughput
/// and --assume-iops when they are given. Those options only apply to image files: a physical disk is
/// always planned from its own measurement.
fn measure(cli: &Cli, target: &Target) -> anyhow::Result<BenchResult> {
    let assumed = cli.assume_throughput.is_some() || cli.assume_iops.is_some();
    if assumed && matches!(target, Target::Physical(_)) {
        anyhow::bail!(
            "--assume-throughput and --assume-iops work with --image only; a physical disk is planned from \
             its own benchmark"
        );
    }
    let mut result = target.bench()?;
    if let Some(mib_s) = cli.assume_throughput {
        if !(mib_s.is_finite() && mib_s > 0.0) {
            anyhow::bail!("--assume-throughput must be a positive number of MiB/s (got {mib_s})");
        }
        let bps = ((mib_s * MIB as f64) as u64).max(1);
        result.sequential_bytes_per_sec = bps;
        result.sequential_start_bytes_per_sec = bps;
        result.sequential_middle_bytes_per_sec = bps;
        result.sequential_end_bytes_per_sec = bps;
    }
    if let Some(iops) = cli.assume_iops {
        if iops == 0 {
            anyhow::bail!("--assume-iops must be at least 1");
        }
        result.random_4k_iops = iops;
        // The assumed figure stands for every access, in order or not.
        result.ordered_4k_iops = 0;
    }
    if assumed && !cli.json {
        eprintln!(
            "Planning with assumed figures (--assume-throughput / --assume-iops), not the measured ones."
        );
    }
    Ok(result)
}

/// Finish `report` and, when `--report` was given, write it there: JSON, or text for a `.txt` path.
fn write_report(cli: &Cli, mut report: Report) -> anyhow::Result<()> {
    report.finish();
    if let Some(path) = &cli.report {
        let format = report.save(path)?;
        eprintln!("Report written to {} ({format}).", path.display());
    }
    Ok(())
}

/// Open the image read-only, creating it zero-filled with `size_mib` MiB first when it does not exist.
fn open_image(path: &Path, size_mib: u64) -> anyhow::Result<FileDisk> {
    if !path.exists() {
        let size = size_mib
            .checked_mul(1 << 20)
            .ok_or_else(|| anyhow::anyhow!("--image-size {size_mib} MiB is too large"))?;
        drop(FileDisk::open_or_create(path, size, IMAGE_SECTOR_BYTES)?);
        eprintln!("Created image {} ({size_mib} MiB, zero-filled).", path.display());
    }
    Ok(FileDisk::open(path, IMAGE_SECTOR_BYTES)?)
}

/// The image presented as the single virtual disk, number 0, of image mode.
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

fn find_disk(number: u32) -> anyhow::Result<Disk> {
    devices::list()?
        .into_iter()
        .find(|d| d.number == number)
        .ok_or_else(|| {
            anyhow::anyhow!("disk {number} not found; run `prioritywipe list` to see the disk numbers")
        })
}

/// Ask the drive of a physical target who it is, print the answer under the disk line unless `json`,
/// and refuse when it answers with another serial than the one Windows lists: Windows has then not
/// re-identified a drive swapped while the computer ran. Nothing is asked of an image.
fn check_drive(target: &Target, json: bool) -> anyhow::Result<()> {
    let Target::Physical(d) = target else {
        return Ok(());
    };
    let check = devices::check_drive_identity(d);
    if !json {
        println!("{}", check.line());
    }
    if let Some(refusal) = check.refusal(d.number) {
        anyhow::bail!("refused: {refusal}");
    }
    Ok(())
}

fn print_identity(target: &Target) {
    match target {
        Target::Physical(d) => {
            let system = if d.is_system { ", system disk" } else { "" };
            let volumes = if d.volumes.is_empty() {
                String::new()
            } else {
                format!(", volumes {}", d.volumes.join(" "))
            };
            println!(
                "Disk {}: {}, serial {}, {}, {} {}{system}{volumes}",
                d.number,
                d.model,
                if d.serial.is_empty() { "(none)" } else { &d.serial },
                human_size(d.size_bytes),
                d.bus,
                d.media
            );
        }
        Target::Image(image) => println!(
            "Image {}: {}, {} B sectors, virtual disk opened read-only",
            image.path().display(),
            human_size(image.size_bytes()),
            image.sector_bytes()
        ),
    }
}

fn print_bench(b: &BenchResult) {
    println!(
        "Sequential read: start {}, middle {}, end {}; pass estimate {}",
        human_rate(b.sequential_start_bytes_per_sec),
        human_rate(b.sequential_middle_bytes_per_sec),
        human_rate(b.sequential_end_bytes_per_sec),
        human_rate(b.sequential_bytes_per_sec)
    );
    if b.ordered_4k_iops > 0 {
        println!(
            "Random 4 KiB read: {} IOPS; in ascending order: {} IOPS",
            b.random_4k_iops, b.ordered_4k_iops
        );
    } else {
        println!("Random 4 KiB read: {} IOPS", b.random_4k_iops);
    }
    println!(
        "Read {} in {:.1} s (sector size {} B).",
        human_size(b.bytes_read),
        b.elapsed_secs,
        b.sector_bytes
    );
}

fn print_plan(p: &Plan, list_items: bool) {
    let budget = p.budget_secs.map_or("no limit".to_owned(), human_duration);
    println!("Tier {} (budget {budget}): {}", p.tier, p.label);
    println!("Work list (from the read-only benchmark and scan; nothing was written):");
    println!(
        "  {:<24} {:>7} {:>10} {:>12}  Status",
        "Phase", "Items", "Bytes", "Est. time"
    );
    for ph in &p.phases {
        let name = format!("{} {}", ph.phase.number(), ph.phase);
        println!(
            "  {name:<24} {:>7} {:>10} {:>12}  {}",
            ph.items.len(),
            human_size(ph.bytes),
            human_secs(ph.estimated_secs),
            if ph.complete { "complete" } else { "partial" }
        );
    }
    println!(
        "  {:<24} {:>7} {:>10} {:>12}  {:.1}% of the disk",
        "total",
        p.items,
        human_size(p.planned_bytes),
        human_secs(p.estimated_secs),
        p.coverage * 100.0
    );
    if !p.more.is_empty() {
        println!("Then, when the plan is done before the deadline, until the deadline:");
        for ph in &p.more {
            let name = format!("{} {}", ph.phase.number(), ph.phase);
            println!(
                "  {name:<24} {:>7} {:>10} {:>12}  as time allows",
                ph.items.len(),
                human_size(ph.bytes),
                human_secs(ph.estimated_secs),
            );
        }
    }
    println!(
        "Complete erase (Full tier, one full pass over the disk): about {}.",
        human_duration(p.full_pass_secs)
    );
    if !p.file_classes.is_empty() {
        let first = if p.custom_extensions.is_empty() {
            String::new()
        } else {
            format!(
                "; your extensions first: {}",
                Priority {
                    custom: p.custom_extensions.clone()
                }
                .display()
            )
        };
        println!("File heads by type, in the order they are overwritten{first}:");
        for c in &p.file_classes {
            println!(
                "  {:<18} {:>9} files  {}",
                c.class.title(),
                c.files,
                c.depth_text()
            );
        }
    }
    for note in &p.notes {
        println!("  - {note}");
    }
    if list_items {
        println!("{:>14} {:>12}  {:<20} Structures", "Offset", "Length", "Phase");
        for (phase, item) in p.work() {
            println!("{:>14} {:>12}  {phase:<20} {}", item.offset, item.len, item.what);
        }
        for (phase, item) in p.more_work() {
            println!("{:>14} {:>12}  {phase:<20} {}", item.offset, item.len, item.what);
        }
    }
}

fn print_layout(l: &Layout, list_regions: bool, list_files: bool) {
    print_partitions(l);
    print_structures(l, list_regions);
    print_files(l, list_files);
    print_warnings(&l.warnings);
}

/// The partition table line and the partitions with their filesystems.
fn print_partitions(l: &Layout) {
    match (l.scheme, &l.whole_disk) {
        (Scheme::None, Some(fs)) => println!(
            "Partition table: none; the whole disk holds one {} volume{}",
            fs.kind,
            if fs.label.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", fs.label)
            }
        ),
        (Scheme::None, None) => println!("Partition table: none recognized"),
        (scheme, _) => println!(
            "Partition table: {scheme}, disk ID {}, {} partition{}",
            l.disk_id,
            l.partitions.len(),
            if l.partitions.len() == 1 { "" } else { "s" }
        ),
    }
    if !l.partitions.is_empty() {
        println!(
            "{:<4} {:>10} {:>10} {:<20} {:<24} Filesystem",
            "#", "Start", "Size", "Type", "Name"
        );
        for p in &l.partitions {
            let filesystem = match &p.filesystem {
                Some(fs) => {
                    let label = if fs.label.is_empty() {
                        String::new()
                    } else {
                        format!(" \"{}\"", fs.label)
                    };
                    let unit = if fs.block_bytes == 0 {
                        String::new()
                    } else {
                        format!(", {} B units", fs.block_bytes)
                    };
                    format!("{}{label}{unit}", fs.kind)
                }
                None => "(not recognized)".to_owned(),
            };
            println!(
                "{:<4} {:>10} {:>10} {:<20} {:<24} {filesystem}",
                p.number,
                human_size(p.offset),
                human_size(p.size_bytes),
                truncate(&p.type_name, 20),
                truncate(&p.name, 24)
            );
        }
    }
}

/// The located regions per volume and, when asked, every region.
fn print_structures(l: &Layout, list_regions: bool) {
    println!("Structures overwritten first (read-only scan; nothing was written):");
    let mut groups: BTreeMap<Option<u32>, (usize, u64)> = BTreeMap::new();
    for r in &l.regions {
        let e = groups.entry(r.partition).or_default();
        e.0 += 1;
        e.1 += r.len;
    }
    for (partition, (count, bytes)) in &groups {
        let what = volume_name(l, *partition);
        println!("  {what:<28} {count:>5} regions {:>10}", human_size(*bytes));
    }
    let share = if l.size_bytes == 0 {
        0.0
    } else {
        l.metadata_bytes as f64 * 100.0 / l.size_bytes as f64
    };
    println!(
        "  {:<28} {:>5} extents {:>10} ({share:.3}% of the disk)",
        "total, coalesced",
        l.extents.len(),
        human_size(l.metadata_bytes)
    );
    if list_regions && !l.regions.is_empty() {
        println!(
            "{:>14} {:>12}  {:<16} {:<10} Structure",
            "Offset", "Length", "Phase", "Partition"
        );
        for r in &l.regions {
            let phase = match r.phase {
                fs::Phase::PartitionTable => "partition table",
                fs::Phase::Metadata => "metadata",
            };
            let partition = r.partition.map_or("-".to_owned(), |n| n.to_string());
            println!("{:>14} {:>12}  {phase:<16} {partition:<10} {r}", r.offset, r.len);
        }
    }
}

/// Name of a volume in the summaries: the whole-disk filesystem, the partition tables, or partition `n`
/// with its filesystem.
fn volume_name(l: &Layout, partition: Option<u32>) -> String {
    match partition {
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
    }
}

/// Every located file with its path, size and type, per volume and sorted by path (`scan --names`).
fn print_names(l: &Layout) {
    print!("{}", names_text(l));
}

/// The text of [`print_names`].
fn names_text(l: &Layout) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(
        s,
        "Files (read from the filesystem; shown here only, never written to a report):"
    );
    if l.file_heads.is_empty() {
        let _ = writeln!(s, "  none located");
        return s;
    }
    let mut groups: BTreeMap<Option<u32>, Vec<&fs::FileHead>> = BTreeMap::new();
    for h in &l.file_heads {
        groups.entry(h.partition).or_default().push(h);
    }
    for (partition, mut heads) in groups {
        heads.sort_by(|a, b| a.path.cmp(&b.path).then(a.offset.cmp(&b.offset)));
        let _ = writeln!(s, "{} ({} files):", volume_name(l, partition), heads.len());
        for h in heads {
            let path = if h.path.is_empty() {
                "(name not read)"
            } else {
                h.path.as_str()
            };
            let _ = writeln!(s, "  {:>10}  {:<14} {path}", human_size(h.size), h.class.title());
        }
    }
    s
}

/// The located file heads per volume and, when asked, every file head.
fn print_files(l: &Layout, list_files: bool) {
    println!("File heads (the first extent of every file whose content lies outside the metadata):");
    if l.file_heads.is_empty() && l.resident_files == 0 {
        println!("  none located");
        return;
    }
    let mut groups: BTreeMap<Option<u32>, (usize, u64)> = BTreeMap::new();
    for h in &l.file_heads {
        let e = groups.entry(h.partition).or_default();
        e.0 += 1;
        e.1 += h.size;
    }
    for (partition, (count, bytes)) in &groups {
        println!(
            "  {:<28} {count:>7} files {:>10} of content",
            volume_name(l, *partition),
            human_size(*bytes)
        );
    }
    println!(
        "  {:<28} {:>7} files {:>10} of content; {} small file{} inside the metadata",
        "total",
        l.file_heads.len(),
        human_size(l.file_bytes),
        l.resident_files,
        if l.resident_files == 1 { "" } else { "s" }
    );
    let mut by_class: BTreeMap<FileClass, (usize, u64)> = BTreeMap::new();
    for h in &l.file_heads {
        let e = by_class.entry(h.class).or_default();
        e.0 += 1;
        e.1 += h.size;
    }
    if !by_class.is_empty() {
        println!("By type (from the extension, or the signature at the start of the content):");
        for (class, (count, bytes)) in &by_class {
            println!(
                "  {:<28} {count:>7} files {:>10} of content",
                class.title(),
                human_size(*bytes)
            );
        }
    }
    if list_files && !l.file_heads.is_empty() {
        println!(
            "{:>14} {:>12} {:>14}  {:<9} {:<8} Type",
            "Offset", "Length", "File size", "Partition", "Ext"
        );
        for h in &l.file_heads {
            let partition = h.partition.map_or("-".to_owned(), |n| n.to_string());
            println!(
                "{:>14} {:>12} {:>14}  {partition:<9} {:<8} {}",
                h.offset,
                h.len,
                h.size,
                h.ext,
                h.class.title()
            );
        }
    }
}

fn print_warnings(warnings: &[String]) {
    if warnings.is_empty() {
        return;
    }
    println!("Warnings:");
    for w in warnings {
        println!("  - {w}");
    }
}

fn print_table(disks: &[Disk]) {
    if disks.is_empty() {
        println!("No physical disks found (on Windows, run as administrator to see all disks).");
        return;
    }
    let header = ["#", "Model", "Serial", "Size", "Bus", "Type", "System", "Volumes"];
    print_row(header);
    for d in disks {
        let number = d.number.to_string();
        let model = truncate(&d.model, 34);
        let serial = truncate(&d.serial, 22);
        let size = human_size(d.size_bytes);
        let bus = d.bus.to_string();
        let media = d.media.to_string();
        let system = if d.is_system { "yes" } else { "" };
        let volumes = d.volumes.join(" ");
        print_row([&number, &model, &serial, &size, &bus, &media, system, &volumes]);
    }
}

fn print_row(c: [&str; 8]) {
    println!(
        "{:<4} {:<34} {:<22} {:>10} {:<6} {:<5} {:<7} {}",
        c[0], c[1], c[2], c[3], c[4], c[5], c[6], c[7]
    );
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
    use sp_core::identity::TablePrint;

    #[test]
    fn version_states_the_licence_and_no_warranty() {
        let err = Cli::try_parse_from(["prioritywipe", "--version"])
            .err()
            .expect("--version ends parsing");
        assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion);
        let text = err.to_string();
        assert!(
            text.starts_with(&format!("prioritywipe {}\n", sp_core::VERSION)),
            "{text}"
        );
        assert!(text.contains("GNU GPL version 3 or later"), "{text}");
        assert!(
            text.contains("There is NO WARRANTY, to the extent permitted by law."),
            "{text}"
        );
        // -V stays one line.
        let short = Cli::try_parse_from(["prioritywipe", "-V"])
            .err()
            .expect("-V")
            .to_string();
        assert_eq!(short.trim_end(), format!("prioritywipe {}", sp_core::VERSION));
    }

    #[test]
    fn image_option_makes_the_disk_number_optional() {
        let cli = Cli::try_parse_from(["prioritywipe", "--image", "x.img", "bench"]).expect("parses");
        assert_eq!(cli.image.as_deref(), Some(Path::new("x.img")));
        assert_eq!(cli.image_size, 256);
        assert!(matches!(cli.command, Command::Bench { disk: None }));

        let cli = Cli::try_parse_from([
            "prioritywipe",
            "plan",
            "2",
            "--tier",
            "full",
            "--image-size",
            "64",
        ])
        .expect("parses");
        assert!(cli.image.is_none());
        assert_eq!(cli.image_size, 64);
        assert!(matches!(
            cli.command,
            Command::Plan {
                disk: Some(2),
                tier: Tier::Full,
                dry_run: false,
                items: false
            }
        ));

        let cli = Cli::try_parse_from(["prioritywipe", "plan", "1", "--items"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::Plan {
                disk: Some(1),
                tier: Tier::Quick,
                dry_run: false,
                items: true
            }
        ));

        let cli = Cli::try_parse_from(["prioritywipe", "--json", "scan", "1", "--regions"]).expect("parses");
        assert!(cli.json);
        assert!(cli.report.is_none());
        assert!(matches!(
            cli.command,
            Command::Scan {
                disk: Some(1),
                regions: true,
                files: false,
                names: false
            }
        ));

        let cli = Cli::try_parse_from(["prioritywipe", "scan", "1", "--report", "run.txt"]).expect("parses");
        assert_eq!(cli.report.as_deref(), Some(Path::new("run.txt")));
        assert!(matches!(
            cli.command,
            Command::Scan {
                disk: Some(1),
                regions: false,
                files: false,
                names: false
            }
        ));

        let cli = Cli::try_parse_from(["prioritywipe", "scan", "--files", "2"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::Scan {
                disk: Some(2),
                regions: false,
                files: true,
                names: false
            }
        ));

        let cli = Cli::try_parse_from(["prioritywipe", "scan", "12", "--names"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::Scan {
                disk: Some(12),
                names: true,
                ..
            }
        ));

        let cli = Cli::try_parse_from(["prioritywipe", "bench"]).expect("parses");
        let err = select_target(&cli, None).expect_err("no disk and no image");
        assert!(err.to_string().starts_with("disk number required"), "{err}");
        let cli = Cli::try_parse_from(["prioritywipe", "--image", "x.img", "bench", "3"]).expect("parses");
        let err = select_target(&cli, Some(3)).expect_err("only disk 0 exists in image mode");
        assert!(err.to_string().contains("number 0"), "{err}");
    }

    #[test]
    fn wipe_parses_its_options() {
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--image",
            "x.img",
            "wipe",
            "--tier",
            "full",
            "--dry-run",
        ])
        .expect("parses");
        assert!(matches!(
            cli.command,
            Command::Wipe {
                disk: None,
                tier: Tier::Full,
                dry_run: true,
                rest_every: None,
                rest_for: None,
            }
        ));
        let cli = Cli::try_parse_from(["prioritywipe", "wipe", "2"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::Wipe {
                disk: Some(2),
                tier: Tier::Quick,
                dry_run: false,
                ..
            }
        ));
    }

    #[test]
    fn confirmation_requires_the_file_name() {
        use std::io::Cursor;
        assert!(confirmed("test.img", &mut Cursor::new("test.img\n")).expect("read"));
        assert!(confirmed("test.img", &mut Cursor::new("  test.img \r\n")).expect("read"));
        assert!(!confirmed("test.img", &mut Cursor::new("TEST.IMG\n")).expect("read"));
        assert!(!confirmed("test.img", &mut Cursor::new("yes\n")).expect("read"));
        assert!(!confirmed("test.img", &mut Cursor::new("")).expect("read"));
    }

    #[test]
    fn firmware_commands_refuse_images_and_parse() {
        let cli = Cli::try_parse_from(["prioritywipe", "--image", "x.img", "firmware", "1"]).expect("parses");
        let err = firmware_target(&cli, 1).expect_err("images have no firmware");
        assert!(
            err.to_string().starts_with("image files have no firmware"),
            "{err}"
        );
        let cli = Cli::try_parse_from(["prioritywipe", "sanitize", "2", "--dry-run", "--timeout-min", "5"])
            .expect("parses");
        assert!(matches!(
            cli.command,
            Command::Sanitize {
                disk: 2,
                dry_run: true,
                timeout_min: 5
            }
        ));
    }

    #[cfg(windows)]
    #[test]
    fn sanitize_never_reaches_the_system_disk() {
        // The system disk by its flag, not by number: Windows renumbers the disks when drives come and go
        // (here it moved from 0 to 5). With no list, a number that does not exist.
        let system = devices::list()
            .ok()
            .and_then(|disks| disks.into_iter().find(|d| d.is_system))
            .map_or(u32::MAX, |d| d.number);
        let cli = Cli::try_parse_from(["prioritywipe", "sanitize", "0"]).expect("parses");
        let err = sanitize(&cli, system, false, 1, &mut io::Cursor::new("")).expect_err("refused");
        let text = err.to_string();
        assert!(
            text.contains("running operating system") || text.contains("not found"),
            "{text}"
        );
    }

    #[test]
    fn assumed_figures_replace_the_benchmark_of_images_only() {
        let path = std::env::temp_dir().join(format!("prioritywipe-cli-{}-assume.img", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--json",
            "--image",
            path.to_str().expect("utf-8 temp path"),
            "--image-size",
            "4",
            "--assume-throughput",
            "0.5",
            "--assume-iops",
            "120",
            "bench",
        ])
        .expect("parses");
        let target = select_target(&cli, None).expect("image");
        let result = measure(&cli, &target).expect("bench");
        assert_eq!(result.sequential_bytes_per_sec, MIB / 2);
        assert_eq!(result.sequential_end_bytes_per_sec, MIB / 2);
        assert_eq!(result.random_4k_iops, 120);
        drop(target);
        let _ = std::fs::remove_file(&path);

        let disk = Disk {
            number: 7,
            path: "disk7".into(),
            model: "Example".into(),
            serial: "S1".into(),
            size_bytes: 1000,
            bus: BusType::Usb,
            media: MediaType::Hdd,
            removable: false,
            is_system: false,
            volumes: Vec::new(),
        };
        let cli = Cli::try_parse_from(["prioritywipe", "--assume-iops", "100", "plan", "7"]).expect("parses");
        let err = measure(&cli, &Target::Physical(disk)).expect_err("physical disks are measured");
        assert!(err.to_string().contains("--image only"), "{err}");
    }

    #[test]
    fn custom_tiers_and_priority_extensions_parse() {
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--image",
            "x.img",
            "--priority-ext",
            "*.PST, kdbx",
            "plan",
            "--tier",
            "45",
        ])
        .expect("parses");
        assert!(matches!(
            cli.command,
            Command::Plan {
                tier: Tier::Custom(45),
                ..
            }
        ));
        assert_eq!(priority(&cli).expect("valid").custom, ["pst", "kdbx"]);
        let cli = Cli::try_parse_from(["prioritywipe", "wipe", "1", "--tier", "custom:90"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::Wipe {
                tier: Tier::Custom(90),
                ..
            }
        ));
        assert!(priority(&cli).expect("default").custom.is_empty());
        assert!(Cli::try_parse_from(["prioritywipe", "plan", "1", "--tier", "0"]).is_err());
        let cli =
            Cli::try_parse_from(["prioritywipe", "--priority-ext", "a/b", "plan", "1"]).expect("parses");
        assert!(priority(&cli).is_err());
    }

    #[test]
    fn free_space_names_the_partitions_it_works_on() {
        // What diskpart makes of `convert gpt` and two volumes: the Microsoft reserved partition comes first.
        let filesystem = |kind| fs::Filesystem {
            kind,
            label: String::new(),
            id: String::new(),
            block_bytes: 4096,
            size_bytes: 0,
        };
        let partition = |number: u32, type_name: &str, kind: Option<FsKind>| fs::Partition {
            number,
            offset: u64::from(number) << 20,
            size_bytes: 1 << 20,
            type_id: String::new(),
            type_name: type_name.into(),
            name: String::new(),
            logical: false,
            filesystem: kind.map(filesystem),
        };
        let mut layout = Layout {
            target: "disk 3".into(),
            size_bytes: 8 << 20,
            sector_bytes: 512,
            scheme: Scheme::Gpt,
            disk_id: String::new(),
            partitions: vec![
                partition(1, "Microsoft reserved", None),
                partition(2, "Basic data", Some(FsKind::Ntfs)),
                partition(3, "Basic data", Some(FsKind::Fat32)),
            ],
            whole_disk: None,
            regions: Vec::new(),
            extents: Vec::new(),
            metadata_bytes: 0,
            file_heads: Vec::new(),
            file_bytes: 0,
            resident_files: 0,
            warnings: Vec::new(),
            table: TablePrint::default(),
        };
        let err = choose_volume(&layout, Some(1))
            .expect_err("the reserved partition")
            .to_string();
        assert_eq!(
            err,
            "partition 1 (Microsoft reserved) holds no recognized filesystem; the free-space overwrite works on \
             FAT, exFAT and NTFS volumes, here partition 2 (NTFS) or partition 3 (FAT32). No changes were made."
        );
        let v = choose_volume(&layout, Some(2)).expect("the NTFS volume");
        assert_eq!((v.partition, v.offset, v.len), (Some(2), 2 << 20, 1 << 20));
        let err = choose_volume(&layout, None).expect_err("two volumes").to_string();
        assert!(
            err.contains("partition 2 (NTFS), partition 3 (FAT32)); choose one"),
            "{err}"
        );

        layout.partitions = vec![partition(1, "Linux filesystem", Some(FsKind::Ext4))];
        let err = choose_volume(&layout, Some(1)).expect_err("ext4").to_string();
        assert!(err.contains("holds ext4;"), "{err}");
        assert!(err.contains("this disk holds none (--online works"), "{err}");

        // `scan --names`: per volume, sorted by path, with the files whose name was not read marked.
        layout.partitions = vec![
            partition(1, "Apple HFS", Some(FsKind::HfsPlus)),
            partition(2, "Linux filesystem", Some(FsKind::Xfs)),
        ];
        let head = |partition: u32, offset: u64, size: u64, path: &str| fs::FileHead {
            offset,
            len: 4096,
            size,
            partition: Some(partition),
            class: FileClass::Documents,
            path: path.into(),
            ..fs::FileHead::default()
        };
        layout.file_heads = vec![
            head(1, 4096, 2_500_000, "/Users/alex/notes.txt"),
            head(1, 8192, 700, "/Documents/2025.pdf"),
            head(2, 12_288, 100, ""),
        ];
        let text = names_text(&layout);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6, "{text}");
        assert!(lines[0].starts_with("Files (read from the filesystem; shown here only"));
        assert_eq!(lines[1], "partition 1 (HFS+) (2 files):");
        assert!(lines[2].ends_with(" /Documents/2025.pdf"), "{text}");
        assert!(
            lines[3].contains("2.5 MB") && lines[3].ends_with(" /Users/alex/notes.txt"),
            "{text}"
        );
        assert_eq!(lines[4], "partition 2 (XFS) (1 files):");
        assert!(lines[5].ends_with("(name not read)"), "{text}");
    }

    #[cfg(windows)]
    #[test]
    fn wipe_never_reaches_the_system_disk() {
        // Disk 0 holds Windows on this machine and on the CI runners. Where it is not listed, or cannot
        // be benchmarked without administrator rights, the command fails before any device is opened
        // for writing as well; an empty answer would cancel in any case.
        let cli = Cli::try_parse_from(["prioritywipe", "wipe", "0"]).expect("parses");
        let err = wipe(
            &cli,
            Some(0),
            Tier::Quick,
            None,
            false,
            &mut io::Cursor::new(""),
            &AtomicBool::new(false),
        )
        .expect_err("refused");
        let text = err.to_string();
        assert!(
            text.contains("running operating system")
                || text.contains("not found")
                || text.contains("administrator"),
            "{text}"
        );
    }

    /// A 4 MiB image file holding 0xA5 in every byte, deleted when dropped.
    struct TestImage(PathBuf);

    impl TestImage {
        fn new(tag: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("prioritywipe-cli-{}-{tag}.img", std::process::id()));
            let _ = std::fs::remove_file(&path);
            let mut image = FileDisk::open_or_create(&path, 4 * MIB, IMAGE_SECTOR_BYTES).expect("image");
            image
                .write_at(0, &vec![0xA5u8; (4 * MIB) as usize])
                .expect("fill");
            image.flush().expect("flush");
            Self(path)
        }

        fn arg(&self) -> String {
            self.0.display().to_string()
        }

        fn name(&self) -> String {
            self.0
                .file_name()
                .expect("file name")
                .to_string_lossy()
                .into_owned()
        }

        fn bytes(&self) -> Vec<u8> {
            std::fs::read(&self.0).expect("read the image")
        }
    }

    impl Drop for TestImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn wipe_dry_run_writes_nothing() {
        let image = TestImage::new("dry-run");
        let cli = Cli::try_parse_from(["prioritywipe", "--image", &image.arg(), "wipe", "--dry-run"])
            .expect("parses");
        let answer = format!("{}\n", image.name());
        let code = wipe(
            &cli,
            None,
            Tier::Full,
            None,
            true,
            &mut io::Cursor::new(answer),
            &AtomicBool::new(false),
        )
        .expect("dry run");
        assert_eq!(code, 0);
        assert!(image.bytes().iter().all(|&b| b == 0xA5));
    }

    #[test]
    fn wipe_overwrites_the_image_only_after_the_typed_confirmation() {
        let image = TestImage::new("confirm");
        let cli = Cli::try_parse_from(["prioritywipe", "--image", &image.arg(), "wipe", "--tier", "full"])
            .expect("parses");
        let go = AtomicBool::new(false);
        let code = wipe(
            &cli,
            None,
            Tier::Full,
            None,
            false,
            &mut io::Cursor::new("no\n"),
            &go,
        )
        .expect("cancelled run");
        assert_eq!(code, 1);
        assert!(image.bytes().iter().all(|&b| b == 0xA5));
        let answer = format!("{}\n", image.name());
        let code = wipe(
            &cli,
            None,
            Tier::Full,
            None,
            false,
            &mut io::Cursor::new(answer),
            &go,
        )
        .expect("run");
        assert_eq!(code, 0);
        assert!(image.bytes().iter().all(|&b| b == 0));
    }

    #[test]
    fn pauses_are_for_the_full_tier_only() {
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "wipe",
            "3",
            "--tier",
            "full",
            "--rest-every",
            "120",
        ])
        .expect("parses");
        assert!(matches!(
            cli.command,
            Command::Wipe {
                rest_every: Some(120),
                rest_for: None,
                ..
            }
        ));
        assert!(Cli::try_parse_from(["prioritywipe", "wipe", "3", "--rest-for", "10"]).is_err());
        assert!(Cli::try_parse_from(["prioritywipe", "wipe", "3", "--rest-every", "0"]).is_err());
        let image = TestImage::new("rest-quick");
        let cli = Cli::try_parse_from(["prioritywipe", "--image", &image.arg(), "wipe"]).expect("parses");
        let rest = write::Rest {
            every: Duration::from_secs(3600),
            pause: Duration::from_secs(900),
        };
        let answer = format!(
            "{}
",
            image.name()
        );
        let err = wipe(
            &cli,
            None,
            Tier::Quick,
            Some(rest),
            false,
            &mut io::Cursor::new(answer),
            &AtomicBool::new(false),
        )
        .expect_err("refused");
        assert!(
            err.to_string()
                .starts_with("refused: --rest-every is for the Full tier"),
            "{err}"
        );
        assert!(image.bytes().iter().all(|&b| b == 0xA5));
    }

    #[test]
    fn an_interrupted_run_stops_and_still_writes_the_report() {
        let image = TestImage::new("interrupt");
        let report = image.0.with_extension("report.json");
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--image",
            &image.arg(),
            "--report",
            &report.display().to_string(),
            "wipe",
            "--tier",
            "full",
        ])
        .expect("parses");
        // As if Ctrl+C came right after the confirmation: the first progress report stops the run.
        let interrupted = AtomicBool::new(true);
        let answer = format!("{}\n", image.name());
        let code = wipe(
            &cli,
            None,
            Tier::Full,
            None,
            false,
            &mut io::Cursor::new(answer),
            &interrupted,
        )
        .expect("run");
        assert_eq!(code, 1);
        assert!(image.bytes().contains(&0xA5), "the run did not stop");
        let saved = Report::load(&report).expect("report written");
        let _ = std::fs::remove_file(&report);
        assert_eq!(saved.label, write::INTERRUPTED_LABEL);
        assert!(saved.verification.is_none(), "no read-back after an interruption");
        assert!(
            saved.notes.iter().any(|n| n.contains("stopped on request")),
            "{:?}",
            saved.notes
        );
    }

    #[test]
    fn a_completed_run_is_read_back() {
        let image = TestImage::new("readback");
        let report = image.0.with_extension("report.json");
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--image",
            &image.arg(),
            "--report",
            &report.display().to_string(),
            "wipe",
            "--tier",
            "full",
        ])
        .expect("parses");
        let answer = format!("{}\n", image.name());
        let code = wipe(
            &cli,
            None,
            Tier::Full,
            None,
            false,
            &mut io::Cursor::new(answer),
            &AtomicBool::new(false),
        )
        .expect("run");
        assert_eq!(code, 0);
        let saved = Report::load(&report).expect("report written");
        let _ = std::fs::remove_file(&report);
        let v = saved.verification.expect("read back");
        assert_eq!(v.sectors, write::DEFAULT_VERIFY_SECTORS);
        assert!(v.passed(), "{v:?}");
    }

    /// Cluster `c` of the FAT16 volume of [`fat16_volume`].
    fn cluster(c: usize) -> usize {
        52_224 + (c - 2) * 1024
    }

    /// Replace the image with a FAT16 volume of 8 MiB with 1 KiB clusters, written by hand: the file
    /// A.TXT of 5000 bytes at clusters 10 to 14, the deleted D.OLD whose 3000 bytes still sit at clusters
    /// 60 to 62, and old bytes in the free clusters 100 to 199.
    fn fat16_volume(image: &TestImage) {
        let mut v = vec![0u8; 8 * MIB as usize];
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
        put(&mut v, 24, &63u16.to_le_bytes());
        put(&mut v, 26, &255u16.to_le_bytes());
        v[36] = 0x80;
        v[38] = 0x29;
        put(&mut v, 39, &0x1234_5678u32.to_le_bytes());
        put(&mut v, 43, b"CLITEST    ");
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
        put(&mut v, cluster(100), &vec![0x5Au8; 100 * 1024]);
        std::fs::write(&image.0, &v).expect("write the image");
    }

    fn free_options(dry_run: bool) -> FreeOptions {
        FreeOptions {
            partition: None,
            tier: Tier::Full,
            dry_run,
            list_deleted: true,
            check_files: true,
            ntfs_records: false,
            probe_capacity: true,
        }
    }

    #[test]
    fn free_space_parses_its_options() {
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--image",
            "x.img",
            "free-space",
            "--partition",
            "2",
            "--tier",
            "full",
            "--list-deleted",
            "--no-ntfs-records",
            "--probe-capacity",
        ])
        .expect("parses");
        assert!(matches!(
            cli.command,
            Command::FreeSpace {
                disk: None,
                partition: Some(2),
                tier: Tier::Full,
                dry_run: false,
                list_deleted: true,
                check_files: false,
                no_ntfs_records: true,
                probe_capacity: true,
                online: None,
                reserve: None,
                trim: false
            }
        ));
        // The NTFS patches are on unless left out.
        let cli =
            Cli::try_parse_from(["prioritywipe", "free-space", "3", "--partition", "2"]).expect("parses");
        assert!(matches!(
            cli.command,
            Command::FreeSpace {
                no_ntfs_records: false,
                ..
            }
        ));
    }

    #[test]
    fn online_free_space_parses_and_sizes_read_well() {
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "free-space",
            "--online",
            "E:\\",
            "--reserve",
            "500M",
            "--trim",
        ])
        .expect("parses");
        assert!(matches!(
            &cli.command,
            Command::FreeSpace { online: Some(p), reserve: Some(r), trim: true, .. }
                if p == Path::new("E:\\") && r == "500M"
        ));
        // A disk or the offline options do not go with --online, and --reserve and --trim need it.
        for args in [
            &["prioritywipe", "free-space", "2", "--online", "E:\\"][..],
            &[
                "prioritywipe",
                "free-space",
                "--online",
                "E:\\",
                "--partition",
                "1",
            ],
            &[
                "prioritywipe",
                "free-space",
                "--online",
                "E:\\",
                "--no-ntfs-records",
            ],
            &["prioritywipe", "free-space", "--reserve", "1G"],
            &["prioritywipe", "free-space", "2", "--partition", "1", "--trim"],
            &["prioritywipe", "free-space", "2", "--reserve", "1G"],
        ] {
            assert!(Cli::try_parse_from(args).is_err(), "{args:?}");
        }
        assert_eq!(parse_size("2G").expect("size"), 2 << 30);
        assert_eq!(parse_size("500m").expect("size"), 500 << 20);
        assert_eq!(parse_size(" 64KiB ").expect("size"), 64 << 10);
        assert_eq!(parse_size("4096").expect("size"), 4096);
        assert!(parse_size("lots").is_err() && parse_size("").is_err());
    }

    // The free space of a folder is queried on Windows and Linux only (`free_bytes`).
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn online_free_space_previews_without_writing_and_refuses_images() {
        let dir = std::env::temp_dir().join(format!("prioritywipe-online-cli-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("folder");
        let cli = Cli::try_parse_from(["prioritywipe", "free-space", "--online", "x", "--dry-run"])
            .expect("parses");
        let go = AtomicBool::new(false);
        let options = |dry_run, reserve| OnlineOptions {
            tier: Tier::Quick,
            reserve,
            dry_run,
            trim: false,
        };
        let code = free_space_online(
            &cli,
            &dir,
            &options(true, Some("1G")),
            &mut io::Cursor::new(""),
            &go,
        )
        .expect("preview");
        assert_eq!(code, 0);
        assert!(std::fs::read_dir(&dir).expect("folder").next().is_none());
        // Cancelled at the confirmation: nothing written either.
        let code = free_space_online(
            &cli,
            &dir,
            &options(false, Some("1G")),
            &mut io::Cursor::new("no\n"),
            &go,
        )
        .expect("cancelled");
        assert_eq!(code, 1);
        assert!(std::fs::read_dir(&dir).expect("folder").next().is_none());
        let image = Cli::try_parse_from(["prioritywipe", "--image", "x.img", "free-space", "--online", "x"])
            .expect("parses");
        let err = free_space_online(&image, &dir, &options(false, None), &mut io::Cursor::new(""), &go)
            .expect_err("refused");
        assert!(err.to_string().contains("No changes were made"));
        let missing = dir.join("missing");
        assert!(free_space_online(
            &cli,
            &missing,
            &options(true, None),
            &mut io::Cursor::new(""),
            &go
        )
        .is_err());
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn free_space_never_reaches_the_system_disk() {
        // Disk 0 holds Windows on this machine and on the CI runners and is refused; where it is not
        // listed, cannot be read without administrator rights or holds no supported volume (Docker's
        // read-only ISO in a Linux container), or on a system without disk access yet (macOS), the command
        // stops before anything is opened for writing, and an empty answer cancels in any case.
        let cli = Cli::try_parse_from(["prioritywipe", "free-space", "0"]).expect("parses");
        match free_space(
            &cli,
            Some(0),
            &free_options(false),
            &mut io::Cursor::new(""),
            &AtomicBool::new(false),
        ) {
            Ok(code) => assert_eq!(code, 1, "an empty answer must cancel"),
            Err(e) => {
                let text = e.to_string();
                assert!(
                    text.contains("running operating system")
                        || text.contains("not found")
                        || text.contains("administrator")
                        || text.contains("no FAT, exFAT or NTFS volume")
                        || text.contains("not implemented on this platform"),
                    "{text}"
                );
            }
        }
    }

    #[test]
    fn free_space_keeps_the_files_and_writes_only_after_the_typed_confirmation() {
        let image = TestImage::new("free-space");
        fat16_volume(&image);
        let report = image.0.with_extension("report.json");
        let cli = Cli::try_parse_from([
            "prioritywipe",
            "--image",
            &image.arg(),
            "--report",
            &report.display().to_string(),
            "free-space",
            "--tier",
            "full",
        ])
        .expect("parses");
        let go = AtomicBool::new(false);
        let original = image.bytes();
        // The dry run and a wrong answer write nothing.
        let code = free_space(&cli, None, &free_options(true), &mut io::Cursor::new(""), &go);
        assert_eq!(code.expect("dry run"), 0);
        let code = free_space(
            &cli,
            None,
            &free_options(false),
            &mut io::Cursor::new("no\n"),
            &go,
        );
        assert_eq!(code.expect("cancelled"), 1);
        assert!(image.bytes() == original, "written without the confirmation");
        let answer = format!("{}\n", image.name());
        let code = free_space(
            &cli,
            None,
            &free_options(false),
            &mut io::Cursor::new(answer),
            &go,
        );
        assert_eq!(code.expect("run"), 0);
        let after = image.bytes();
        assert!(
            after[cluster(10)..cluster(10) + 5000].iter().all(|&b| b == b'A'),
            "the file changed"
        );
        assert!(
            after[cluster(60)..cluster(200)].iter().all(|&b| b == 0),
            "free space left"
        );
        let root = 70 * 512;
        assert_eq!(after[root..root + 32], original[root..root + 32]);
        assert_eq!(after[root + 32], 0xE5);
        assert!(after[root + 33..root + 64].iter().all(|&b| b == 0));
        let saved = Report::load(&report).expect("report written");
        let _ = std::fs::remove_file(&report);
        assert_eq!(saved.run, RunKind::FreeSpace);
        assert!(
            saved.label.starts_with("Free-space overwrite, complete"),
            "{}",
            saved.label
        );
        let record = saved.free_space.expect("free-space record");
        assert_eq!((record.records_found, record.records_removed), (1, 1));
        let check = record.check.expect("checked");
        assert!(check.passed() && check.files_unchanged == Some(true), "{check:?}");
    }
}
