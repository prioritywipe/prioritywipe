# 02 — SupperPupper engine: prior art and sanitization design (summary)

*Copied from the approved plan of 2026-10-28 (condensed version of the technical research report). Context: PriorityWipe is an open-source media-sanitization utility for the owner's own drives, NIST SP 800-88 / IEEE 2883 category. Vocabulary note: "Quick" tiers are a degradation strategy and are labelled as not a NIST Clear; Full = Clear; firmware sanitize = Purge.*

## Prior-art verdict and engine design

**Verdict: nothing on the market implements the full idea** (benchmark → pick a time budget → parse the live
filesystem → destroy partition tables + backups, FS metadata + backups, the head of every file, then stripes, then
full pass). The ingredients exist separately; the orchestration/policy layer is new. Closest neighbours:
- `diskpart clean` (Windows): overwrites only MBR/GPT structures. `wipefs -a`: erases FS *signatures* only.
  `sgdisk --zap-all`: partition tables only. None are FS-aware, none have a time budget.
- HDShredder Professional (Miray): manual "area deletion" = nearest commercial analog, but manual, not prioritized.
- Active@ KillDisk Pro: *verification* is percentage-based; the wipe is full-disk.
- Patents US 7,571,176 / 8,099,437 / 8,782,089 ("Selective file erasure using metadata modifications"): prior art for
  the *metadata-first* idea in the abstract. Not a blocker for shipping (no filing planned), but worth knowing.
- Academic: Reardon, Basin, Čapkun, "SoK: Secure Data Deletion" (IEEE S&P 2013) — taxonomy, no time-budget idea.

**Recommended wipe pipeline (HDD):**
- Phase 0 (no writes): enumerate disks, refuse system/boot disk, read model+serial for typed confirmation, detect
  rotational/SSD/bus type, 5–10 s benchmark (256 MB sequential at start/middle/end + 2 s random 4K/64K IOPS +
  SMR cliff detection), parse all partitions/filesystems **read-only** and build an LBA-sorted, coalesced write plan.
- Phase 1: partition tables incl. backups (GPT protective MBR, header LBA1, entries LBA2-33, **backup entries +
  header at last LBA**; MBR + EBR chain).
- Phase 2: FS metadata + backups (highest value per byte): NTFS boot sector + **backup boot sector at last sector of
  volume**, `$MFT` (LCN from boot sector offset 0x30, do not assume 786432), `$MFTMirr` (offset 0x38), `$LogFile`,
  `$Bitmap`, `$UsnJrnl`; FAT32 boot + FSInfo + backup boot (sector 6) + both FATs + root dir; exFAT main + backup boot
  regions (sectors 0-23), FAT, allocation bitmap, up-case table, root dir; ext2/3/4 primary superblock (offset 1024)
  + sparse_super backups (groups 0, 1, 3^n, 5^n, 7^n) + group descriptors + inode tables + journal; HFS+ volume header
  (1024) + alternate header (1024 bytes before end) + catalog/extents/attributes forks; APFS block 0 + whole checkpoint
  descriptor/data areas + omap; Btrfs superblocks at 64 KiB / 64 MiB / 256 GiB; XFS per-AG superblocks; ZFS 4 labels.
- Phase 3: first N KB of every file (N ≥ one cluster, scale up with budget, per-type: full-extent overwrite for
  ZIP-container formats like DOCX/XLSX, databases, plaintext — fixed-N does not defeat those).
- Phase 4: striped overwrite of remaining content regions (prefer regions known to hold file data).
- Phase 5: full single pass if budget remains (= the NIST 800-88 Clear technique on HDD; one pass is enough per NIST and
  Wright/Kleiman/Sundhar 2008). Reset HPA/DCO first (like Jetico BCWipe).

**Why LBA sorting is the crux:** HDD random writes ≈ 75–100 IOPS. 500k files × 64 KB heads unsorted ≈ 83 min; sorted and
coalesced ≈ 3.5 min at 150 MB/s (~24× difference).

**Budget math at 150 MB/s:** 5 min ≈ 45 GB, 20 min ≈ 180 GB, 60 min ≈ 540 GB. Full pass: 1 TB ≈ 1.9 h, 4 TB ≈ 7.4 h,
8 TB ≈ 15 h. So on big disks the 5-min tier = P1+P2+P3 (everything that collapses "named file tree + easy carving"
into "hard fragment carving"); the 60-min tier on a 1 TB disk is nearly a full pass.

