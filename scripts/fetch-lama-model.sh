#!/usr/bin/env bash
# Install the LaMa ONNX model for AI Remove Object.
#
# Explicit and offline-first by design: the editor never downloads models on
# its own, and no URL is hardcoded here. You supply the source, so you decide
# which publisher and licence you trust.
#
# Usage:
#   ./scripts/fetch-lama-model.sh --from ~/Downloads/big-lama.onnx
#   ./scripts/fetch-lama-model.sh --url  https://<your-source>/lama.onnx
#
# See models/README.md for details.

set -euo pipefail

FROM=""
URL=""
DEST=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --from) FROM="$2"; shift 2 ;;
    --url)  URL="$2";  shift 2 ;;
    --dest) DEST="$2"; shift 2 ;;
    -h|--help)
      sed -n '2,20p' "$0" | sed 's/^# \?//'
      exit 0 ;;
    *) echo "unknown option: $1" >&2; exit 1 ;;
  esac
done

if [[ -z "$DEST" ]]; then
  BASE="${XDG_DATA_HOME:-${HOME:-.}}"
  case "$(uname -s)" in
    Darwin) BASE="${HOME}/Library/Application Support" ;;
    *)      BASE="${HOME:-.}" ;;
  esac
  DEST="${BASE}/ProjectYX/models/lama/lama.onnx"
fi

if [[ -z "$FROM" && -z "$URL" ]]; then
  cat <<'EOF'

AI model not installed.

This script needs a source. Either:
  --from <path>   use a file you already downloaded
  --url  <link>   download from a source you trust

A URL is not hardcoded on purpose. See models/README.md.
EOF
  exit 1
fi

mkdir -p "$(dirname "$DEST")"
TMP="${DEST}.partial"

cleanup() { rm -f "$TMP"; }
trap cleanup EXIT

if [[ -n "$FROM" ]]; then
  [[ -f "$FROM" ]] || { echo "source not found: $FROM" >&2; exit 1; }
  echo "Copying from $FROM ..."
  cp -f "$FROM" "$TMP"
else
  echo "Downloading from $URL ..."
  echo "(make sure this is a trusted publisher - see models/README.md)"
  if command -v curl >/dev/null 2>&1; then
    curl -fL --progress-bar -o "$TMP" "$URL"
  elif command -v wget >/dev/null 2>&1; then
    wget -O "$TMP" "$URL"
  else
    echo "need curl or wget" >&2; exit 1
  fi
fi

# Validate before promoting: a saved HTML error page is a very common mistake,
# and a partial file at the real path is worse than no file at all.
SIZE=$(wc -c < "$TMP" | tr -d ' ')
MIN=$((1024 * 1024))
if [[ "$SIZE" -lt "$MIN" ]]; then
  cat <<EOF

Rejected: only ${SIZE} bytes.
That is too small to be a model - you probably saved an HTML error or
consent page instead of the weights.
EOF
  exit 1
fi

mv -f "$TMP" "$DEST"
trap - EXIT

echo
echo "Installed: $DEST"
echo "Size: $((SIZE / 1024 / 1024)) MB"
echo
echo "Optional integrity check:"
echo "  sha256sum '$DEST' | cut -d' ' -f1 > '$(dirname "$DEST")/lama.sha256'"
