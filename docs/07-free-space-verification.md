# 07 — Verification of the free-space overwrite

What `prioritywipe free-space` leaves for recovery tools, measured with `scripts/verify-free-space.sh` (PriorityWipe
0.1.0, The Sleuth Kit 4.12, PhotoRec 7.1, ntfs-3g 2022.10, dosfstools, exfatprogs, Debian 12 container). The
script is the method; this page is its record. Re-run it after any change to the free-space analysis, planner or
runner and update the tables.

The free-space overwrite keeps every file of a volume and overwrites what deleted files left behind: the records
that name them (directory entries, MFT records), the clusters where they started, then the rest of the free space.
It is for a stick or a disk that is handed on with files on it. It is not a sanitization of the disk: the files
that stay are readable, and flash memory keeps spare blocks that no overwrite through the filesystem reaches.

## Method

1. **Known files**, each tagged with a unique marker: a *keep set* of 40 files (`WCK-nnnnn`) and a *delete set* of
   115 files (`WCD-nnnnn`), 79 MB in total:

   | Kind | Keep set | Delete set | Where the marker sits |
   |---|---|---|---|
   | JPEG (noise image, 200 to 1000 pixels a side) | 15 | 40 | comment segment in the header |
   | PNG (noise image) | 5 | 15 | text chunk |
   | ZIP (stored random data, 50 KB to 3 MB) | 5 | 15 | member name, at the start and at the end |
   | Text (1 KB to 380 KB) | 15 | 35 | on every line |
   | Small text (under 200 bytes) | | 10 | on every line; resident in the MFT record on NTFS |

   A third of the names are long ("Holiday photo WCD-00042.jpg"). The keep set lies in the root and in a folder
   `Keep`; the delete set in the root, in a folder `Old` that stays, and in a folder `Gone` that is deleted whole.

2. **Images.** For each of FAT16, FAT32 (512-byte clusters), exFAT (4 KiB clusters) and NTFS (4 KiB clusters): a
   256 MiB disk image with a GPT and one partition, formatted with mkfs.vfat, mkfs.exfat or mkntfs, filled through
   the filesystem driver (a loop mount; ntfs-3g for NTFS), unmounted so that everything reaches the image, mounted
   again, the delete set removed (`rm`, and `rm -r` for `Gone`), unmounted. That image is the *original*.

3. **Simulated disk.** On a 256 MiB image every tier would cover all free space, which hides the order of the
   stages. The timed tiers are therefore planned as if the image were part of a 2 TB hard disk at 150 MB/s and 100
   IOPS (`--assume-throughput`, `--assume-iops`), so Quick gets the share of the free space it would get on that
   disk: about 2%. The writes themselves run at full speed.

4. **Overwrite.** One copy of the original per tier, overwritten with
   `prioritywipe --image <copy> free-space --partition 1 --tier <tier> --check-files` (on NTFS with the NTFS patches)
   after the typed file-name confirmation. Each run writes its JSON report, which records the check after the run.

5. **Recovery attempts** on the original and on every copy, all on the partition:
   - fsck: `fsck.vfat -n`, `fsck.exfat -n`, `ntfsfix -n`;
   - the keep set read back through a read-only mount and compared by SHA-256, and its markers in the raw partition;
   - The Sleuth Kit: `fls -r -d` (names of deleted files the directories and the MFT still list) and `tsk_recover`
     (deleted files restored: byte-identical to a deleted original, or holding one of its markers);
   - on NTFS, `ntfsundelete -s` (deleted files it lists);
   - PhotoRec, every file family, 512-byte block size: files carved byte-identical to a deleted original, and
     deleted originals whose marker appears in any carved file;
   - a raw scan of the partition for delete-set markers as ASCII (file content) and as UTF-16 (file names on NTFS
     and exFAT; FAT splits long names into 13-character pieces, so they show 0 there and are covered by fls);
   - the records of deleted files that PriorityWipe's own analysis finds before the run, and finds left after it.

The files are generated afresh for every run (noise images, random archives), so the counts of the originals and of
PhotoRec's carved files vary a little from run to run.

## Results (fourth run, 2026-10-31, current planner and NTFS patches)

Cells count delete-set files (115) unless they say otherwise. "Records" is what PriorityWipe's own analysis reports:
records of deleted files found before the run, removed by it, and found again after it.

| Filesystem | Run | Free space overwritten | fsck | Kept files intact | fls -d: deleted names | tsk_recover: restored intact | ntfsundelete | PhotoRec: intact / with a marker | Markers in the raw partition | Names in UTF-16 | Records found / removed / left |
|---|---|---|---|---|---|---|---|---|---|---|---|
| FAT16 | original | — | clean | 40 of 40 | 115 | 115 | n/a | 93 / 93 | 115 | n/a | 86 |
| FAT16 | Quick | 2.4% | clean | 40 of 40 | 0 | 0 | n/a | 0 / 17 | 60 | n/a | 86 / 86 / 0 |
| FAT16 | Full | 100% | clean | 40 of 40 | 0 | 0 | n/a | 0 / 0 | 0 | n/a | 86 / 86 / 0 |
| FAT32 | original | — | clean | 40 of 40 | 89 | 115 | n/a | 92 / 94 | 115 | n/a | 86 |
| FAT32 | Quick | 2.5% | clean | 40 of 40 | 0 | 26 | n/a | 26 / 39 | 65 | n/a | 86 / 86 / 0 |
| FAT32 | Full | 100% | clean | 40 of 40 | 0 | 0 | n/a | 0 / 0 | 0 | n/a | 86 / 86 / 0 |
| exFAT | original | — | clean | 40 of 40 | 115 | 115 | n/a | 93 / 93 | 115 | 71 | 86 |
| exFAT | Quick | 2.4% | clean | 40 of 40 | 0 | 0 | n/a | 0 / 30 | 60 | 0 | 86 / 86 / 0 |
| exFAT | Full | 100% | clean | 40 of 40 | 0 | 0 | n/a | 0 / 0 | 0 | 0 | 86 / 86 / 0 |
| NTFS | original | — | clean | 40 of 40 | 114 | 114 | 115 | 100 / 100 | 115 | 115 | 116 |
| NTFS | Quick | 2.3% | clean | 40 of 40 | 0 | 0 | 0 | 0 / 27 | 60 | 0 | 116 / 116 / 0 |
| NTFS | Full | 100% | clean | 40 of 40 | 0 | 0 | 0 | 0 / 0 | 0 | 0 | 116 / 116 / 0 |

