#!/bin/sh
# Verification of what each tier leaves recoverable. Builds a GPT disk image with one partition of the
# filesystem FS (ntfs, the default; fat for FAT32; exfat; ext4) holding known files (JPEG, PNG, ZIP, text,
# and small text files that NTFS keeps inside the MFT, each tagged with a unique marker WCM-nnnnn),
# overwrites one copy per tier with `prioritywipe --image ... wipe`, and then runs standard recovery tools
# against every copy and the untouched original:
#
#   - TestDisk: the partition table it lists, and whether its deeper search finds the volume;
#   - the filesystem listing: ntfsls for NTFS, a read-only mount otherwise; whether the filesystem still
#     opens and how many of the files it lists;
#   - PhotoRec: the files it carves, how many are byte-identical to an original, and how many distinct
#     originals any carved file carries a marker of;
#   - a raw scan of the image for markers, as ASCII (file content) and as UTF-16 (the file names of NTFS
#     and exFAT, which carry the marker too; FAT long names are split and ext names are bytes, so those two
#     show n/a), and a block comparison with the original: how many of the original's non-zero 4 KiB
#     blocks still hold their original data.
#
# The image is small, so the planner is told to assume a slow device (--assume-throughput and
# --assume-iops) scaled from a simulated disk: by default a 2 TB hard disk at 150 MB/s and 100 IOPS,
# on which no tier but Full fits a complete pass. The image then gets about the share of its content
# that the simulated disk would get within the tier's budget.
#
# Meant for a privileged Debian container with the repository at /src and a work directory at /work,
# for example from Windows (Docker Desktop):
#
#   docker run --rm --privileged -v ${PWD}:/src -v D:\tmp\prioritywipe-verify:/work \
#     -v prioritywipe-cargo:/usr/local/cargo/registry -v prioritywipe-target:/target \
#     rust:1-slim-bookworm sh /src/scripts/verify-recovery.sh
#
# Add -e FS=fat (or exfat, ext4) and a work directory of its own for the other filesystems; they are
# populated through a loop mount, which is why the container is privileged.
#
# Only files under /work are written. The results table goes to /work/results.md, the tool logs and
# wipe reports next to it; the wiped copies and carved files are deleted unless KEEP=1.
set -eu
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}"
WORK="${WORK:-/work}"
SIZE_MIB="${SIZE_MIB:-1024}"
SIM_DISK_GB="${SIM_DISK_GB:-2000}"
SIM_MBS="${SIM_MBS:-150}"
SIM_IOPS="${SIM_IOPS:-100}"
TIERS="${TIERS:-quick standard thorough full}"
KEEP="${KEEP:-0}"
FS="${FS:-ntfs}"

BASIC_DATA=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7
case "$FS" in
  ntfs) type_guid=$BASIC_DATA; found_re='^ +NTFS(,| found)'; fs_title=NTFS ;;
  fat) type_guid=$BASIC_DATA; found_re='^ +FAT32,'; fs_title=FAT32 ;;
  exfat) type_guid=$BASIC_DATA; found_re='^ +exFAT'; fs_title=exFAT ;;
  ext4) type_guid=0FC63DAF-8483-4772-8E79-3D69E4773FAF; found_re='^ +ext[234] blocksize'; fs_title=ext4 ;;
  *) echo "FS must be ntfs, fat, exfat or ext4 (got $FS)"; exit 1 ;;
esac

need=""
for tool in photorec testdisk mkntfs ntfscp ntfsls mkfs.vfat mkfs.exfat mkfs.ext4 sfdisk convert zip python3; do
  command -v "$tool" >/dev/null 2>&1 || need=1
done
if [ -n "$need" ]; then
  echo "== installing testdisk, ntfs-3g, dosfstools, exfatprogs, e2fsprogs, imagemagick, zip, fdisk, python3"
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq testdisk ntfs-3g dosfstools exfatprogs e2fsprogs \
    imagemagick zip fdisk python3 >/dev/null
fi
mnt=/mnt/prioritywipe-verify
mkdir -p "$mnt"

