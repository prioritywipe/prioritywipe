#!/bin/sh
# Hard stops of the free-space overwrite (`prioritywipe free-space`): the run is killed (SIGKILL, no chance
# to clean up) in the middle of its writes, as a crash or a closed laptop would end it, and the volume is
# checked as it was left and again after a second run. For each filesystem of FS_LIST (fat16, fat32,
# exfat, ntfs) builds a GPT disk image with one partition, fills it through the filesystem driver with a
# keep set of files (markers WCK-nnnnn) and a delete set (markers WCD-nnnnn; some with long names, some
# in a folder that stays, some in a folder deleted whole), deletes the delete set, and traces one
# undisturbed Full run with strace: its writes to the image, and the flush that ends each stage. Then,
# for the first, a middle and the last write of every stage, on a fresh copy:
#
#   - a Full run that strace kills as it starts that write (strace -e inject=pwrite64:signal=SIGKILL);
#   - after the stop: fsck (fsck.vfat -n, fsck.exfat -n, ntfsfix -n), the keep set read back through a
#     read-only mount and compared by SHA-256, and prioritywipe's own analysis (a dry run) still reading
#     the volume;
#   - a second Full run with --check-files: its exit status and its check after the run;
#   - after it: fsck, the keep set, and the names of deleted files The Sleuth Kit's fls -d still lists.
#
# The kill ends the process between two writes; every write before it has reached the image. A stop that
# lands only some sectors of a write (a power cut, a pulled stick) is covered by the unit tests in
# crates/sp-core/src/freespace/tests/hard_stop.rs, which replay every write of a run with sectors lost.
#
# Meant for a privileged Debian container (loop mounts, FUSE for ntfs-3g) with the repository at /src,
# a work directory at /work (about 600 MB; a tmpfs keeps the many image copies off the disks) and the
# results copied to /out, for example from Windows (Docker Desktop):
#
#   docker run --rm --privileged --tmpfs /work:size=2g -e OUT=/out -v ${PWD}:/src \
#     -v D:\tmp\prioritywipe-stop:/out -v prioritywipe-cargo:/usr/local/cargo/registry \
#     -v prioritywipe-target:/target rust:1-slim-bookworm sh /src/scripts/verify-hard-stop.sh
#
# Only files under /work and OUT are written. The results go to /work/results.md, the logs next to it;
# with OUT set they are copied there at the end.
set -eu
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}"
WORK="${WORK:-/work}"
SIZE_MIB="${SIZE_MIB:-128}"
FS_LIST="${FS_LIST:-fat16 fat32 exfat ntfs}"
OUT="${OUT:-}"
BASIC_DATA=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7

need=""
for tool in fls mkntfs ntfs-3g ntfsfix mkfs.vfat fsck.vfat mkfs.exfat fsck.exfat sfdisk python3 strace; do
  command -v "$tool" >/dev/null 2>&1 || need=1
done
if [ -n "$need" ]; then
  echo "== installing sleuthkit, ntfs-3g, dosfstools, exfatprogs, fdisk, python3, strace"
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq sleuthkit ntfs-3g dosfstools exfatprogs fdisk \
    python3 strace >/dev/null
fi
mnt=/mnt/prioritywipe-stop
mkdir -p "$mnt"

echo "== build"
(cd /src && cargo build -p sp-cli --locked -q)
PRIORITYWIPE="$CARGO_TARGET_DIR/debug/prioritywipe"
"$PRIORITYWIPE" --version

