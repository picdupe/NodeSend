#!/usr/bin/env bash
set -euo pipefail

# Build NodeSend and its AppImage on a Linux builder.
# Usage: ./ci/linux.sh [debug] [stable|test]
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$ROOT"

PROFILE_ARG="release"
CHANNEL="stable"
for arg in "$@"; do
  case "$arg" in
    debug) PROFILE_ARG="debug" ;;
    stable|test) CHANNEL="$arg" ;;
    *) echo "Unknown argument: $arg. Usage: ./ci/linux.sh [debug] [stable|test]" >&2; exit 2 ;;
  esac
done
echo "Update channel: $CHANNEL"

PYTHON="$(command -v python3 || true)"
if [[ -z "$PYTHON" ]]; then
  echo "Python 3 is required to synchronize the release version." >&2
  exit 127
fi
"$PYTHON" ci/version.py sync

if ! command -v cargo >/dev/null 2>&1; then
  echo "Rust/Cargo is required to build NodeSend. Install it with:" >&2
  echo "  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh" >&2
  echo "Then restart the shell or run: source \"\$HOME/.cargo/env\"" >&2
  exit 127
fi

if [[ "$PROFILE_ARG" != "debug" ]]; then
  : "${TAURI_SIGNING_PRIVATE_KEY:?Set TAURI_SIGNING_PRIVATE_KEY to the updater signing key (keep it outside the repository) before a release build.}"
  NODESEND_UPDATER_PUBLIC_KEY="$(python3 -c 'import json; print(json.load(open("src-tauri/tauri.conf.json", encoding="utf-8"))["plugins"]["updater"]["pubkey"])')"
  export NODESEND_UPDATER_PUBLIC_KEY
  : "${NODESEND_UPDATER_PUBLIC_KEY:?The updater public key is missing from src-tauri/tauri.conf.json. Configure the updater signing public key.}"
fi

npm run build
# Build the shared executable once.
if [[ "$PROFILE_ARG" == "debug" ]]; then
  PROFILE=debug
  npm exec -- tauri build --bundles appimage --debug --config src-tauri/tauri.linux.fast.json
else
  PROFILE=release
  npm exec -- tauri build --bundles appimage
fi