Re-run on 2026-11-03 after stage 1 moved to windows of nearby patches: every cell the same or within PhotoRec's
run-to-run variation, the filesystems clean and every kept file intact; on NTFS the 163 patches of stage 1 went out in
8 writes. Quick covered 2.2 to 2.4% of the free space instead of 2.3 to 2.5%, since stage 1 is now priced higher.

Every run ended with exit code 0 and a passed check: allocation structures and the metadata of the files
byte-identical, every patch and the sampled free space read back as planned, and with `--check-files` every byte
outside the free space unchanged. All 40 kept files read back intact after every run, and all 40 keep-set markers
are still in the raw partition. Records found are fewer than deleted files because the files of the deleted folder
`Gone` are listed in its own clusters, which are free space; the analysis follows that folder and finds them too
(116 deleted files with a free start on FAT16 and exFAT). On NTFS the run also cleared the old entries that 47
directory index blocks and MFT records in use still held in their unused space (`--ntfs-records`).

What the run shows:

- **Full leaves nothing of the deleted files on any of the four filesystems**: no tool lists, restores or carves
  one, no marker of one is left in the partition, and no name of one is left in UTF-16 on NTFS and exFAT.
- **Quick, about 2.4% of the free space on the simulated 2 TB disk, removes every record and every signature**: on
  FAT16, exFAT and NTFS fls, tsk_recover and ntfsundelete find nothing, and PhotoRec carves no deleted file intact.
  The bodies of 60 files are still in the untouched 97% of the free space, and PhotoRec carves fragments of 17 to
  30 of them; that is what a 5-minute budget on a 2 TB disk leaves. On a stick, where the free space is small and
  the budget is the same, Quick usually completes (the plan says so beforehand).
- **FAT32 with 512-byte clusters keeps a deleted folder's later entries after Quick.** The folder `Gone` held 30
  files; its entries filled clusters that were not contiguous, and the analysis follows a deleted directory only
  over contiguous clusters (its chain is gone). tsk_recover, which searches all free space for orphaned entries,
  restores 26 of those files after Quick, and PhotoRec carves 26 whose starts the plan did not know. Full leaves
  nothing. Real FAT32 volumes have 4 to 32 KiB clusters, where a folder's entries rarely span clusters.
- **NTFS kept 16 names in live structures until the fourth run.** `ntfscluster` placed them in the index blocks of
  the live directories (the root and `Old`) and in MFT records in use: when NTFS removes an entry from an index, or
  an attribute shrinks, the old bytes stay in the unused space behind the entries. That space is not free space,
  and the first three runs did not touch it. Since the fourth run two more NTFS patches clear it, behind
  `--ntfs-records` like the free-record patch until checked under chkdsk: the space after the entries of each index
  block, and the space after "bytes in use" of each record in use. Both keep what is in use byte for byte; ntfsfix
  finds the volume clean and the check after the run passes.

## Windows, through the volume lock (elevated VHDX, 2026-10-31)

`scripts/test-free-space-vdisk.ps1`, run by the owner from an elevated prompt, makes a 512 MiB VHDX with a GPT, an
NTFS volume of 248 MiB and a FAT32 volume next to it, both formatted by Windows. On the NTFS volume it writes 200
files to keep (one with an alternate data stream, one with a second name through a hard link), and 200 larger
files in a folder and 200 small ones in the root, which it then deletes. It runs
`prioritywipe free-space <disk> --partition 2 --tier full --check-files --ntfs-records`, which locks and dismounts only
that volume, and checks the result with Windows' own tools.

| | Offline run |
|---|---|
| Records of deleted files | 401 found, 401 removed, none skipped |
| Directory index blocks and records in use cleared of old entries | 18 |
| Starts of deleted files overwritten | 199 of 199 |
| Free space overwritten | 239.9 MB, 100%, in 2.1 s |
| Check after the run | passed: allocation and file metadata unchanged, every byte outside the free space unchanged, 419 patches and 1024 sampled sectors as planned |
| `chkdsk /scan` | no problems found (exit 0) |
| `fsutil dirty query` | not dirty |
| Kept files | 201 hashes unchanged, the alternate data stream intact |
| The FAT32 volume on the same disk | stayed mounted |

Repeated on 2026-11-04 (`bfaa183`, Windows PowerShell 5.1), after the free-record patch began to keep the record's
update sequence number (`4c1be4f`, section "Hard stops" below): the same counts (401 records removed, 18 index blocks
and records in use cleared, 199 of 199 starts, 239.9 MB of free space, 100%, in 3.7 s), the check after the run
passed, `chkdsk /scan` found no problems (exit 0), the volume not dirty, the 201 kept files and the alternate data
stream unchanged, and the FAT32 volume stayed mounted.

