# PriorityWipe

PriorityWipe is a free, open-source (GPL-3.0-or-later) **media-sanitization utility** for your own used hard
disks, SSDs, USB sticks and memory cards before they are sold, donated or recycled, following NIST SP 800-88 /
IEEE 2883 practice. It belongs to the same category as DBAN, nwipe/ShredOS, Parted Magic "Erase Disk" and
Microsoft's `diskpart clean all`. What sets it apart is a **time-budgeted mode** (5, 20 or 60 minutes, or Full):
it overwrites the partition tables, filesystem metadata and file headers first, then as much content as the time
allows, and ends with an honest coverage report. A second mode overwrites only the free space of a volume and keeps
its files. "SupperPupper" is the name of the engine.

**Status:** preview (0.9), not released yet. Windows and Linux, each with a window and a command line; macOS builds
work on image files only. Try it on drives that hold nothing you need. [CHANGELOG.md](CHANGELOG.md) lists what each
version brings; builds will be on the [Releases](https://github.com/prioritywipe/prioritywipe/releases) page.

## Safety

- The disk the running system booted from is refused.
- Before anything is written, the disk's model, serial number, size, bus and mounted volumes are shown, and the run
  starts only after you type the disk's serial number (or the image file's name).
- `--dry-run` prints the plan without writing anything. No network access, no telemetry.
- Honest labels: the timed tiers are not a NIST Clear and say so; a Full overwrite is the Clear technique of NIST SP
  800-88 Rev. 2, and its label names what it cannot reach; the drive's own block erase is a Purge technique, and a
  crypto erase is one only under conditions PriorityWipe cannot check. Whether a result is good enough for the data
  that was on the drive is your decision.

## Disclaimer

PriorityWipe is free software, provided "as is", without warranty of any kind, to the extent permitted by applicable
law (sections 15 and 16 of the GNU General Public License, `LICENSE`). Nothing here excludes or limits any right or
liability that applicable law does not allow to be excluded or limited.

- **An overwrite is destructive and final.** PriorityWipe cannot undo what it wrote. Before you confirm, check the
  disk yourself (its size, how it is connected and the volumes on it), not only the name and serial number the
  system reports: detecting the system disk and the typed confirmation are safeguards, not guarantees. Keep a backup
  of everything you want to keep.
- **Back up before a free-space overwrite too.** It is built to leave your files alone, but a power cut, a failing
  disk, another program writing at the same time or a bug can still damage a filesystem.
- **Old data can survive.** An overwrite reaches only what a disk lets software address. It cannot reach the spare
  and remapped areas that SSDs, USB sticks, memory cards and hard disks keep for themselves, areas hidden by the HPA
  or DCO, or copies elsewhere, such as backups, snapshots and mirrors. The timed tiers overwrite only part of a disk;
  the rest stays recoverable. The free-space overwrite leaves what the filesystem keeps for itself (journals, shadow
  copies, the Recycle Bin, page and hibernation files) and reports what it found. Treat a software overwrite as a
  best effort. For a drive that held sensitive data, also use the drive's own firmware sanitize, with the drive
  connected directly (USB adapters often block it), or have the drive physically destroyed.
- **A firmware sanitize is only as good as the drive's firmware.** PriorityWipe reports the result the drive gives
  and cannot check the drive's internals.
- **The report is a record, not a certificate.** It is an unsigned log of what PriorityWipe did and what it could not
  reach; it is not a certificate of erasure and not an assessment of compliance with any standard or regulation.
- **Use PriorityWipe only on storage you own or are authorised to erase**, including any data of other people on it.

## Documents

| File | What it holds |
|---|---|
| [docs/02-supperpupper-technology.md](docs/02-supperpupper-technology.md) | Prior art, the engine's sanitization model, SSD/NVMe strategy, honesty limits, standards labels, OS notes, reusable libraries |
| [docs/03-product-spec.md](docs/03-product-spec.md) | Product outline and the specification as implemented: data model, time model, executor, report format, free-space overwrite |
| [docs/06-verification.md](docs/06-verification.md) | What each tier of the whole-disk overwrite leaves for TestDisk, PhotoRec and a raw scan, on NTFS, FAT32, exFAT and ext4 |
| [docs/07-free-space-verification.md](docs/07-free-space-verification.md) | What the free-space overwrite leaves for The Sleuth Kit, ntfsundelete, PhotoRec and a raw scan, on FAT16, FAT32, exFAT and NTFS |

Commit IDs quoted in the documents refer to the development history before the first public commit (2026-11-28).

## Licence and contributing

The core is licensed under the GNU General Public License, version 3 or later (`LICENSE`). Its author plans a paid
Pro edition (signed certificates, batch runs) under separate terms. How to report problems and contribute:
[CONTRIBUTING.md](CONTRIBUTING.md).