**SSD/NVMe decision tree (overwriting flash is slow AND not guaranteed; corrected 2026-11-29 from the NIST text):** NVMe →
Sanitize, block erase before crypto erase, else Format NVM; SATA SSD → ATA SANITIZE (block erase) else Secure Erase, which
on flash is only a Clear (Rev. 1, Table A-8, which advises against the Enhanced mode without the manufacturer's word);
self-encrypting/Apple → crypto erase, a Purge technique only if the data was always encrypted with strong keys (Rev. 2,
section 3.2); handle the "frozen" state: suspend/resume or hot-replug; eMMC → mmc sanitize; fallback → single-pass overwrite
= Clear technique only, say so.

**What the quick tier does NOT defeat (must be honest in UI/docs):** ZIP-container formats (DOCX/XLSX/PPTX have a
`PK` header before every member), plaintext/CSV/logs, periodic-sync media (MP3/MPEG-TS), SQLite/DB internals, and all
content past N until Phases 4/5 reach it. Validate the quick tier against Recuva, PhotoRec, TestDisk, Disk Drill,
EaseUS, R-Studio, DMDE.

**Labels to use:** "Quick (5 min)" = defeats standard recovery tools, *not* a NIST Clear; "Full" = the NIST 800-88
Clear technique, with its limits; firmware block erase (status log reports success) = a Purge technique. Never say
"unrecoverable" for partial tiers; never advertise DoD 5220.22-M passes as a feature (obsolete).

**NIST SP 800-88 Rev. 2** (final 2025-09-26, read 2026-11-29 with its FAQ of 2026-07-16; IEEE 2883 not read): Clear
covers all user-addressable locations, one pass suffices (3.1.1, FAQ Q6). It removed the tables per device and points to
IEEE 2883 (appendix D). Verification checks that the technique completed, sampling is not required (4.5.1); validation,
the decision that the result is good enough for the data, is the organization's (4.5.2). So a label names the technique
used and never claims the outcome.

**OS gotchas:**
- Windows: open `\\.\PhysicalDriveN` as admin with `FILE_FLAG_NO_BUFFERING|FILE_FLAG_WRITE_THROUGH`, sector-aligned
  I/O; writes inside a mounted volume fail with ERROR_ACCESS_DENIED unless each volume is `FSCTL_LOCK_VOLUME` +
  `FSCTL_DISMOUNT_VOLUME` and the handle is held for the whole wipe; or take the disk offline via
  `IOCTL_DISK_SET_DISK_ATTRIBUTES` (Set-Disk -IsOffline). `IOCTL_DISK_DELETE_DRIVE_LAYOUT` + `IOCTL_DISK_UPDATE_PROPERTIES`
  afterwards. Detect SSD via `StorageDeviceSeekPenaltyProperty`, bus type/serial via `StorageDeviceProperty`.
  **ATA Secure Erase is WinPE-only since Windows 8**; NVMe Sanitize via `IOCTL_STORAGE_PROTOCOL_COMMAND` only on
  Windows 11 / Server 2022 desktop; `IOCTL_STORAGE_REINITIALIZE_MEDIA` = NVMe crypto-erase for data disks. So on Windows
  desktop: HDD overwrite + NVMe crypto-erase; everything else needs a bootable environment or vendor tool.
- Linux: root, `O_DIRECT` with sector-aligned buffers (`BLKSSZGET`), unmount + swapoff, `BLKRRPART` after,
  `/sys/block/*/queue/rotational`, `lsblk -J`; hdparm / nvme-cli / blkdiscard for firmware paths.
- macOS: `diskutil unmountDisk`, write `/dev/rdiskN`, sudo + Full Disk Access; internal disks on T2/Apple Silicon are
  always-encrypted → "Erase All Content and Settings" is the sanctioned path; external SSD → APFS encrypted + erase.

**Reusable parsers:** libtsk/The Sleuth Kit (C, all target filesystems incl. APFS/exFAT/HFS+, gives file→extent maps;
mixed IPL/CPL/GPL/MIT licence — audit); Go: diskfs/go-diskfs (MIT; MBR/GPT/FAT32/ext4), Velocidex/go-ntfs (Apache-2.0);
Rust: `ntfs` (MIT/Apache, stale ~3 y), `fatfs` (MIT), `ext4-view` (MIT/Apache), APFS crates immature.