The NTFS patches of stage 1, behind `--ntfs-records` until this check, leave a volume that Windows' chkdsk finds
consistent; since then they are on by default (`--no-ntfs-records` leaves them out). Windows File Recovery was not installed on the test machine, so the recovery-tool results are those of
the Docker runs above. What the Docker runs could not show, found on the way:

- **A volume handle ends where the filesystem says the volume ends.** For NTFS that is its last whole cluster,
  before the backup boot sector in the partition's last sector; a read there returned nothing. The handle now asks
  for the whole partition (`FSCTL_ALLOW_EXTENDED_DASD_IO`) right after it is opened.
- **On a GPT disk Windows puts a Microsoft reserved partition first**, which Disk Management does not show, so the
  first visible volume is partition 2. `--partition` on a partition without a FAT, exFAT or NTFS filesystem now says
  what the partition is and which ones would do.
- **The NTFS log of a mounted volume is not clean**, so the preview warns that the state is checked again once the
  volume is locked. Windows leaves the log clean when it dismounts the volume, and that check passes.

With `-Mode online` the same script runs `prioritywipe free-space --online E:\ --tier full --trim` on the mounted
volume, with the same files kept and deleted:

| | Online run |
|---|---|
| MFT takeover | 768 small files took over every free MFT record |
| Free space filled | 235.4 MB of 235.7 MB (99.9%) with files of zeros, then deleted again; no fill folder left |
| TRIM | reported to the drive through the system's retrim (`defrag E: /L`) |
| `chkdsk /scan` | no problems found (exit 0) |
| `fsutil dirty query` | not dirty |
| Kept files | 201 hashes unchanged, the alternate data stream intact |
| The FAT32 volume on the same disk | stayed mounted |

The takeover leaves the MFT 256 KiB larger than before: when the last free record is taken, NTFS adds a piece to
the MFT, and it does not give that space back (50314 free clusters afterwards, against 50378 after the offline run
on the same layout).

## A real 10 TB hard disk (2026-11-03)

The same disk and volume as the fifth run of docs/06 (`scripts/verify-real-disk.sh`, stage `free`): 60,000 marked
files written through ntfs-3g on an NTFS partition over the whole 10 TB HGST, 30% of them (18,066) deleted again,
41,934 kept. One fresh volume per tier, then `prioritywipe free-space 5 --partition 1 --tier T --check-files`.

| | Original | Quick (5 min) | Thorough (60 min) |
|---|---|---|---|
| Whole run, preview to check | | 24 min | 77 min |
| Writing (the budget) | | 5 min: stopped in stage 1 | 55 min 37 s: the plan in full |
| Records of deleted files removed | | 18,066 of 18,066 | 18,066 of 18,066 |
| Starts of deleted files overwritten | | none | 15,399 of 15,399 |
| Free space overwritten | | 0 | 392.7 GB (4.0%) |
| Deleted names, fls -d / ntfsundelete | 17,681 / 18,066 | 0 / 0 | 0 / 0 |
| PhotoRec: deleted files in carved data | 14,101 | 14,101 | 0 |
| Deleted files with a marker in the raw data / a name | 18,066 / 18,066 | 15,399 / 2,075 | 0 / 0 |
| Kept files intact, ntfsfix -n | 41,934, clean | 41,934, clean | 41,934, clean |

Thorough did what the image runs showed: no deleted file left to fls, ntfsundelete, PhotoRec or a raw search, and
every kept file unchanged. Quick fell short, which the images could not show:

- **Stage 1 wrote one patch at a time.** Each of its 56,851 compare-and-write patches was read, checked and written
  on its own, about 175 a second on the hard disk, where every write waits until the disk has it. The five minutes
  ended inside stage 1: every record of a deleted file was removed, but not all patches of index blocks and records
  in use were written, and no start of a deleted file was reached. The 2,075 names still in the raw data sat in
  those patches; Thorough, which wrote them all, left none. The plan had priced stage 1 at one access per group of
  nearby patches, far too little. Since 2026-11-03 stage 1 reads the patches of a window (each at most 64 KiB past
  the one before, at most 1 MiB in all) in one read, checks each, and writes neighbouring sectors in one write; the
  plan prices every write at half an access, so on a hard disk the preview shows how much of the budget stage 1
  takes. Measured again below.
- **The runs took about 20 minutes more than their budget.** Most of it was the file check the script asks for
  (`--check-files`): it reads every byte outside the free space, here 72 GB of kept files, before the run and again
  after it. Without it, what lies outside the budget is the benchmark, the analysis and its repetition under the
  lock, and the read-back of the patches and the sample. `--check-files` now says how much it reads and about how
  long that takes.

Quick again after stage 1 moved to windows (2026-11-03, `a065971`): the same script on a fresh volume of the same
files (`STAGES=free FREE_TIERS=quick CHECK_FILES=0 MEASURE=0`), then a read-only check of the kept files against
their checksums and fls.

| Quick (5 min) | Before | After | With the time left (`5af9c4d`) |
|---|---|---|---|
| Stage 1: 56,851 record patches | not done after 5 min, about 175 a second | 46 s in 6,504 writes, about 1,240 a second | 46 s, the same |
| Stage 2: starts of deleted files | not reached | 15,399 of 15,399, 182.9 MB in 2 min 2 s | the same, done after 2 min 54 s of writing |
| Time left after the plan | none | 2 min 12 s unused | 2 min 6 s: 1.1 GB more of the deleted files' parts the budget left out |
| Writing | 5 min: the budget ran out | 2 min 48 s: the plan in full | 5 min 0 s: the plan, then until the deadline |
| Whole run, start to report | 24 min (with `--check-files`) | 3 min 42 s | 5 min 55 s |
| Deleted names, fls -d | 0 | 0 | 0 |
| Kept files | 41,934 intact | 41,934 intact (sha256 of every file) | 41,934 intact (sha256 of every file) |

