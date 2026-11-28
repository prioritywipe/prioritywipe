#!/bin/sh
# Sourced by the real-disk verification scripts. Resolves the disk under test from DEVICE (for example
# /dev/sdd) and refuses to go on unless its model and size are exactly EXPECT_MODEL and EXPECT_BYTES and none
# of its partitions is mounted. Sets DISK_NUMBER (the number `prioritywipe list` gives it) and PRIORITYWIPE.
#
# The container should see no other disk node than DEVICE (docker run --device DEVICE, not --privileged)
# wherever the steps allow it.
: "${DEVICE:?DEVICE must name the disk under test, for example /dev/sdd}"
: "${EXPECT_MODEL:?EXPECT_MODEL must be the model prioritywipe lists for DEVICE}"
: "${EXPECT_BYTES:?EXPECT_BYTES must be the size of DEVICE in bytes}"
PRIORITYWIPE="${PRIORITYWIPE:-/target/release/prioritywipe}"

cat > /tmp/guard.py <<'PY'
import json, sys
dev, model = sys.argv[1], sys.argv[2]
hits = [d for d in json.load(sys.stdin) if d["path"] == dev]
if len(hits) != 1 or hits[0]["model"] != model:
    found = [(d["number"], d["model"]) for d in hits]
    sys.exit(f"GUARD: {dev} is listed as {found}, expected {model!r}")
print(hits[0]["number"])
PY

guard() {
  name=${DEVICE#/dev/}
  [ -b "$DEVICE" ] || { echo "GUARD: $DEVICE is not a block device"; exit 1; }
  size=$(($(cat "/sys/block/$name/size") * 512))
  [ "$size" = "$EXPECT_BYTES" ] || { echo "GUARD: $DEVICE has $size bytes, not $EXPECT_BYTES"; exit 1; }
  DISK_NUMBER=$("$PRIORITYWIPE" --json list | python3 /tmp/guard.py "$DEVICE" "$EXPECT_MODEL") || exit 1
  if grep -q "^$DEVICE" /proc/mounts; then echo "GUARD: a partition of $DEVICE is mounted"; exit 1; fi
  echo "guard: $DEVICE is disk $DISK_NUMBER, $EXPECT_MODEL, $EXPECT_BYTES bytes, nothing mounted"
}