## Build and run

Prerequisites: a stable Rust toolchain (`rustup default stable`) and, on Windows, the MSVC build tools.

```bash
cargo build --workspace
```

```bash
cargo test --workspace
```

List the physical disks (read-only; shows model, serial, size, bus, media type, system-disk flag and volumes):

```bash
cargo run -p sp-cli -- list
```

Benchmark a disk, read-only (about five seconds; on Windows run from an elevated prompt):

```bash
cargo run -p sp-cli -- bench 1
```

Read a disk's partition table and filesystems and list the structures a sanitization overwrites first
(read-only; on Windows run from an elevated prompt; `--regions` lists every located byte range, `--files` every
located file head):

```bash
cargo run -p sp-cli -- scan 1 --regions
```

To see whose files are on a disk before anything is overwritten, `--names` lists the full path, size and type of
every located file, per volume and sorted by path. The names are shown on the screen only: `--names` refuses
`--json`, and no report, plan or JSON output ever holds a file name. The window's "File names (read-only)" button
shows the same list with a filter.

```bash
cargo run -p sp-cli -- scan 12 --names
```

Build the work list of a tier (always a dry run; the system disk is refused). The command benchmarks and scans the
disk read-only, then prints per phase how many writes are planned, the bytes they cover, the estimated time and
whether the phase is complete, followed by the standards label and the caveats; `--items` lists every planned write
with its offset, length, phase and the structures it covers (see "How the planner orders the work" below):

```bash
cargo run -p sp-cli -- plan 1 --tier quick --dry-run --items
```

The tiers are `quick` (5 minutes), `standard` (20), `thorough` (60) and `full` (one complete pass, no limit), or a
budget of your own in minutes: `--tier 45` or `--tier custom:45` (1 to 10080). The plan also prints the time of a
complete erase, and, when no complete pass fits, how far it reaches into each file type. `--priority-ext` names
extensions whose files go before every built-in type:

```bash
cargo run -p sp-cli -- plan 1 --tier 30 --priority-ext "pst,kdbx,dwg" --dry-run
```

Add `--json` for machine-readable output. Add `--report <path>` to `bench`, `scan` or `plan` to also write a report
of the run: JSON by default (schema version 1: product and engine version, disk identity, start and end time,
benchmark result, layout summary, tier and plan summary (the phases with their counts and estimates, without the
items), standards label, warnings, notes, and a `phases` list that stays empty until the engine sanitizes), or the
text rendering when the path ends with `.txt`:

```bash
cargo run -p sp-cli -- plan 1 --tier quick --dry-run --report D:\tmp\disk1-plan.json
```

Open the desktop window. It runs the same engine calls as the command line on a background thread: the disk list
(system disk greyed out), the benchmark and the layout scan, the tier cards computed from the benchmark (Quick,
Standard, Thorough, a Custom card with its own number of minutes, and Full, each with the coverage, the estimate and
the time of a complete erase), a "File types first" field for extensions to overwrite before the built-in types, and
the work list of the chosen tier (phases, items, bytes, estimates, how far it reaches into each file type, label and
notes), which it builds as soon as the benchmark and the scan exist. The sanitize button then opens a dialog that names what is overwritten and asks for
the typed confirmation, the image's file name or the disk's serial number (`disk N` for a device that reports none
or shares it with another disk, as the slots of a card reader do);
only a matching text enables the button that starts the run. The run shows a progress bar and every phase of the
plan as done, running or waiting with its bytes, the rate and the time left; it can be stopped after the current
write, and ends with the result (how it ended, what each phase wrote, the summary, the read-back check, the label)
and a button that saves the report as JSON or text. After a physical disk the window says that Disk Management now
lists it as "Not Initialized"; when a physical disk cannot be opened without administrator rights, it says how to
restart the window elevated. A small image file gets smaller benchmark chunks, as on the command line. The earlier
results of that disk are cleared after a run, since they no longer describe it:

![The PriorityWipe window on a test image: benchmark, layout scan of three partitions and the tier cards](docs/window.png)


```bash
cargo run -p sp-gui
```

The "Open image file..." button, or the `--image <path>` option, switches the window to image mode, as the option of
the same name does for the command line:

```bash
cargo run -p sp-gui -- --image D:\tmp\test.img
```