The check after the run read back all 56,851 patches and 1,024 sampled sectors as planned. The plan is now on the
cautious side: it priced each access at the benchmark's random read over the whole disk (72 a second), while the
records and the starts lay in the first 870 GB, where stage 2 took under 8 ms a start. Quick ended with
2 min 12 s of its budget unused; no PhotoRec scan this time. Since then a run whose plan is done before the
deadline goes on with what the budget left out, in the plan's order, until the deadline (docs/03 section 5.4).

Measured once more with that (2026-11-03, `5af9c4d`, same script and settings, a fresh volume of the same files):
the plan was done after 2 min 54 s of writing, and the run went on with the parts of deleted files stage 2 had left
out (their first 64 KiB, then the rest of text, database and container files; about 3.6 GB in all). In the 2 min 6 s
left it wrote 1.1 GB of them, about 8.8 MB/s, and stopped at the deadline: 1.3 GB written in stage 2, 5 min 0 s of
writing in all. The free space beyond the deleted files was not reached, as the order intends. The report adds
"in the time left the run covered 1.1 GB more of the free space"; its label says "about 0%", since 1.3 GB is 0.01%
of 9.9 TB. Afterwards fls listed all 41,934 kept files and no deleted name, and every kept file matched its
checksum; the check after the run passed as before.

## Hard stops (2026-11-04)

A free-space run can end at any moment: a crash, a closed laptop, a pulled stick, a power cut. The kept files must
come through that unchanged, and a second run must be able to finish the job. Two checks.

**Every write, with sectors lost** (unit tests in `crates/sp-core/src/freespace/tests/hard_stop.rs`). A RAM disk
logs every write and flush of a Full run on the FAT16, exFAT and NTFS test volumes. The run is then replayed as if
it had stopped after each write of stage 1 (16 times each on FAT16 and exFAT, 32 times on NTFS, each time with other
sectors lost) and after 12 writes of the later stages: the writes before the last flush landed; of the writes since,
each 512-byte sector landed or not at random, as a drive with a write cache may keep them after a power cut. After
every stop: nothing outside the free space and the patches changed; the volume still reads, with its allocation
structures, its live metadata and the starts of all its files byte-identical; every NTFS record and index block that
was patched still carries its update sequence number in every sector; every patch either landed whole or is found
again; and a second Full run completes, its check passes, and it leaves no deleted file, no patch and no skipped
record.

The first version of the test found one fault. The patch that empties a free MFT record advanced the record's update
sequence number, as NTFS does when it writes a record. A stop that landed one sector of the record and not the other
left sectors that disagree on the number; NTFS takes such a record for damaged, and PriorityWipe's own analysis passed
over it without a word, so what was left of the deleted file in it stayed out of reach of later runs. The patch now
writes the record with the same number, as the patches of records in use and of index blocks already did: either
sector alone still reads, as a free record partly old and partly empty, and the next run empties it. A free record
whose sectors disagree (left by an earlier version, or by another program) is now counted among the records left
alone. The FAT and exFAT patches are one sector each and passed from the start.

**The real program, killed** (`scripts/verify-hard-stop.sh`, Debian 12 container, 128 MiB GPT images formatted and
filled by the Linux drivers: 20 files kept, 70 deleted). strace traces one undisturbed Full run (`--check-files`):
its writes to the image and the flush that ends each stage. Then, on a fresh copy each time, strace kills a run
(SIGKILL) as it starts the first, a middle and the last write of every stage, and the volume is checked as the stop
left it and again after a second Full run.

| Volume | Writes of the run: records / starts / free space | Stopped as it started write | After each stop | Records still found after the stops in stage 1 | Second run, each time | After it, each time |
|---|---|---|---|---|---|---|
| FAT16 | 3 / 149 / 40 | 1, 2, 3, 4, 78, 152, 153, 172, 192 | fsck clean, 20 of 20 kept files intact, the analysis reads | 51, 50, 20 | completed, check passed, every record left removed | fsck clean, 20 of 20 kept files intact, fls -d lists no deleted name |
| FAT32 | 11 / 111 / 32 | 1, 6, 11, 12, 67, 122, 123, 138, 154 | the same | 51, 30, 8 | the same | the same |
| exFAT | 4 / 149 / 39 | 1, 2, 4, 5, 79, 153, 154, 173, 192 | the same | 51, 50, 10 | the same | the same |
| NTFS | 4 / 148 / 43 | 1, 2, 4, 5, 78, 152, 153, 174, 195 | the same | 71, 0, 0 | the same | the same |

Before the runs fls -d listed 70, 54, 70 and 69 deleted names; an undisturbed run removed 51 records on FAT and
exFAT and 71 on NTFS. On NTFS the first write of stage 1 holds all 71 free-record patches (the MFT's records lie
together), and the next three clear old entries in records in use and in index blocks. The kill ends the process
between writes, so this check cannot tear a write; that case is the unit tests'. With the patch keeping the number,
the Windows check above passed again: chkdsk finds the volume consistent.

## A real memory card (2026-11-04)

The owner's 32 GB SD card from a GoPro in a USB card reader (disk 9, `Generic MassStorageClass`, FAT32 with
32 KiB clusters, 4.7 GB in 23 files, 26.9 GB free), with `scripts/verify-real-flash.ps1` (elevated): the SHA-256 of
every file, `bench`, a raw image of the card, a dry run, then `free-space 9 --partition 1 --tier quick --check-files`
and the same with `full`, the hashes and an image after each. The card reader reports one serial for its four slots,
so the typed confirmation was `disk 9`. The card reads at 92 MB/s and writes at 68 MB/s.