mkdir -p "$WORK"
cd "$WORK"
rm -rf files ./*.img ./*.log ./*.txt ./*.json ./*.sha256 results.md files.list

echo "== known files"
# set kind id kib folder long-name
awk 'function emit(set, kind, kib, dir, long) { printf "%s %s %05d %d %s %d\n", set, kind, ++n, kib, dir, long }
BEGIN { srand(11)
  for (i = 0; i < 20; i++) emit("keep", i % 2 ? "bin" : "txt", 1 + int(rand() * 400), i % 3 ? "." : "Keep", i % 2)
  for (i = 0; i < 60; i++) emit("del", i % 2 ? "bin" : "txt", 1 + int(rand() * 400), i % 3 == 0 ? "Old" : i % 3 == 1 ? "Gone" : ".", i % 2)
  for (i = 0; i < 10; i++) emit("del", "tiny", 0, ".", 0)
}' > files.list
mkdir -p files/Keep files/Old files/Gone
while read -r set kind id kib dir long; do
  if [ "$set" = keep ]; then marker="WCK-$id"; else marker="WCD-$id"; fi
  ext=$kind
  [ "$kind" = tiny ] && ext=txt
  name="$marker.$ext"
  [ "$long" = 1 ] && name="Holiday notes $marker.$ext"
  out="files/$dir/$name"
  case "$kind" in
    bin) { printf '%s' "$marker"; head -c "$((kib * 1024))" /dev/urandom; } > "$out" ;;
    txt) awk -v m="$marker" -v kib="$kib" 'BEGIN { for (i = 0; i < kib * 16; i++)
           printf "%s line %06d the quick brown fox jumps over the lazy dog 0123456789\n", m, i }' > "$out" ;;
    tiny) printf '%s small note\n' "$marker" > "$out" ;;
  esac
done < files.list
(cd files && find . -type f -name '*WCK-*' -exec sha256sum {} + | sort -k2) > keep.sha256
keep_count=$(wc -l < keep.sha256)
del_count=$(find files -type f -name '*WCD-*' | wc -l)
echo "keep set $keep_count files, delete set $del_count files"

# Exit status, check after the run and records found / removed / left of a free-space report.
cat > /tmp/report.py <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
s = r["free_space"]
c = s.get("check") or {}
check = "passed" if c and not c.get("error") and c["allocation_unchanged"] and c["live_metadata_unchanged"] \
    and c.get("files_unchanged") is not False and c["patches_failed"] == 0 and c["mismatches"] == 0 else "FAILED"
print(f"{check}, records {s['records_found']} / {s['records_removed']} / {c.get('records_left', '?')}")
PY

total=$((SIZE_MIB * 2048))
part=$((total - 4096))

mount_rw() {
  if [ "$FS" = ntfs ]; then ntfs-3g "$1" "$mnt"; else mount -o loop "$1" "$mnt"; fi
}

mount_ro() {
  if [ "$FS" = ntfs ]; then ntfs-3g -o ro "$1" "$mnt" 2>/dev/null; else mount -o loop,ro "$1" "$mnt" 2>/dev/null; fi
}

# fsck and the keep set of disk image $1, the fsck log named after $2: "clean, keep set 20 of 20".
volume() {
  dd if="$1" of=part.img bs=1M skip=1 count=$((part / 2048)) status=none
  log="fsck-$2.log"
  case "$FS" in
    fat16|fat32) fsck.vfat -n part.img > "$log" 2>&1 && fsck=clean || fsck="ERRORS ($log)" ;;
    exfat) fsck.exfat -n part.img > "$log" 2>&1 && fsck=clean || fsck="ERRORS ($log)" ;;
    ntfs) ntfsfix -n part.img > "$log" 2>&1 && fsck=clean || fsck="ERRORS ($log)" ;;
  esac
  if mount_ro part.img; then
    kept=$( (cd "$mnt" && sha256sum -c "$WORK/keep.sha256" 2>/dev/null) | grep -c ': OK$' || true)
    umount "$mnt"
    keep="$kept of $keep_count"
  else
    keep="does not mount"
  fi
  echo "$fsck, keep set $keep"
}

# A Full run on disk image $1 named $2 on the command line, report $3, log $4, under strace, which logs
# the writes to the image and the flushes to $5 and, with $6, kills the run as it starts write $6.
run() {
  echo "$2" > confirm.txt
  inject=""
  [ -z "${6:-}" ] || inject="-e inject=pwrite64:signal=SIGKILL:when=$6"
  # shellcheck disable=SC2086 # $inject is empty or one option
  strace -f -qq -o "$5" -e trace=pwrite64,fsync,fdatasync $inject "$PRIORITYWIPE" --image "$1" --report "$3" \
    free-space --partition 1 --tier full --check-files < confirm.txt > "$4" 2>&1
}

{
  echo "Delete set: $del_count files; keep set: $keep_count files. Each run is killed as it starts the write"
  echo "shown, on a fresh copy; then a second Full run (--check-files) on what it left."
  echo
  echo "| Image | Stopped at | Stage | After the stop: fsck, keep set | Analysis after the stop | Second run | After it: fsck, keep set | fls -d: deleted names |"
  echo "|---|---|---|---|---|---|---|---|"
} > results.md

for FS in $FS_LIST; do
  echo "== $FS: format, fill, delete"
  rm -f part.img
  truncate -s "$((part * 512))" part.img
  case "$FS" in
    fat16) mkfs.vfat -F 16 -n VERIFY part.img >/dev/null ;;
    fat32) mkfs.vfat -F 32 -s 1 -n VERIFY part.img >/dev/null ;;
    exfat) mkfs.exfat -c 4K -L VERIFY part.img >/dev/null ;;
    ntfs) mkntfs -q -F -Q -c 4096 -p 2048 -H 255 -S 63 -L VERIFY part.img >/dev/null 2>&1 ;;
    *) echo "unknown filesystem $FS"; exit 1 ;;
  esac
  mount_rw part.img
  cp -r files/. "$mnt"/
  umount "$mnt"
  mount_rw part.img
  (cd files && find . -type f -name '*WCD-*' ! -path './Gone/*') | while read -r f; do rm -f "$mnt/$f"; done
  rm -rf "$mnt/Gone"
  umount "$mnt"
  truncate -s "${SIZE_MIB}M" "$FS.img"
  printf 'label: gpt\nstart=2048, size=%d, type=%s\n' "$part" "$BASIC_DATA" | sfdisk -q "$FS.img"
  dd if=part.img of="$FS.img" bs=1M seek=1 conv=notrunc status=none
  rm -f part.img
  names=$(fls -r -d -o 2048 "$FS.img" 2>/dev/null | grep -c 'WCD-' || true)
  echo "| $FS original | - | - | $(volume "$FS.img" "$FS-original") | - | - | - | $names |" >> results.md

  echo "== $FS: an undisturbed Full run"
  cp "$FS.img" stop.img
  status=0
  run stop.img stop.img "full-$FS.json" "full-$FS.log" "full-$FS.trace" || status=$?
  echo "| $FS undisturbed | - | - | $(volume stop.img "$FS-full") | - | exit $status, $(python3 /tmp/report.py "full-$FS.json") | - | $(fls -r -d -o 2048 stop.img 2>/dev/null | grep -c 'WCD-' || true) |" >> results.md
  tail -1 results.md
  # The stages in order, and per stage (the flushes before a write) its first, a middle and its last
  # write: "write stage" lines, then "total N".
  python3 -c 'import json,sys; print("\n".join(p["name"] for p in json.load(open(sys.argv[1]))["phases"]))' \
    "full-$FS.json" > "stages-$FS.txt"
  awk 'BEGIN { s = 0 }
       /pwrite64\(/ { w++; if (!(s in first)) first[s] = w; last[s] = w }
       /f(data)?sync\(/ { s++ }
       END { for (i = 0; i <= s; i++) if (i in first) {
               m = int((first[i] + last[i]) / 2)
               print first[i], i; if (m > first[i]) print m, i; if (last[i] > m) print last[i], i }
             print "total", w }' "full-$FS.trace" > "points-$FS.txt"
  total=$(awk '$1 == "total" { print $2 }' "points-$FS.txt")

  i=0
  grep -v '^total' "points-$FS.txt" | while read -r k stage; do
    i=$((i + 1))
    name=$(sed -n "$((stage + 1))p" "stages-$FS.txt")
    [ -n "$name" ] || name="stage $((stage + 1))"
    echo "== $FS: stop at write $k of $total ($name)"
    cp "$FS.img" stop.img
    run stop.img stop.img "stop-$FS-$i.json" "stop-$FS-$i.log" "stop-$FS-$i.trace" "$k" || true
    # A run that ends by itself writes its report; a killed run leaves none.
    if [ -f "stop-$FS-$i.json" ]; then stopped="write $k of $total: NOT STOPPED"; else stopped="write $k of $total"; fi
    after=$(volume stop.img "$FS-stop-$i")
    if "$PRIORITYWIPE" --image stop.img --json free-space --partition 1 --dry-run < /dev/null > "dry-$FS-$i.json" 2>"dry-$FS-$i.log"; then
      analysis=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print("reads, %d records found" % d["records_found"])' "dry-$FS-$i.json")
    else
      analysis="REFUSED (dry-$FS-$i.log)"
    fi
    status=0
    run stop.img stop.img "again-$FS-$i.json" "again-$FS-$i.log" "again-$FS-$i.trace" || status=$?
    if [ -f "again-$FS-$i.json" ]; then second="exit $status, $(python3 /tmp/report.py "again-$FS-$i.json")"; else second="exit $status, no report"; fi
    finished=$(volume stop.img "$FS-again-$i")
    names=$(fls -r -d -o 2048 stop.img 2>/dev/null | grep -c 'WCD-' || true)
    echo "| $FS | $stopped | $name | $after | $analysis | $second | $finished | $names |" >> results.md
    tail -1 results.md
  done
  rm -f stop.img part.img
  [ "${KEEP:-0}" = 1 ] || rm -f "$FS.img"
done

echo
echo "== results"
cat results.md
if [ -n "$OUT" ]; then
  mkdir -p "$OUT"
  cp results.md keep.sha256 files.list ./*.txt ./*.log ./*.json "$OUT"/
fi
echo "VERIFY HARD STOP DONE"
