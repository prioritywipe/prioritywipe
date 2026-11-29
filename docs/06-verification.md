# 06 — Verification with standard recovery tools

What each tier leaves recoverable, measured on 2026-10-29 with `scripts/verify-recovery.sh` (PriorityWipe 0.1.0,
PhotoRec and TestDisk 7.1, ntfs-3g, Debian 12 container). The script is the method; this page is its record.
Re-run it after any change to the planner or the executor and update the tables.

Eight runs are recorded. The first used one head length for every file. The second overwrote file heads type by
type: documents first, then archives, images, videos, audio and other files, each type covered as deep as the
budget allows before the next goes deeper. The third also overwrites the contents of every directory in phase 2, so
the file names go with the rest of the metadata; it adds a column for file names. The fourth (2026-10-30), the
current planner, covers the whole first extent of text, database and container files before any other file goes
deeper, and repeats the measurement on FAT32, exFAT and ext4 next to NTFS, with PhotoRec held to a 512-byte block
size (see "Fourth run"). The fifth (2026-11-02) leaves the simulation: a real 10 TB hard disk with 60,000 files,
the planner timed by the drive's own benchmark (see "Fifth run"). The sixth (2026-11-07) is a used 250 GB SATA
SSD with the owner's own 23,634 files, as a disk handed on would be (see "Sixth run"). The seventh (2026-11-10)
is Quick on the same SSD filled again, with the planner that uses the time a plan leaves, and again on 2026-11-17 with the write calibration (see
"Seventh run").
The eighth (2026-11-14 and 15) is Quick and Full on a 4 TB USB disk whose photos were deleted long before, with
the write speed of the Full pass measured stretch by stretch (see "Eighth run").

## Fifth run: a real 10 TB hard disk (2026-11-02)

The owner's spare HGST Ultrastar HUH721010ALE604 (10 TB, 7,200 rpm) on a direct SATA port, handed to the Linux kernel
of WSL 2 with `wsl --mount --bare`, measured with `scripts/verify-real-disk.sh` (PriorityWipe 0.1.0 Linux build,
Debian 12 container, PhotoRec 7.1 with a 512-byte block size, The Sleuth Kit, ntfs-3g). No simulation: the plan
came from the drive's benchmark, sequential reads of 215 MB/s at the start and 105 MB/s at the end, 80 random
4 KiB reads per second.

First the Full tier overwrote the disk (10.0 TB in 18 h 28 min, read-back all zero), so that whatever the scans
found later came from the test volume. Then, for each tier, a GPT with one NTFS partition over the whole disk
(mkntfs, 4 KiB clusters), 60,000 marked files written through ntfs-3g (102.5 GB in 600 folders: 33% JPEG, 33% text,
15% small notes held in the MFT, 12% PNG, 6% stored ZIP, 1% camera-RAW-like TIFF of 18 to 32 MB), and
`prioritywipe wipe --tier T` of the whole disk. ntfs-3g left gaps of 4 to 15 MiB between files, so the files lie
spread over 870 GB. The scans read the 51,051 cluster runs the volume had allocated (103 GB, taken from `$Bitmap`
before the run): the marker scan run by run, PhotoRec through one device-mapper device that joins them.

| Tier | Time (budget) | Written | File heads reached | TestDisk partitions | Volume opens | PhotoRec carved | Carved byte-identical | Files with a marker in the raw data | File names in the raw data |
|---|---|---|---|---|---|---|---|---|---|
| Original | | | | 1 | yes | 46,748 | 46,469 | 60,000 | 60,000 |
| Quick | 3 min 24 s (5 min) | 543 MB | first 4 KiB of the 19,724 documents and of 3,089 of 3,652 archives; no image | 0 | no | 45,143 | 27,613 | 50,818 | 0 |
| Standard | 17 min (20 min) | 78.4 GB | documents and archives whole, the first 4.2 MB of every image | 0 | no | 2 (noise taken for `.dta`) | 0 | 0 | 0 |
| Thorough | 54 min (60 min) | 393 GB | every file whole, then 290 GB of stripes | 0 | no | 0 | 0 | 0 | 0 |

1. **Seeks decide Quick on a hard disk.** The planner priced every head write at the measured 80 per second and
   planned 22,813 of them for the 4 min 49 s left after the metadata. The run took 3 min 24 s (the writes go in disk
   order, so the seeks were shorter than random ones). Documents come first, so the budget covered every text file
   and most archives and reached no image: all JPEG and PNG files stayed carvable, 27,613 of them intact. What
   "Limits" below predicted for a real drive is now measured: on a large disk with tens of thousands of files,
   Quick removes the structure and the names but not the photos.
2. **Standard and Thorough left nothing** to the standard tools: no partition, no volume, no carved file (two
   noise blocks taken for Stata files), no marker, no file name.
3. **The layout was the hard case.** With 4 to 15 MiB between files, no two heads were close enough to be joined
   into one write. On a volume Windows filled, files lie back to back and the planner's bridging of neighbouring
   heads writes several per seek, so Quick reaches more files there.
4. **The drive stayed healthy.** SMART before the runs (2026-11-01): 144 pending sectors, 1 offline uncorrectable,
   0 reallocated. After the Full pass: 0 pending, 0 reallocated, so every pending sector took the rewrite and
   none was remapped. After the tier and free-space runs (docs/07, about 11 h more of writing and reading):
   unchanged, and the kernel logged no medium error in any step.

## Eighth run: Quick and Full on a used 4 TB USB disk (2026-11-14 and 15)