The first attempt stopped at the capacity probe: the flush of the locked, dismounted FAT volume answered "not ready"
(error 21), the system log showed no disk error, and the run refused with the probed sectors written back; the files
hashed the same afterwards. Since `b2a48e5` a locked volume whose flush answers "not ready" flushes the disk under it.

| | As it was | Quick (5 min) | Full |
|---|---|---|---|
| Writing | | 5 min 0 s: the budget ran out | 6 min 26 s: the plan in full |
| Whole run, preview to report (with `--check-files`, 5.1 GB read twice) | | 7 min 13 s | 8 min 43 s |
| Capacity probe | | 18 markers, passed | 18 markers, passed |
| Records of deleted files removed | 105 | 105 of 105 | none left to remove |
| Starts of deleted files overwritten | | 1 of 1 | none left |
| Free space overwritten | | 20.8 GB (77.4%) | 26.9 GB (100%) |
| Stage 5 sample: empty pieces, read first? | | 0%, no | 77%, no |
| Deleted names, fls -d | 105 | 0 | 0 |
| JPEG / MP4 signatures at cluster starts beyond the 15 media files on the card | 50 / 53 | 9 / 8 | 0 / 0 |
| PhotoRec: files carved, of them videos / total | 119, 49 / 20.4 GB | 35, 13 / 6.0 GB | 14, 8 / 4.1 GB |
| Kept files | 23 | 23 intact | 23 intact |

The check after each run passed (allocation and file metadata unchanged, every byte outside the free space
unchanged, the patches and 1,024 sampled sectors read back). After Full, what PhotoRec carves is the card's own
files (the same sizes as the kept videos); after Quick it still carved five deleted videos whole (670, 629, 275, 68
and 18 MB) and parts of others.

Two things the images and the hard disk could not show:

- **The estimate used the read speed.** The preview said every tier covers 100% in 4 min 53 s, the free space
  divided by the benchmark's 92 MB/s read. The card writes at 68 MB/s, so Quick ran out of time at 77%; Full needed
  6 min 26 s. On the HGST the two speeds were equal and the estimate held. The wrong estimate also chose the
  order: a plan that fits its budget writes stage 5 in offset order, so Quick left the last 23% of the free space
  as one untouched block, and the five whole videos sat there. Priced at the write speed, Quick would have known
  it does not fit and written coarse to fine in 1 MiB slots: the same 23% of the file starts would be left, but
  with a hole every MiB, so no video and few photos whole.
- **Removing the records does nothing against a carver here.** A copy of the card's image stopped after stages 1
  and 2 (killed under strace at the first write of stage 5, four writes in all, `card-12b.img`) lists no deleted
  name and finds no deleted file in the analysis, but PhotoRec carves exactly what it carves from the untouched
  card: the same 119 files, byte for byte (SHA-256 of each; only PhotoRec's own `report.xml` differs). The 105
  records were the camera's last files before a format or a deletion pass; only one still pointed at free data,
  and that cluster held no file signature any more. The 103 other file starts in the free space have no record,
  so stage 2 cannot reach them, and stage 5 removes them in proportion to its coverage (77% written, 17 of 103
  left). They lie all over the free space (2026-11-05, signatures counted per GB of the image): the card's own
  files in the first 5 GB, the deleted ones in almost every GB from 7 to 30 GB, a camera's FAT allocation going
  round the card; nothing to wipe first. The shortest
  run that leaves the usual tools nothing to list or carve is therefore stages 1 and 2 plus a pass that reads the
  free space and overwrites the clusters that start a file: on this card 26.9 GB at 92 MB/s, about 4 min 50 s
  against 6 min 26 s for Full, a gain of the write/read speed ratio (0.73 here; larger on sticks that write at
  10–20 MB/s, none on hard disks, where Full takes the same time and does more). The carver is then left with
  headerless video bodies. Not implemented yet; see docs/03 section 5.10.

## A slow USB stick (2026-11-05)

The owner's old 256 MB USB 2.0 stick (disk 10, `USB2.0 Flash Disk`, FAT16 with 4 KiB clusters, 62,721 clusters,
reads at 11.1 MB/s and writes at 6.2 MB/s, a ratio of 0.57), the slow flash the read-first thresholds were waiting
for. Its serial is the single control character 0x1F; the listing now drops such characters and the confirmation
was `disk 10` (`694c852`). `scripts/fill-flash.ps1` put 42 marked files on it (JPEG with the marker in an
application segment, text files of marker lines) and deleted 30 of them, 15 in the root and 15 with their folder;
12 files (12.4 MB) were kept, 244.7 MB free. Before the run only 87 of the 62,787 clusters were zero: the stick was
full of its earlier content. Then `scripts/verify-real-flash.ps1` with Quick and Full, and a second Quick after the
threshold change below, on the stick the Full run had left.

