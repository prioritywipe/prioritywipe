#!/bin/sh
# Fills the package-manager templates in packaging/ (winget, Scoop, Chocolatey, AUR) with a release's
# version, repository URL, date and SHA-256 sums, and writes them to <output directory>/manifests:
#
#   sh scripts/package-manifests.sh <version> <SHA256SUMS.txt> <repository URL> <output directory>
#
# for example `sh scripts/package-manifests.sh 0.1.0 dist/SHA256SUMS.txt https://github.com/prioritywipe/prioritywipe
# dist`. The manifests are submitted by hand once the release is published: winget as
# a pull request to microsoft/winget-pkgs, Scoop to the Extras bucket, Chocolatey with `choco pack` and
# `choco push`, the AUR with `makepkg --printsrcinfo > .SRCINFO`. Used by .github/workflows/release.yml.
set -eu
version="$1"
sums="$2"
repo="${3%/}"
outdir="$4/manifests"

sum_of() {
  awk -v f="$1" '$2 == f || $2 == "*" f { print $1; found = 1 } END { if (!found) exit 1 }' "$sums" || {
    echo "no SHA-256 sum for $1 in $sums" >&2
    exit 1
  }
}
windows=$(sum_of "prioritywipe-$version-x86_64-pc-windows-msvc.zip")
linux=$(sum_of "prioritywipe-$version-x86_64-unknown-linux-gnu.tar.gz")
date=$(date -u +%Y-%m-%d)

here=$(cd "$(dirname "$0")/.." && pwd)
rm -rf "$outdir"
mkdir -p "$outdir"
cp -R "$here/packaging/." "$outdir/"
find "$outdir" -type f | while read -r f; do
  sed -e "s|@VERSION@|$version|g" -e "s|@REPO@|$repo|g" -e "s|@DATE@|$date|g" \
    -e "s|@SHA256_WINDOWS@|$windows|g" -e "s|@SHA256_LINUX@|$linux|g" "$f" > "$f.tmp"
  mv "$f.tmp" "$f"
done
# winget wants the manifests in a folder per version.
mkdir -p "$outdir/winget/$version"
mv "$outdir"/winget/*.yaml "$outdir/winget/$version/"
if grep -r -l '@[A-Z0-9_]*@' "$outdir"; then
  echo "unfilled fields remain in the files above" >&2
  exit 1
fi
echo "$outdir"
