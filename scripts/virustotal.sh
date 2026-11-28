#!/bin/sh
# Submits release files to VirusTotal (API v3) and prints one Markdown line per file with the link to its
# report, for the release notes. Files up to 32 MB go to /files directly; larger ones through a one-time
# upload URL. The public API allows four requests per minute, so the script waits between files.
#
#   VT_API_KEY=... sh scripts/virustotal.sh dist/*.zip dist/*.tar.gz > virustotal.md
#
# Without VT_API_KEY nothing is sent and every line says so. A failed submission is reported in its line
# and makes the exit code 1 after all files were tried.
set -u
API=https://www.virustotal.com/api/v3
WAIT="${VT_WAIT_SECONDS:-16}"
LIMIT=$((32 * 1024 * 1024))
status=0
first=1

for f in "$@"; do
  name=$(basename "$f")
  sum=$(sha256sum "$f" | cut -d' ' -f1)
  link="https://www.virustotal.com/gui/file/$sum"
  if [ -z "${VT_API_KEY:-}" ]; then
    echo "- \`$name\`: not submitted (no VT_API_KEY); look it up by SHA-256 $sum"
    continue
  fi
  [ "$first" = 1 ] || sleep "$WAIT"
  first=0
  url="$API/files"
  if [ "$(wc -c < "$f")" -gt "$LIMIT" ]; then
    url=$(curl -sS --fail -H "x-apikey: $VT_API_KEY" "$API/files/upload_url" \
      | sed -n 's/.*"data": *"\([^"]*\)".*/\1/p')
    sleep "$WAIT"
  fi
  if [ -n "$url" ] && curl -sS --fail -o /dev/null -H "x-apikey: $VT_API_KEY" -F "file=@$f" "$url"; then
    echo "- \`$name\`: [VirusTotal report]($link)"
  else
    echo "- \`$name\`: submission failed; look it up by SHA-256 $sum"
    status=1
  fi
done
exit "$status"