# The Tauri updater uses the signed AppImage archive (.AppImage.tar.gz), not
# the directly runnable .AppImage. Add this platform to the same local manifest
# as Windows so one latest.json can be committed after all platform builds.
if [[ "$PROFILE" == "release" ]]; then
  VERSION="$(python3 -c 'import json; d=json.load(open("version.json", encoding="utf-8")); print(d["version"])')"
  BUILD="$(python3 -c 'import json; d=json.load(open("version.json", encoding="utf-8")); print(d["build"])')"
  INTERNAL_VERSION="${VERSION}-build.${BUILD}"
  PUBLIC_VERSION="v${VERSION}.${BUILD}"
  APPIMAGE_DIR="src-tauri/target/release/bundle/appimage"
  mapfile -t UPDATER_ARCHIVES < <(find "$APPIMAGE_DIR" -maxdepth 1 -type f -name '*.AppImage.tar.gz' -print | sort)
  if [[ ${#UPDATER_ARCHIVES[@]} -gt 0 ]]; then
    if [[ ${#UPDATER_ARCHIVES[@]} -ne 1 ]]; then
      echo "Expected one signed AppImage updater archive, found ${#UPDATER_ARCHIVES[@]}." >&2
      exit 1
    fi
    UPDATER_ARCHIVE="${UPDATER_ARCHIVES[0]}"
    UPDATER_SIGNATURE="${UPDATER_ARCHIVE}.sig"
    if [[ ! -s "$UPDATER_SIGNATURE" ]]; then
      echo "Cannot generate updater manifest: signature is missing or empty: $UPDATER_SIGNATURE" >&2
      exit 1
    fi
    ARCHIVE_NAME="NodeSend_${PUBLIC_VERSION}_x86_64.AppImage.tar.gz"
    if [[ "$UPDATER_ARCHIVE" != "$APPIMAGE_DIR/$ARCHIVE_NAME" ]]; then
      mv -f -- "$UPDATER_ARCHIVE" "$APPIMAGE_DIR/$ARCHIVE_NAME"
      mv -f -- "$UPDATER_SIGNATURE" "$APPIMAGE_DIR/$ARCHIVE_NAME.sig"
    fi
    DOWNLOAD_BASE="${NODESEND_UPDATE_DOWNLOAD_BASE_URL:-https://gitcode.com/picdupe/NodeSend/releases/download/v${VERSION}}"
    DOWNLOAD_BASE="${DOWNLOAD_BASE%/}"
    export NODESEND_MANIFEST_VERSION="$INTERNAL_VERSION"
    export NODESEND_MANIFEST_PUBLIC_VERSION="$PUBLIC_VERSION"
    export NODESEND_MANIFEST_PLATFORM="linux-x86_64"
    export NODESEND_MANIFEST_SIGNATURE="$(cat "$APPIMAGE_DIR/$ARCHIVE_NAME.sig")"
    export NODESEND_MANIFEST_URL="${DOWNLOAD_BASE}/${ARCHIVE_NAME}"
    export NODESEND_MANIFEST_FALLBACK_URL="${NODESEND_GITHUB_UPDATE_DOWNLOAD_BASE_URL:-https://github.com/picdupe/NodeSend/releases/download/v${VERSION}}/${ARCHIVE_NAME}"
    export NODESEND_MANIFEST_PATH="$ROOT/updates/$CHANNEL/latest.json"
    python3 - <<'PY'
import json
import os
import re
from pathlib import Path

path = Path(os.environ["NODESEND_MANIFEST_PATH"])
path.parent.mkdir(parents=True, exist_ok=True)
version = os.environ["NODESEND_MANIFEST_VERSION"]
platform = os.environ["NODESEND_MANIFEST_PLATFORM"]
tuning_source = (Path.cwd() / "src-tauri" / "src" / "tuning.rs").read_text(encoding="utf-8")
protocol_match = re.search(
    r"(?m)^\s*pub\(crate\)\s+const\s+PROTOCOL_VERSION:\s*u16\s*=\s*(\d+);",
    tuning_source,
)
if not protocol_match:
    raise SystemExit("Cannot read PROTOCOL_VERSION from src-tauri/src/tuning.rs.")
protocol_version = int(protocol_match.group(1))

manifest = {"version": version, "protocol_version": protocol_version, "platforms": {}}
if path.exists():
    try:
        existing = json.loads(path.read_text(encoding="utf-8-sig"))
    except (OSError, json.JSONDecodeError) as exc:
        raise SystemExit(f"Cannot merge existing updater manifest {path}: {exc}. Fix or remove the invalid JSON before building.")
    if existing.get("version") == version:
        platforms = existing.get("platforms", {})
        if not isinstance(platforms, dict):
            raise SystemExit(f"Cannot merge existing updater manifest {path}: 'platforms' must be an object.")
        manifest["platforms"].update(platforms)
        if "android" in existing:
            manifest["android"] = existing["android"]
        if "notes" in existing:
            manifest["notes"] = existing["notes"]
        if "release_page_url" in existing:
            manifest["release_page_url"] = existing["release_page_url"]
        print(f"Merging updater manifest for existing version/build: {version}")

manifest["platforms"][platform] = {
    "signature": os.environ["NODESEND_MANIFEST_SIGNATURE"],
    "url": os.environ["NODESEND_MANIFEST_URL"],
    "fallback_urls": [os.environ["NODESEND_MANIFEST_FALLBACK_URL"]],
}
manifest["release_page_url"] = "https://gitcode.com/picdupe/NodeSend/releases"
path.write_text(json.dumps(manifest, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
print(f"Updater manifest generated: {path}")
print(f"Linux updater download URL: {os.environ['NODESEND_MANIFEST_URL']}")
PY
  else
    echo "Updater manifest skipped: no AppImage updater archive was produced in $APPIMAGE_DIR."
  fi
fi

mkdir -p dist/linux
cp "src-tauri/target/$PROFILE/nodesend" dist/linux/
cp "src-tauri/target/$PROFILE/bundle/appimage/"*.AppImage dist/linux/ 2>/dev/null || true
echo "Linux artifacts written to dist/linux"