The owner's old photo disk, released for tests on 2026-11-15: a Samsung D3 Station, 4 TB behind a USB 3 bridge,
4096-byte sectors, the drive inside not identified (the bridge answers neither ATA nor NVMe queries). One HFS+ volume
over the whole disk, whose catalog listed 427 files (317 documents, 32 archives, 78 others, 1.1 GB); the photos had
been deleted years before. The owner's recovery before the runs, PhotoRec over the whole disk, carved 238,566 files
(1.08 TB), 121,331 of them JPEG (22.6 GB): a disk whose content is almost all deleted files that no catalog points
to, as a disk handed on often is. `verify-real-wipe.ps1 -Tiers quick -NoBeforeImage -NoImages -SampleEveryMiB 1024`,
then the same with `-Tiers full -RestEveryMin 30 -RestMin 1`. No image was taken (4 TB), so the check after each tier
is the read-only scan, the read-back of 1024 sectors and 3,727 samples of 1 MiB, one every GiB, not PhotoRec.

Benchmark: sequential reads of 152.9 MB/s at the start, 153.5 in the middle and 78.7 at the end, pass estimate
116.4 MB/s, 65 random 4 KiB reads per second. `sanitize --dry-run` refused, as it should behind a USB bridge, and
recommended the Full tier.

| Tier | Time (estimate) | Written | Write speed | Windows sees | Partition table | 1 MiB samples with data (of 3,727) | Read-back |
|---|---|---|---|---|---|---|---|
| Quick | 5 min 0 s (5 min; the plan in full, then 12.8 GB more) | 39.3 GB (1.0%) | 131 MB/s; calibration 107.8 | RAW, no partition | none recognized | 2,921 (78.4%) | 1024 sectors, all zero |
| Full | 8 h 1 min of writing and 16 pauses of 1 min (9 h 33 min) | 4.0 TB (100%) | 172.4 falling to 86.1 MB/s, 138.5 on average | RAW, no partition | none recognized | 0 | 1024 sectors, all zero |

Quick's plan: write calibration (110 writes, 325 MB), partition tables (4 KiB), filesystem metadata (catalog file,
volume headers, 786.7 MB), the heads of all 427 files whole (50 writes, 2.3 MB), content stripes (3,461 writes,
25.4 GB, 3 min 23 s), then in the time left more stripes (12.8 GB in 1 min 28 s).

1. **Quick does not reach deleted files.** The scan locates files through the catalog, and the catalog held 427
   small files; the 121,331 photos lay in space it called free, reached only by the stripes, 38.2 GB spread over
   4 TB. The volume and its names are gone (no partition, no filesystem), but 78% of the samples still hold data,
   and the photos stay carvable wherever a stripe missed them. "Limits" below predicted this for deleted files;
   this run measures it on a real disk. On such a disk only Full, or a firmware sanitize, removes the content.
