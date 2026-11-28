#!/bin/sh
# Verification of the free-space overwrite (`prioritywipe free-space`) with standard recovery tools. For
# each filesystem of FS_LIST (fat16, fat32, exfat, ntfs) builds a GPT disk image with one partition,
# fills it through the filesystem driver with a keep set of files (markers WCK-nnnnn) and a delete set
# (markers WCD-nnnnn: JPEG, PNG, ZIP, text and tiny text files; some with long names, some in a folder
# that stays, some in a folder that is deleted whole), deletes the delete set through the driver, and
# then compares that image with copies after `prioritywipe free-space` of each tier in TIERS:
#
#   - fsck (fsck.vfat -n, fsck.exfat -n, ntfsfix -n): the filesystem is still consistent;
#   - the keep set read back through a read-only mount and compared by SHA-256;
#   - what undelete tools find: The Sleuth Kit's fls -d (names of deleted files), tsk_recover (deleted
#     files restored; byte-identical to a deleted original, or holding any of its markers) and, on NTFS,
#     ntfsundelete -s;
#   - PhotoRec (carving, 512-byte block size): delete-set files carved byte-identical, and delete-set
#     markers in any carved file;
#   - a raw scan of the partition for delete-set markers as ASCII (content) and as UTF-16 (the names
#     NTFS and exFAT keep), and for keep-set markers;
#   - the records of deleted files prioritywipe's own analysis still finds (from its report), next to the
#     count fls -d gives for the original.
#
# Timed tiers plan as if the image were a part of a large slow disk (--assume-throughput and
# --assume-iops scaled from SIM_DISK_GB, SIM_MBS and SIM_IOPS, by default a 2 TB hard disk at 150 MB/s
# and 100 IOPS), so the free space does not fit and the order of the stages shows. NTFS runs apply
# the NTFS patches (the default). Every run uses --check-files.
#
# Meant for a privileged Debian container (loop mounts, FUSE for ntfs-3g) with the repository at /src
# and a work directory at /work, for example from Windows (Docker Desktop):
#
#   docker run --rm --privileged -v ${PWD}:/src -v D:\tmp\prioritywipe-free:/work \
#     -v prioritywipe-cargo:/usr/local/cargo/registry -v prioritywipe-target:/target \
#     rust:1-slim-bookworm sh /src/scripts/verify-free-space.sh
#
# Only files under /work are written. The results go to /work/results.md, the tool logs and the
# prioritywipe reports next to it; the overwritten copies and the carved files are deleted unless KEEP=1.
set -eu
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}"
WORK="${WORK:-/work}"
SIZE_MIB="${SIZE_MIB:-256}"
FS_LIST="${FS_LIST:-fat16 fat32 exfat ntfs}"
TIERS="${TIERS:-quick full}"
SIM_DISK_GB="${SIM_DISK_GB:-2000}"
SIM_MBS="${SIM_MBS:-150}"
SIM_IOPS="${SIM_IOPS:-100}"
KEEP="${KEEP:-0}"
BASIC_DATA=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7

need=""
for tool in photorec fls tsk_recover mkntfs ntfs-3g ntfsundelete ntfsfix mkfs.vfat fsck.vfat mkfs.exfat \
  fsck.exfat sfdisk convert zip python3; do
  command -v "$tool" >/dev/null 2>&1 || need=1
done
if [ -n "$need" ]; then
  echo "== installing testdisk, sleuthkit, ntfs-3g, dosfstools, exfatprogs, imagemagick, zip, fdisk, python3"
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq testdisk sleuthkit ntfs-3g dosfstools exfatprogs \
    imagemagick zip fdisk python3 >/dev/null
fi
mnt=/mnt/prioritywipe-free
mkdir -p "$mnt"

echo "== build"
(cd /src && cargo build -p sp-cli --locked -q)
PRIORITYWIPE="$CARGO_TARGET_DIR/debug/prioritywipe"
"$PRIORITYWIPE" --version