Overwrite a disk, or an image file, as a tier plans it. The command runs the read-only benchmark and scan, prints the
work list, asks you to type the confirmation (the disk's serial number as `list` shows it, or `disk N` for a device
that reports none or shares it with another disk, as the slots of a card reader do; the image's file name in image
mode), then writes with a progress line and prints the result: how the run ended, what each phase wrote, and the report's label, which turns into an "interrupted" label when the plan
was not completed. After the confirmation, before the plan is built, a write calibration of 3 to 15 s, 60 s for Full (zeros over
the largest files, then the largest stretches of content, counted in the budget and in the coverage) measures the disk's write speed, and the work list
printed before is timed again with it; `--assume-throughput` and `--assume-iops` skip it. After the run, up to 1,024 sectors sampled evenly across what was written are read back and must
hold zeros; a failed check replaces the label with "Overwrite not verified". Ctrl+C during the run stops it after the
write in progress, brings the disk back online and still writes the report (no read-back then). `--dry-run` stops
after the work list. The exit code is 0 when the plan was written in full or the budget ended the run and the
read-back passed, 1 when the run was not confirmed, stopped by Ctrl+C or an error, or failed the read-back. `--report <path>` writes the report of
the run. On Windows a physical disk needs an elevated prompt; the system disk is refused before anything is opened
for writing, the device behind the number must still carry the listed model and serial, a disk marked read-only is
refused, and the disk is taken offline for the run (so no volume of it stays mounted) and brought back online
afterwards, where Windows then shows it as not initialized:

```bash
cargo run -p sp-cli -- --image D:\tmp\test.img wipe --tier quick --report D:\tmp\test-wipe.txt
```

```bash
cargo run -p sp-cli -- wipe 3 --tier full --report D:\tmp\disk3-wipe.txt
```

Show what a drive's firmware can do and the recommended path (read-only; on Windows an elevated prompt is needed for
the controller query). For NVMe drives the controller's Identify data gives the Sanitize methods (crypto erase,
block erase, overwrite) and the Format NVM attributes, and the Sanitize Status log the state of the last sanitize.
For SATA drives the ATA IDENTIFY DEVICE data gives the Sanitize methods (crypto scramble, block erase, overwrite), the
Security feature set (Secure Erase and Enhanced Secure Erase with their times, password, locked and frozen state) and
whether a host protected area or a device configuration overlay is supported or set; READ NATIVE MAX ADDRESS EXT and
DEVICE CONFIGURATION IDENTIFY then say how many sectors are hidden past the reported capacity, which neither the
overwrite nor the operating system reaches (this version reports them and does not reset them). All three are
commands that only read. The recommendation is an NVMe sanitize that Windows can send to a data disk, a bootable
environment or vendor tool where desktop Windows cannot pass the command (SATA SSDs: ATA Sanitize and Secure Erase
are WinPE-only, and Secure Erase on flash is a Clear, not a Purge, by NIST SP 800-88 Rev. 1; the recommendation names
the methods the drive offers and how to clear a frozen state), or the Full
overwrite for rotational disks, USB bridges and RAID volumes (whose members a firmware command does not reach). The
window shows the same under "Firmware (read-only)" for a physical disk:

```bash
cargo run -p sp-cli -- firmware 3
```

Run the drive's own NVMe sanitize (Windows, NVMe data disks whose controller reports crypto or block erase). The
command shows the capabilities and the plan, asks for the serial number, opens the disk through the same checked
path as `wipe` (system disk refused, identity re-checked, disk offline), sends `IOCTL_STORAGE_REINITIALIZE_MEDIA`
with block erase where supported, crypto erase otherwise, and then reads the Sanitize Status log: only a log that
reports success gives the label "the drive reported success (NIST SP 800-88 Rev. 2 Purge technique)", for a crypto
erase with the conditions under which it counts as one; otherwise the report says "not a Purge" and the exit code is
1. `--dry-run` stops after the plan:

```bash
cargo run -p sp-cli -- sanitize 3 --report D:\tmp\disk3-sanitize.txt
```

Workspace layout: `crates/sp-core` (the SupperPupper engine library; `devices`, the `block` device abstraction with
its RAM and image-file backends, the read-only `bench`, the read-only `fs` layout scan, the `plan` work list with its
display-only preview, and the `report` record of a run are implemented so far), `crates/sp-cli` (binary `prioritywipe`),
`crates/sp-gui` (binary `prioritywipe-gui`; the desktop window runs the same calls, including the run after the
confirmation).
The `wipe` subcommand writes to image files and to physical disks through `devices::open_for_writing`, on Windows
and on Linux (see "Linux" below); macOS has no device layer yet. CI (`.github/workflows/ci.yml`) runs fmt, clippy, build and tests
on Windows, Linux and macOS.

### Linux