# Format part.img with $FS and copy the known files into its root directory.
make_fs() {
  case "$FS" in
    ntfs)
      mkntfs -q -F -Q -c 4096 -p 2048 -H 255 -S 63 -L VERIFY part.img >/dev/null 2>&1
      for f in files/*; do
        ntfscp part.img "$f" "/${f#files/}" >/dev/null
      done
      return ;;
    fat) mkfs.vfat -F 32 -s 8 -n VERIFY part.img >/dev/null ;;
    exfat) mkfs.exfat -c 4K -L VERIFY part.img >/dev/null ;;
    ext4) mkfs.ext4 -q -F -b 4096 -L VERIFY part.img ;;
  esac
  mount -o loop part.img "$mnt"
  cp files/* "$mnt"/
  umount "$mnt"
}

# Whether the filesystem in partition image $1 still opens, and how many known files it lists.
list_files() {
  if [ "$FS" = ntfs ]; then
    if ntfsls -f "$1" > "$2" 2>&1; then
      echo "opens, $(grep -c 'WCM-' "$2" || true) files"
    else
      echo "does not open"
    fi
    return
  fi
  opts=ro
  [ "$FS" = ext4 ] && opts=ro,noload
  if mount -o "loop,$opts" "$1" "$mnt" 2> "$2"; then
    ls "$mnt" >> "$2" 2>&1 || true
    umount "$mnt"
    echo "opens, $(grep -c 'WCM-' "$2" || true) files"
  else
    echo "does not open"
  fi
}

echo "== build"
(cd /src && cargo build -p sp-cli --locked -q)
PRIORITYWIPE="$CARGO_TARGET_DIR/debug/prioritywipe"
"$PRIORITYWIPE" --version

mkdir -p "$WORK"
cd "$WORK"
rm -rf files rec-* ./*.img ./*.log ./*.txt ./*.json results.md files.list manifest.sha256
mkdir files

echo "== known files"
# Sizes come from a fixed awk seed and image content from fixed ImageMagick seeds; the ZIP members are
# random bytes, so their checksums differ between runs (each run's manifest records them).
awk 'BEGIN { srand(1)
  n = 0
  for (i = 0; i < 150; i++) printf "jpg %05d %d %d\n", ++n, 200 + int(rand() * 1200), 200 + int(rand() * 1200)
  for (i = 0; i < 50; i++)  printf "png %05d %d %d\n", ++n, 100 + int(rand() * 400), 100 + int(rand() * 400)
  for (i = 0; i < 40; i++)  printf "zip %05d %d 0\n", ++n, 50 + int(rand() * 6000)
  for (i = 0; i < 100; i++) printf "txt %05d %d 0\n", ++n, 1 + int(rand() * 300)
  for (i = 0; i < 10; i++)  printf "tiny %05d %d 0\n", ++n, 2 + int(rand() * 5)
}' > files.list
while read -r kind id a b; do
  marker="WCM-$id"
  case "$kind" in
    jpg) convert -seed "$id" -size "${a}x${b}" xc: +noise Random -set comment "$marker" -quality 92 \
           "files/$marker.jpg" ;;
    png) convert -seed "$id" -size "${a}x${b}" xc: +noise Random -set comment "$marker" \
           "files/$marker.png" ;;
    zip) head -c "$((a * 1024))" /dev/urandom > "/tmp/$marker.bin"
         (cd /tmp && zip -q -0 -j "$WORK/files/$marker.zip" "$marker.bin")
         rm "/tmp/$marker.bin" ;;
    txt) awk -v m="$marker" -v kib="$a" 'BEGIN { for (i = 0; i < kib * 16; i++)
           printf "%s line %06d the quick brown fox jumps over the lazy dog 0123456789\n", m, i }' \
           > "files/$marker.txt" ;;
    tiny) awk -v m="$marker" -v n="$a" 'BEGIN { for (i = 0; i < n; i++) printf "%s small note %d\n", m, i }' \
           > "files/$marker.txt" ;;
  esac
done < files.list
(cd files && sha256sum -- *) > manifest.sha256
files_count=$(wc -l < manifest.sha256)
files_bytes=$(du -cb files/* | tail -1 | cut -f1)
echo "$files_count files, $files_bytes bytes"

echo "== original image: ${SIZE_MIB} MiB, GPT, one $fs_title partition"
total=$((SIZE_MIB * 2048))
part=$((total - 4096))
truncate -s "${SIZE_MIB}M" original.img
printf 'label: gpt\nstart=2048, size=%d, type=%s\n' "$part" "$type_guid" | sfdisk -q original.img
truncate -s "$((part * 512))" part.img
make_fs
dd if=part.img of=original.img bs=1M seek=1 conv=notrunc status=none
rm part.img

# Assumed throughput for the image: the simulated disk's rate scaled by image size / disk size.
assume=$(awk -v mbs="$SIM_MBS" -v mib="$SIZE_MIB" -v gb="$SIM_DISK_GB" \
  'BEGIN { printf "%.6f", mbs * 1e6 / 1048576 * (mib * 1048576) / (gb * 1e9) }')
echo "simulated disk: ${SIM_DISK_GB} GB at ${SIM_MBS} MB/s, ${SIM_IOPS} IOPS; image planned at $assume MiB/s"

# Non-zero 4 KiB blocks of the original, and how many of them a copy still holds unchanged.
cat > /tmp/blocks.py <<'PY'
import sys
B, CH = 4096, 1 << 20
zero = bytes(B)
nonzero = kept = 0
with open(sys.argv[1], "rb") as a, open(sys.argv[2], "rb") as b:
    while True:
        x, y = a.read(CH), b.read(CH)
        if not x:
            break
        if x.count(0) == len(x):
            continue
        for i in range(0, len(x), B):
            bx = x[i:i + B]
            if bx != zero[:len(bx)]:
                nonzero += 1
                if bx == y[i:i + B]:
                    kept += 1
print(nonzero, kept)
PY

# Carved files: count by type, originals recovered byte-identical, originals with any marker.
cat > /tmp/carved.py <<'PY'
import hashlib, os, re, sys
known = {}
for line in open(sys.argv[1]):
    digest, name = line.split(None, 1)
    known[digest] = name.strip()
kinds, intact, marked = {}, set(), set()
pat = re.compile(rb"WCM-\d{5}")
for d, _, names in os.walk(sys.argv[2]):
    for n in names:
        if n == "report.xml":
            continue
        data = open(os.path.join(d, n), "rb").read()
        ext = n.rsplit(".", 1)[-1]
        kinds[ext] = kinds.get(ext, 0) + 1
        h = hashlib.sha256(data).hexdigest()
        if h in known:
            intact.add(known[h])
        marked.update(pat.findall(data))
detail = ",".join(f"{k}:{v}" for k, v in sorted(kinds.items())) or "none"
print(sum(kinds.values()), len(intact), len(marked), detail)
PY

# Distinct markers written as UTF-16LE: NTFS keeps file names in UTF-16, so these are file names.
cat > /tmp/names.py <<'PY'
import re, sys
pat = re.compile(rb"W\x00C\x00M\x00-\x00((?:[0-9]\x00){5})")
seen = set()
with open(sys.argv[1], "rb") as f:
    tail = b""
    while True:
        chunk = f.read(1 << 24)
        if not chunk:
            break
        data = tail + chunk
        seen.update(m.group(1) for m in pat.finditer(data))
        tail = data[-32:]
print(len(seen))
PY

# Planned coverage and the bytes written per phase, from the wipe report.
cat > /tmp/report.py <<'PY'
import json, sys
r = json.load(open(sys.argv[1]))
p = r["plan"]
phases = "; ".join(f"{x['name']} {x['bytes_written'] / 1048576:.1f} MiB" for x in r["phases"])
print(f"{100 * p['coverage']:.1f}%|{r['label']}|{phases}")
PY

echo "| Image | Planned coverage | TestDisk partition table | TestDisk deeper search | Filesystem listing | PhotoRec carved | Byte-identical originals carved | Originals with a carved fragment | Originals with a marker in the raw image | File names in the raw image (UTF-16) | Original non-zero 4 KiB blocks unchanged |" > results.md
echo "|---|---|---|---|---|---|---|---|---|---|---|" >> results.md
: > phases.md

analyse() {
  name="$1"; img="$2"; coverage="$3"
  listed=$(testdisk /list "$img" 2>/dev/null | grep -c -E '^ *[0-9]+ [PE*L] ' || true)
  rm -f testdisk.log
  testdisk /log /cmd "$img" analyze,search >/dev/null 2>&1 || true
  mv testdisk.log "testdisk-$name.log" 2>/dev/null || : > "testdisk-$name.log"
  if grep -q -E "$found_re" "testdisk-$name.log"; then
    found="$fs_title volume found"
  else
    found="nothing found"
  fi
  dd if="$img" of=/tmp/part.img bs=1M skip=1 count=$((part / 2048)) status=none
  ls_files=$(list_files /tmp/part.img "listing-$name.txt")
  rm -f /tmp/part.img
  rm -rf "rec-$name" "rec-$name".*
  # A fixed 512-byte block size makes PhotoRec look for a file start in every sector; left to itself it
  # guesses the block size from the first file it finds, often 64 KiB on a wiped copy, and then misses the
  # files that start between those boundaries.
  photorec /log /d "$WORK/rec-$name" /cmd "$img" partition_none,blocksize,512,fileopt,everything,enable,search \
    >/dev/null 2>&1 || true
  mv photorec.log "photorec-$name.log" 2>/dev/null || true
  mkdir -p "carved-$name"
  for d in "rec-$name".*; do
    [ -d "$d" ] || continue
    find "$d" -type f -exec mv {} "carved-$name"/ \;
    rmdir "$d"
  done
  # shellcheck disable=SC2046 # the four fields are meant to split
  set -- $(python3 /tmp/carved.py manifest.sha256 "carved-$name")
  carved="$1"; intact="$2"; fragments="$3"; kinds="$4"
  raw=$(grep -a -o -E 'WCM-[0-9]{5}' "$img" | sort -u | wc -l)
  # ext keeps names as plain bytes; FAT splits a long name into 13-character pieces across entries, which
  # the UTF-16 pattern cannot match. Both are covered by the listing and the raw marker count instead.
  if [ "$FS" = ext4 ]; then
    names="n/a (bytes)"
  elif [ "$FS" = fat ]; then
    names="n/a (split)"
  else
    names=$(python3 /tmp/names.py "$img")
  fi
  # shellcheck disable=SC2046 # the two fields are meant to split
  set -- $(python3 /tmp/blocks.py original.img "$img")
  echo "| $name | $coverage | $listed listed | $found | $ls_files | $carved ($kinds) | $intact of $files_count | $fragments of $files_count | $raw of $files_count | $names of $files_count | $2 of $1 |" >> results.md
  tail -1 results.md
  [ "$KEEP" = 1 ] || rm -rf "carved-$name"
}

echo "== analyse the original"
analyse original original.img "none"

for tier in $TIERS; do
  echo "== wipe a copy with tier $tier"
  cp original.img "$tier.img"
  echo "$tier.img" | "$PRIORITYWIPE" --image "$tier.img" --assume-throughput "$assume" \
    --assume-iops "$SIM_IOPS" --report "wipe-$tier.json" wipe --tier "$tier" > "wipe-$tier.txt" 2>&1
  summary=$(python3 /tmp/report.py "wipe-$tier.json")
  echo "| $tier | $(echo "$summary" | cut -d'|' -f2) | $(echo "$summary" | cut -d'|' -f3) |" >> phases.md
  echo "== analyse $tier"
  analyse "$tier" "$tier.img" "$(echo "$summary" | cut -d'|' -f1)"
  [ "$KEEP" = 1 ] || rm -f "$tier.img"
done

echo
echo "== results ($fs_title): $files_count files, $files_bytes bytes; simulated ${SIM_DISK_GB} GB disk at ${SIM_MBS} MB/s"
cat results.md
echo
echo "| Tier | Report label | Bytes written per phase |"
echo "|---|---|---|"
cat phases.md
echo "VERIFY RECOVERY DONE"