| | As it was | Quick (5 min) | Full on Quick's result | Quick after Full, 128 MiB threshold |
|---|---|---|---|---|
| Writing | | 47 s: the plan in full | 39 s | 28 s |
| Whole run, preview to report (with `--check-files`) | | 70 s | 62 s | 51 s |
| Estimate for the tier (from the read speed) | | 24–26 s | 22 s | |
| Capacity probe | | 10 markers, passed | 10 markers, passed | 10 markers, passed |
| Records of deleted files removed | 33 | 33 of 33 | none left | none left |
| Starts of deleted files overwritten | | 40 of 40 (28.8 MB) | none left | none left |
| Free space overwritten | | 215.9 MB (100%) | 244.7 MB (100%) | 33.6 MB written, 211.2 MB read and found empty |
| Stage 5 sample: empty pieces, read first? | | not sampled (233 MiB free, below the 256 MiB minimum) | not sampled | 100%, yes |
| Files with a test marker in the raw image: deleted / kept | 30 / 12 | 0 / 12 | 0 / 12 | 0 / 12 |
| JPEG signatures at cluster starts | 33 | 9 (the kept pictures) | 9 | 9 |
| Clusters that read as zero | 87 | | 59,810 | |
| Kept files | 12 | 12 intact | 12 intact | 12 intact |
| `fls -d`: deleted entries listed | 75 (the 30 test files and 45 older ones) | 0 | 0 | (no image kept) |
| PhotoRec: files carved, of them with a deleted test marker | 60 (193.9 MB), 30 | 12 (12.1 MB, the kept files), 0 | 12, 0 | |

The check after each run passed. What the stick showed:

- **The estimate was off by the speed ratio again.** The preview priced Quick at 24–26 s from the 11.1 MB/s read
  speed; the stick writes at 6.2 MB/s and Quick took 47 s, still inside its 5 minutes. On a stick ten times slower
  (a 25 MB/s read, 2–5 MB/s write, 32 GB) the same error turns a "fits" into a run that ends at 40–60%.
- **Read-first needs a lower floor.** With 233 MiB free the first two runs never sampled, because stage 5 read
  first only from 256 MiB on; the floor is now 128 MiB (the sample reads 16 MiB, an eighth of it). The third run
  sampled 256 pieces, found them all empty, wrote 32 MiB blind to time the writes, and then read the remaining
  211 MB instead of writing it: 28 s against 39 s for the blind Full on the same free space, 11 s less on a
  245 MB volume. Where the empty share is lower the gain shrinks with it; the choice (empty share above 1.25 times
  write/read) is made from the measured speeds, so a stick that reads no faster than it writes keeps writing blind.
- **The recovery tools agree with the raw counts** (run on 2026-11-07, once Docker answered again). On the stick as
  it was, `fls -d` listed 75 deleted entries, the 30 test files and 45 names from the stick's earlier life, and
  PhotoRec carved 60 files (193.9 MB): the 12 kept files, every one of the 30 deleted test files (15 with the `del`
  marker, 15 with `old`), and 18 older files without a marker. After Quick and after Full `fls` listed nothing and
  PhotoRec carved exactly the 12 kept files (9 pictures, 3 text files, 12.1 MB), byte-identical in both images.

## A used SATA SSD (2026-11-06)

The owner's Samsung SSD 850 EVO 250 GB (disk 11, SATA, firmware EMT01B6Q), five years of use as a data disk: one
NTFS volume with 4 KiB clusters, 23,634 files (171.5 GB, documents, pictures, virtual machines) and 78.6 GB free.
The files were copied off first (robocopy, every file hashed the same afterwards) and the owner released the disk
for tests. `scripts/verify-real-flash.ps1 -AnyBus` as on the card: hashes of every file, `bench`, an image, the
dry run, then Quick and Full with `--check-files`, hashes and an image after each. The disk reads its old data
slowly (69–76 MB/s at the start of the disk, 177–204 in the middle, 472–475 at the end; the benchmark's pass
estimate 135–148 MB/s) and writes at 400–426 MB/s (the calibration of stage 5).

The preview found no records of deleted files (0 in 1,723 sectors), 1,723 index blocks and records in use with old
entries in their unused space, 67.1 MB of NTFS log and a Recycle Bin of 4 files out of reach, and warned that the
log was not clean while the volume was mounted; after the lock and dismount it was, and the run went on. The
estimate, priced at the read speed, gave Quick 50% of the free space in its 5 minutes and the other tiers
9 min 44 s.

| | As it was | Quick (5 min) | Full on Quick's result |
|---|---|---|---|
| Writing | | 4 min 8 s: the plan in full, 51 s of the budget left | 7 min 59 s |
| Whole run, preview to report (`--check-files` reads 171.5 GB twice) | | 43 min 50 s | 49 min 0 s |
| Estimate for the tier (from the read speed) | | 39.6 GB, 50% in 5 min | 9 min 44 s |
| Index blocks and records in use cleared | 1,723 | 1,723 of 1,723 | none left |
| Records of deleted files | 0 | 0 | 0 |
| Free space overwritten | | 78.6 GB (100%) | 78.6 GB (100%) |
| Stage 5 sample: empty pieces, read first? | | 100%, no (write 400 MB/s, read 136 MB/s) | 100%, no |
| Clusters that read as zero, of 61,049,646 | 20,404,476 (33.4%) | 20,404,476 | |
| File signatures at cluster starts (JPEG / PNG / PDF / ZIP / OLE / MP4) | 8,471 / 2,251 / 520 / 2,589 / 2,997 / 139 | the same, every count | |
| Kept files | 23,634 | 23,634 intact | 23,634 intact |
| Image of the disk | 59 min, 70.6 MB/s | 46 min, 90.2 MB/s | 61 min, 68.2 MB/s |
| `fls -r -d`: deleted entries listed | 1 (a chkdsk log in reserved record 19) | 1, the same | 1, the same |
| `ntfsundelete -s`: entries, of them recoverable | 22, 0 | 22, 0 | 20, 0 |
| Non-zero bytes in the unallocated space (`blkls`, 78.6 GB) | 0 | 0 | 0 |
| PhotoRec over the free space only: files carved | 0 | 0 | 0 |