`prioritywipe list` reads `/sys/block` (the common disk names and loop devices with a backing file), the udev database
in `/run/udev/data` for the serial number, model and bus, and `/proc/mounts` and `/proc/swaps` for the mount points,
which are mapped back to whole disks through their partitions and device-mapper slaves; a disk that holds `/` or
swap is the system disk and never selectable. Disk numbers are the positions in that list, sorted by device name.
`bench`, `scan` and `plan` open `/dev/<disk>` with `O_DIRECT` and need root (`sudo`). `wipe <n>` re-checks the disk's
path, model and serial against a fresh listing, refuses the system disk and a disk whose sysfs `ro` flag is set,
unmounts every filesystem of the disk and its partitions (deepest mount point first) and switches off its swap,
refuses a disk that a device-mapper, LVM, encryption or RAID device holds (deactivate it first), and then opens it
with `O_DIRECT | O_DSYNC | O_EXCL`, so that the kernel refuses the open while anything still uses the disk. Closing
it issues `BLKRRPART`, so the kernel reads the (now empty) partition table again. The same commands run against a
loop device, which is how the Linux side is checked from this Windows machine: `scripts/linux-check.sh` builds the
command line in a privileged `rust:1-slim-bookworm` container, runs the tests, attaches a 256 MiB copy of a test
image as a loop device, runs `list`, `bench`, `scan` and `plan` on it, mounts its ext4 partition and runs `wipe
--tier full` with the typed confirmation, then checks that the partition was unmounted, that the loop file is all
zero and that the report's read-back passed (the invocation is in the script's header). Commits must be signed off (`git commit -s`, see CONTRIBUTING.md).

### What the layout scan locates

`sp_core::fs::scan` reads any `BlockDevice` and returns a `Layout`: the partitioning scheme (MBR with its
extended-partition chain, or GPT with both headers and both entry arrays), every partition with the filesystem
found in it, and a sorted list of sector-aligned regions grouped into two phases: partition tables with their
backups, then filesystem metadata with its backups. The regions are also coalesced into extents for the planner.
Nothing is written; damaged structures produce warnings instead of failures.

