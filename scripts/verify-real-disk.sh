#!/bin/sh
# Verification on a real disk (docs/03 test plan). Puts a realistic NTFS volume on the disk
# under test (GPT, one partition over the whole disk, FILES marked files of a photo-heavy home disk, see
# real-disk-files.py) and measures what standard recovery tools find:
#
#   - stage `tiers`: for every tier in TIERS, a fresh volume, `prioritywipe wipe --tier T` of the whole disk;
#   - stage `free`: for every tier in FREE_TIERS, a fresh volume with DELETE_PERCENT of the files deleted,
#     `prioritywipe free-space --partition 1 --tier T --check-files`; the kept files must stay intact.
#
# CHECK_FILES=0 leaves out `--check-files` (it reads every kept byte twice, outside the time budget) and
# MEASURE=0 leaves out the measurements, for a timed run alone.
#
# Each volume is measured before (once per stage) and after the run: TestDisk's partition list, the NTFS
# boot sector and its backup, the filesystem listing and the deleted names (The Sleuth Kit's fls, and
# ntfsundelete), PhotoRec (files carved, byte-identical to a written file, carrying a marker), and a raw scan
# for markers (ASCII content, UTF-16 names). The scans read only the parts of the disk the volume allocated,
# taken from its $Bitmap before any file is deleted, so a 10 TB disk is not read whole after every run: the
# disk should hold only zeros before the first volume (scripts/real-disk-full.sh). ntfs-3g leaves gaps of
# 4 to 15 MiB between files, so the parts are cluster runs with gaps under 1 MiB merged (some 50,000 on the
# HGST, 146 GiB spread over 870 GB), and PhotoRec reads them joined end to end in one device-mapper device.
#
# Needs a privileged container (partition nodes, loop devices, an ntfs-3g mount). Every write goes to
# DEVICE, which real-disk-guard.sh checks by model and size before each step that writes:
#
#   docker run -d --name hgst-verify --privileged -v D:\tmp\hgst-experiments:/work \
#     -v ${PWD}:/src:ro -v prioritywipe-target:/target:ro -e DEVICE=/dev/sdd \
#     -e EXPECT_MODEL="HGST HUH721010ALE604" -e EXPECT_BYTES=10000831348736 debian:bookworm \
#     sh /src/scripts/verify-real-disk.sh
#
# Results go to /work/real-disk.md, logs and wipe reports to /work/<stage>/; carved files go to SCRATCH
# (inside the container) and are deleted after counting.
set -eu
WORK="${WORK:-/work}"
SCRATCH="${SCRATCH:-/var/tmp/verify}"
FILES="${FILES:-60000}"
STAGES="${STAGES:-tiers free}"
TIERS="${TIERS:-quick standard thorough}"
FREE_TIERS="${FREE_TIERS:-quick thorough}"
DELETE_PERCENT="${DELETE_PERCENT:-30}"
CHECK_FILES="${CHECK_FILES:-1}"
MEASURE="${MEASURE:-1}"

need=""
for tool in ntfs-3g mkntfs ntfsundelete ntfsfix testdisk photorec fls icat sfdisk convert dmsetup python3; do
  command -v "$tool" >/dev/null 2>&1 || need=1
done
if [ -n "$need" ]; then
  echo "== installing ntfs-3g, testdisk, sleuthkit, fdisk, imagemagick, dmsetup, python3"
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ntfs-3g testdisk sleuthkit fdisk imagemagick dmsetup \
    python3 >/dev/null 2>&1
fi
. /src/scripts/real-disk-guard.sh
guard

part_offset=$((2048 * 512))
part_sectors=$(((EXPECT_BYTES / 512 - 4096) / 8 * 8))
part_bytes=$((part_sectors * 512))
mnt=/mnt/verify
mkdir -p "$WORK" "$SCRATCH" "$mnt"
results="$WORK/real-disk.md"
log() { echo "$(date -u +%H:%M:%S) $*" | tee -a "$WORK/timeline.txt"; }

# Medium errors the kernel logged for DEVICE so far (read or write errors the disk reported).
disk_errors() {
  dmesg 2>/dev/null | grep -c -E "(critical medium|I/O) error.*dev ${DEVICE#/dev/}|${DEVICE#/dev/}.*(Medium Error|Unrecovered read)" || true
}

# Node of partition 1 of DEVICE after the kernel re-read the table (containers have no udev).
part_node() {
  name=${DEVICE#/dev/}
  case "$name" in *[0-9]) p="${name}p1" ;; *) p="${name}1" ;; esac
  blockdev --rereadpt "$DEVICE"
  i=0
  while [ ! -e "/sys/block/$name/$p/dev" ] && [ "$i" -lt 40 ]; do sleep 0.25; i=$((i + 1)); done
  [ -e "/sys/block/$name/$p/dev" ] || { echo "the kernel shows no partition 1 on $DEVICE"; exit 1; }
  rm -f "/dev/$p"
  mknod "/dev/$p" b "$(cut -d: -f1 "/sys/block/$name/$p/dev")" "$(cut -d: -f2 "/sys/block/$name/$p/dev")"
  PART="/dev/$p"
}

