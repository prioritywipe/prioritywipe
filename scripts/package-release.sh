#!/bin/sh
# Packs the release binaries of one target into dist/prioritywipe-<version>-<target>.zip (Windows) or .tar.gz
# (Linux, macOS), with LICENSE and README.md, and prints the archive's path.
#
#   sh scripts/package-release.sh <target triple> <version> <directory with the binaries> <output directory>
#
# Used by .github/workflows/release.yml; runs in the Git Bash of Windows runners as well.
set -eu
target="$1"
version="$2"
bindir="$3"
outdir="$4"

case "$target" in
  *windows*) exe=".exe" ;;
  *) exe="" ;;
esac
name="prioritywipe-$version-$target"
stage="$outdir/$name"
rm -rf "$stage"
mkdir -p "$stage"
for bin in prioritywipe prioritywipe-gui; do
  if [ ! -f "$bindir/$bin$exe" ]; then
    echo "missing $bindir/$bin$exe" >&2
    exit 1
  fi
  cp "$bindir/$bin$exe" "$stage/"
done
cp LICENSE README.md "$stage/"

case "$target" in
  *windows*)
    archive="$name.zip"
    rm -f "$outdir/$archive"
    if command -v 7z >/dev/null 2>&1; then
      (cd "$outdir" && 7z a -tzip -bso0 "$archive" "$name" >/dev/null)
    elif command -v zip >/dev/null 2>&1; then
      (cd "$outdir" && zip -qr "$archive" "$name")
    else
      (cd "$outdir" && powershell -NoProfile -Command "Compress-Archive -Path '$name' -DestinationPath '$archive'")
    fi
    ;;
  *)
    archive="$name.tar.gz"
    tar -C "$outdir" -czf "$outdir/$archive" "$name"
    ;;
esac
rm -rf "$stage"
echo "$outdir/$archive"