2. **The write calibration ran out of files.** Its window writes zeros over the largest live files; here they
   were 110 pieces of 325 MB, written in 3.0 s, so the measurement stopped early and gave 107.8 MB/s against
   131 MB/s for the run (-18%), seek-bound small pieces timed instead of the disk's sequential speed. The plan was
   timed low and the time left went into more stripes, so nothing was lost but the estimate. Since 2026-11-16 the
   calibration goes on over the largest stretches of content when the files run out (docs/03, section 2.5).
   Re-tested on 2026-11-16 with the same 446 files copied back onto a fresh NTFS volume: the calibration
   wrote 2.3 GB in 15.2 s at 153.5 MB/s, the files whole and then content, so the file-heads phase was empty.
   But it wrote near the start of the disk, its fastest part, and the plan timed the stripes spread over all
   of it at that rate: 35.4 GB planned, 32.4 GB written when the budget ran out, so the run ended inside the
   plan with the "interrupted" label. Since 2026-11-17 the rate is scaled by the read benchmark's profile
   (153.5 to 117.1 MB/s here; never scaled up), and the plan says when the calibration already zeroed every
   file instead of "no time left" for the file heads. Confirmed on 2026-11-17 with the files copied back once
   more: the calibration measured 153.5 MB/s again and the plan was timed at 115.1 MB/s ("25% slower as a
   whole"); the stripes, 26.2 GB estimated at 283 s, took 210 s (125 MB/s, the estimate 8% low, the safe side),
   the plan was written in full and the time left went into 10.9 GB more stripes: 39.7 GB in 5 min against
   34.9 GB the time before, labelled "Time-budgeted partial overwrite", read-back all zero. One 8 KB write
   remained in the file-heads phase, the gap between two bridged files the calibration had already zeroed;
   such gaps are no longer planned on their own.
3. **Full is a Clear.** Every sector written once in 8 h 1 min of writing, the read-back and all 3,727 samples zero.
   The estimate from the read benchmark (9 h 33 min) was 19% long: the disk writes at its outer tracks faster than
   the five-second read benchmark measured there (172 against 153 MB/s).
4. **No slowdown over hours.** The owner took the disk for drive-managed SMR, which slows down once its media cache
   is full, so the Full pass paused 1 min after every 30 min of writing (`wipe --rest-every`, since `8cc9ad8`) and
   recorded the speed of each stretch. Two measurements say the disk needs no pauses. `scripts/smr-pause-test.ps1`
   (2026-11-15) wrote 312 GB sequentially at 168 to 175 MB/s and then 314 GB of random 1 MiB writes at 62 to
   68 MB/s, with idle pauses of 2 to 20 min between, and found no collapse anywhere; a drive-managed SMR disk with a
   20 to 25 GiB cache would have collapsed within minutes of random writes. And `scripts/write-speed-profile.ps1`
   wrote 20 s at the middle of each 30-minute stretch on the rested disk: every stretch of the Full pass was within
   3% of the rested speed at the same place (the short last stretch, a few minutes at the very end, +11%). The fall
   from 172 to 86 MB/s is the inner tracks, the same 2:1 the read benchmark shows, not the hours of writing.

| Place on the disk | 157 GB | 773 GB | 1,368 GB | 1,936 GB | 2,468 GB | 2,954 GB | 3,382 GB | 3,754 GB | 3,917 GB |
|---|---|---|---|---|---|---|---|---|---|
| Full pass, MB/s | 172.4 | 169.1 | 161.6 | 152.7 | 142.6 | 126.3 | 111.1 | 94.7 | 86.1 |
| Rested disk, MB/s | 169.8 | 167.9 | 161.7 | 153.4 | 140.7 | 129.9 | 110.3 | 95.0 | 87.1 |

## Seventh run: Quick again on the 250 GB SSD, with the time-left planner (2026-11-10)

The same Samsung 850 EVO 250 GB, zeroed by the Full tier of the sixth run and filled again by
`scripts/refill-disk.ps1`: a GPT with one NTFS partition (4 KiB clusters) and the 23,630 files (171.3 GB) copied
back from the copy robocopy had made (9 min 44 s at 293 MB/s; count, bytes and the SHA-256 of 200 files equal to
the source), 78.6 GB free that read as zeros. Same files, so the placement differs from the sixth run but not the
content. Meant to measure the time a plan leaves (docs/03, section 2.6, since 2026-11-09): `verify-real-wipe.ps1
-Tiers quick -NoBeforeImage`, the image afterwards read as in the sixth run.

The benchmark this time: sequential reads of 326.5 MB/s at the start, 337.8 in the middle and 464.6 at the end,
pass estimate 366.9 MB/s (153.7 in the sixth run, when the same drive read five years of its own writes), 8,227
random 4 KiB reads per second. The plan grew with it: partition tables (2 items), filesystem metadata (1,389 items,
108.4 MB), file heads (3,042 writes, 102.4 GB, 4 min 39 s: 9,330 documents, 8,478 images, 131 videos and 10 audio
files whole, 64 archives and 2,204 other files to 1.1 GB each, 11 container, database and text files whole),
content stripes (6,771 writes, 7.1 GB, 20 s, partial); 109.6 GB, 43.8% of the disk; then, in the time left, deeper
into files (3,186 writes, 65.6 GB, 2 min 59 s) and more content stripes (39,291 writes, 74.8 GB, 3 min 29 s); Full
estimate 11 min 19 s.

| Tier | Time (estimate) | Written | Windows sees | TestDisk partitions | 1 MiB samples with data (of 932) | Zero clusters | PhotoRec over the whole image |
|---|---|---|---|---|---|---|---|
| Quick, sixth run | 3 min 16 s (5 min, 1 min 44 s unused) | 47.6 GB (19.0%) at 243 MB/s | RAW, no partition | 0 NTFS; 3 "Linux" | 472 (50.6%) | 52.2% | 429,629 files, 61.6 GB |
| Quick, this run | 5 min 0 s (5 min; the budget ran out) | 93.8 GB (37.5%), 3,619 writes at 313 MB/s | RAW, no partition | 0 NTFS; 2 "Linux" | 285 (30.6%) | 70.5% | 317,486 files, 37.5 GB |

The budget ran out 8.7 GB before the end of the file heads: of the 815 writes of the "other files" class, the last
in priority order, 5 were made; the content stripes and the time-left list were not reached. Signature counts of
the image after Quick, next to the sixth run (the "before" column is the image of docs/07):

| Clusters that start with | Before | After Quick, sixth run | After Quick, this run |
|---|---|---|---|
| zeros | 33.4% | 52.2% | 70.5% |
| NTFS FILE record | 99,998 | 74,424 | 68,119 |
| NTFS index block | 47,695 | 32,879 | 21,281 |
| JPEG | 8,471 | 141 | 72 |
| PNG | 2,251 | 1,011 | 946 |
| GIF | 455 | 426 | 420 |
| PDF | 520 | 1 | 0 |
| ZIP / Office Open XML | 2,589 | 62 | 42 |
| OLE / old Office | 2,997 | 160 | 49 |
| SQLite | 202 | 144 | 103 |
| MP4 | 139 | 11 | 0 |
| EXE / DLL | 43,076 | 35,502 | 26,711 |
| VMDK header | 42 | 0 | 0 |

1. **The time left was not reached: the estimate erred the other way.** The read benchmark gave 366.9 MB/s on a
   disk whose free 78.6 GB were trimmed zeros, which the drive returns at 464.6 MB/s without reading flash; the
   writes went at 313 MB/s, the 850 EVO's speed past its write cache. So the 4 min 39 s of file heads took the
   whole budget and the run ended on the deadline inside phase 3, with the lowest class, the stripes and both
   time-left phases unreached. In the sixth run the same benchmark erred by -37% (153.7 against 243) and left
   1 min 44 s; here by +17% (366.9 against 313) and left nothing. The planner's order held: what was lost is the
   last class, and the "other files" heads it did not reach are 8.7 GB of a 102.4 GB phase.
2. **Twice the coverage of the sixth run.** 93.8 GB against 47.6: every picture and video whole (JPEG clusters
   141 to 72, MP4 11 to 0), the old Office documents 160 to 49, the containers to 1.1 GB each instead of 268.4 MB
   (NTFS records of the guest systems 74,424 to 68,119, EXE/DLL 35,502 to 26,711). What is left lies in GB 27 to
   170 of the disk: the inside of the VM disks, ISO images, memory files and mailboxes beyond their first 1.1 GB,
   the same files the sixth run named, less of each. PhotoRec agrees: 317,486 files and 37.5 GB carved against
   429,629 and 61.6 GB, 4,412 of them over 1 MiB against 5,334, and again text, source, XML and ELF binaries from
   the guest systems inside the containers, not the owner's documents (89 JPEG, no PDF).
3. **The read benchmark has now missed in both directions on one drive.** A short write calibration before the
   plan, the open item of docs/07 and of the sixth run, is the fix with a measurement behind it; the owner chose
   it on 2026-11-11 and it is in the planner since (docs/03, section 2.5): after the confirmation a run writes
   zeros over the largest files for 15 s (Quick) and times the plan with the rate of the second half of that
   window. Measured on 2026-11-17 (below, "Quick with the write calibration").
4. **Times of the measurement itself.** The refill 12 min 40 s; the 250 GB image 29 min 35 s at 140.9 MB/s;
   TestDisk's search 2 h 30 min (38 min in the sixth run; the two "Linux" partitions it found are guest
   partition tables inside VM disks again); PhotoRec over the whole image 26 h 56 min (3 h 8 min in the sixth
   run, on the same image size and the same container; it carved fewer files and spent the time elsewhere).