# A read-only loop device over the volume's place on the disk, whatever the partition table says now.
volume_loop() { losetup -f --show -r -o "$part_offset" --sizelimit "$part_bytes" "$DEVICE"; }

# A read-only device-mapper device that joins the regions in $1 end to end (containers have no udev).
joined=verify-joined
join_regions() {
  python3 /tmp/table.py "$DEVICE" "$1" | dmsetup create --readonly --noudevsync "$joined"
  dmsetup mknodes "$joined"
  echo "/dev/mapper/$joined"
}
dmsetup remove --noudevsync "$joined" 2>/dev/null || true

cat > /tmp/regions.py <<'PY'
# Allocated cluster runs of an NTFS $Bitmap as absolute disk byte ranges, gaps under 1 MiB merged.
import sys
bitmap, base, cluster = open(sys.argv[1], "rb").read(), int(sys.argv[2]), 4096
runs, start, prev, gap = [], None, None, (1 << 20) // cluster
step = 1 << 16
for chunk_at in range(0, len(bitmap), step):
    chunk = bitmap[chunk_at:chunk_at + step]
    if chunk.count(0) == len(chunk):
        continue
    for i, byte in enumerate(chunk):
        if not byte:
            continue
        for bit in range(8):
            if byte >> bit & 1:
                c = (chunk_at + i) * 8 + bit
                if start is not None and c - prev > gap:
                    runs.append((start, prev))
                    start = None
                if start is None:
                    start = c
                prev = c
if start is not None:
    runs.append((start, prev))
for a, b in runs:
    print(base + a * cluster, (b - a + 1) * cluster)
PY

