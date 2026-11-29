# 03 — Product proposal and specification: PriorityWipe (SupperPupper engine)

*Started from the plan of 2026-10-28 and extended during implementation. Context: an open-source media-sanitization utility for the owner's own drives (NIST SP 800-88 / IEEE 2883 category). Engine summary: docs/02; test results: docs/06 and docs/07.*

## Proposal (from the approved plan)

**Positioning:** "Wipe a drive before you sell it, in the time you have." Pick 5 / 20 / 60 minutes or Full; the tool
benchmarks the disk, shows exactly what each tier will destroy *on this disk*, does it, and hands you a report.
Honest labels: Quick tiers defeat standard recovery tools (Recuva, PhotoRec, TestDisk, Disk Drill, R-Studio, DMDE) but
are not NIST Clear; Full = the NIST 800-88 Clear technique; firmware sanitize = a Purge technique (conditions in 4.2).

**Why it can get popular (gaps it fills, from the review):** the only time-budgeted wiper; the only free Windows GUI
that detects erase capabilities and does the right thing for SSDs; one signed portable binary with no installer, no
runtime, no adware, across Windows/Linux/macOS; live progress/ETA/coverage meter; JSON + text report for free. The
free Windows-GUI segment is still won by a 1 MB binary from 2012 (Disk Wipe), so the bar is low and the roundup
writers are reachable.

**UX flow (GUI and CLI share it):** list disks (model, serial, size, bus, SSD/HDD, mounted volumes; system disk greyed
out and refused) → select → 5–10 s benchmark → tier cards with per-tier "what gets destroyed" preview and ETA →
typed-serial confirmation → lock/dismount volumes, take disk offline → progress (phase, MB/s, coverage %, ETA) →
report (JSON + text; Pro: signed PDF) → one-time dismissible "buy me a coffee / built by it4it.solutions" line.
`--dry-run` prints the plan without writing. No network calls, no telemetry.

**Architecture (Rust workspace, GPL-3.0-or-later; Apache-2.0 until 2026-11-26):**
- `crates/sp-core` (the SupperPupper engine, library): disk enumeration + safety (`windows-sys` IOCTLs, Linux sysfs/
  udev/ioctl, macOS IOKit/diskutil), benchmark (sequential start/middle/end + random IOPS + SMR cliff detection),
  partition/filesystem parsers (MBR/GPT; NTFS via `ntfs` crate, FAT via `fatfs`, ext4 via `ext4-view`, exFAT own
  parser from the MS spec; other filesystems per docs/02). The remaining components (planner, executor, firmware
  sanitize paths, reporting) and the CLI/GUI crates will be specified incrementally during implementation.


**Roadmap (from the plan):** v0.1 Windows + Linux CLI (enumeration, safety checks, benchmark, NTFS/FAT/exFAT/ext4
support, time tiers, JSON report) → v0.2 Windows GUI, signed releases, winget/Scoop/Chocolatey, portal listings, launch
article → v0.3 SSD/NVMe firmware sanitize paths, macOS build, PortableApps package → v1.0 Pro edition, Microsoft Store
MSIX, optional bootable USB image.

**Test strategy (from the plan):** unit tests for the read-only parsers on fixture images; integration runs on loop
devices / VHD images with known files; verification of sanitization effectiveness with standard recovery tools after
each tier (a NIST 800-88 verification step); throughput benchmarks on real HDDs over a USB dock; VirusTotal check of
every release in CI; safety tests (system-disk refusal, confirmation prompt, dry-run).

## Specification (as implemented)

The sections below describe the engine as it is built, so that the command line, the window and any later front end
behave the same way. The code in `crates/sp-core` is the reference; this text says what it guarantees and why. Status
of 2026-10-29, engine version 0.1.0.

1. Data model and pipeline phases
2. Time model, budget fit and labels
3. Executor
4. Report format
5. Free-space overwrite (offline, and online in 5.9)

Two statements of the proposal above are superseded. The quick tiers resist recovery by standard tools for files
with a recognizable header, but plain text survives the shortest budget in fragments (measured in docs/06). The
filesystem parsers are the engine's own read-only parsers, not the crates named in the architecture paragraph.

### 1. Data model and pipeline phases

#### 1.1 The pipeline

Every run goes through the same steps. All steps before the confirmation only read.

| Step | Module and call | Input | Output |
|---|---|---|---|
| List | `devices::list` | the operating system's disk list | `Disk` per disk, the system disk flagged |
| Benchmark | `bench::run`, `bench::run_with` | one device | `BenchResult` |
| Scan | `fs::scan` | one device | `Layout` |
| Plan | `plan::build_with` | `Identity`, `BenchResult`, `Layout`, `Tier`, `Priority` | `Plan` |
| Confirm | command line or window | the plan and the typed token | go or cancel |
| Execute | `write::execute` | a writable device and the plan | `Outcome` |
| Report | `report::Report` | everything above | JSON or text record |

The tier cards use `plan::preview` instead of a full plan: it needs only the benchmark and says what one sequential
pass could cover within each budget. The confirmation token is the disk's serial number, `disk N` when the disk
reports none or another disk reports the same (the slots of a card reader), or the image's file name.

#### 1.2 Device identity

`Identity` names the device every later record refers to.

| Field | Meaning |
|---|---|
| `name` | short name for sentences: `disk 1`, `image D:\tmp\test.img` |
| `path` | `\\.\PhysicalDrive1`, `/dev/sdb`, or the image path |
| `disk_number` | the operating system's number for a physical disk; none for an image |
| `size_bytes` | capacity |
| `media` | rotational, solid-state or unknown |
| `is_system` | the device holds the running operating system |

A device with `is_system` set is refused by the planner, by the preview, by the device layer's write path and by the
commands, each on its own. The plan also records the device's size and sector size, and the executor refuses a plan
whose size or sector size differs from the device it is given.

#### 1.3 Benchmark result

`BenchResult` holds the read throughput at the start, middle and end of the device, their harmonic mean as the
throughput to assume for a whole pass, the random 4 KiB read operations per second, the 4 KiB reads per second in
ascending order a 4096th of the device apart (half a second; since 2026-11-20, 0 in older reports), the sector size,
and the bytes and time the benchmark took. The planner uses the harmonic-mean throughput and the random IOPS, which
becomes the time of one separate write (section 2); the free-space plan prices its writes, all made in offset
order, at the ordered IOPS instead when they are faster (section 5.4). For image files the command line can replace
the figures with assumed ones (`--assume-throughput`, `--assume-iops`, which stands for both kinds of access), so
that a small test image stands in for a large disk; a physical disk is always planned from its own measurement.

#### 1.4 Layout

`Layout` is everything the scan found, in device byte offsets.

| Field | Meaning |
|---|---|
| `scheme`, `disk_id`, `partitions` | MBR or GPT, the disk identifier, and the partitions in table order with the filesystem each holds |
| `whole_disk` | a filesystem that occupies the device without a partition table |
| `regions` | the structures to overwrite first, sorted by offset; they may overlap |
| `extents` | the regions coalesced: sorted, non-overlapping, non-adjacent |
| `metadata_bytes` | the bytes the extents cover |
| `file_heads` | the first extent of every located file whose content lies outside the metadata, sorted by offset |
| `file_bytes` | the content bytes of those files |
| `resident_files` | files whose content lies inside the metadata, such as NTFS resident data |
| `warnings` | anything unexpected that the scan worked around |

A `Region` is a sector-aligned byte range with the phase it belongs to (partition table or metadata), its kind (boot
sector, `$MFT`, FAT, inode table, journal, directory and others), a detail such as `backup` or `run 2 of 3`, and the
partition it lies in. Regions of the partition-table phase are the MBR and extended boot records and the GPT headers
and entry arrays, primary and backup. Every other region belongs to the metadata phase. The README lists, per
filesystem, what the scan locates; for NTFS, FAT, exFAT and ext it includes the contents of every directory, because
the file names are kept there.