### Quick with the write calibration (2026-11-17)

The same SSD, blank after the eighth run's tests, filled by `refill-disk.ps1` from another of the owner's folders:
10,512 photo files (175.2 GB: 7,469 JPEG, 2,070 Canon RAW, 178 TIFF and 24 Photoshop PSB files of 81.2 GB, the
largest 18.2 GB) in 9 min 38 s, the SHA-256 of 200 files equal to the source. `verify-real-wipe.ps1 -Tiers quick
-NoBeforeImage -NoImages -SampleEveryMiB 256`, so no image and no carving: the run measures the timing.

The benchmark read 336.3 MB/s at the start, 344.8 in the middle and 464.1 at the end (the trimmed free space
again), pass estimate 373.7 MB/s. The calibration wrote 5.6 GB over the largest PSB file in 15.0 s: 372.9 MB/s over
the window and 315.6 MB/s in its second half, past the drive's write cache; not scaled, since the benchmark found
the end of the drive faster than its start. The plan, timed at 315.6 MB/s: partition tables, metadata (585 items),
file heads (2,100 writes, 83.2 GB, 263.8 s: documents, archives, the video and the other files whole, the first
67.1 MB of each of the 9,761 images), content stripes (6,071 writes, 6.4 GB, 20.8 s, partial); 300.0 s with the
calibration.

| Phase | Estimated | Took | Written |
|---|---|---|---|
| write calibration | | 15.0 s | 5.6 GB |
| partition tables and metadata | 0.4 s | under 1 s | 90.1 MB |
| file heads | 263.8 s | 265 s | 83.2 GB |
| content stripes | 20.8 s | 20 s, the budget ran out | 6.1 of 6.4 GB |

Overwrote 95.0 GB (38.0%) in 8,523 items over 5 min 0 s; the read-back of 1,024 sectors all zero; Windows saw RAW,
no partition; 315 of 932 samples of 1 MiB (33.8%) still held data, the rest of the photos past their first 67.1 MB.

1. **The calibration timed the SSD within 1%.** The file heads took 265 s for 263.8 estimated, the stripes wrote
   at 305 MB/s for 315.6: the read benchmark had erred by -37% and +17% on this drive in the sixth and seventh
   runs.
2. **An exact estimate ended the run inside its plan.** The plan filled the budget to the last second, so the 1 s
   of overhead left 0.25 GB of the stripes unwritten and the run took the "Interrupted overwrite" label, although
   it wrote 1.2 GB more than the seventh run. Since 2026-11-18 the plan fills 95% of the time the calibration
   leaves and the last 5% goes to the time-left list (docs/03, section 2.5); on the 4 TB USB disk of the eighth
   run, whose estimate was 8% low, the plan was done early anyway.
3. **Confirmed on 2026-11-18.** The same files copied back once more (9 min 41 s, 200 SHA-256 equal), the same
   Quick run: the calibration 314.4 MB/s, the plan 285 s after it, the file heads 268 s for 264.7 estimated, the
   content stripes (1.7 GB) in 5 s, then 12 s deeper into the images (3.7 GB): 94.3 GB in 5 min 0 s, "the plan
   was written in full", labelled "Time-budgeted partial overwrite", read-back all zero, 307 of 932 samples with
   data.