cat > /tmp/table.py <<'PY'
# A device-mapper table that joins the regions (byte offset and length per line) of a device end to end.
import sys
at = 0
for line in open(sys.argv[2]):
    off, length = map(int, line.split())
    print(at, length // 512, "linear", sys.argv[1], off // 512)
    at += length // 512
PY

cat > /tmp/boot.py <<'PY'
# Whether the NTFS boot sector and its backup (last sector of the partition) are still there.
import os, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
off, size = int(sys.argv[2]), int(sys.argv[3])
def ntfs(at):
    os.lseek(fd, at, 0)
    return os.read(fd, 512)[3:11] == b"NTFS    "
print(f"{'yes' if ntfs(off) else 'no'}/{'yes' if ntfs(off + size - 512) else 'no'}")
PY

cat > /tmp/markers.py <<'PY'
# Distinct markers in the given regions of the disk: kept and deleted, ASCII (content) and UTF-16 (names).
import os, re, sys
fd = os.open(sys.argv[1], os.O_RDONLY)
ascii_pat = re.compile(rb"WC([MD])-(\d{6})")
utf16_pat = re.compile(rb"W\x00C\x00([MD])\x00-\x00((?:[0-9]\x00){6})")
seen = {k: set() for k in ("Ma", "Da", "Mu", "Du")}
for line in open(sys.argv[2]):
    off, length = map(int, line.split())
    end, tail = off + length, b""
    while off < end:
        os.lseek(fd, off, 0)
        chunk = os.read(fd, min(64 << 20, end - off))
        if not chunk:
            break
        data = tail + chunk
        for m in ascii_pat.finditer(data):
            seen[m.group(1).decode() + "a"].add(m.group(2))
        for m in utf16_pat.finditer(data):
            seen[m.group(1).decode() + "u"].add(m.group(2))
        tail, off = data[-40:], off + len(chunk)
print(*(len(seen[k]) for k in ("Ma", "Da", "Mu", "Du")))
PY

cat > /tmp/carved.py <<'PY'
# Carved files: count by type, byte-identical to a kept file, and distinct kept / deleted markers in them.
import hashlib, os, re, sys
known = {line.split(None, 1)[0] for line in open(sys.argv[1])}
kinds, intact, kept, gone = {}, 0, set(), set()
pat = re.compile(rb"WC([MD])-(\d{6})")
for d, _, names in os.walk(sys.argv[2]):
    for n in names:
        if n == "report.xml":
            continue
        data = open(os.path.join(d, n), "rb").read()
        ext = n.rsplit(".", 1)[-1]
        kinds[ext] = kinds.get(ext, 0) + 1
        if hashlib.sha256(data).hexdigest() in known:
            intact += 1
        for m in pat.finditer(data):
            (kept if m.group(1) == b"M" else gone).add(m.group(2))
detail = ",".join(f"{k}:{v}" for k, v in sorted(kinds.items(), key=lambda kv: -kv[1])[:6]) or "none"
print(sum(kinds.values()), intact, len(kept), len(gone), detail)
PY

cat > /tmp/report.py <<'PY'
# The run's result from its report: coverage or free-space figures, the label and the time it took.
import json, sys
from datetime import datetime
r = json.load(open(sys.argv[1]))
def t(s):
    return datetime.fromisoformat(s.replace("Z", "+00:00"))
took = (t(r["finished_at"]) - t(r["started_at"])).total_seconds() / 60 if r.get("finished_at") else 0
f = r.get("free_space")
if f:
    c = f.get("check") or {}
    what = (f"records {f['records_removed']}/{f['records_found']} removed, {f['deleted_heads']} heads, "
            f"free space {100 * f['free_bytes_overwritten'] / max(f['free_bytes'], 1):.1f}% overwritten, "
            f"files unchanged: {c.get('files_unchanged')}")
else:
    what = f"{100 * r['plan']['coverage']:.1f}% planned, " + ", ".join(
        f"{p['name']} {p['bytes_written'] / 1e9:.1f} GB" for p in r["phases"])
print(f"{what}; {took:.0f} min|{r['label']}")
PY

echo "== base images"
mkdir -p "$SCRATCH/bases"
i=0
for size in 640x480 800x600 1024x768 1280x960 1600x1200 1920x1080 2048x1536 2400x1600 1200x1600 3000x2000 \
  720x1280 1080x1920; do
  i=$((i + 1))
  [ -s "$SCRATCH/bases/b$i.jpg" ] || convert -seed "$i" -size "$size" xc: +noise Random -quality 90 "$SCRATCH/bases/b$i.jpg"
done
for i in 1 2 3 4 5 6; do
  [ -s "$SCRATCH/bases/p$i.png" ] || convert -seed "$((100 + i))" -size "$((150 * i))x$((100 * i))" xc: +noise Random "$SCRATCH/bases/p$i.png"
done

# A fresh volume in $1 with $2 percent of the files deleted again.
populate() {
  dir=$1
  pct=$2
  guard
  log "$dir: GPT and one NTFS partition over the disk, $FILES files, $pct% deleted again"
  printf 'label: gpt\nstart=2048, size=%d, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n' "$part_sectors" |
    sfdisk -q "$DEVICE"
  part_node
  mkntfs -q -Q -F -c 4096 -s 512 -p 2048 -H 255 -S 63 -L VERIFY "$PART"
  ntfs-3g "$PART" "$mnt"
  python3 /src/scripts/real-disk-files.py "$mnt" "$FILES" "$pct" "$SCRATCH/bases" "$dir/manifest.sha256" \
    "$dir/deleted.list"
  umount "$mnt"
  loop=$(volume_loop)
  icat -f ntfs "$loop" 6 > "$SCRATCH/bitmap"
  losetup -d "$loop"
  python3 /tmp/regions.py "$SCRATCH/bitmap" "$part_offset" > "$dir/regions.txt"
  rm -f "$SCRATCH/bitmap"
  if [ -s "$dir/deleted.list" ]; then
    ntfs-3g "$PART" "$mnt"
    (cd "$mnt" && tr '\n' '\0' < "$dir/deleted.list" | xargs -0 rm -f)
    umount "$mnt"
  fi
  sync
  log "$dir: $(wc -l < "$dir/manifest.sha256") files to keep, $(wc -l < "$dir/deleted.list") deleted;" \
    "allocated parts: $(awk '{n++; s += $2} END {printf "%d regions, %.1f GB", n, s / 1e9}' "$dir/regions.txt")"
}

# Measure the disk now and add a row named $2 with the run summary $3 to the results.
measure() {
  dir=$1
  name=$2
  summary=$3
  [ "$MEASURE" = 1 ] || return 0
  log "measure $name"
  cd "$SCRATCH"
  listed=$(testdisk /list "$DEVICE" 2>/dev/null | grep -c -E '^ *[0-9]+ [PE*L] ' || true)
  boot=$(python3 /tmp/boot.py "$DEVICE" "$part_offset" "$part_bytes")
  loop=$(volume_loop)
  if fls -f ntfs -r -p "$loop" > "$dir/fls-$name.txt" 2>&1; then
    listing="$(grep -c 'WCM-' "$dir/fls-$name.txt" || true) kept"
  else
    listing="does not open"
  fi
  fls_deleted=$(fls -f ntfs -r -d -p "$loop" 2>/dev/null | grep -c 'WCD-' || true)
  undelete=$(ntfsundelete -s "$loop" 2>/dev/null | grep -c 'WCD-' || true)
  keep="-"
  fix="-"
  case "$name" in
    free-*)
      fix=$(ntfsfix -n "$loop" > "$dir/ntfsfix-$name.txt" 2>&1 && echo clean || echo "reports problems")
      if ntfs-3g -o ro "$loop" "$mnt" 2> "$dir/mount-$name.txt"; then
        bad=$(cd "$mnt" && sha256sum -c --quiet "$dir/manifest.sha256" 2>/dev/null | grep -c FAILED || true)
        keep="$(($(wc -l < "$dir/manifest.sha256") - bad)) of $(wc -l < "$dir/manifest.sha256")"
        umount "$mnt"
      else
        keep="does not mount"
      fi ;;
  esac
  losetup -d "$loop"
  # shellcheck disable=SC2046 # the four counts are meant to split
  set -- $(python3 /tmp/markers.py "$DEVICE" "$dir/regions.txt")
  raw_kept=$1
  raw_gone=$2
  names_kept=$3
  names_gone=$4
  rm -rf "$SCRATCH/rec"
  mkdir -p "$SCRATCH/rec"
  all=$(join_regions "$dir/regions.txt")
  # PhotoRec reads the terminal for a key now and then: give it no input.
  photorec /log /d "$SCRATCH/rec/r" /cmd "$all" partition_none,blocksize,512,fileopt,everything,enable,search \
    < /dev/null > /dev/null 2>&1 || true
  dmsetup remove --noudevsync "$joined"
  mv photorec.log "$dir/photorec-$name.log" 2>/dev/null || true
  # shellcheck disable=SC2046 # the five fields are meant to split
  set -- $(python3 /tmp/carved.py "$dir/manifest.sha256" "$SCRATCH/rec")
  rm -rf "$SCRATCH/rec"
  kept=$(wc -l < "$dir/manifest.sha256")
  gone=$(wc -l < "$dir/deleted.list")
  echo "| $name | $summary | $listed | $boot | $listing; $fls_deleted deleted | $undelete | $1 ($5) | $2 | $3 of $kept | $4 of $gone | $raw_kept / $names_kept of $kept | $raw_gone / $names_gone of $gone | $keep | $fix | $(disk_errors) |" >> "$results"
  log "$(tail -1 "$results")"
}

