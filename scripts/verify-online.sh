#!/bin/sh
# Verification of the online free-space overwrite (`prioritywipe free-space --online`) on real filesystems
# filled to the brim. For each filesystem of FS_LIST (fat32, exfat, ext4, ntfs) it formats an image of
# SIZE_MIB MiB, mounts it through a loop device and the filesystem driver (ntfs-3g for NTFS), writes a keep
# set (content markers WKC-nnnnn) and a delete set (WDC-nnnnn in 225 KB text files named "Deleted report
# WDN-nnnnn.txt", WSC-nnnnn in small files of about 100 bytes), deletes the delete set, mounts again and
# runs `free-space --online <mount point> --tier full --trim` with the typed confirmation (TRIM=0 leaves
# --trim out). It then checks the
# filesystem (fsck), the keep set (SHA-256), that no fill folder is left, and counts in the raw image:
#
#   - the content markers of the deleted 225 KB files: in free space, which the fill must reach;
#   - the content markers of the deleted small files: NTFS keeps such files inside their MFT records,
#     which a fill through the filesystem does not reach;
#   - the names of the deleted files (ASCII and UTF-16): kept in the filesystem's records.
#
# Meant for a privileged Debian container (loop devices, FUSE for ntfs-3g) with the repository at /src
# and a work directory at /work, for example from Windows (Docker Desktop):
#
#   docker run --rm --privileged -v ${PWD}:/src -v D:\tmp\prioritywipe-online:/work \
#     -v prioritywipe-cargo:/usr/local/cargo/registry -v prioritywipe-target:/target \
#     rust:1-slim-bookworm sh /src/scripts/verify-online.sh
#
# Only the image files under /work are written. The results go to /work/online-results.md, the logs and
# the prioritywipe reports next to it.
set -eu
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}"
WORK="${WORK:-/work}"
SIZE_MIB="${SIZE_MIB:-64}"
FS_LIST="${FS_LIST:-fat32 exfat ext4 ntfs}"
# KEEP=1 keeps the images; DIAG=1 also says where the deleted content left after the run lies.
KEEP="${KEEP:-0}"
DIAG="${DIAG:-0}"
TRIM="${TRIM:-1}"
# Where the images live: a folder whose filesystem can punch holes lets the loop devices take TRIM
# (IMG_DIR=/tmp in the container; a Windows folder shared into it cannot).
IMG_DIR="${IMG_DIR:-$WORK}"

need=""
for tool in mkfs.vfat fsck.vfat mkfs.exfat fsck.exfat mkfs.ext4 e2fsck mkntfs ntfs-3g ntfsfix python3 losetup; do
  command -v "$tool" >/dev/null 2>&1 || need=1
done
if [ -n "$need" ]; then
  echo "== installing ntfs-3g, dosfstools, exfatprogs, e2fsprogs, python3"
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq ntfs-3g dosfstools exfatprogs e2fsprogs python3 \
    mount >/dev/null
fi

echo "== build"
(cd /src && cargo build -p sp-cli --locked -q)
PRIORITYWIPE="$CARGO_TARGET_DIR/debug/prioritywipe"
"$PRIORITYWIPE" --version

mnt=/mnt/prioritywipe-online
mkdir -p "$mnt" "$WORK"
cd "$WORK"
rm -f ./online-*.img ./online-*.json ./online-*.log ./online-*.sha256 online-results.md

# Distinct markers of one kind in the raw bytes of a file: content, small, keep, names.
count() {
  python3 - "$1" "$2" <<'PY'
import re, sys
data = open(sys.argv[1], 'rb').read()
kind = sys.argv[2]
def utf16(text):
    return b''.join(re.escape(c.encode('utf-16-le')) for c in text) + rb'(?:\d\x00){5}'
if kind == 'names':
    found = {m.decode('ascii') for m in re.findall(rb'WDN-\d{5}', data)}
    found |= {m.decode('utf-16-le') for m in re.findall(utf16('WDN-'), data)}
else:
    tag = {'content': b'WDC-', 'small': b'WSC-', 'keep': b'WKC-'}[kind]
    found = set(re.findall(re.escape(tag) + rb'\d{5}', data))
print(len(found))
PY
}

