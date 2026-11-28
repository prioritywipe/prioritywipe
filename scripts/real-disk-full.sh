#!/bin/sh
# Full overwrite of a real disk with `prioritywipe wipe --tier full`, as the first write of the real-disk
# verification (docs/03 test plan): one complete pass, the report, and a read-only sample of the result.
# Meant for a container that sees the disk under test and nothing else, for example:
#
#   docker run -d --name hgst-full --device /dev/sdd:/dev/sdd -v D:\tmp\hgst-experiments:/work \
#     -v ${PWD}:/src:ro -v prioritywipe-target:/target:ro -e DEVICE=/dev/sdd \
#     -e EXPECT_MODEL="HGST HUH721010ALE604" -e EXPECT_BYTES=10000831348736 debian:bookworm \
#     sh /src/scripts/real-disk-full.sh
#
# Writes the whole of DEVICE once, and files only under /work/full.
set -eu
command -v python3 >/dev/null 2>&1 || { apt-get update -qq && apt-get install -y -qq python3 >/dev/null; }
. /src/scripts/real-disk-guard.sh
guard
out=/work/full
mkdir -p "$out"
cd "$out"
date -u +"started %Y-%m-%d %H:%M:%S UTC"
# A disk without a serial number is confirmed as `disk N`.
status=0
printf 'disk %s\n' "$DISK_NUMBER" | "$PRIORITYWIPE" --report wipe-full.json wipe "$DISK_NUMBER" --tier full \
  > wipe-full.txt 2> wipe-full.progress || status=$?
date -u +"ended %Y-%m-%d %H:%M:%S UTC, exit $status"
cat wipe-full.txt
tail -c 400 wipe-full.progress | tr '\r' '\n' | tail -3
echo "== read-only sample of the result"
python3 /src/scripts/sample-disk.py "$DEVICE" 1024 > sample-after-full.txt 2>&1 || true
cat sample-after-full.txt
echo "FULL DONE (wipe exit $status)"
