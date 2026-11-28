#!/bin/sh
# Builds the command line on Linux, runs the engine and command tests, overwrites the free space of a
# mounted FAT32 partition on a loop device of its own with `free-space --tier full --probe-capacity` (one
# file kept, one deleted), exercises the read-only commands on a loop device backed by a copy of a test image (list,
# bench, scan and plan), and then overwrites that loop device with `wipe --tier full` while one of its
# partitions is mounted. Meant for a privileged Linux container with the repository at /src and the test
# images at /images, for example from Windows (Docker Desktop):
#
#   docker run --rm --privileged -v ${PWD}:/src -v D:\tmp\prioritywipe-fs-images:/images \
#     -v prioritywipe-cargo:/usr/local/cargo/registry -v prioritywipe-target:/target \
#     rust:1-slim-bookworm sh /src/scripts/linux-check.sh
#
# Only the loop devices over the image files in /tmp are written; no other disk is touched.
set -e
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-/target}"
IMAGE="${IMAGE:-/images/gpt.img}"
cd /src
echo "== build and test"
cargo build -p sp-cli --locked
cargo test -p sp-core -p sp-cli --locked
PRIORITYWIPE="$CARGO_TARGET_DIR/debug/prioritywipe"
if ! command -v mkfs.vfat >/dev/null 2>&1 || ! command -v sfdisk >/dev/null 2>&1; then
  apt-get update -qq
  DEBIAN_FRONTEND=noninteractive apt-get install -y -qq dosfstools fdisk >/dev/null
fi

# The disk number `list` gives the loop device $1.
disk_number() {
  "$PRIORITYWIPE" --json list | awk -v d="\"$1\"" '/"number":/ { n = $2 } $0 ~ d { gsub(",", "", n); print n; exit }'
}

# Containers have no udev: make the device node of partition $2 of loop device $1 from its sysfs entry.
partition_node() {
  node="/sys/block/${1#/dev/}/${1#/dev/}p$2/dev"
  [ -e "$1p$2" ] || mknod "$1p$2" b "$(cut -d: -f1 "$node")" "$(cut -d: -f2 "$node")"
}

echo "== free-space on a mounted FAT32 partition of a 128 MiB loop device"
free=/tmp/prioritywipe-free.img
rm -f "$free"
truncate -s 128M "$free"
printf 'label: gpt\nstart=2048, size=200000, type=EBD0A0A2-B9E5-4433-87C0-68B6B72699C7\n' | sfdisk -q "$free"
fdev=$(losetup -f --show -P "$free")
trap 'losetup -d "$fdev"' EXIT
sleep 1
partition_node "$fdev" 1
mkfs.vfat -F 32 -s 1 -n FREETEST "${fdev}p1" >/dev/null
fmnt=/mnt/prioritywipe-free
mkdir -p "$fmnt"
mount "${fdev}p1" "$fmnt"
awk 'BEGIN { for (i = 0; i < 2000; i++) printf "WCK-KEEP line %05d the quick brown fox\n", i }' > /tmp/keep.txt
awk 'BEGIN { for (i = 0; i < 2000; i++) printf "WCD-GONE line %05d the quick brown fox\n", i }' > "$fmnt/gone.txt"
cp /tmp/keep.txt "$fmnt/keep.txt"
umount "$fmnt"
mount "${fdev}p1" "$fmnt"
rm "$fmnt/gone.txt"
sync
grep -q -a WCD-GONE "${fdev}p1" || { echo "the deleted file's content is not on the partition"; exit 1; }
fn=$(disk_number "$fdev")
if [ -z "$fn" ]; then echo "the loop device is not in the list"; exit 1; fi
printf 'disk %s\n' "$fn" | "$PRIORITYWIPE" --report /tmp/prioritywipe-free.json free-space "$fn" --partition 1 \
  --tier full --check-files --probe-capacity
if grep -q " $fmnt " /proc/mounts; then echo "the partition is still mounted"; exit 1; fi
if grep -q -a WCD-GONE "${fdev}p1"; then echo "the deleted file's content is still on the partition"; exit 1; fi
mount -o ro "${fdev}p1" "$fmnt"
cmp /tmp/keep.txt "$fmnt/keep.txt" || { echo "the kept file changed"; exit 1; }
umount "$fmnt"
grep -q '"files_unchanged": true' /tmp/prioritywipe-free.json || { echo "no passed file check in the report"; exit 1; }
grep -q '"records_removed": 1' /tmp/prioritywipe-free.json || { echo "the deleted record was not removed"; exit 1; }
grep -q '"probed_sectors": [1-9]' /tmp/prioritywipe-free.json || { echo "no capacity probe in the report"; exit 1; }
losetup -d "$fdev"
trap - EXIT
echo "unmounted, free space overwritten, kept file unchanged"

echo "== loop device over a 256 MiB copy of $IMAGE"
copy=/tmp/prioritywipe-loop.img
cp "$IMAGE" "$copy"
truncate -s 256M "$copy"
dev=$(losetup -f --show -P "$copy")
trap 'losetup -d "$dev"' EXIT
echo "attached as $dev"
sleep 1

echo "== list"
"$PRIORITYWIPE" list
n=$(disk_number "$dev")
if [ -z "$n" ]; then echo "the loop device is not in the list"; exit 1; fi
echo "loop device is disk $n"

echo "== bench $n"
"$PRIORITYWIPE" bench "$n"
echo "== scan $n --files"
"$PRIORITYWIPE" scan "$n" --files
echo "== plan $n --tier quick --dry-run"
"$PRIORITYWIPE" plan "$n" --tier quick --dry-run
echo "== wipe $n --tier full with partition 3 (ext4) mounted"
mnt=/mnt/prioritywipe-p3
mkdir -p "$mnt"
partition_node "$dev" 3
mount "${dev}p3" "$mnt"
echo "marker" > "$mnt/marker.txt"
sync
printf 'disk %s\n' "$n" | "$PRIORITYWIPE" --report /tmp/prioritywipe-wipe.json wipe "$n" --tier full
if grep -q " $mnt " /proc/mounts; then echo "the partition is still mounted"; exit 1; fi
if ! cmp -s -n "$(stat -c %s "$copy")" "$copy" /dev/zero; then echo "the loop file is not all zero"; exit 1; fi
grep -q '"mismatches": 0' /tmp/prioritywipe-wipe.json || { echo "no passed read-back in the report"; exit 1; }
echo "unmounted, overwritten in full, read back"
echo "LINUX CHECK PASSED"