The check after each run passed. What the SSD showed:

- **The free space of a trimmed SSD is empty before the run.** Windows trims the clusters of deleted files on an
  SSD and this drive answers reads of trimmed blocks with zeros, so the 78.6 GB of free space read as zeros
  already: the sample of stage 5 found 100% empty, the zero-cluster count of the image is the free space plus the
  zero-filled parts of files, and every signature count is the same before and after Quick. A carver finds
  nothing in the free space of such a disk whether or not it is overwritten; what the run changed were the 1,723
  index blocks and records whose unused space still held old entries and attributes, the names and small data of
  deleted files. Stage 5 wrote 78.6 GB of zeros over zeros because writing (400 MB/s) is faster than reading
  (136 MB/s) on this disk, which is the right choice for the time but tells the user nothing. The preview could
  sample the free space read-only, as stage 5 does after the lock, and say that it reads as empty already and that
  the run will clear names in N index blocks and records; not implemented yet.
- **The estimate erred the other way.** Priced at the read speed the preview promised Quick 50%; the drive writes
  three times faster than it reads its old data, and Quick wrote everything with 51 s to spare. Full, started
  minutes after Quick's 78.6 GB of writes, wrote at 164 MB/s, half of Quick's 316 MB/s, the drive's housekeeping
  after a large write; the calibration at its start still measured 426 MB/s. An estimate from a short write
  calibration would have been right for Quick and too optimistic for Full by a factor of two.
- **The recovery tools find nothing on any of the three images** (run on 2026-11-07 in a Debian container, the
  NTFS partition as a read-only loop device). The unallocated space holds not one non-zero byte before the run,
  which is the TRIM finding above measured directly, and PhotoRec over the free space alone (8 minutes per image)
  carves nothing from any image. `ntfsundelete -s` lists 22 free records (20 after Full), all 0% recoverable, and
  `fls -r -d` lists one deleted name in every image: `bootex.log`, the log chkdsk writes at boot, in record 19.
  Records 16 to 23 are reserved for the system files and the run leaves them alone by design, so this name stays;
  it tells nothing about the owner, but a free reserved record that carries a name could be cleared like the
  others (not implemented yet). The index-slack clearing that was the run's whole effect on this disk is not
  something these tools read, so the images before and after look the same to them.

## A USB hard disk with the write calibration (2026-11-20)

The first free-space run timed with a write calibration (docs/03 section 5.4, step 3) on disk 12, the owner's 4 TB
Samsung D3 Station (USB). `scripts/refill-disk.ps1` put one NTFS volume with 4 KiB clusters over the whole disk
(GPT, with Windows' 16 MB reserved partition before it) and copied 10,512 photo files (175.2 GB, the SHA-256 of 200
files equal to the source); then every second file in path order was deleted: 5,256 files, 80.9 GB (3,657 JPEG,
1,093 Canon RAW, 342 XMP, 87 TIFF), leaving 5,256 files (94.3 GB). `verify-real-flash.ps1 -AnyBus -Tiers quick
-NoImages` (which since `332ee9a` does not count the reserved partition): hashes, the dry run, Quick with
`--check-files`, hashes again.

The benchmark read 153.4 MB/s at the start, 148.8 in the middle and 78.7 at the end (pass estimate 115.6 MB/s) and
34 random reads a second. The preview found 5,254 records of deleted files in 6,600 sectors, 1,346 index blocks and
records in use with old entries, and 5,252 deleted files whose first clusters were free; priced at the read speed and
29 ms per write, Quick reached 238.8 MB (0.0%). The NTFS log was not clean while mounted; after the lock it was.

| Quick (5 min) | Planned | Took | Written |
|---|---|---|---|
| write calibration | 15 s | 16 s | 2.6 GB, 170.7 MB/s in the second half, 172.0 over the window |
| deleted-file records (599 writes) | about 4 min 30 s with the starts | 7 s | 14.7 MB |
| deleted-file starts (5,252 files) | | 32 s | 560.7 MB |
| time left: free space, coarse to fine | | 245 s | 28.9 GB, 118 MB/s |
| in all | 2.8 GB in 4 min 46 s | 5 min 0 s, the plan in full | 32.0 GB |

All 5,254 records removed, all 5,252 starts overwritten, the capacity probe passed (11 markers), the check after the
run passed (allocation and file metadata unchanged, every byte outside the free space unchanged, 6,600 patches and
1,024 sampled sectors as planned), and all 5,256 kept files hashed the same. Label: "about 1% of the free space and
the records of deleted files".

1. **The calibration measured the write speed where it wrote.** The largest free extents and deleted files lie near
   the start of the disk: 170.7 MB/s there; the coarse-to-fine slots spread over the whole 4 TB ran at 118 MB/s
   (the inner tracks, and a seek per slot). Not scaled by the benchmark's zones, as the whole-disk plan is, since
   the benchmark measures the disk, not the volume; here the volume is the disk.
2. **The estimate is now set by the access time.** The plan prices every separate write at one random read of the
   benchmark (34 a second, 29 ms), and the records and starts are almost all separate writes: about 4 min 30 s
   planned, 39 s taken (the records about 12 ms a write, the starts about 6 ms a file, written in offset order).
   The 10 TB HGST showed the same in 2026-11-03 (8 ms a start). The time-left list used the 4 min 6 s that freed
   up, so nothing was lost, but the plan promised 2.8 GB and the run wrote 32.0 GB, and the preview showed Quick
   at 0.0% on a hard disk. Since `773fdfb` the free-space plan prices them at reads in ascending order (finding 3).
