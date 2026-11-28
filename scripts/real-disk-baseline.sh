#!/bin/sh
# Read-only record of a real disk before the verification runs: what `prioritywipe` lists, measures, scans and
# plans for every tier. Meant for a container that sees the disk read-only and nothing else, for example:
#
#   docker run --rm --device /dev/sdd:/dev/sdd:r -v D:\tmp\hgst-experiments:/work -v ${PWD}:/src:ro \
#     -v prioritywipe-target:/target:ro -e DEVICE=/dev/sdd -e EXPECT_MODEL="HGST HUH721010ALE604" \
#     -e EXPECT_BYTES=10000831348736 debian:bookworm sh /src/scripts/real-disk-baseline.sh
#
# Writes only under /work/baseline.
set -eu
command -v python3 >/dev/null 2>&1 || { apt-get update -qq && apt-get install -y -qq python3 >/dev/null; }
. /src/scripts/real-disk-guard.sh
guard
out=/work/baseline
mkdir -p "$out"
cd "$out"
"$PRIORITYWIPE" list > list.txt
"$PRIORITYWIPE" bench "$DISK_NUMBER" > bench.txt 2>&1
cat bench.txt
"$PRIORITYWIPE" scan "$DISK_NUMBER" --regions > scan.txt 2>&1 || true
head -40 scan.txt
for tier in quick standard thorough full; do
  "$PRIORITYWIPE" --report "plan-$tier.json" plan "$DISK_NUMBER" --tier "$tier" --dry-run > "plan-$tier.txt" 2>&1 || true
  echo "== plan $tier"
  head -30 "plan-$tier.txt"
done
echo "BASELINE DONE"