# Where deleted content left after the run lies: the 4 KiB blocks (ext4) or clusters (exFAT) that hold
# a marker, and whether the filesystem counts them as allocated.
where_left() {
  python3 - "$1" "$2" > "online-$2-left.txt" <<'PY'
import re, struct, subprocess, sys
img, fs = sys.argv[1], sys.argv[2]
data = open(img, 'rb').read()
offsets = sorted({m.start() // 4096 * 4096 for m in re.finditer(rb'WDC-\d{5}', data)})
print('%d blocks of 4 KiB hold deleted content' % len(offsets))
if fs == 'ext4':
    blocks = ' '.join(str(o // 4096) for o in offsets[:40])
    if blocks:
        for cmd in ('icheck ' + blocks, 'testb ' + blocks):
            out = subprocess.run(['debugfs', '-R', cmd, img], capture_output=True, text=True)
            print(out.stdout.strip())
elif fs == 'exfat':
    sector = 1 << data[108]
    cluster = sector << data[109]
    heap = struct.unpack_from('<I', data, 88)[0] * sector
    root = struct.unpack_from('<I', data, 96)[0]
    at = heap + (root - 2) * cluster
    bitmap = None
    for i in range(0, cluster, 32):
        if data[at + i] == 0x81:
            first, size = struct.unpack_from('<IQ', data, at + i + 20)
            bitmap = data[heap + (first - 2) * cluster: heap + (first - 2) * cluster + size]
            break
    for o in offsets[:40]:
        c = (o - heap) // cluster + 2
        used = bitmap is not None and bitmap[(c - 2) // 8] >> ((c - 2) % 8) & 1
        print('offset %d cluster %d %s' % (o, c, 'allocated' if used else 'free'))
else:
    for o in offsets[:40]:
        print('offset %d' % o)
PY
}

# What the report says about TRIM.
trim_field() {
  python3 - "$1" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
lines = [n for n in r.get('notes', []) + r.get('warnings', []) if n.startswith('TRIM')]
print(lines[0].rstrip('.') if lines else 'not asked')
PY
}

# The fields of a prioritywipe report: free bytes, bytes written, stop.
report_fields() {
  python3 - "$1" <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))['online']
print('%.1f MiB | %.1f MiB (%.1f%%) | %s' % (r['free_bytes'] / 2**20, r['bytes_written'] / 2**20,
      100 * r['bytes_written'] / max(r['free_bytes'], 1), r['stop']))
PY
}

{
  echo "| Filesystem | Free before | Filled | Stop | Deleted content before / after | Deleted small files before / after | Deleted names before / after | Kept files intact | fsck | Fill folder left | TRIM |"
  echo "|---|---|---|---|---|---|---|---|---|---|---|"
} > online-results.md

for fs in $FS_LIST; do
  echo "== $fs"
  img="$IMG_DIR/online-$fs.img"
  truncate -s "${SIZE_MIB}M" "$img"
  case $fs in
    fat32) mkfs.vfat -F 32 -n ONLINE "$img" >/dev/null ;;
    exfat) mkfs.exfat -L ONLINE "$img" >/dev/null ;;
    ext4) mkfs.ext4 -q -L online "$img" ;;
    ntfs) mkntfs -q -Q -F -L online "$img" >/dev/null ;;
  esac
  dev=$(losetup -f --show "$img")
  mount_it() {
    if [ "$fs" = ntfs ]; then ntfs-3g "$dev" "$mnt"; else mount "$dev" "$mnt"; fi
  }
  mount_it
  python3 - "$mnt" <<'PY'
import os, sys
root = sys.argv[1]
for d in ('Keep', 'Old'):
    os.makedirs(os.path.join(root, d), exist_ok=True)
for i in range(1, 6):
    with open(os.path.join(root, 'Keep', 'Kept file WKN-%05d.txt' % i), 'w') as f:
        f.write(''.join('WKC-%05d line %d of a file that stays\n' % (i, n) for n in range(3000)))
for i in range(1, 11):
    folder = os.path.join(root, 'Old') if i % 2 else root
    with open(os.path.join(folder, 'Deleted report WDN-%05d.txt' % i), 'w') as f:
        f.write(''.join('WDC-%05d line %d of a file that is deleted\n' % (i, n) for n in range(5000)))
for i in range(11, 21):
    with open(os.path.join(root, 'small WDN-%05d.txt' % i), 'w') as f:
        f.write(('WSC-%05d a small file that is deleted\n' % i) * 3)
PY
  (cd "$mnt/Keep" && sha256sum ./*) > "online-$fs.sha256"
  sync
  umount "$mnt"
  mount_it
  rm -f "$mnt"/Deleted* "$mnt"/Old/Deleted* "$mnt"/small*
  sync
  umount "$mnt"
  content0=$(count "$img" content)
  small0=$(count "$img" small)
  names0=$(count "$img" names)
  mount_it
  status=0
  trim=""
  [ "$TRIM" = 1 ] && trim="--trim"
  printf '%s\n' "$mnt" | "$PRIORITYWIPE" --report "$WORK/online-$fs.json" free-space --online "$mnt" \
    --tier full $trim > "online-$fs.log" 2>&1 || status=$?
  left=$(ls -A "$mnt" | grep -c PriorityWipe-free-space || true)
  intact=$( (cd "$mnt/Keep" && sha256sum -c --quiet "$WORK/online-$fs.sha256" >/dev/null 2>&1) && echo "5 of 5" || echo "CHANGED")
  umount "$mnt"
  case $fs in
    fat32) fsck.vfat -n "$dev" > "online-$fs-fsck.log" 2>&1 && clean=clean || clean=ERRORS ;;
    exfat) fsck.exfat -n "$dev" > "online-$fs-fsck.log" 2>&1 && clean=clean || clean=ERRORS ;;
    ext4) e2fsck -fn "$dev" > "online-$fs-fsck.log" 2>&1 && clean=clean || clean=ERRORS ;;
    ntfs) ntfsfix -n "$dev" > "online-$fs-fsck.log" 2>&1 && clean=clean || clean=ERRORS ;;
  esac
  losetup -d "$dev"
  if [ "$status" -ne 0 ]; then
    echo "prioritywipe ended with exit code $status:"
    cat "online-$fs.log"
    exit 1
  fi
  echo "| $fs | $(report_fields "online-$fs.json") | $content0 / $(count "$img" content) | $small0 / $(count "$img" small) | $names0 / $(count "$img" names) | $intact | $clean | $left | $(trim_field "online-$fs.json") |" >> online-results.md
  if [ "$DIAG" = 1 ]; then where_left "$img" "$fs"; cat "online-$fs-left.txt"; fi
  [ "$KEEP" = 1 ] || rm -f "$img"
done
cat online-results.md