A `FileHead` is the first extent of one file: its offset and length on the device (sector-aligned, at most the
file's content rounded up to whole allocation units), the file's size, its partition, the extension of its name and
its file-type class, and whether its type needs the whole first extent (section 2.4). Only the first extent is
recorded; the later extents of a fragmented file are not.

A `FileHead` also has a `path`, the file's full path in its volume from `/`, for the owner to check whose files are
on a disk before a wipe (`scan --names`, the window's "File names (read-only)" button). Only `scan_with_names` fills
it; the ordinary scan, and therefore every plan and run, leaves it empty. It is never serialized, so the JSON form,
the plan and the report hold no file name, and `--names` refuses `--json`. A path that begins with `?/` has a folder
above it that the walk did not find; an empty path means the filesystem's walk reads no names (XFS).

#### 1.5 File-type classes

Every file head carries one class, used for the order of phase 3 (`filetype::FileClass`):

| Order | Class | Examples |
|---|---|---|
| 1 | your extensions | the extensions given with `--priority-ext` or in the window |
| 2 | documents | Office files, PDF, text, CSV, mail stores, databases, keys and certificates, source code |
| 3 | archives | ZIP, 7-Zip, RAR, tar and compressed files, disk images |
| 4 | images | JPEG, PNG, HEIF, camera raw, Photoshop |
| 5 | videos | MP4, QuickTime, Matroska, AVI, Windows Media |
| 6 | audio | MP3, FLAC, WAVE, Ogg, AAC |
| 7 | other files | everything else, and files whose type is not known |

The scan takes the class from the extension of the file's name when the extension is in the built-in table. A file
without a known extension is classified by the signature at the start of its content: one sector is read for each
such file, in offset order, for at most 4096 files; the rest stay "other files" and the scan warns. Office Open XML
and OpenDocument files are told apart from plain ZIP archives by the member names in their first bytes, and content without
control characters counts as plain text, a document. The user's extensions are not part of the scan: the planner
applies them (`Priority`), so changing them needs no new scan.

#### 1.6 Tiers

| Tier | Budget | Command line |
|---|---|---|
| Quick | 5 minutes | `--tier quick` |
| Standard | 20 minutes | `--tier standard` |
| Thorough | 60 minutes | `--tier thorough` |
| Custom | 1 to 10,080 minutes | `--tier 45`, `--tier custom:45` |
| Full | no limit: one complete pass | `--tier full` |

In JSON a preset tier is its lower-case name and a custom tier is `{"custom": 45}`.

#### 1.7 Plan

`Plan` is the ordered work list for one device and tier. `PlanSummary` is the same record with every phase reduced
to its counts; reports carry the summary.

| Field | Meaning |
|---|---|
| `target`, `disk_number`, `disk_size_bytes`, `sector_bytes`, `media` | the device the plan is for |
| `tier`, `budget_secs` | the tier and its budget; no budget for Full |
| `sequential_bytes_per_sec`, `access_secs` | the time model taken from the benchmark (section 2) |
| `full_pass_secs` | the estimated time of one complete pass: the "complete erase" time on every tier card |
| `phases` | the phases that have work, in running order |
| `items`, `planned_bytes`, `coverage` | the number of writes, the bytes they cover, and that share of the device |
| `estimated_secs` | the sum of the phases' estimates, never more than the budget |
| `complete` | the plan covers every sector of the device |
| `nist_clear` | the tier is Full: a complete single pass without a time limit, the Clear technique (the field keeps its name) |
| `label`, `notes` | the standards label and the caveats shown with the plan (section 2) |
| `file_classes` | what phase 3 covers of each file-type class, in priority order |
| `custom_extensions` | the user's extensions the plan was built with |

A phase (`PhasePlan`) holds its write items, the bytes they cover, its estimated time, and whether it is complete. A
`WorkItem` is one write: a sector-aligned offset and length, and a description. Items of phases 1 and 2 name the
structures they cover (`partition 1: boot sector, $MFT (run 1 of 2)`); items of phase 3 name their file-type class;
content items of phases 4 and 5 have none. A `ClassPlan` gives, for one class, the number of located files, the
number whose first bytes the plan covers, and how far into each file it reaches: a head length, or the whole first
extent.

#### 1.8 The five phases

| Phase | Title | What it overwrites | When it is in the plan | Complete when |
|---|---|---|---|---|
| 1 | partition tables | MBR, extended boot records, GPT headers and entry arrays, primary and backup | a partition table was found | every located structure fits the budget |
| 2 | filesystem metadata | boot sectors and their backups, allocation tables and bitmaps, `$MFT`, inode tables, journals, directory contents and the other regions of the scan | a filesystem was found | every located structure fits the budget |
| 3 | file heads | the first bytes of every located file, class by class in priority order | the budget does not allow one complete pass and the scan located files | every located file gets at least its first bytes |
| 4 | content stripes | evenly spaced writes across the content that phases 1 to 3 leave | the budget does not allow one complete pass and time is left after phase 3 | never: stripes are partial by definition |
| 5 | remaining content | everything phases 1 and 2 leave, front to back | one complete pass fits the time left after phase 2 | always |

Phases 3 and 4 and phase 5 exclude each other: either one complete pass fits, or the budget is spent on file heads
and stripes. The Full tier has no budget, so its plan is always phases 1, 2 and 5 and covers every sector. Phases run
in the order of their numbers. A phase that does not fit the remaining budget keeps its smallest structures (phases
1 and 2) or an evenly spaced subset of its files (phase 3), and the phases after it get only the time that is left;
how the budget is split is section 2.

#### 1.9 Invariants

Every plan satisfies these rules. The planner's tests check the first five on every plan they build; the refusals
have tests of their own.

- Every item starts and ends on a sector boundary and lies inside the device.
- No two items overlap, within a phase or across phases.
- Items are sorted by offset within a phase, except phase 3, which is sorted within each file-type class and runs
  the classes in priority order.
- `planned_bytes` is the sum of the item lengths, `coverage` is `planned_bytes` divided by the device size, and
  `complete` is true exactly when `planned_bytes` equals the device size.
- `estimated_secs` is at most the budget.
- A plan is never built for the system disk, for a device of unknown size, for a layout of another size, or for a
  benchmark that measured no throughput (`PlanError`).

### 2. Time model, budget fit and labels

#### 2.1 Time model

The planner estimates every write with one formula (`Cost` in `plan.rs`):

    time of one write = length / throughput + access time

| Figure | Source | Typical value |
|---|---|---|
| throughput | in a dry run, the harmonic mean of the benchmark's start, middle and end reads (section 1.3); in a run, the write speed of the write calibration (below) | 150 MB/s for a 2 TB rotational disk |
| access time | 1 / the random 4 KiB IOPS of the benchmark; 10 ms when it measured none | 10 ms at 100 IOPS |

**The write calibration** (`write::calibrate`, `plan::build_calibrated`, since 2026-11-11). The read benchmark
missed the write speed of one SSD by -37% and then by +17% (docs/06, sixth and seventh runs). So a run, once
confirmed, writes zeros for a short window before it builds the plan it executes: over the first extents of the
largest files the scan located, largest first, then over the largest stretches of content between the located
structures and those files (so that a disk with few live files does not end the window early in a few small,
scattered writes: 3 s and -18% on a 4 TB USB disk with 427 files, docs/06, eighth run; since 2026-11-16), then a
flush. The window is a twentieth of the budget, 3 to 15 s (15 s for Quick), 60 s for
the Full tier, whose calibration writes are part of the pass and cost nothing (10 s until 2026-11-20, which on a
250 GB SSD measured 374 MB/s, still partly in the write cache, against 313 for the pass; docs/06, seventh run), and never more than a tenth of the device. The throughput the plan is timed with is the rate of the second half of the window, which on a
solid-state disk lies past the write cache when the window is long enough; when the writes end before the second
half, the rate of the whole window. That rate is scaled down when the read benchmark found the whole device slower
than the place the calibration wrote (the byte-weighted middle of its writes, between the benchmark's start, middle
and end samples), never up: a rotational disk writes its inner tracks at about half the speed of its outer ones,
and a calibration over a few files near the start measures the outer ones only (since 2026-11-17; docs/06, eighth
run). The calibration's writes are the plan's first phase, `calibration` (number 0),
already written when the plan is built; its time comes off the budget; every later item lies outside what it
zeroed, and its bytes count in the coverage. The plan fills 95% of the time the calibration leaves; the last 5%
goes to the time-left list (section 2.6), so that an exact estimate does not end the run a second inside its plan
(since 2026-11-18; docs/06, seventh run). The access time still comes from the read benchmark. A dry run and a
run with assumed speeds (`--assume-throughput`, `--assume-iops`) keep the read estimate and say so in the first
note; the command line and the window print the work list again once it is timed with the calibration, and the
report carries the calibration (`Plan::calibration`) and a phase record for it.

The estimate of a phase is the sum over its writes, and the estimate of the plan is the sum over its phases. The
complete-erase time on every tier card and in every plan (`full_pass_secs`) is the device size divided by the
throughput, without access time, because one pass from the first sector to the last needs no separate seeks: about
3 hours 42 minutes for the 2 TB disk above. All figures come from a read benchmark; the plan says so in its first
note (section 2.7).

The tier cards use `plan::preview`, which needs no scan: it assumes one sequential pass and reports what the budget
covers at the measured throughput, `throughput × budget`, capped at the device size. That is an upper bound; the
plan for the same tier covers less, because structures and file heads cost access time.

#### 2.2 Writing through small gaps

Within phases 1, 2 and 3, two items closer together than the bridge length are joined into one write that also
overwrites the gap between them:

    bridge length = min(throughput × access time, 1 MiB)

Below that length writing the gap costs less time than a separate access. At 150 MB/s and 10 ms the formula gives
1.5 MB, so the cap of 1 MiB applies. The bytes of a bridged gap count towards the phase that wrote them. Whatever an
earlier phase already covers is subtracted before a later phase builds its items, so no byte is planned twice.

#### 2.3 Splitting the budget

The phases take the budget in the order of their numbers; each gets the time the earlier phases' estimates leave.
The Full tier has no budget, which the planner treats as unlimited time.

1. **Phases 1 and 2** (`fit`). When all items of the phase fit the time left, all are kept and the phase is
   complete. Otherwise the items are taken from the smallest to the largest until the next one no longer fits; the
   kept items are put back in offset order, the phase is incomplete, and a note says how many of how many
   structures are kept. Small structures first means the partition tables, boot sectors and their backups win over
   a large `$MFT` or journal.
2. **The rest of the device.** Everything phases 1 and 2 do not cover is the content. When one write per content
   range fits the time left, the content becomes phase 5 and the plan covers every sector.
3. **Otherwise phases 3 and 4.** Phase 3 takes what it can of the time left (section 2.4), and phase 4 spreads
   stripes over the content that is still uncovered with whatever time remains (section 2.5). When the scan located
   no files, phase 3 is skipped with a note, and the stripes stand in for it.

#### 2.4 File heads (phase 3)

Files are grouped by class in priority order (section 1.5); the user's extensions come first. The planner then
works in two passes over the classes.

**First bytes.** The smallest head is 4 KiB, or the allocation unit of the file's filesystem when that is larger,
rounded up to a whole sector and never more than the file's first extent. Class by class, the smallest head of
every file is added while the total still fits. At the first class that does not fit, the planner estimates the
share of its files the remaining time allows, `(time left − cost of the earlier classes) / cost of this class`,
and tries an evenly spaced subset of that share, shrinking it by a fifth up to ten times until it fits. That class
is then partly covered and the classes after it get nothing.

**Deeper.** Only when the first bytes of every class fit, the files go as deep as the remaining time allows, in
two rounds. The first round takes the files whose type needs the whole first extent (`FileHead::whole_extent`):
ZIP containers, which repeat a local header before every member; databases and mail stores, whose pages and records
are recognizable throughout; plain text; and MPEG and MP3 streams, which resynchronize on every frame. For those a
fixed head does not stop carving (docs/02, phase 3). The flag comes from the extension (`filetype::WHOLE_EXTENT`)
or, for a file without a known extension, from the type its signature names. The second round takes every other
file. Each round runs class by class in priority order. The steps are the head lengths 8 KiB, 16 KiB and so on, doubling up to 1 GiB, and then the
whole first extent. The cost grows with the step, so a bisection over the steps finds the deepest one that fits
together with the choices made before it. A group that cannot go deeper keeps its first bytes, and the groups
after it still get their turn with the time that is left.

The writes run class by class, sorted by offset within a class, one write per file (or per bridged run of files).
Going deeper therefore lengthens a write instead of adding one. The plan records the result per class
(`file_classes`): files located, files covered, the depth reached by its ordinary files, and the number of its
files covered whole in the first round (`whole_extent_files`). The phase is complete when every located
file has at least its first bytes.

#### 2.5 Content stripes (phase 4)

Stripes spread the remaining time evenly over the content no earlier phase covers, so that every part of the disk
gets some writes.

| Step | Rule |
|---|---|
| Stripe length | `throughput × access time × 4`, rounded up to whole MiB, between 1 MiB and 64 MiB, so that seeking stays a small share of each write |
| Count | as many stripes of that length as fit the time left |
| Cap | at most 50,000 stripes; above that the length grows to `the bytes the budget can write / 50,000`, rounded up to whole MiB |
| Spacing | the uncovered content is laid end to end and divided into equal periods, one stripe at the start of each |
| Alignment | a stripe starts on a 1 MiB boundary where its range allows it and on a sector boundary always; a stripe that runs past the end of a range continues in the next one as a separate write |
| Final check | trailing stripes are dropped until the total estimate fits the time left |

At 150 MB/s and 10 ms a stripe is 6 MiB and costs about 52 ms, so a whole 5-minute budget would buy about 5,800
stripes, some 36 GB spread over the disk. Stripes never complete the phase: they are partial by design, and the
plan says how many there are, how large, and across how much content.

#### 2.6 Estimates and the run

The plan's estimate is never more than its budget (section 1.9). It is still an estimate: the dry run's read
benchmark predicts write speed well on rotational disks and less well on solid-state disks, the run's write
calibration (section 2.5) measures a short window at one place of the disk, and the access time of a write can
differ from that of a random read. The executor therefore does not trust the estimate. It stops when the budget ends, even
if the plan is not finished, and the report records the coverage actually reached (sections 3 and 4). A plan that
fits one complete pass into a budget says so in a note for this reason.

**The time left** (`Plan::more`, since 2026-11-09). The estimate errs the other way as often: the SSD of docs/06
(sixth run) wrote at 243 MB/s against a read estimate of 154 MB/s, so Quick finished its plan with 1 min 44 s of
its 5 minutes unused. A partial plan with a budget therefore carries a second list, what the run goes on with when
the plan is done before the deadline, until the deadline. It continues phase 3's order where the plan stopped: first
the smallest head of every file in the classes the plan did not reach whole (an evenly spaced subset becomes every
file), then deeper into the files group by group in the order of the "deeper" pass (whole-extent types class by
class, then every other class), one rung of the ladder at a time up to the whole first extent, each item the slice
between two depths of one file (phase `more-heads`, "deeper into files"); then more stripes over whatever is still
uncovered (phase `more-stripes`). Each list is estimated at up to the whole budget again (the deeper list ends with
the item that reaches it), so it is bounded and the dry run shows it. The time-left phases are never part of
`planned_bytes`, `coverage` or `estimated_secs`; the plan's note names them and the report records what was reached
(section 3.4). On the SSD the deeper list would have gone into the VM disks, ISO files and mailboxes over 1 GB,
whose bodies were what the recovery tools still found after Quick.

#### 2.7 Labels and notes

Every plan and every preview carries one standards label:

| Label | When |
|---|---|
| "Full overwrite: one complete pass over the disk (NIST SP 800-88 Rev. 2 Clear technique; does not reach ...)" | the Full tier; the limits are "the spare areas of flash" on a solid-state disk ("any spare areas of flash" when a physical disk does not say what it is) and "areas hidden by an HPA or DCO" on a physical disk; an image file that does not say it is flash has none |
| "Time-budgeted overwrite: one complete pass is estimated to fit the budget (the Full tier, without a time limit, is the NIST SP 800-88 Rev. 2 Clear technique)" | a plan of a budgeted tier that covers every sector |
| "Time-budgeted partial overwrite: not a NIST SP 800-88 Clear" | every other plan, and every preview of a budgeted tier |

Only the Full tier claims the Clear technique of NIST SP 800-88 Rev. 2 (`nist_clear`). A label names the technique, not
the outcome: accepting the result for the data that was on the disk is the owner's decision (Rev. 2, section 4.5.2). A budgeted tier that happens to cover the whole
disk is not labelled Clear, because its run stops at the budget whether or not the pass is finished. A preview
of such a tier keeps the partial label and adds the note "One complete pass fits within this budget."

The notes follow the label, in this order; each appears only when its condition holds:

| Note | Condition |
|---|---|
| the estimate comes from a read benchmark and may be optimistic for solid-state disks | a dry run, or a run with assumed speeds |
| the estimate comes from a write calibration: bytes, seconds, the rate used and the rate over the whole window | a run timed with the write calibration (section 2.5) |
| one complete pass is estimated to fit; the run stops at the budget and the report records the coverage | a budgeted plan that covers every sector |
| how much of the disk, in bytes and per cent, is outside the plan and keeps its content | the plan is not complete |
| phase 1 or 2 does not fit: how many of its structures are kept | a structure phase is cut |
| what phase 3 covers, class by class, in how many writes | phase 3 has writes |
| no files located, or no time left for file heads | phase 3 was due but has no writes |
| how many stripes, of what largest length, across how much content; or no time left for content | phase 4 was due |
| a firmware sanitize (a Purge technique) is the recommended path for a solid-state disk, and an overwrite does not reach its spare areas | the device is solid-state |
| host-protected and device-configuration-overlay areas are not reset in this version | the Full tier on a physical disk |

### 3. Executor

#### 3.1 Responsibilities

`write::execute` carries out one confirmed plan on one device. It does not choose the device, apply the safety rules
or ask for the confirmation: the front end does that before it opens the device for writing (sections 1.1 and 3.2).
The executor checks one thing itself: the plan must describe the device it is given. When the plan's size or
sector size differs from the device's, it returns `Refusal::WrongDevice` before the first write.

#### 3.2 Before the first write

Both front ends follow the same order, and everything before the last step only reads:

1. **System disk.** A disk flagged `is_system` is refused before any device is opened for writing, and again by the
   opener itself (section 1.2).
2. **Benchmark, scan, plan.** The read-only steps of section 1.1 build the plan and show it with its label and notes.
   `prioritywipe wipe --dry-run` stops here and writes only the report.
3. **Typed confirmation.** The prompt names the disk's number, model, serial, size, bus, media and mounted volumes,
   or the image's path and size. The user types the token: the serial number, `disk N` for a disk that reports none
   or shares it with another disk (all slots of a card reader report the reader's serial), or the image's file
   name. Anything else cancels and nothing is written. The window checks the typed text a second
   time when the run starts.
4. **Opening for writing.** An image file is opened, or created at the plan's size. A physical disk is opened on
   Windows by `devices::open_for_writing`, which:
   - needs administrator rights;
   - checks that the disk behind the number still reports the listed model and serial, so a disk swapped or
     renumbered since the listing is refused;
   - asks the drive itself for its serial and refuses a drive that answers with another one (see *Drive
     identity* below);
   - refuses a disk the operating system marks read-only;
   - opens `\\.\PhysicalDriveN` unbuffered and write-through;
   - takes the disk offline for the run, which dismounts its volumes, so that no filesystem driver writes to it
     at the same time;
   - compares the partition-table area with the fingerprint the scan took (see below) and refuses when it changed;
     the disk is brought back online.

   On Linux the same opener re-checks the path, model and serial against a fresh listing, refuses a disk whose
   sysfs `ro` flag is set, unmounts the filesystems of the disk and its partitions and switches off its swap,
   refuses a disk held by a device-mapper, LVM, encryption or RAID device, and opens `/dev/<disk>` with
   `O_DIRECT | O_DSYNC | O_EXCL`; closing it issues `BLKRRPART`. It needs root. macOS has no physical write path
   in this version; the opener reports the device as unsupported.

**Drive identity.** On 2026-11-04 a drive swapped on a running PC (AMD B550, AHCI, a SATA port without hot-plug
notices) kept the previous drive's identity in Windows: `Get-PhysicalDisk`, `Get-Disk`, `Win32_DiskDrive` and the
storage descriptor all still named the previous drive's serial while reads reached the new drive, another HGST of the same model
and capacity. Model, size and the descriptor's serial therefore cannot tell the drives apart, so two more checks run
before the first write, in both front ends and in `sanitize` (module `identity`):

- *The drive's own serial.* `devices::check_drive_identity` sends ATA IDENTIFY DEVICE (serial words 10–19, model
  27–46, WWN 108–111) through ATA pass-through to a SATA drive, or reads NVMe Identify Controller, and compares the
  serial with the listed one: spaces, punctuation and case ignored, byte-swapped and hex-encoded forms accepted. The
  commands `wipe`, `free-space` (offline), `plan` and `sanitize` print the answer under the disk line and refuse a
  different serial before the benchmark; the write openers ask again on their own handle. The refusal says that no
  changes were made and that Windows has not re-identified the drive: rescan with `pnputil /scan-devices` in an
  administrator prompt, or restart. Not asked, and said so in the output: drives behind USB bridges and RAID
  controllers, virtual disks, card readers, and drivers that pass no identify command. Not compared: an empty serial,
  and a name Windows made itself, such as the EUI-64 it lists for many NVMe drives. An NVMe driver may answer
  Identify Controller from its own copy; NVMe drives are not swapped unannounced in practice. Checked on the same PC
  on 2026-11-04: an elevated `prioritywipe plan 4` received the new drive's own serial and WWN from it while
  Windows still listed the old serial, and refused before the benchmark.
- *The partition-table area.* The scan keeps a fingerprint of LBA 0–33 (`Layout::table`), cut where the first
  partition begins and left out for a filesystem that fills the device (its boot sector and allocation table change
  while it is mounted). The openers read the same bytes once the disk is offline or the volume is locked and refuse
  the run when they differ. This also catches a swap where pass-through is not available, unless both drives start
  with the same bytes (two blank drives, for example).

#### 3.3 Writing

| Rule | Behaviour |
|---|---|
| Order | phase by phase in the plan's order, item by item in each phase's order (section 1.9) |
| Data | zeros; one pass; no pattern or random data |
| Write size | at most the buffer, 8 MiB by default, rounded down to whole sectors; a longer item becomes several writes |
| Alignment | every write starts and ends on a sector boundary because every item does; the device layer checks it again and refuses a write outside the device |
| Unbuffered buffers | the Windows writer copies through a sector-aligned buffer when needed, kept for reuse |
| Flush | at the end of every phase; on a physical disk this also empties the disk's own cache where the disk supports the request |
| Afterwards | dropping the device brings a disk it took offline back online and asks the operating system to read its layout again; the disk then shows as not initialized |

Zeros in one pass follow the Clear method of NIST SP 800-88 Rev. 2 for rotational disks: a single overwrite pass with a fixed
value such as zeros. A sample of the written sectors is read back afterwards (section 3.7); the verification of
docs/06 checks the result with recovery tools as well.

#### 3.4 How a run ends

Before every write the executor compares the time since the run started with the plan's budget. The run ends in one
of four ways (`Stop`):

| Stop | When | Last write | Exit code of `wipe` |
|---|---|---|---|
| `Completed` | every item of every phase is written | — | 0 |
| `Budget` | the budget is used up | the write in progress finishes; no new write starts | 0 |
| `Cancelled` | the progress callback answers `Stop`: the window's stop button, or Ctrl+C in `wipe` | the write in progress finishes | 1 |
| `Error` | the device reports a write or flush error | none after the failed one; the device is flushed | 1 |

When the plan is written in full before the deadline and the plan has a time-left list (section 2.6), the run goes
on with it, phase by phase, until the deadline; `Options::use_time_left` turns this off, which `wipe` does when the
speeds are assumed (`--assume-throughput`, `--assume-iops`), because such a run is a simulation. The deadline then
ends the time-left phase without ending the run as `Budget`: the outcome is `Completed`, the plan's label stands,
the phase records of the time-left phases follow the plan's (the one the deadline cut as not completed),
`Outcome::more_bytes` counts the bytes past the plan, and the summary says "the plan was written in full, and the
time left went into 25.0 GB more past the plan". The read-back check samples the time-left ranges too. The progress
snapshots count the time-left phases as the run reaches them: `phase_count`, `items` and `planned_bytes` grow when
a time-left phase starts, so the front ends' bars stay within their scale.

The budget is measured from the start of the run, not from the confirmation, so the benchmark and the scan do not
use it. The Full tier has no budget and ends only by completing, a stop or an error. A run that ends on the budget is
a normal end for a time-budgeted tier, hence exit code 0; the report says how far it got.

An error carries the phase, the offset and length of the failed write (length 0 for a failed flush) and the device's
own error. Nothing after it is attempted, because a disk that fails one write may fail others.

#### 3.5 Progress

The progress callback receives a `Progress` snapshot at the start and the end of every phase and about every
250 ms in between, and its answer can stop the run. The snapshot holds the phase and its number, the bytes written
in the phase and in the run against the planned bytes, the items written, the position just past the last write,
the elapsed time, the average throughput so far and the time left of the budget. The command line rewrites one
progress line on stderr; the window shows a progress view with a stop button, fed by the engine's worker thread.

#### 3.6 The outcome

`Outcome` is what the run did:

| Field | Meaning |
|---|---|
| `phases` | one `PhaseRecord` per phase that started: its name, start and end times, bytes written, and whether it finished |
| `items_written`, `bytes_written` | items written in full, and all bytes written, including those of an unfinished item |
| `elapsed_secs` | the run's duration |
| `stop` | how it ended (section 3.4) |

`Outcome::record_in` enters the run into the report: it marks the report as a run that wrote, adds the phase records
and the end time, and appends a one-sentence summary, such as "Overwrote 1.2 GB (0.1% of the disk) in 350 items
over 5 min 0 s; the budget ran out." When the run stopped before the plan was complete, for any reason including
the budget, the report's label becomes "Interrupted overwrite: the run stopped before the plan was complete (not a
NIST SP 800-88 Clear)" in place of the plan's label. A Full run that ends early is therefore never reported as the
Clear technique. Section 4 describes the report.

#### 3.7 Read-back check

After a run that was not stopped by the user, both front ends call `Outcome::verify`. It works out which ranges
were written (the plan's items in running order, as far as the bytes written reach), picks up to 1,024 sectors
(`DEFAULT_VERIFY_SECTORS`) evenly spaced across them, reads each in offset order and checks that it holds zeros.
On a rotational disk this costs about ten seconds of seeks after the budget. The result (`VerifyRecord`: sectors
read, bytes, sectors that were not zero with the offset of the first, sectors that could not be read) goes into
the report. When any sampled sector is not zero or cannot be read, the label becomes "Overwrite not verified: the
read-back check found sectors that do not hold zeros or could not be read (not a NIST SP 800-88 Clear)" and `wipe`
exits with 1. The check catches a device that acknowledges writes it does not store; it is a sample, not a second
pass, and on a physical disk the sectors may come from the disk's own cache.

A run stopped by the window's Stop button or by Ctrl+C is not read back: the user asked for the disk back. Ctrl+C
is armed only after the confirmation; before it, Ctrl+C ends the program as usual, with nothing written.

### 4. Report format

#### 4.1 Purpose and forms

A `Report` records one run: what was done, to which disk, when, and with what result. It is the basis of the Pro
edition's signed certificate, which adds a signature and a PDF rendering on top and changes none of the fields.
One record has two forms:

| Form | Produced by | Read back |
|---|---|---|
| JSON, pretty-printed, versioned schema | `Report::to_json`, `Report::save` for any path not ending in `.txt` | `Report::load`, `Report::from_json` |
| Text, for people | `Report::to_text`, `Report::save` for a `.txt` path (any case) | no |

The command line writes a report of any command when it is given `--report PATH`. The window saves the last
sanitization of the selected device with "Save report...", by default as `prioritywipe-report.json`. Neither writes a
report anywhere else, and neither sends one over the network.

#### 4.2 Run kinds and labels

| `run` | Written by | `read_only` | Label |
|---|---|---|---|
| `bench` | `bench` | true | "Read-only run: no sanitization" |
| `scan` | `scan` | true | the same |
| `plan` | `plan`, `wipe --dry-run` | true | the plan's label (section 2.7) |
| `sanitize` | `wipe` after the confirmation, the window's run | false | the plan's label; the interrupted label when the run stopped early (section 3.6); the not-verified label when the read-back check failed (section 3.7) |
| `sanitize` | `sanitize` (firmware) | false | "Firmware sanitize (block erase): the drive reported success (NIST SP 800-88 Rev. 2 Purge technique)"; for a crypto erase the conditions follow instead (the drive always encrypted its data with strong keys and no sensitive data was stored on it unencrypted, which PriorityWipe cannot check); or "... not verified: the drive's sanitize status log does not report success; not a Purge" |
| `free-space` | `free-space` after the confirmation, the window's free-space run | false | the free-space plan's label (section 5.3), never a Clear; the interrupted label when the run stopped early; "Free-space overwrite not verified" when the check after the run failed |

The label is the report's one claim about the standards. It never says more than what was done: an overwrite run
names the Clear technique only when it was the Full tier and finished, a firmware run names the Purge technique only
when the drive's own status log reports success, and an overwrite whose read-back sample found a sector without zeros claims nothing.

#### 4.3 JSON fields

Schema version 1. Every report has every top-level field; a part the run did not produce is `null` or empty.

| Field | Type | Meaning |
|---|---|---|
| `schema` | number | the schema version, 1 |
| `product`, `version` | string | `PriorityWipe` and the engine version, such as `0.1.0` |
| `run` | string | `bench`, `scan`, `plan`, `sanitize` or `free-space` |
| `read_only` | bool | the run wrote nothing to the disk |
| `disk` | object | the disk as listed: `number`, `path`, `model`, `serial`, `size_bytes`, `bus`, `media`, `removable`, `is_system`, `volumes`; an image appears as disk 0 with its path |
| `started_at`, `finished_at` | string, string or null | UTC times in RFC 3339 form, `2026-10-30T09:15:00Z`, one-second resolution |
| `tier` | string, object or null | `quick`, `standard`, `thorough`, `full` or `{"custom": 45}`; null for a benchmark or a scan |
| `label` | string | the standards label (section 4.2) |
| `bench` | object or null | the benchmark result (section 1.3) |
| `scan` | object or null | the scan summary (section 4.4) |
| `plan` | object or null | the plan summary: the plan record of section 1.7 with each phase reduced to `phase`, `items`, `bytes`, `estimated_secs` and `complete`; the individual writes are left out |
| `phases` | array | the phase records of a sanitization, in running order (section 4.5); empty for a read-only run |
| `verification` | object or null | the read-back check (section 3.7): `sectors`, `bytes_read`, `mismatches`, `first_mismatch`, `read_errors`; null when none was made |
| `free_space` | object, absent otherwise | what a free-space overwrite found and did, with its check (section 5.7); only in `free-space` reports |
| `warnings` | array of strings | what the scan found unexpected and worked around |
| `notes` | array of strings | the plan's notes are inside `plan`; these are the run's own, such as the executor's summary sentence |
| `notice` | string | what the report is not: "This report is an unsigned record of what PriorityWipe did. It is not a certificate of erasure or of compliance with any standard." (empty in reports written before 2026-11-28) |

Byte counts are integers in bytes and times are seconds as numbers, so the JSON can be checked without parsing the
text form.

#### 4.4 Scan summary

The full layout, with every region and file head, can run to megabytes, so the report keeps a summary
(`ScanSummary`): the partitioning scheme and disk identifier; one entry per volume with its partition number (null
for a filesystem that fills the whole device), offset, size, partition type and name, filesystem, label, and the
number and bytes of the regions located in it; the regions and bytes of the partition tables; the totals of
regions, coalesced extents and metadata bytes; and the numbers of file heads, their content bytes and the files
held entirely inside the metadata. The last three fields were added after version 1 and read as zero from an older
report.

#### 4.5 Phase records

A sanitization adds one `PhaseRecord` per phase that started:

| Field | Meaning |
|---|---|
| `name` | the phase's title: `partition tables`, `filesystem metadata`, `file heads`, `content stripes`, `remaining content`, `firmware sanitize (method)`, or for a free-space overwrite `deleted-file records`, `deleted-file starts`, `free space` |
| `started_at`, `finished_at` | when the phase started and ended |
| `bytes_written` | the bytes the phase overwrote; 0 for a firmware sanitize, because the drive erases in its own firmware |
| `bytes_read`, `skipped` | the bytes read to compare patches before writing them, and the patches left alone because their bytes had changed; absent when 0 |
| `completed` | true when the phase ran to its end; false when the budget, a stop or a write error ended it, or when a firmware sanitize was not verified |

Phases the run never reached have no record. Comparing the records with the `plan` summary shows how far the run got:
the planned bytes of each phase against the bytes written.

#### 4.6 Text form

The text form shows the same record line by line, in this order: product, schema and engine; the run kind and label,
with "Nothing was written to the disk." for a read-only run; start and end times with the duration; the disk; the
benchmark; the layout with one line per volume; the tier and its budget; the plan with one line per phase and its
notes; the phase records, or "none recorded"; the read-back check, when one was made; warnings; notes; the notice as the
last line. Sizes are in decimal units with one decimal
(`1.5 TB`, `150.0 MB/s`) and durations as `45 s`, `5 min 0 s` or `1 h 51 min`. The text form is for reading and
printing; the JSON is the record to keep and to check.

#### 4.7 Compatibility

A field may be added within a schema version, with a default so that older reports still read; the scan summary's
file counts, the plan's `file_classes` and `custom_extensions`, `ClassPlan::whole_extent_files` and the report's
`verification` and `notice` were added that way. A field that changes meaning
or disappears raises the version. `Report::from_json` reads the `schema` field first and refuses any version other
than its own, with an error that names both, instead of misreading a report written by another engine version.

#### 4.8 Known limits

- The two front ends start the clock at different points. The command line starts its report before the
  benchmark; the window builds the report after the run and sets `started_at` to when the run job started, opening
  the disk included.
- The command line sets `finished_at` again when it writes the file, a moment after the run's end.
- Nothing in the report proves it was not edited after the run. The Pro edition's signature is meant to close that
  gap; until then the SHA-256 of the saved file, noted by the owner at the time, is the only check.

### 5. Free-space overwrite

#### 5.1 Purpose and limits

The free-space overwrite keeps every file of one volume and overwrites what deleted files left behind: the records
that name them, the clusters where they started, then the rest of the free space. It is for a stick or a disk that
is handed on with files on it. It is not a sanitization of the disk, and its label says so: the files that stay are
readable, and flash memory keeps spare blocks that no overwrite through the filesystem reaches. Supported are FAT12,
FAT16, FAT32, exFAT and NTFS 3.1. It works on a volume of an image file and, taken out of use for the run, on a
volume of a physical disk, on the system disk a data partition only (section 5.6); the online mode (section 5.9)
works through the filesystem of any mounted volume. Measured with standard recovery tools in docs/07.

#### 5.2 Analysis

`fs::free::read(volume, mode)` reads one volume from its first byte and returns a `FreeSpace` record. It only reads.

| Part | FAT12/16/32 | exFAT | NTFS |
|---|---|---|---|
| Free cluster | entry 0 in the FAT, every copy equal | bitmap bit 0 and the FAT entry not marked bad | `$Bitmap` bit 0 |
| Clean state | boot-sector state byte and the clean and no-error bits of FAT entry 1 | volume flags: not dirty, no media failure | `$Volume` flags not dirty and no chkdsk under way; `$LogFile` restart area clean or the log empty; no hibernated `hiberfil.sys` |
| Live files checked | every chain followed: no free, bad or out-of-range cluster, no loop | every entry set's clusters, contiguous or through the FAT, allocated | every run of every record in use (attribute lists included) allocated and inside the volume |
| Records of deleted files | deleted short and long-name entries in live directories, stale entries after the end marker | deleted entry sets (types 0x01 to 0x7F) in live directories | free MFT records that still hold attributes, with their extension records; old entries in the unused space of live directory index blocks and of records in use |
| Where a deleted file started | the start cluster and the size, assumed contiguous as recovery tools assume it; a deleted directory followed cluster by cluster while the clusters are free and hold entries, and the files listed in it taken as deleted too | the stream entry's first cluster and length, whole when contiguous; a deleted directory read for the entry sets in it | the first run of the unnamed `$DATA` (in an extension record when the attribute list says so); a directory's index allocation |
| Data out of reach | Recycle Bin and trash folders, by name | the same | the same, the change journal, `$LogFile`, page and hibernation files, shadow copies |

A record of a deleted file becomes a `Scrub`: one sector (one record on NTFS), its digest as read, what changes in
it (bytes 1 to 31 of each entry, the deletion mark kept; or the NTFS record emptied: header kept, attributes
replaced by the end marker, bytes in use set, fixups encoded again with the same update sequence number) and how
many records it removes. Keeping the number keeps a record readable when a hard stop (a crash, a pulled stick, a
power cut) lands only some of its sectors: every sector still carries the number, so the record reads as partly old
and partly empty, still free, and the next run empties it; a free record whose sectors disagree is left alone and
counted. NTFS leaves old bytes in live structures too: an index entry removed from a directory, or an
attribute that shrank, stays behind the entries or the end marker. Two more NTFS patches clear that space and count
no records: the unused space of a record in use (after "bytes in use"; the root directory and user records) and,
in each `$I30` index block of a live directory, the space after its entries (every entry when the index's `$BITMAP`
marks the block unused). Both keep the update sequence number, write the fixups again and change nothing before
"bytes in use" or the end of the entries, so the live digest is unchanged. The analysis also keeps `alloc_digest`
(the FATs, the bitmaps) and `live_digest` (the live directory entries, the used part of each MFT record in use) for
the check after the run.

The volume is refused (`Refusal`) when it is not cleanly unmounted or its log is not clean, a FAT copy disagrees,
the FAT type contradicts the cluster count, FAT32 mirroring is off, exFAT has two FATs (TexFAT), NTFS is not 3.1,
Windows is hibernated on it, the filesystem is larger than its partition or its sector smaller than the device's,
the allocation map cannot be read completely, a live file uses a cluster the map calls free, or a directory is
damaged. In `Mode::Preview`, used on a volume that may be mounted, the state refusals (dirty, log, hibernation, FAT
copies, an incomplete map, a live cluster marked free, a damaged directory) become warnings; the run analyses the
volume again in `Mode::Locked`, where they refuse.

#### 5.3 Plan

`freespace::plan(analysis, bench, tier, ntfs_records)` builds a `FreePlan` in three stages, with the time model of
section 2.1 and the tier's budget:

1. **Records of deleted files**: every patch, sorted by offset. NTFS patches (free records, unused space of
   records in use and of index blocks) only with `ntfs_records`, on by default since they passed their check
   under Windows chkdsk (docs/07; `--no-ntfs-records` and the window's switch turn it off); without it the plan
   counts those records as not planned and its notes say how many NTFS structures keep old entries.
2. **Starts of deleted files** whose first clusters are still free, in three passes: the first cluster of every
   file (where its signature is; a deleted directory whole, since its clusters hold names), then its first 64 KiB,
   then the rest of the text, database and container files (`filetype::needs_whole_extent`). Within a pass the files
   go group by group, directories first and then the type classes of section 1.5, newest first within a group; each
   group is written in offset order. The stage stops at the first file that no longer fits the budget; the parts
   it does not reach stay in the plan as `more_heads`, in the same order, and the first clusters of the files it
   does not reach as `later_starts`, to count them when they are written (section 5.4).
3. **Free space**: the rest of it. When it all fits, in offset order, and the plan is complete. When not, coarse to
   fine: the free space is cut into slots (1 to 64 MiB, so that the access before a slot costs at most a fifth of
   writing it), taken in bit-reversed order, so that after the first 2^k slots no gap is wider than 1/2^k of the free
   space, as many as fit the budget; each round is written in offset order. The slots the budget does not reach
   stay in the plan as `more`, in the same order, for the time left when the plan is done early (section 5.4).

The label says "Free-space overwrite, complete" when stages 2 and 3 cover all free space, otherwise "Time-budgeted
free-space overwrite: about N% of the free space", says whether the records were included and that the files were
kept, and ends "Not a sanitization of the disk". The notes count the records, the starts covered, the free space
covered and the slot size, and list the data out of reach, the NTFS records not planned and the flash caveat.

#### 5.4 Run

`freespace::run(volume, bench, request, expected, progress)`:

1. Analyses the volume again in `Mode::Locked` and refuses unless its identity (filesystem, serial, label, cluster
   size and count, size) is the one the confirmed preview showed. Nothing is written before this.
2. Plans from that analysis, never from the preview.
3. With `probe_capacity` (`--probe-capacity`; always for USB disks, removable media and cards,
   `freespace::probes_by_default`) checks the capacity before the first write. A stick with counterfeit capacity
   reports more bytes than its flash holds and maps the addresses past its real size onto lower ones, usually by
   ignoring the high address bits, so an overwrite of the upper free space would land on the files. The probe saves
   and then marks a low free sector `L` and each free sector `L + 2^k` (1 MiB up to the volume's size; a marker holds
   a tag, a nonce and its offset), flushes and reads every marker back. A device that wraps at a power of two puts
   the marker of `L + 2^k` onto `L`, a sector the probe saved; one that drops or fails the writes does not give its
   markers back. Either way the saved bytes are written back and the run is refused (`Refusal::Capacity`). When every
   marker reads back, the marker sectors are overwritten with zeros and count as free space written.
   With `write_calibration` (the command line unless speeds are assumed, and the window; since 2026-11-20) it then
   writes zeros through the fence for the tier's calibration window (section 2.5: a twentieth of the budget, 3 to
   15 s, 60 s for Full, at most a tenth of the volume): over the free parts of deleted files, largest first, then
   over the largest free extents, so that it writes long runs and measures the writing rather than the seeks. The
   plan is then built again (`freespace::plan_calibrated`) with the rate of the second half of that window: what
   it zeroed counts as covered (a deleted file whose start it took whole counts as reached), its time comes off
   the budget, and the plan fills 95% of the time left, the last 5% going to what the budget left out (step 8).
   The patches are the same, so the fence stays right. The rate is not scaled by the benchmark's zones as in the
   whole-disk plan: the benchmark measures the disk, not the volume. The calibration is the run's first phase
   record; a write error in it ends the run as an error, with the check of what it wrote.
4. Writes through a fence that lets a write through only when it lies inside the free clusters of the analysis or
   the sectors of a planned patch; anything else fails as a device error and ends the run.
5. Writes the patches as compare-and-writes (`write::Writer::compare_and_write_many`), window by window: the patches
   of a window (each at most 64 KiB past the end of the one before, at most 1 MiB in all) are read again in one
   read, each patch is built from those bytes and kept only when their digest is the planned one and the patch's
   conditions still hold (otherwise it is skipped and counted), and the sectors of the kept patches are written,
   neighbouring sectors in one write; the sectors between them are never written. The plan prices a window at one
   access and its read, each write at half an access (a hard disk waits for the platter to come round).
6. Writes zeros over the starts and the free space chunk by chunk, stage by stage, with a flush after each stage, a
   stop at the deadline, and progress reports (the executor's `Progress`) that can stop the run.
7. In stage 5, unless the device is a hard disk and when the stage holds at least 128 MiB, chooses between writing
   every chunk and reading each chunk first. It samples 256 pieces of 64 KiB spread evenly across the stage and
   counts those that hold no data (only zeros, or only 0xFF as erased flash reads), writes the first 32 MiB blind to
   measure the write speed, and from then on reads first when the empty share exceeds 1.25 times the write speed
   divided by the benchmark's read speed, as on flash that is mostly empty. Reading first, each chunk is read once
   and only its 64 KiB pieces with data are written. The empty pieces count as covered; the check after the run
   samples only what was written.
8. When a budgeted plan is done before the deadline, goes on until the deadline with what the budget left out, in
   the plan's order: first the parts of deleted files stage 2 did not reach (`more_heads`, in stage 2's order), then
   the free space stage 5 did not reach (`more`, its coarse-to-fine slots; read first when stage 5 chose to). The
   estimate prices every access at the benchmark's ordered read (`Cost::of_bench_ordered`; the random read when the
   benchmark measured no ordered reads or they were slower), since every stage writes in offset order. Until
   2026-11-20 it took the random read over the whole disk, far too cautious on a hard disk: on the 10 TB HGST
   Quick wrote its plan in 2 min 48 s of 5 min, and on the 4 TB USB disk the records and starts took 39 s for
   about 4 min 30 s planned (docs/07). An ordered read still waits longer than a write the disk can cache, and
   reading first on flash costs less than the writes it counted on. The deadline ends this part normally, not as an interruption.
   The time beyond the estimate continues the record of the last stage of the same kind or adds one.

The outcome (`FreeOutcome`) holds the phase records (with `bytes_read` and `skipped`), the records removed and
skipped, the free bytes written and found empty (`free_bytes_empty`), the part of them past the plan
(`free_bytes_beyond`), the deleted files whose starts were overwritten, past the plan included (`head_files`; a
file counts when every byte of its first cluster was written), the choice of stage 5 (`read_first`), the sectors
the capacity probe checked (`probed_sectors`), how the run ended, and the check. When the run went past the plan,
the label gives the share the run covered rather than the plan's, and a note says how much more it covered.

#### 5.5 Check after the run

When anything was written, the volume is analysed again: the allocation structures and the live metadata must be
byte-identical (the two digests), every written patch must read back as planned, and up to 1,024 sectors sampled
evenly across the written free space must hold zeros. `--check-files` also digests every byte outside the free space
and the patched sectors before and after the run, which reads all used space twice. The check records the records
of deleted files the analysis still finds. A failed check gives the label "Free-space overwrite not verified".

#### 5.6 Volumes of physical disks

`devices::open_volume_for_writing(disk, offset, len)` opens the partition the scan found as a device of its own.
On Windows the volume is found by its disk extent and opened as `\\?\Volume{GUID}`, allowed to reach the whole
partition (`FSCTL_ALLOW_EXTENDED_DASD_IO`: otherwise the handle ends where the filesystem says the volume ends,
for NTFS at its last whole cluster, before the backup boot sector), locked (`FSCTL_LOCK_VOLUME`,
tried for five seconds; a volume with open files is refused) and dismounted; the disk's other volumes stay mounted,
and dropping the device unlocks the volume, which Windows mounts again on its next use. On Linux the partition's
filesystem is unmounted and the partition opened with `O_EXCL`; swap and partitions held by device-mapper, LVM or
RAID are refused, and the partition stays unmounted afterwards. Either way the disk must still carry the listed
model and serial, the drive must answer with that serial where it is asked, and the disk's partition-table area must
be what the scan read (section 3.2, *Drive identity*). The preview reads the mounted volume through the read-only disk device, where the state checks are
warnings only.

On the disk of the running system only data partitions are overwritten, and `--partition` must name one. A partition
is refused by its type (`freespace::system_disk_refusal`: EFI system, BIOS boot, Microsoft reserved, Windows
recovery, Linux boot and root) and, before the confirmation and again when it is opened, by what the system uses
(`devices::system_volume_refusal`): on Windows the volume of the running Windows and every volume without a drive
letter or mount folder; on Linux a partition mounted at `/`, `/boot`, `/boot/efi`, `/efi`, `/usr` or `/var`. A data
volume that programs use cannot be locked or unmounted and is refused as well; the online mode (section 5.9) reaches
it through the filesystem.

#### 5.7 Report

A run writes a report of kind `free-space`, a dry run one of kind `plan`. It adds `free_space`: the volume
(filesystem, serial, label, cluster size and count, size), its partition number, the free bytes and the free bytes
overwritten, the records of deleted files found, removed, left alone (`records_skipped`) and not planned, the
deleted files whose start was free and how many of them stage 2 reached, the data out of reach, the sectors the
capacity probe checked (`probed_sectors`, absent when it did not run), the free bytes found empty
(`free_bytes_empty`, absent when 0), the choice of stage 5 (`read_first`: `samples`, `empty_share`,
`write_bytes_per_sec`, `read_bytes_per_sec`, `used`; absent when it did not choose), and the check
(`allocation_unchanged`, `live_metadata_unchanged`, `files_unchanged`, `patches_checked`, `patches_failed`,
`sectors`, `mismatches`, `read_errors`, `records_left`, `error`). Its phase records may carry `bytes_read` and
`skipped`. The report never holds the name of a deleted file; `--list-deleted` shows the names on the screen only.

#### 5.8 Known limits

- NTFS keeps old names where no patch reaches: `$LogFile` and the change journal (`$UsnJrnl`), listed as data out
  of reach; an index block that does not lie in one run of its directory's index allocation is left alone.
- On FAT, a deleted directory is followed only over contiguous clusters; entries in the later clusters of a
  fragmented deleted directory are reached by stage 3 only, so a partial run can leave them to tools that search
  all free space for orphaned entries (docs/07: tsk_recover on FAT32 with 512-byte clusters after Quick).
- A FAT32 entry whose start cluster lost its high word on deletion points elsewhere; its start is then not found.
- Flash: the spare area and the blocks the controller remapped are out of reach. The capacity probe finds sticks
  that wrap at a power of two and sticks that drop or fail writes past their real size. A stick that maps those
  addresses some other way passes the probe, and the overwrite can still land on its files; the check after the
  run then fails.
- The read-first thresholds (128 MiB, 32 MiB, the factor 1.25) are set from the speeds of typical sticks; on the
  one real card measured (docs/07, 2026-11-04: 0% empty, write 0.73 of read) stage 5 rightly wrote blind, and a
  256 MB stick (2026-11-05, 233 MiB free, write 0.57 of read) fell under the earlier 256 MiB minimum; with 128 MiB
  it read first on its emptied free space and took 28 s where the blind run took 39 s. A chunk
  that cannot be read is written whole. A read scan that sorts the free space by what it holds (structures, file
  headers, text) before writing it is not implemented. The card showed what it would buy: the deleted files a
  carver finds on a camera card have no record left, so stages 1 and 2 do not touch them, and stage 5 removes
  their starts only in proportion to its coverage (77% written, 17 of 103 starts left). A pass that reads the
  free space once and overwrites the clusters that start a file would leave the usual tools nothing to list or
  carve in the free space's read time (4 min 50 s there against 6 min 26 s for Full), a gain of the write/read
  speed ratio: none on hard disks, large on slow-writing sticks.
- The preview's time estimate of the tiers divides the free space by the benchmark's sequential read speed; the
  card writes at 68 MB/s and reads at 92 MB/s, so Quick promised 100% and reached 77%, and the SATA SSD wrote at
  400 MB/s what it read at 136. Since 2026-11-20 the run times its plan with a write calibration (section 5.4,
  step 3); the preview, which writes nothing, keeps the read estimate. Not yet measured on a real device.
- On the system disk the offline mode reaches data partitions only; the online mode (section 5.9) works on every
  volume, the running system's included.

#### 5.9 Online mode

`prioritywipe free-space --online PATH` works through the filesystem of the mounted volume that holds PATH: any
filesystem the system writes, the running system's volume included (`fill`). Nothing is taken out of use.

1. The filesystem (`fill::filesystem`) is read, and whether the volume holds the running system
   (`fill::is_system_volume`). The reserve is 2 GiB on the system's volume, so that the system keeps room for its
   page file, logs and updates, and nothing elsewhere (`--reserve` sets it). Fill folders that an interrupted run
   left (`PriorityWipe-free-space-*` holding the marker file `prioritywipe-fill.txt`) are deleted; the typed confirmation
   is PATH as given.
2. On NTFS the MFT takeover comes first, within half the budget: small files of 600 bytes of zeros, which NTFS keeps
   inside their records of 1 KiB, are created in batches of 256 (4,096 per folder), so that NTFS hands out its free
   MFT records and writes them anew, until a batch takes more than 512 bytes of free space per file (the MFT grows:
   no free record is left) or the volume is full. The free records hold the names and the small files of deleted
   files, which a fill with large files never reaches. The files are deleted when the takeover ends; the records
   keep their zeros, and on a filesystem that turned out to keep small files in clusters the fill below takes
   those clusters whole.
3. Files of zeros, at most 1 GiB each (within FAT32's 4 GiB), written in chunks of 8 MiB (on Windows written through
   to the disk and kept out of the search index) and synced file by file, fill the free space until only the
   reserve is left (the free space is asked again every 256 MiB, in case something else writes), the deadline
   comes, the run is cancelled or the volume is full. Without a reserve the fill goes on until the volume reports
   full, past the free space reported (as root, ext4's reserve for root is taken too). Near the end smaller and
   smaller writes take the last clusters, then files of one cluster until not even one can be written. Every
   write, and the marker file, is a whole number of clusters (the cluster size asked from the system,
   `fill::cluster_bytes`) and synced: a driver writes only the sectors a write covers, and the rest of a cluster
   keeps what it held (exFAT on Linux kept a deleted file's text behind a short marker file).
4. The fill folder is deleted however the run ends (a guard). With `--trim` the drive is then told that the free
   space holds nothing (`fill::trim`: FITRIM on Linux, which reports the bytes; on Windows the system's retrim,
   `defrag <volume> /L`; both need administrator rights), so that an SSD or a stick may erase the blocks; a failure
   is a warning in the report. The report, of kind `free-space`, carries `online`:
   the folder, whether the volume is the system's, the free bytes before, the reserve, the bytes and files written,
   the MFT takeover's files and whether it went on until the MFT grew (`mft_takeover_files`,
   `mft_takeover_complete`), why the fill stopped (`stop`: `full`, `reserve`, `budget`, `limit`, `cancelled`) and
   whether the files were deleted (`removed`).

The label says "Online free-space overwrite" when the fill reached the reserve or a full volume, otherwise
"Time-budgeted online free-space overwrite: about N%", that the files on the volume were kept, that the filesystem
chose the places and its records of deleted files were not reached, and "Not a sanitization of the disk". Limits,
measured in docs/07: the filesystem's own records outside free MFT records (directory entries and indexes, inodes,
journals) keep the names of deleted files; what the filesystem keeps for itself stays out of reach (ext4 holds some
free clusters back even from root); shadow copies, restore points and snapshots keep old blocks; on an SSD the
writes reach logical blocks only, and the spare area is out of reach as in the offline mode.

The window offers both modes under "Free space only (keeps your files)": "Offline: the volume taken out of use" and
"Online: through the filesystem", the latter with the disk's mounted volumes (drive letters or mount points) to choose
from, their free space and filesystem, the time tiers, and a confirmation in which the volume is typed as listed. The
system disk is selectable there for its free space only: the whole-disk overwrite is disabled for it, and the
offline mode lists only the partitions whose type may hold data.