if [ ! -s "$results" ]; then
  echo "| Run | Result | TestDisk partitions | NTFS boot / backup | fls: names listed | ntfsundelete | PhotoRec carved | carved byte-identical | kept files in carved data | deleted files in carved data | kept markers raw / names | deleted markers raw / names | kept files intact | ntfsfix -n | kernel medium errors |" > "$results"
  echo "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|" >> "$results"
fi
log "start: $FILES files per volume, stages $STAGES; kernel medium errors so far: $(disk_errors)"

for stage in $STAGES; do
  dir="$WORK/$stage"
  mkdir -p "$dir"
  case "$stage" in
    tiers)
      first=1
      for tier in $TIERS; do
        populate "$dir" 0
        if [ "$first" = 1 ]; then
          measure "$dir" "tiers-original" "volume as written"
          first=0
        fi
        guard
        log "wipe --tier $tier"
        status=0
        printf 'disk %s\n' "$DISK_NUMBER" | "$PRIORITYWIPE" --report "$dir/wipe-$tier.json" wipe "$DISK_NUMBER" \
          --tier "$tier" > "$dir/wipe-$tier.txt" 2> "$dir/wipe-$tier.progress" || status=$?
        summary=$(python3 /tmp/report.py "$dir/wipe-$tier.json" 2>/dev/null | cut -d'|' -f1 || echo "no report")
        log "wipe --tier $tier: exit $status, $summary"
        measure "$dir" "wipe-$tier" "$summary"
      done ;;
    free)
      first=1
      for tier in $FREE_TIERS; do
        populate "$dir" "$DELETE_PERCENT"
        if [ "$first" = 1 ]; then
          measure "$dir" "free-original" "volume as written, $DELETE_PERCENT% deleted"
          first=0
        fi
        guard
        log "free-space --partition 1 --tier $tier"
        status=0
        check=""
        [ "$CHECK_FILES" = 1 ] && check=--check-files
        # $check is one flag or nothing, so it is left unquoted.
        printf 'disk %s\n' "$DISK_NUMBER" | "$PRIORITYWIPE" --report "$dir/free-$tier.json" free-space \
          "$DISK_NUMBER" --partition 1 --tier "$tier" $check > "$dir/free-$tier.txt" \
          2> "$dir/free-$tier.progress" || status=$?
        summary=$(python3 /tmp/report.py "$dir/free-$tier.json" 2>/dev/null | cut -d'|' -f1 || echo "no report")
        log "free-space --tier $tier: exit $status, $summary"
        measure "$dir" "free-$tier" "$summary"
      done ;;
    *)
      echo "unknown stage $stage"
      exit 1 ;;
  esac
done
log "done; kernel medium errors: $(disk_errors)"
cat "$results"
echo "VERIFY REAL DISK DONE"