mkdir -p "$WORK"
cd "$WORK"
rm -rf files carved-* tsk-* ./*.img ./*.log ./*.txt ./*.json ./*.sha256 results.md files.list

echo "== known files"
# set kind id a b folder long-name
awk 'function emit(set, kind, a, b, dir, long) { printf "%s %s %05d %d %d %s %d\n", set, kind, ++n, a, b, dir, long }
BEGIN { srand(7)
  for (i = 0; i < 15; i++) emit("keep", "jpg", 200 + int(rand() * 800), 200 + int(rand() * 800), i % 3 ? "." : "Keep", 0)
  for (i = 0; i < 5; i++)  emit("keep", "png", 100 + int(rand() * 300), 100 + int(rand() * 300), ".", 0)
  for (i = 0; i < 5; i++)  emit("keep", "zip", 50 + int(rand() * 2000), 0, "Keep", 0)
  for (i = 0; i < 15; i++) emit("keep", "txt", 1 + int(rand() * 200), 0, i % 2 ? "Keep" : ".", i % 2)
  for (i = 0; i < 40; i++) emit("del", "jpg", 200 + int(rand() * 800), 200 + int(rand() * 800), i % 3 == 0 ? "Old" : i % 3 == 1 ? "Gone" : ".", i % 2)
  for (i = 0; i < 15; i++) emit("del", "png", 100 + int(rand() * 300), 100 + int(rand() * 300), i % 3 == 0 ? "Gone" : ".", i % 2)
  for (i = 0; i < 15; i++) emit("del", "zip", 50 + int(rand() * 3000), 0, i % 2 ? "Old" : ".", 0)
  for (i = 0; i < 35; i++) emit("del", "txt", 1 + int(rand() * 300), 0, i % 3 == 0 ? "Old" : i % 3 == 1 ? "Gone" : ".", i % 2)
  for (i = 0; i < 10; i++) emit("del", "tiny", 2 + int(rand() * 5), 0, ".", 0)
}' > files.list
mkdir -p files/Keep files/Old files/Gone
while read -r set kind id a b dir long; do
  if [ "$set" = keep ]; then marker="WCK-$id"; else marker="WCD-$id"; fi
  ext=$kind
  [ "$kind" = tiny ] && ext=txt
  name="$marker.$ext"
  [ "$long" = 1 ] && name="Holiday photo $marker.$ext"
  out="files/$dir/$name"
  case "$kind" in
    jpg) convert -seed "$id" -size "${a}x${b}" xc: +noise Random -set comment "$marker" -quality 92 "$out" ;;
    png) convert -seed "$id" -size "${a}x${b}" xc: +noise Random -set comment "$marker" "$out" ;;
    zip) head -c "$((a * 1024))" /dev/urandom > "/tmp/$marker.bin"
         (cd /tmp && zip -q -0 -j "$WORK/$out" "$marker.bin")
         rm "/tmp/$marker.bin" ;;
    txt) awk -v m="$marker" -v kib="$a" 'BEGIN { for (i = 0; i < kib * 16; i++)
           printf "%s line %06d the quick brown fox jumps over the lazy dog 0123456789\n", m, i }' > "$out" ;;
    tiny) awk -v m="$marker" -v n="$a" 'BEGIN { for (i = 0; i < n; i++) printf "%s small note %d\n", m, i }' > "$out" ;;
  esac
done < files.list
(cd files && find . -type f -name '*WCK-*' -exec sha256sum {} + | sort -k2) > keep.sha256
(cd files && find . -type f -name '*WCD-*' -exec sha256sum {} + | sort -k2) > del.sha256
keep_count=$(wc -l < keep.sha256)
del_count=$(wc -l < del.sha256)
echo "keep set $keep_count files, delete set $del_count files, $(du -sb files | cut -f1) bytes"

# Distinct markers of a set in a file or directory: ASCII and UTF-16LE.
cat > /tmp/markers.py <<'PY'
import os, re, sys
prefix = sys.argv[1].encode()
ascii_re = re.compile(re.escape(prefix) + rb"-\d{5}")
wide_re = re.compile(b"".join(re.escape(bytes([c])) + b"\x00" for c in prefix) + rb"-\x00(?:\d\x00){5}")
found, wide = set(), set()
paths = []
for p in sys.argv[2:]:
    if os.path.isdir(p):
        paths += [os.path.join(d, n) for d, _, ns in os.walk(p) for n in ns]
    else:
        paths.append(p)
for path in paths:
    with open(path, "rb") as f:
        tail = b""
        while True:
            chunk = f.read(1 << 24)
            if not chunk:
                break
            data = tail + chunk
            found.update(ascii_re.findall(data))
            wide.update(wide_re.findall(data))
            tail = data[-32:]
print(len(found), len(wide))
PY

# Files under a directory that are byte-identical to a file of a manifest.
cat > /tmp/intact.py <<'PY'
import hashlib, os, sys
known = {line.split()[0] for line in open(sys.argv[1])}
count = 0
for d, _, names in os.walk(sys.argv[2]):
    for n in names:
        if n == "report.xml":
            continue
        if hashlib.sha256(open(os.path.join(d, n), "rb").read()).hexdigest() in known:
            count += 1
print(count)
PY

# Coverage, label, records left, check and stages from a free-space report.
cat > /tmp/report.py <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
s = r["free_space"]
c = s.get("check") or {}
cov = 100 * s["free_bytes_overwritten"] / max(1, s["free_bytes"])
check = "passed" if c and not c.get("error") and c["allocation_unchanged"] and c["live_metadata_unchanged"] \
    and c.get("files_unchanged") is not False and c["patches_failed"] == 0 and c["mismatches"] == 0 else "FAILED"
stages = "; ".join(f"{p['name']} {p['bytes_written'] / 1048576:.1f} MiB" for p in r["phases"])
print(f"{cov:.1f}%|{s['records_found']}|{s['records_removed']}|{c.get('records_left', '?')}|{check}|{r['label']}|{stages}")
PY

total=$((SIZE_MIB * 2048))
part=$((total - 4096))
assume=$(awk -v mbs="$SIM_MBS" -v mib="$SIZE_MIB" -v gb="$SIM_DISK_GB" \
  'BEGIN { printf "%.6f", mbs * 1e6 / 1048576 * (mib * 1048576) / (gb * 1e9) }')
echo "timed tiers planned as on a ${SIM_DISK_GB} GB disk at ${SIM_MBS} MB/s and ${SIM_IOPS} IOPS: $assume MiB/s"

mount_rw() {
  if [ "$FS" = ntfs ]; then ntfs-3g "$1" "$mnt"; else mount -o loop "$1" "$mnt"; fi
}

mount_ro() {
  if [ "$FS" = ntfs ]; then ntfs-3g -o ro "$1" "$mnt" 2>/dev/null; else mount -o loop,ro "$1" "$mnt" 2>/dev/null; fi
}

check_fs() {
  case "$FS" in
    fat16|fat32) fsck.vfat -n "$1" > "$2" 2>&1 ;;
    exfat) fsck.exfat -n "$1" > "$2" 2>&1 ;;
    ntfs) ntfsfix -n "$1" > "$2" 2>&1 ;;
  esac
}

# One row of the results for partition image $2 named $1; $3 is the coverage cell, $4 the records-left cell.
analyse() {
  name="$1"; p="$2"; coverage="$3"; records="$4"
  if check_fs "$p" "fsck-$name.log"; then fsck=clean; else fsck="ERRORS (fsck-$name.log)"; fi
  if mount_ro "$p"; then
    kept=$( (cd "$mnt" && sha256sum -c "$WORK/keep.sha256" 2>/dev/null) | grep -c ': OK$' || true)
    umount "$mnt"
    keep="$kept of $keep_count"
  else
    keep="does not mount"
  fi
  names=$(fls -r -d "$p" 2>/dev/null | grep -c 'WCD-' || true)
  rm -rf "tsk-$name"
  tsk_recover "$p" "tsk-$name" >/dev/null 2>&1 || true
  mkdir -p "tsk-$name"
  restored=$(find "tsk-$name" -type f | wc -l)
  restored_intact=$(python3 /tmp/intact.py del.sha256 "tsk-$name")
  # shellcheck disable=SC2046 # two fields
  set -- $(python3 /tmp/markers.py WCD "tsk-$name")
  restored_marked=$1
  if [ "$FS" = ntfs ]; then
    undelete=$(ntfsundelete -s "$p" 2>/dev/null | grep -c 'WCD-' || true)
  else
    undelete="n/a"
  fi
  rm -rf "carved-$name" "carved-$name".*
  photorec /log /d "$WORK/carved-$name" /cmd "$p" partition_none,blocksize,512,fileopt,everything,enable,search \
    >/dev/null 2>&1 || true
  mv photorec.log "photorec-$name.log" 2>/dev/null || true
  mkdir -p "carved-$name"
  for d in "carved-$name".*; do
    [ -d "$d" ] || continue
    find "$d" -type f -exec mv {} "carved-$name"/ \;
    rmdir "$d"
  done
  carved=$(find "carved-$name" -type f ! -name report.xml | wc -l)
  carved_intact=$(python3 /tmp/intact.py del.sha256 "carved-$name")
  # shellcheck disable=SC2046 # two fields
  set -- $(python3 /tmp/markers.py WCD "carved-$name")
  carved_marked=$1
  # shellcheck disable=SC2046 # two fields
  set -- $(python3 /tmp/markers.py WCD "$p")
  raw_ascii=$1; raw_wide=$2
  # shellcheck disable=SC2046 # two fields
  set -- $(python3 /tmp/markers.py WCK "$p")
  echo "| $FS $name | $coverage | $fsck | $keep | $1 of $keep_count | $names | $restored files, $restored_intact intact, $restored_marked with a marker | $undelete | $carved files, $carved_intact intact, $carved_marked with a marker | $raw_ascii | $raw_wide | $records |" >> results.md
  tail -1 results.md
  [ "$KEEP" = 1 ] || rm -rf "carved-$name" "tsk-$name"
}

{
  echo "Delete set: $del_count files; keep set: $keep_count files. Cells count delete-set files or markers unless they say keep set."
  echo
  echo "| Image | Free space overwritten | fsck | Keep set intact | Keep-set markers (raw) | fls -d: deleted names | tsk_recover | ntfsundelete -s | PhotoRec | Delete-set markers (raw, ASCII) | Names (raw, UTF-16) | prioritywipe: records found / removed / left |"
  echo "|---|---|---|---|---|---|---|---|---|---|---|---|"
} > results.md
: > stages.md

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
  "$PRIORITYWIPE" --image "$FS.img" --json free-space --partition 1 --dry-run > "dry-$FS.json" 2>"dry-$FS.log"
  found=$(python3 -c 'import json,sys; d=json.load(open(sys.argv[1])); print(d["records_found"], d["deleted_files"])' "dry-$FS.json")
  analyse original part.img "none" "$(echo "$found" | cut -d' ' -f1) found, $(echo "$found" | cut -d' ' -f2) with a free start"
  for tier in $TIERS; do
    echo "== $FS: free-space $tier"
    cp "$FS.img" "$FS-$tier.img"
    status=0
    echo "$FS-$tier.img" | "$PRIORITYWIPE" --image "$FS-$tier.img" --assume-throughput "$assume" \
      --assume-iops "$SIM_IOPS" --report "free-$FS-$tier.json" free-space --partition 1 --tier "$tier" \
      --check-files > "free-$FS-$tier.txt" 2>&1 || status=$?
    summary=$(python3 /tmp/report.py "free-$FS-$tier.json")
    echo "| $FS $tier | exit $status | $(echo "$summary" | cut -d'|' -f5) | $(echo "$summary" | cut -d'|' -f6) | $(echo "$summary" | cut -d'|' -f7) |" >> stages.md
    dd if="$FS-$tier.img" of="part-$tier.img" bs=1M skip=1 count=$((part / 2048)) status=none
    analyse "$tier" "part-$tier.img" "$(echo "$summary" | cut -d'|' -f1)" \
      "$(echo "$summary" | cut -d'|' -f2) / $(echo "$summary" | cut -d'|' -f3) / $(echo "$summary" | cut -d'|' -f4)"
    rm -f "part-$tier.img"
    [ "$KEEP" = 1 ] || rm -f "$FS-$tier.img"
  done
  [ "$KEEP" = 1 ] || rm -f "$FS.img"
  rm -f part.img
done

echo
echo "== results"
cat results.md
echo
echo "| Run | prioritywipe | Check after the run | Report label | Bytes written per stage |"
echo "|---|---|---|---|---|"
cat stages.md
echo "VERIFY FREE SPACE DONE"