3. **Reads in ascending order on the same disk.** The benchmark with the ordered sample, run again the same day on
   the disk as the run left it: 150.7 / 153.5 / 78.7 MB/s (pass 116.0), 65 random reads a second and 131 in
   ascending order (7.6 ms each). The random figure moves between benchmarks: 63 and 65 with the volume idle, 34
   in the run's own benchmark, taken right after the deletion of 5,256 files. Worked out by hand with the run's
   counts and 7.6 ms per access, the calibrated plan would have priced the records at about 7 s (599 reads and
   599 writes; 7 s taken) and the starts at about 83 s (some 10,500 separate writes; 32 s taken: the 64 KiB after
   a start lies right behind it and costs little more than its bytes), left about 180 s for coarse to fine in
   5 MiB slots at about 137 MB/s with the access, and planned about 28 GB in 5 min against the 32.0 GB written;
   the preview, at the read speed, about 20 GB (0.5%) instead of 238.8 MB (0.0%). Still cautious, but by about
   15% instead of a factor of 11; the remaining gap is the write that follows another one closely.

## How the order of stage 2 was found

PhotoRec, intact deleted files after Quick:

| Run | Stage 2 | FAT16 | FAT32 | exFAT | NTFS |
|---|---|---|---|---|---|
| first | 64 KiB of each file, or its whole first extent for text, database and container types, type by type | 80 | 78 | 80 | 73 |
| second | first 64 KiB of every file, then the rest of those types; deleted folders followed | 13 | 21 | 13 | 15 |
| third | first cluster of every file, then 64 KiB, then the rest | 0 | 19 | 0 | 0 |

In the first run the text files, overwritten whole, used up the budget before any picture's header was reached.
A carving tool recognises a file by its first bytes, so the first cluster of every file now comes first; the
second and third passes then deepen the files that can be read without a header.

## Online mode (`--online`)

`scripts/verify-online.sh` checks the online mode, which fills the free space through the filesystem of a mounted
volume. For each of FAT32, exFAT, ext4 and NTFS (ntfs-3g) it formats a 64 MiB image, mounts it through a loop
device, writes a keep set (5 text files) and a delete set (10 text files of 225 KB named "Deleted report
WDN-nnnnn.txt", 10 files of about 100 bytes), deletes the delete set, mounts again and runs
`prioritywipe free-space --online <mount point> --tier full`. Then: fsck, the keep set by SHA-256, the fill folder gone,
and in the raw image the content markers of the deleted files and their names (ASCII and UTF-16).

Run of 2026-10-31 (current fill, with the MFT takeover on NTFS):

| Filesystem | Free before | Filled | Stop | Deleted content before / after | Deleted small files before / after | Deleted names before / after | Kept files intact | fsck | Fill folder left |
|---|---|---|---|---|---|---|---|---|---|
| FAT32 | 62.4 MiB | 62.4 MiB (100%) | full | 10 / 0 | 10 / 0 | 0 / 0 | 5 of 5 | clean | 0 |
| exFAT | 61.4 MiB | 61.4 MiB (100%) | full | 10 / 0 | 10 / 0 | 20 / 19 | 5 of 5 | clean | 0 |
| ext4 | 49.6 MiB | 52.8 MiB (106%) | full | 10 / 5 | 10 / 0 | 20 / 20 | 5 of 5 | clean | 0 |
| NTFS | 60.9 MiB | 60.7 MiB (100%) | full | 10 / 0 | 10 / 0 | 20 / 4 | 5 of 5 | clean | 0 |

What the run shows:

- **The content of deleted files is gone on FAT32, exFAT and NTFS**, and every kept file is intact. The fill runs
  until the volume reports full, so it also takes space the free figure leaves out (ext4's reserve for root: 106%).
- **NTFS: the MFT takeover reaches the small files.** NTFS keeps files of about 100 bytes inside their MFT records;
  without the takeover all 10 stayed after the fill, with it none does, and 16 of the 20 names of deleted files are
  gone with the records. The 4 names left are most likely in the index blocks of the live directories, where the
  offline runs found such names (see above); only the offline mode clears those.
- **FAT32 and exFAT keep the names** of deleted files in the directory entries of the live folders, which a fill
  does not touch (19 of 20 on exFAT; on FAT32 the raw scan cannot count them, since FAT splits long names into
  pieces of 13 characters). The offline mode removes them.
- **ext4 holds some free blocks back from everyone, root included** (a reserve of 2% of its clusters, at most 4,096),
  and the fill cannot take them: on this small volume 202 blocks with parts of 5 deleted files stayed, while
  `e2fsck` and `debugfs icheck` confirm they belong to no file.
- **Every write is a whole number of clusters.** A first run left one cluster of a deleted file on exFAT: the
  driver wrote only the first sector of the fill's short marker file, and the rest of its cluster kept the old
  text. The marker file and the last small writes now take whole clusters, synced.

With `--trim` (`IMG_DIR=/tmp`, so that the loop devices sit on a filesystem that can punch holes and take TRIM; on
the Windows folder shared into the container TRIM fails with "operation not supported", which the report records
as a warning) the results are the same, and FITRIM reports 65.4 MB on FAT32, 64.4 MB on exFAT, 63.6 MB on NTFS and
0.9 MB on ext4 as unused. On ext4 the TRIM also reaches the clusters held back from the fill: trimmed blocks of a
loop device read as zeros, and parts of 1 instead of 5 deleted files stay. Whether trimmed blocks read as zeros on
a real drive depends on the drive (most SSDs return zeros after TRIM); the data stays out of reach of tools that
read through the drive either way once its controller has erased the blocks.