| Filesystem | Structures located |
|---|---|
| NTFS | boot sector and its backup at the end of the volume, `$MFT` (all extents of the base record), `$MFTMirr`, `$LogFile`, `$Bitmap`, `$UsnJrnl:$J`, the index records of every directory (the file names) |
| FAT12/16/32 | reserved area (boot sector, FSInfo, backup boot sector), every FAT copy, root directory (cluster chain on FAT32), the clusters of every subdirectory (the file names) |
| exFAT | main and backup boot regions, every FAT copy, root directory chain, allocation bitmap, up-case table, the clusters of every subdirectory (the file names) |
| ext2/3/4 | primary and backup superblocks and group descriptor tables (sparse_super, sparse_super2, meta_bg), block and inode bitmaps, initialized inode tables, journal extents (extent tree or block map), the blocks of every directory (the file names) |
| HFS+/HFSX | volume header and alternate header, allocation, extents-overflow, catalog and attributes files (header extents), journal |
| APFS | container superblock (the newest from the checkpoint area), checkpoint descriptor and data areas, container and volume object maps, volume superblocks, every node of each unencrypted volume's file-system tree |
| Btrfs | superblock copies, system chunks, metadata chunks from the chunk tree (this device's stripes) |
| XFS | AG headers and B-tree roots of every allocation group, internal log, every inode chunk (from each group's inode B-tree), the blocks of every directory |
| ZFS | the four vdev labels |
| LUKS1/2, LVM2, Linux RAID, swap | headers, key slots, metadata areas |
| ReFS, BitLocker, classic HFS | recognized; boot sector or header only |

For NTFS the scan also walks the master file table once and records, for every file in use whose content lies
outside its record, the first extent of its unnamed `$DATA` stream (offset and length, cut to the file's content
rounded up to whole clusters) and the file's size: `Layout::file_heads`, sorted by offset, what phase 3 of a
sanitization overwrites. A sparse run at the start of a file is skipped, an attribute list is followed to the
extension record that holds the stream, records not in use and the system files are left out, and files whose
content is resident in the `$MFT` are only counted (`Layout::resident_files`), because the metadata phase already
covers them. For FAT12/16/32 and exFAT the directory tree is walked from the root and every file's first contiguous
run of clusters is recorded, found through the first FAT, or taken as the whole file when its exFAT stream entry says
it has no FAT chain; deleted entries, long-name entries and the volume label are skipped. For ext2/3/4 the used part
of every initialized inode table is read and every regular file with content gives its first extent: the first
initialized extent of its extent tree, or the first run of its block map continued into the single-indirect block;
files with inline data are counted as resident. For HFS+ the leaf nodes of the catalog B-tree give every file's name
and the first extent of its data fork. For XFS every in-use inode in extents format found through the inode B-trees
gives a regular file's first extent; XFS names live in the directories, which are not parsed, so these files are
typed by their content signature. For Btrfs the root tree leads to the default filesystem tree and every subvolume,
whose inode items, inode refs (names) and extent data at offset 0 give the first extent, mapped through the chunks;
inline extents count as resident and shared extents are recorded once. For APFS each unencrypted volume's
file-system tree gives every regular file's first extent with the name and size from its inode; an encrypted volume
is reported, not walked. The containers (LUKS, LVM, md, ZFS, ReFS, BitLocker) are not walked for files.

Every head also gets the extension of the file's name and a type class (`sp_core::filetype`): documents (office
files, PDF, text, CSV, mail, databases, keys and certificates, source code), archives and disk images, images,
videos, audio, and other files. The name comes from the NTFS `$FILE_NAME` attribute (the long name before the 8.3
one), the FAT long-name entries (or the 8.3 name when their checksum does not match), the exFAT name entries, or the
ext directory blocks, which are read after the inode walk (at most 256 MiB of them). A file whose name gives no known
type is classified by the signature at the start of its content (PDF, OLE and Office Open XML documents, PST,
SQLite, KeePass, PEM, ZIP, RAR, 7-Zip, gzip, xz, tar, VHDX, JPEG, PNG, HEIF, MP4, Matroska, AVI, MP3, FLAC and
others, and plain text): one sector read per file, for at most 4096 files. `scan --files` lists the heads with their
extension and type and counts them per type; the report records the counts.

`scan --names` (`fs::scan_with_names`) also keeps each file's full path, in a field that is never serialized. FAT
and exFAT carry the folder path down their directory walks; NTFS, HFS+, APFS, ext and Btrfs store a parent folder
number per file, so their folders are collected during the walk and the paths resolved after it. A path that
starts with `?/` has a folder above it that the walk did not find. XFS heads have no names. The ordinary scan keeps
no names, so a wipe or a plan never holds them in memory.

### How the planner orders the work

`sp_core::plan::build` turns the benchmark, the layout scan and a tier into a `Plan`: the phases in running order,
each a list of sector-aligned, non-overlapping write items sorted by offset (the LBA-sorted, coalesced write plan of
docs/02); phase 3 is sorted within each file type and runs the types in priority order. The time model is the sequential rate from the benchmark (in a run, from the write calibration
made after the confirmation; `plan::build_calibrated`) plus one access time per write, taken from the random-read
IOPS (in the free-space plan, whose writes go in offset order, from the reads in ascending order when they are
faster).

1. Partition tables and their backups (phase 1), then filesystem metadata and its backups (phase 2): the regions of
   the scan coalesced into extents; a gap between two structures that costs less to write than a separate access
   (at most 1 MiB) is written through. When a phase does not fit the remaining budget, its smallest structures are
   kept, so boot sectors, superblocks and tables come before large journals.
2. When one sequential pass over the rest of the device fits the remaining budget, it follows as phase 5 ("remaining
   content") and covers every file anyway. Otherwise the file heads come next (phase 3), type by type in priority
   order: the extensions given with `--priority-ext` (or in the window) first, then documents, archives, images,
   videos, audio and other files. First the first 4 KiB (at least one allocation unit) of every file of each type in
   turn; when that does not fit, an evenly spaced subset of the type where the budget runs out, and nothing of the
   types after it. When the first bytes of every file fit, the files go deeper: first the files whose content can be
   recovered past their first bytes (ZIP containers such as docx and xlsx, databases and mail stores, plain text,
   MPEG and MP3 streams), type by type, then every other file type by type, each to the largest step of a ladder
   from 4 KiB to 1 GiB, or the whole first extent, that still fits. A spreadsheet or a text file is thus covered
   whole before a photo gets more than its header. The writes run type by type, each file in one write; a file is never written
   past its first extent, and heads closer together than one access time's worth of data are written through as one
   write. The plan's notes and `Plan::file_classes` say what each type gets.
3. The rest of the device, after that, as evenly spaced stripes that use up the budget (phase 4). A stripe is long
   enough to keep the access time a small share of each write (1 MiB to 64 MiB, larger when there would be more than
   50,000 stripes) and starts on a 1 MiB boundary where the content allows it.

The plan records the coverage, the estimate per phase and in total (never more than the budget), whether every
sector is covered, and the standards label: only the Full tier, which has no time limit, is labelled the Clear
technique of NIST SP 800-88 Rev. 2, with what the pass cannot reach on the device (the spare areas of flash, areas
hidden by an HPA or DCO); a time tier whose complete pass is estimated to fit says so and keeps its time limit. The
report stores the plan without its items (`PlanSummary`); `plan --json` prints the whole work list.

### How a plan is executed

`sp_core::write::execute` overwrites the items of a plan on a `BlockDevice` with a zero-filled buffer, phase by phase
in running order, and flushes the device at the end of every phase. It refuses a plan built for another device
(capacity or sector size) before writing anything. The run stops when the budget counted from its start runs out,
when the device reports an error (recorded with the offset and length of the failed write) or when the caller's
progress callback asks for it; the callback is called at the start and the end of every phase and at least every
250 ms in between with the phase, the bytes written, the average rate and the time left. The outcome holds one
`PhaseRecord` per phase that started (bytes written, complete or stopped early) and goes into the report with
`Outcome::record_in`, which also replaces the plan's label by an honest "interrupted" label when the run stopped
early. `Outcome::verify` reads back a sample of the written sectors (evenly spaced, in offset order) and records how
many held zeros; a failed check gives the "not verified" label. `prioritywipe wipe` and the window's sanitize button run it on image files and, on Windows, on physical disks
opened through `devices::open_for_writing`.

### Overwriting only the free space (keeping the files)

For a stick or a disk that is handed on with files on it, `prioritywipe free-space` keeps every file of one volume
(FAT, exFAT or NTFS) and overwrites what deleted files left behind, within the same time tiers:

1. the records that still name deleted files (FAT and exFAT directory entries, free NTFS MFT records and the old
   entries left in the unused space of NTFS directory indexes and records in use; `--no-ntfs-records` leaves the
   NTFS ones alone), so undelete tools list nothing;
2. the starts of deleted files, directories first, then documents, archives, images, videos, audio and other files,
   newest first: one cluster of each (where the file's signature is), then 64 KiB, then the rest of text, database
   and container files, so carving tools recognise nothing;
3. the rest of the free space, coarse to fine when it does not all fit, so an early end leaves no large untouched area;
   on flash that is mostly empty and writes slower than it reads, each chunk is read first and only its pieces with
   data are written, which lets a budget reach further.

When the plan is done before the budget runs out, the run goes on until the deadline with what the budget left out,
in the same order, and the report says how much more it covered.

```
prioritywipe --image stick.img free-space --dry-run --list-deleted
prioritywipe --image stick.img free-space --tier standard --check-files
prioritywipe free-space 2 --partition 1 --tier full
prioritywipe free-space --online C:\ --tier standard
prioritywipe free-space --online /media/stick --tier full --trim
```

The volume is analysed again after it is locked (Windows: only that volume is locked and dismounted; Linux: it is
unmounted and opened exclusively), USB disks, removable media and cards are checked for counterfeit capacity
(markers written a power of two apart must read back, or the run is refused before it overwrites anything; also
`--probe-capacity`), a write calibration of the tier's window (zeros over the largest free parts of deleted
files, then the largest free extents) times the plan with the measured write speed instead of the preview's read
estimate, every write is checked against the free clusters of that analysis, record patches
are written only over the bytes they were planned for, and afterwards the allocation structures and the metadata of
the files must be byte-identical (`--check-files` also compares every byte outside the free space). The report says
how many records were removed, how much free space was overwritten, and what a free-space overwrite cannot reach
(Recycle Bin, trash folders, shadow copies, the NTFS change journal, page and hibernation files); it never holds the
names of deleted files. It is not a sanitization of the disk, and its label says so. The window offers the same as
"Free space only (keeps your files)". Results with standard recovery tools: [docs/07](docs/07-free-space-verification.md);
the specification: docs/03 section 5.

On the disk of the running system the offline mode takes a data partition named with `--partition` and refuses the
system's own volume and its boot, reserved and recovery partitions.

`--online` works through the filesystem of a mounted volume instead, any filesystem and the running system's volume
too, without taking it out of use: files of zeros fill the free space (leaving 2 GiB on the system's volume) and are
deleted again; on NTFS small files first take over the free MFT records, where the names and small files of deleted
files are kept. The filesystem chooses the places, so there is no order, and its other records of deleted files
(directory entries, indexes, inodes) keep their names; the offline mode removes those too. In the window, the
free-space mode has an Offline and an Online switch, and the system disk can be selected there for its free space.

## Releases

`.github/workflows/release.yml` builds a release when a tag `v<version>` is pushed; the tag must match the
workspace version in `Cargo.toml`. For each target (Windows x64, Linux x64, macOS on Apple silicon and Intel) it
runs the tests, builds `prioritywipe` and `prioritywipe-gui` with `cargo build --release --locked` (on Linux with
`cargo zigbuild` against glibc 2.17, so the binaries run on CentOS 7, Debian 10 and later; the window links only the
C library and loads X11, Wayland and GL at run time), signs them when the certificates are configured, and packs
them with LICENSE and README.md into `prioritywipe-<version>-<target>.zip` (Windows) or `.tar.gz`
(`scripts/package-release.sh`). A last job writes `SHA256SUMS.txt`, submits every archive to VirusTotal
(`scripts/virustotal.sh`), fills the package-manager templates in `packaging/` (winget portable-zip manifests, a
Scoop manifest with `checkver` and `autoupdate`, a Chocolatey `.portable` package and an AUR `-bin` PKGBUILD) with
the release's sums into `package-manifests.zip` (`scripts/package-manifests.sh`), and creates a **draft** GitHub
release with the archives, the sums, the manifests and notes that list the signing state, the sums and the
VirusTotal links. Nothing is published until the draft is reviewed and published by hand; the manifests are then
submitted by hand. Started by hand (workflow_dispatch), the workflow runs everything except the
release and keeps the sums, notes and manifests as an artifact.

The notes start with the version's section of `CHANGELOG.md`, and the run stops when there is none. Versions before
1.0 and versions with a suffix such as `1.0.0-rc.1` are marked as a pre-release. To release, set the version in
`Cargo.toml`, add its section to `CHANGELOG.md`, commit, then tag and push the tag:

```bash
git tag -a v0.9.0 -m "PriorityWipe 0.9.0"
```

```bash
git push origin v0.9.0
```

Signing switches on with repository secrets; without them the binaries are
unsigned and the release notes say so:

| Platform | Secrets | What the workflow does |
|---|---|---|
| Windows | `WINDOWS_CERTIFICATE_PFX` (base64), `WINDOWS_CERTIFICATE_PASSWORD`; variable `TIMESTAMP_URL` (default Certum) | Authenticode with SHA-256 and an RFC 3161 timestamp, then `signtool verify` |
| macOS | `APPLE_CERTIFICATE_P12` (base64), `APPLE_CERTIFICATE_PASSWORD`, `APPLE_SIGNING_IDENTITY`, `APPLE_ID`, `APPLE_TEAM_ID`, `APPLE_APP_PASSWORD` | Developer ID signature with the hardened runtime, then notarization with `notarytool` |
| all | `VT_API_KEY` | VirusTotal submission of every archive |

A certificate that lives only on a smart card or in a cloud signing service, such as the Certum Open Source card
or SimplySign, cannot be exported as a PFX; such a build is signed on the owner's machine with `signtool` and
uploaded to the draft release in place of the unsigned archive, with new sums. SignPath Foundation signs through
its own GitHub action, which would replace the Windows signing step.

### Testing the signing step

Until the real certificate exists, a self-signed one tests the whole Windows signing path: the signature, the
timestamp, packaging and checksums. It gives no trust: Windows treats such a build like an unsigned one, so it is
never distributed. Make it outside the repository (Git Bash; the private key stays only inside the password-protected
PFX, and nothing is added to the Windows certificate stores):

```bash
openssl rand -hex 24 > password.txt
```

```bash
MSYS_NO_PATHCONV=1 openssl req -x509 -newkey rsa:3072 -sha256 -days 365 -nodes -keyout key.pem -out cert.pem -subj "/CN=PriorityWipe TEST signing - not for distribution" -addext "keyUsage=critical,digitalSignature" -addext "extendedKeyUsage=codeSigning"
```

```bash
openssl pkcs12 -export -inkey key.pem -in cert.pem -out test-signing.pfx -passout file:password.txt && rm key.pem
```

Sign a local release build the way the workflow does, then check it; `Get-AuthenticodeSignature` reports
`UnknownError` (the test root is not trusted) but shows the signer and the timestamp, and `signtool verify /pa`
refuses the chain by design:

```powershell
signtool sign /f test-signing.pfx /p (Get-Content password.txt) /fd SHA256 /tr http://time.certum.pl /td SHA256 prioritywipe.exe prioritywipe-gui.exe
```

In GitHub, put the PFX as base64 (`[Convert]::ToBase64String([IO.File]::ReadAllBytes('test-signing.pfx'))`) into
`WINDOWS_CERTIFICATE_PFX`, the password into `WINDOWS_CERTIFICATE_PASSWORD`, and set the repository variable
`SIGNING_TEST=true`. The workflow then checks that each binary carries a signature and a timestamp instead of a
trusted chain, the release notes say "test signature, not for distribution", the build is kept as an artifact, and a
tag run creates no release and fails at its last step. For the real certificate replace both secrets and delete the
variable; with Azure Artifact Signing the PFX step is replaced by Microsoft's signing action instead.

## Testing without real drives

The engine reads and writes through one interface, `sp_core::block::BlockDevice`, so the same code runs on three
kinds of storage. Development and testing climb these layers in order; real drives come last.

1. **In-process virtual disks** (`MemDisk`, a zero-filled RAM buffer; `FileDisk`, an image file) for unit tests and
   CI: no privileges, no hardware, runs on every OS. `cargo test --workspace` covers round trips, alignment and range
   checks, a benchmark on a 64 MiB RAM disk and a plan preview on an image. The CLI uses the same backend with the
   global `--image <path>` option: a missing image is created zero-filled (`--image-size <MiB>`, default 256), `list`
   shows it as virtual disk 0, `bench`, `scan` and `plan` run against it without elevation (also with `--report`),
   `wipe` still refuses. On an image smaller than 192 MiB the benchmark samples chunks of a third of the image, so
   the small filesystem images made by the standard tools work too.

   ```bash
   cargo run -p sp-cli -- --image D:\tmp\test.img list
   ```

   ```bash
   cargo run -p sp-cli -- --image D:\tmp\test.img bench
   ```

   ```bash
   cargo run -p sp-cli -- --image D:\tmp\test.img scan --regions
   ```

   The layout scan's own tests build MBR, GPT and filesystem images in memory from the on-disk formats (see
   `crates/sp-core/src/fs/fixtures.rs`). Images made by the standard tools (`mkntfs`, `mkfs.fat`, `mkfs.exfat`,
   `mkfs.ext4`, `mkfs.btrfs`, `mkfs.xfs`, `sgdisk`, `sfdisk`, for example in an Alpine container) are the second
   check: `scan --image <file>` against the tools' own layout dumps. For the file heads, files are put into such
   images without mounting them (`ntfscp` for NTFS, `mcopy` for FAT, `debugfs -w` for ext; exFAT through a
   loop-device mount in a privileged container) and the reported heads are compared with what `ntfsinfo -v -F`,
   `mshowfat` and `debugfs -R stat` print, or with the bytes found at the reported offsets.

   ```bash
   cargo run -p sp-cli -- --image D:\tmp\test.img plan --tier quick --dry-run --items
   ```

2. **An attached VHDX** (Windows, elevated prompt) for end-to-end runs through the physical-disk code path:
   `scripts\test-vdisk.ps1` creates a small expandable VHDX on D: with diskpart, attaches it without initialization
   (no partition table, no volume, nothing mounted) and prints the disk number that `prioritywipe list` assigns to it
   (bus type `virt`, model "Msft Virtual Disk"). `bench <n>` and `plan <n>` then exercise `\\.\PhysicalDriveN`
   exactly as they will on real hardware, while only the VHDX file is ever written. `scripts\test-vdisk.ps1 -Remove`
   detaches and deletes it. `scripts\test-wipe-vdisk.ps1` (elevated) goes the whole way: it creates and attaches a
   VHDX, puts an NTFS volume with a marker file on it, checks that the disk number really is that virtual disk of
   the expected size with the test volume, runs `prioritywipe wipe <n>` with the typed confirmation, scans the disk
   afterwards, prints the report and detaches and deletes the VHDX. On Linux `scripts/linux-check.sh` does the same
   on a loop device inside a container, read-only steps and the overwrite; macOS will use `hdiutil attach
   -nomount` the same way.

   What each tier leaves recoverable is measured by `scripts/verify-recovery.sh`, in a privileged Debian
   container: it builds a GPT image with an NTFS volume of known files, overwrites one copy per tier and runs
   TestDisk, ntfsls and PhotoRec against every copy and the original. Because the image is small, the planner is
   told to assume a slow device with the image-only options `--assume-throughput <MiB/s>` and `--assume-iops <n>`
   (scaled from a simulated 2 TB hard disk), so each tier gets the share of the content it would get on that disk.
   The results are recorded in [docs/06-verification.md](docs/06-verification.md).

3. **Real disks**, later, on a USB dock with drives that hold nothing of value: first `list`, `bench` and `plan`
   (read-only), then sanitization runs with verification by standard recovery tools after each tier. The system disk
   is refused at every layer.

### Windows build notes

- The Rust toolchain lives on D: (`RUSTUP_HOME=D:\rust\rustup`, `CARGO_HOME=D:\rust\cargo`, user environment
  variables) because C: had no free space; `D:\rust\cargo\bin` is on the user PATH.
- rustc links with MSVC. If the build stops with `LNK1104: cannot open file 'msvcrt.lib'`, the Visual Studio
  instance it picked lacks the desktop x64 libraries; run cargo through `scripts\cargo-msvc.ps1 <cargo args>`, which
  uses vswhere to enter the environment of the instance that has the full C++ x64/x86 build tools. Put a `--` right
  after the script name when the cargo arguments contain `-p` or their own `--`, for example
  `scripts\cargo-msvc.ps1 -- clippy --workspace --all-targets -- -D warnings`.
- Shells started by editors or agents may not carry the user environment variables; set `RUSTUP_HOME` and
  `CARGO_HOME` in the shell first if cargo reports that no default toolchain is configured.