4. **Full afterwards (2026-11-20).** `-Tiers full -NoBeforeImage -NoImages -SampleEveryMiB 256`: 250.1 GB in
   13 min 17 s (312.7 MB/s), the plan in full, 1,024 sectors read back all zero, 0 of 932 samples with data,
   Windows sees RAW; a NIST SP 800-88 Clear, as in the sixth run (16 min 6 s then). The Full tier's 10 s
   calibration wrote 4.1 GB and measured 374.1 MB/s in its second half, still partly in the drive's write cache
   (Quick's 15 s window measured 314.4): the estimate was 11 min 8 s, 16% short; the read estimate before the
   confirmation, 10 min 58 s. Since 2026-11-20 the Full tier's window is 60 s (docs/03, section 2.5): its writes
   are part of the pass and cost nothing.

## Sixth run: a used 250 GB SATA SSD (2026-11-07)

The owner's Samsung SSD 850 EVO 250 GB (disk 11, SATA, firmware EMT01B6Q), five years of use as a data disk and the
disk of the free-space runs in docs/07, released for this once its files were copied off: a GPT with one NTFS
partition (4 KiB clusters), 23,634 files (171.5 GB: documents, pictures, mail, virtual machines) and 78.6 GB of
trimmed free space that already read as zeros. 37 files over 1 GB held 129.3 GB of the content: 15 VMware disks
(44.7 GB), 6 ISO images (32.8 GB), 5 VM memory files (19.3 GB), 3 Outlook mailboxes (21.4 GB), 5 CSV exports
(7.6 GB), 2 MP4 videos and 1 ZIP. Measured on Windows with `scripts/verify-real-wipe.ps1` (PriorityWipe 0.1.0, elevated,
the disk named by serial and size), the image read in the Debian 12 container (TestDisk and PhotoRec 7.1 with a
512-byte block size, The Sleuth Kit) and by the signature count of docs/07 (one 4 KiB cluster at a time, bins of
1 GB). No marked test files: the content is the owner's, so only counts are recorded, never the carved files.

The firmware report before the runs: ATA Sanitize not supported (no crypto scramble, block erase or overwrite),
Security Erase and Enhanced Secure Erase supported (about 8 min) but frozen, as Windows leaves every drive at
start-up, host protected area supported and set with nothing hidden. `sanitize --dry-run` refused (exit 1) and named
the Enhanced Secure Erase from a bootable medium or the vendor's tool as the Purge (wrong, corrected on 2026-11-29: by
NIST SP 800-88 Rev. 1, Table A-8, Secure Erase on flash is a Clear, and its Enhanced mode needs the manufacturer's word).

The Quick plan came from the drive's own benchmark: sequential reads of 93.9 MB/s at the start, 167.8 in the middle
and 344.7 at the end (the trimmed range), pass estimate 153.7 MB/s, 5,804 random 4 KiB reads per second. The
work list: partition tables (2 items), filesystem metadata (775 items, 108.5 MB: boot sectors, `$MFT`, every
directory), file heads (10,508 writes, 45.7 GB, 4 min 59 s), 26 content stripes; by class, 9,331 documents whole,
64 archives to 268.4 MB each (11 container, database and text files whole), 8,478 images to 65.5 KB, 131 videos to
1.0 MB, 10 audio files whole, 2,204 other files to 16.4 KB; 18.3% of the disk, and a Full estimate of 27 min 7 s.

| Tier | Time (estimate) | Written | Windows sees | TestDisk partitions | 1 MiB samples with data (of 932) | Zero clusters | PhotoRec over the whole image |
|---|---|---|---|---|---|---|---|
| Original | | | GPT, one NTFS volume | 1 (NTFS) | | 33.4% | not run (the owner's files) |
| Quick | 3 min 16 s (5 min, 1 min 44 s unused) | 47.6 GB (19.0%), 9,755 writes at 243 MB/s | RAW, no partition | 0 NTFS; 3 "Linux" partition entries | 472 (50.6%) | 52.2% | 429,629 files, 61.6 GB: 133,063 txt, 58,172 xml, 55,558 ELF, 43,951 c, 29,296 h, 13,408 dll, 7,166 gz, 1,921 png, 746 gif, 118 jpg, 112 sqlite, 55 ppt, 32 doc, 19 zip, 13 mov, 12 xls, 8 mbox, 1 each pdf, docx, xlsx, pptx; 383,670 under 64 KiB, 5,334 over 1 MiB |
| Full | 16 min 6 s (14 min 17 s) | 250.1 GB (100%), 259 MB/s | RAW, no partition | | 0 | | no image kept: every sample zero |

Signature counts of the image after Quick against the image of docs/07, taken before the free-space runs (those
changed only the unused space of records and index blocks, so the content columns compare like with like):

| Clusters that start with | Before | After Quick |
|---|---|---|
| zeros | 33.4% | 52.2% |
| NTFS FILE record | 99,998 | 74,424 |
| NTFS index block | 47,695 | 32,879 |
| JPEG | 8,471 | 141 |
| PNG | 2,251 | 1,011 |
| GIF | 455 | 426 |
| PDF | 520 | 1 |
| ZIP / Office Open XML | 2,589 | 62 |
| OLE / old Office | 2,997 | 160 |
| SQLite | 202 | 144 |
| MP4 | 139 | 11 |
| EXE / DLL | 43,076 | 35,502 |
| VMDK header | 42 | 0 |

1. **Quick removed the volume and the owner's documents and pictures.** Partition tables, boot sectors, `$MFT`,
   every directory, every document whole and the head of every image and video went in 3 min 16 s. Windows sees a
   RAW disk, TestDisk finds no NTFS boot sector or backup, and of the owner's 8,471 JPEG, 520 PDF and 2,589
   Office clusters 141, 1 and 62 remain; PhotoRec carved one PDF, one DOCX and 118 JPEG from 250 GB.
2. **What survived is the inside of the large container files.** Every surviving signature lies in GB 62 to 157 of
   the disk, where the 37 files over 1 GB sit. The archive class covers 268.4 MB of each, so the first 268.4 MB of
   every VM disk, ISO and mailbox went and the rest kept its content: the 74,424 NTFS records and 32,879 index
   blocks that remain are the filesystems of Windows guests inside the VMware disks and memory files, TestDisk's
   three "Linux" partitions are guest partition tables, and PhotoRec's 429,629 files (text, XML, ELF binaries,
   C sources, DLLs, small PNG and GIF) are guest operating-system files and the pictures inside those containers.
   None of it is a file the owner saved on this disk, but a mailbox or a VM disk is the owner's data all the same:
   on a disk with VM images, ISO files or mailboxes, Quick is not enough, and Standard (archives whole) or Full is
   the tier to choose. Since 2026-11-09 the planner answers this with the time the plan leaves: when the plan is
   done before the deadline, the run goes on deeper into the files in the same order, the container class first
   (docs/03, section 2.6), which here would have put the unused 1 min 44 s, about 25 GB, into those files.
3. **The estimate came from the read speed again.** The drive read its old content at 153.7 MB/s and wrote at
   243 MB/s, so the plan stopped at 45.8 GB and the run had 1 min 44 s left, time for about 25 GB more of the
   containers. The Full estimate erred the other way (14 min 17 s from a 291.9 MB/s pass estimate measured on a
   half-zero disk; the write took 16 min 6 s at 259 MB/s). Same open item as docs/07: a short write calibration
   before the plan (in the planner since 2026-11-11; see the seventh run).
4. **Full is the Clear.** 250.1 GB in one write of 16 min 6 s, the read-back of 1,024 sectors and all 932 samples
   zero; no image was needed.
5. **The firmware path on a SATA SSD under Windows is bootable only.** The 850 EVO has no ATA Sanitize, and its
   Enhanced Secure Erase (called the Purge then; see the correction above) is frozen by the computer's firmware at
   start-up; PriorityWipe refused the dry run with that advice, as it should. A Full overwrite does not reach the spare
   area of an SSD; the report says so.
6. **Times of the measurement itself.** The 250 GB image took 21 min at 197 MB/s; TestDisk's search 38 min;
   PhotoRec over the whole image 3 h 2 min; the signature count about 20 min.

## Method

1. **Known files.** 350 files, 343 MB in total, each tagged with a unique marker `WCM-nnnnn`:

   | Kind | Count | Size | Where the marker sits |
   |---|---|---|---|
   | JPEG (noise image) | 150 | about 0.1 to 4 MB | comment segment in the header |
   | PNG (noise image) | 50 | about 30 KB to 0.7 MB | text chunk near the start |
   | ZIP (stored random data) | 40 | 50 KB to 6 MB | member name, at the start and in the central directory at the end |
   | Text | 100 | 1 KB to 300 KB | on every line |
   | Small text | 10 | under 200 bytes | on every line; resident in the MFT record |

2. **Image.** A 1 GiB disk image with a GPT and one NTFS partition (4 KiB clusters, label VERIFY), files copied in with
   `ntfscp`. A SHA-256 manifest of the originals is kept.

3. **Simulated disk.** On a 1 GiB image every tier fits a complete pass, which would hide the time-budgeted
   behaviour. The planner is therefore told to assume a slow device with the image-only options
   `--assume-throughput` and `--assume-iops`. The throughput is scaled from a 2 TB hard disk at 150 MB/s and
   100 IOPS, so each tier gets the share of the disk it would get on that drive. The writes themselves run at
   full speed.

4. **Wipe.** One copy of the image per tier, overwritten with `prioritywipe --image <copy> wipe --tier <tier>` after the
   typed file-name confirmation. Each run writes its JSON report.

5. **Recovery attempts** on the original and on every wiped copy:
   - TestDisk: the partitions it lists from the partition table, and whether its deeper search (analyse, search)
     finds the NTFS volume through the main or the backup boot sector;
   - ntfsls on the partition region: whether the filesystem opens, and how many files it lists;
   - PhotoRec over the whole image with every file family enabled: files carved, carved files byte-identical to an
     original, and distinct originals whose marker appears in any carved file;
   - a raw scan of the image for markers (what a hex editor or `strings` would show);
   - a block comparison with the original: of the original's non-zero 4 KiB blocks, how many still hold their
     original data.

## Fourth run: four filesystems, content-aware heads (current planner)

The same 350 files and the same simulated 2 TB disk, on a GPT image with one partition of each filesystem: NTFS
(mkntfs, files copied with ntfscp), FAT32 (mkfs.vfat, 4 KiB clusters), exFAT (mkfs.exfat, 4 KiB clusters) and ext4
(mkfs.ext4, 4 KiB blocks), the last three filled through a loop mount. Two changes to the method: PhotoRec now gets
a fixed block size of 512 bytes, so it looks for a file start in every sector. Left to itself it guesses the block
size from the first file it finds, often 64 KiB on a wiped copy, and then misses the files that start between
those boundaries; the earlier runs carry that weakness. The filesystem listing is ntfsls for NTFS and a read-only
mount for the others.

| Filesystem | Tier | Coverage | Phase 2 + 3 written | PhotoRec carved | Originals with a raw marker | File names in the raw image | Non-zero blocks unchanged |
|---|---|---|---|---|---|---|---|
| NTFS | original | none | — | 219 (148 jpg, 50 png, 21 zip) | 350 | 350 | 85,358 (100%) |
| NTFS | Quick | 2.2% | 5.6 + 16.8 MiB | 73 (txt) | 163 | 0 | 79,612 (93%) |
| NTFS | Standard | 9.0% | 5.6 + 85.2 MiB | 0 | 76 | 0 | 62,099 (73%) |
| NTFS | Thorough | 26.9% | 5.6 + 217.6 MiB | 0 | 26 | 0 | 25,888 (30%) |
| NTFS | Full | 100% | one full pass | 0 | 0 | 0 | 0 |
| FAT32 | original | none | — | 240 (150 jpg, 50 png, 40 zip) | 350 | n/a | 84,059 (100%) |
| FAT32 | Quick | 2.2% | 2.0 + 20.7 MiB | 0 | 90 | n/a | 78,594 (93%) |
| FAT32 | Standard | 8.9% | 2.0 + 88.4 MiB | 0 | 75 | n/a | 61,257 (73%) |
| FAT32 | Thorough | 27.0% | 2.0 + 221.9 MiB | 0 | 23 | n/a | 25,216 (30%) |
| FAT32 | Full | 100% | one full pass | 0 | 0 | n/a | 0 |
| exFAT | original | none | — | 240 (150 jpg, 50 png, 40 zip) | 350 | 350 | 83,914 (100%) |
| exFAT | Quick | 2.2% | 1.1 + 21.6 MiB | 0 | 90 | 0 | 78,354 (93%) |
| exFAT | Standard | 8.9% | 1.1 + 89.9 MiB | 0 | 75 | 0 | 60,862 (73%) |
| exFAT | Thorough | 26.9% | 1.1 + 221.9 MiB | 0 | 21 | 0 | 24,878 (30%) |
| exFAT | Full | 100% | one full pass | 0 | 0 | 0 | 0 |
| ext4 | original | none | — | 240 (150 jpg, 50 png, 40 zip) | 350 | n/a | 84,107 (100%) |
| ext4 | Quick | 2.2% | 18.1 + 4.4 MiB | 94 (txt) | 184 | n/a | 82,875 (99%) |
| ext4 | Standard | 8.9% | 18.1 + 69.9 MiB | 0 | 85 | n/a | 65,721 (78%) |
| ext4 | Thorough | 26.9% | 18.1 + 221.9 MiB | 0 | 23 | n/a | 25,844 (31%) |
| ext4 | Full | 100% | one full pass | 0 | 0 | n/a | 0 |

On every filesystem and every tier, TestDisk lists no partition and its deeper search finds no volume on a wiped
copy, the filesystem no longer opens, and no carved file is byte-identical to an original. (The ext4 column of the
run's own table said "ext4 volume found" for every copy: the search pattern matched TestDisk's header line
"ext2fs lib"; the logs show no ext volume found on any wiped copy, and the script's patterns are anchored now.)
File names are counted as UTF-16 markers, which works for NTFS and exFAT; FAT splits a long name into 13-character
pieces and ext keeps names as plain bytes, so those two show n/a, and their names are covered by the listing and
the raw marker count.

What the fourth run adds:

- **On FAT32 and exFAT, Quick leaves nothing to carve.** Their metadata is small (1 to 2 MiB), so phase 3 gets
  almost the whole budget, reaches the first bytes of every file and then the whole first extent of every text and
  ZIP file. The 90 markers left in the raw image sit in the content of JPEGs and inside ZIPs, past their overwritten
  headers.
- **On NTFS and ext4, Quick still leaves text.** Their metadata takes a large share of a 5-minute budget (5.6 MiB
  of `$MFT` and logs on NTFS, 18.1 MiB of inode tables and journal on ext4), so phase 3 reaches the first bytes of
  every file but not the whole of the text files: PhotoRec carves text fragments of 73 (NTFS) and 94 (ext4) files.
  From Standard on, nothing is carved on any filesystem.
- **The block size matters.** With PhotoRec's own block-size guess the third run carved 67 text files after Quick on
  NTFS; with every sector searched it carves 73. The tables of the earlier runs below are kept as they were
  measured.

## Results with directory contents in phase 2 (third run)

| Image | Coverage | PhotoRec carved | Originals with a raw marker | File names in the raw image | Non-zero blocks unchanged |
|---|---|---|---|---|---|
| original | none | 219 (148 jpg, 50 png, 21 zip) | 350 of 350 | 350 of 350 | 85,358 (100%) |
| Quick | 2.2% | 67 (txt) | 163 | 0 | 79,612 (93%) |
| Standard | 9.0% | 0 | 76 | 0 | 62,099 (73%) |
| Thorough | 26.9% | 0 | 26 | 0 | 25,888 (30%) |
| Full | 100% | 0 | 0 | 0 | 0 (0%) |

TestDisk, ntfsls and the identical-file counts are as in the table below: no tier leaves a partition, a volume or
an intact file. File names are counted as the distinct markers written in UTF-16, the encoding NTFS uses for names.
In the original, all 350 names are in the `$MFT` records and again in the root directory's index records. The
earlier planner overwrote only the `$MFT`, so the index records kept every name through the partial tiers; phase 2
now covers them, and no name survives any tier. Phase 2 still writes 5.6 MiB.

## Results with the file-type priority (second run)

| Image | Coverage | TestDisk table | TestDisk search | ntfsls | PhotoRec carved | Identical originals | Originals in carved files | Originals with a raw marker | Non-zero blocks unchanged |
|---|---|---|---|---|---|---|---|---|---|
| original | none | 1 partition | NTFS found | opens, 350 files | 219 (148 jpg, 50 png, 21 zip) | 219 of 350 | 219 of 350 | 350 of 350 | 85,358 of 85,358 (100%) |
| Quick | 2.2% | none | nothing found | does not open | 67 (txt) | 0 | 67 | 163 | 79,633 (93%) |
| Standard | 9.0% | none | nothing found | does not open | 0 | 0 | 0 | 76 | 62,120 (73%) |
| Thorough | 27.0% | none | nothing found | does not open | 0 | 0 | 0 | 26 | 25,925 (30%) |
| Full | 100% | none | nothing found | does not open | 0 | 0 | 0 | 0 | 0 (0%) |

How far phase 3 reached into each type on the simulated disk:

| Tier | Documents (100 files) | Archives (40) | Images (200) | Content stripes |
|---|---|---|---|---|
| Quick | first 128 KiB | first 128 KiB | first 4 KiB | none |
| Standard | whole files | first 2 MiB | first 8 KiB | 1.0 MiB |
| Thorough | whole files | whole files | first 512 KiB | 53.0 MiB |

The 26 files with a marker left after Thorough were traced to their clusters with `ntfscluster`. 23 are PNG files
larger than 512 KiB, whose comment chunk ImageMagick wrote near the end of the file, beyond the covered head; their
headers are overwritten and PhotoRec carves none of them. 3 are fragmented ZIP files: "whole files" means the whole
first extent, and their later fragments, which hold the central directory with the member names, lie in other
extents.

## Results with one head length for every file (first run)

| Image | Coverage | TestDisk table | TestDisk search | ntfsls | PhotoRec carved | Identical originals | Originals in carved files | Originals with a raw marker | Non-zero blocks unchanged |
|---|---|---|---|---|---|---|---|---|---|
| original | none | 1 partition | NTFS found | opens, 350 files | 219 (148 jpg, 50 png, 21 zip) | 219 of 350 | 219 of 350 | 350 of 350 | 85,358 of 85,358 (100%) |
| Quick | 2.2% | none | nothing found | does not open | 90 (txt) | 0 | 90 | 180 | 80,574 (94%) |
| Standard | 8.9% | none | nothing found | does not open | 22 (txt) | 0 | 22 | 110 | 63,731 (75%) |
| Thorough | 26.9% | none | nothing found | does not open | 0 | 0 | 0 | 26 | 15,354 (18%) |
| Full | 100% | none | nothing found | does not open | 0 | 0 | 0 | 0 | 0 (0%) |

What each tier's plan contained on the simulated disk:

| Tier | Partition tables | Filesystem metadata | File heads | Content stripes or remaining content | Report label |
|---|---|---|---|---|---|
| Quick | 34 KB | 5.6 MiB | first 32 KB of all 340 non-resident files, 10.5 MiB | 12 stripes, 6.6 MiB | partial overwrite, not a NIST SP 800-88 Clear |
| Standard | 34 KB | 5.6 MiB | first 256 KB of every file, 76.5 MiB | 12 stripes, 9.4 MiB | partial overwrite, not a NIST SP 800-88 Clear |
| Thorough | 34 KB | 5.6 MiB | first 2 MB of every file, 267.9 MiB | 4 stripes, 2.0 MiB | partial overwrite, not a NIST SP 800-88 Clear |
| Full | 34 KB | 5.6 MiB | not needed | remaining content, 1018.4 MiB | NIST SP 800-88 Clear |

The baseline shows the tools work on this image. PhotoRec recovered 219 of the 240 typed files intact from the
untouched original. It missed 2 JPEGs and 3 ZIPs, which `ntfscp` had stored in fragments. It did not report the
text files of the original at all.

## Findings

The findings below come from the first run; the second run changes findings 3 and 4 as noted, and the fourth run
(above) extends them to FAT32, exFAT and ext4.

1. **Every tier removes the structure.** After any tier, TestDisk finds neither the partition table nor the NTFS
   volume, even with its deeper search, and the filesystem no longer opens. Phases 1 and 2 cover both GPT copies,
   both NTFS boot sectors, the MFT and its mirror at the start of the run.

2. **Every tier stops recovery of typed files by standard tools.** After Quick, PhotoRec carves no JPEG, PNG or
   ZIP, and no carved file matches an original. Carving starts at a recognized header, and phase 3 overwrites the
   header of every located file.

3. **Plain text is the exception.** Text needs no header to be recognized. After Quick, PhotoRec carved text from
   90 files, and markers of 180 files are readable in the raw image. Standard reduces this to 22 carved files.
   Thorough leaves none carved, but markers of 26 files remain in the raw image. Text, CSV, logs, source code and
   similar formats are readable wherever their content survives.
   With the file-type priority, Standard and Thorough cover every document whole and PhotoRec carves nothing. Quick
   still leaves text fragments from 67 files, because its budget reaches the first 128 KiB of each document and the
   larger text files continue past that.

4. **Partial tiers leave most of the content bytes.** Quick leaves 94% of the original's non-zero blocks unchanged,
   and Standard 75%. Those bytes are not organized into files that standard tools can name or open, but they are on
   the disk. A specialist working with the raw image could still extract content from them. With the priority order
   the share is about the same for Quick and Standard and higher for Thorough (30% instead of 18%), because the
   budget goes to whole documents and archives first and less to the tails of large images.

5. **Full leaves nothing.** No partition, volume, carved file, marker or original block survives.

## What the product may claim

- Quick, Standard and Thorough: partitions, filesystem and the headers of located files are overwritten, every
  located file in Standard and Thorough. Standard recovery tools then find no partitions; after Standard and
  Thorough they recover no typed files intact. Quick reaches the headers of every file only where the files are
  few for the disk: on the 10 TB disk with 60,000 files it covered the documents and archives, not the photos
  (fifth run). Files deleted before the run are not located at all and are reached only by the content stripes:
  on a 4 TB disk of deleted photos, 78% of samples still held data after Quick (eighth run). This is **not** a NIST
  SP 800-88 Clear: most content bytes remain, and text content stays readable in the raw data. The report's label
  already says so.
- Full: a NIST SP 800-88 Clear. Nothing was recoverable by the tools above.
- A disk holding sensitive text, such as documents exported to plain text, CSV or source code, should get the Full
  tier or a firmware sanitize, not a time-budgeted tier. The tier cards and the report notes should state this.

## Limits of this verification

- **File names in large directories.** Phase 2 covers the directory contents the scan walks: every NTFS index
  allocation, in the directory's base record or, for a large directory, in the extension records its attribute list
  points to (since 2026-10-30; checked on a synthetic volume, not yet on a real one), every FAT and exFAT directory
  up to the walk's limits, and up to 4096 blocks of each ext directory. Directories beyond those limits keep their
  names.
- **Fragmented files.** Phase 3 reaches the first extent of a file. The later extents of a fragmented file are reached
  only by the stripes or by Full.
- **Scaled, not real hardware.** The simulation scales the throughput but not the number of files: 340 files on
  1 GiB correspond to about 680,000 files on 2 TB. On a real drive the seeks for that many heads cost far more
  of the budget at 100 IOPS. The fifth run measured it on a real 10 TB hard disk: Quick reached 23,000 of 51,000
  file heads. One drive and one file layout; the sixth and seventh runs add a SATA SSD, the eighth a USB disk.
- **Four filesystems.** NTFS, FAT32, exFAT and ext4 were measured (fourth run). HFS+, APFS, Btrfs and XFS, which
  the scan also walks for files since 2026-10-30, were not: the container has no HFS+ or APFS write support, and
  XFS and Btrfs were checked only for the located file heads, not with recovery tools.
- **Contiguous, freshly written files.** Files written by `ntfscp` to an empty volume are mostly unfragmented (three of the ZIP files were not).
  Deleted files, older fragments and unallocated space with old content were not part of this test. Their headers
  are not located by the scan and are reached only by the stripes or by Full.
- **Standard tools only.** No laboratory techniques were tried. A single overwrite is the Clear
  technique of NIST SP 800-88 for this media class; the partial tiers make no claim against specialist recovery.
- **SSDs.** On flash media, overwrites go through the controller's mapping, so remapped blocks may keep old data.
  This test says nothing about SSDs; for them the firmware sanitize (a Purge technique) is the recommended path.

Where this document calls a Full run a Clear, it means the Clear technique of NIST SP 800-88: the program's label names
the technique and its limits since 2026-11-29, and the runs before that day carried the shorter label.

## Re-running

```bash
docker run --rm --privileged -v ${PWD}:/src -v D:\tmp\wipeclock-verify:/work -v prioritywipe-cargo:/usr/local/cargo/registry -v prioritywipe-target:/target rust:1-slim-bookworm sh /src/scripts/verify-recovery.sh
```

`FS` picks the filesystem (`ntfs`, the default; `fat`, `exfat`, `ext4`), with a work directory of its own per
filesystem. `SIZE_MIB`, `SIM_DISK_GB`, `SIM_MBS`, `SIM_IOPS`, `TIERS` and `KEEP=1` change the
image size, the simulated disk, the tiers and whether the wiped copies and carved files are kept. The results table
is written to `results.md` in the work directory, next to the TestDisk and PhotoRec logs and the wipe reports.
