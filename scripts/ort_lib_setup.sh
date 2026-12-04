#!/usr/bin/env bash
# ort dylib setup (P2-033, ADR-0096): fetch the ONNX Runtime shared libs
# this VM cannot download through ort-sys, and point cargo at them.
#
#   ./scripts/ort_lib_setup.sh
#
# Why: ort-sys downloads its prebuilt binaries from cdn.pyke.io, which
# answers Cloudflare 403 for this VM's egress IP, and the upstream
# microsoft/onnxruntime GitHub releases are proxy-404. The same
# binaries ship in the official PyPI `onnxruntime==1.31.0` wheel
# (PyPI is reachable), so this script extracts
# `libonnxruntime.so.1.31.0` (+ providers-shared) from the wheel into
# `.scratch/ort-lib/` (gitignored) and records the location in the
# MACHINE-LOCAL `$HOME/.cargo/config.toml` [env] as ORT_LIB_LOCATION
# (+ ORT_PREFER_DYNAMIC_LINK=1 — dynamic linking is not ort-sys's
# default, and the wheel ships no static lib). CI needs none of this:
# GitHub Actions reaches the CDN directly and uses the default
# download path. Idempotent: re-running it is a no-op when the lib
# and the cargo env are already in place. Run once per fresh clone
# or after a wipe of `.scratch/` (VM resets do not wipe it — home
# persists — but a fresh checkout starts without it).
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
LIB_DIR="$ROOT/.scratch/ort-lib"
WHEEL_DIR="$ROOT/.scratch/ort-wheel"
WHEEL="onnxruntime-1.31.0-cp312-cp312-manylinux_2_28_x86_64.whl"
SO="libonnxruntime.so.1.31.0"
CARGO_CONFIG="$HOME/.cargo/config.toml"

if [ -f "$LIB_DIR/$SO" ] && [ -L "$LIB_DIR/libonnxruntime.so" ] && [ -L "$LIB_DIR/libonnxruntime.so.1" ]; then
    echo "ort-lib: $LIB_DIR/$SO already present"
else
    echo "ort-lib: downloading onnxruntime==1.31.0 wheel (PyPI)..."
    mkdir -p "$WHEEL_DIR" "$LIB_DIR"
    python3 -m pip download "onnxruntime==1.31.0" --no-deps -d "$WHEEL_DIR" --quiet
    python3 - "$WHEEL_DIR/$WHEEL" "$LIB_DIR" <<'PYEOF'
import sys, zipfile
wheel, lib_dir = sys.argv[1], sys.argv[2]
z = zipfile.ZipFile(wheel)
for name in ("onnxruntime/capi/libonnxruntime.so.1.31.0",
             "onnxruntime/capi/libonnxruntime_providers_shared.so"):
    z.extract(name, lib_dir + "-tmp")
PYEOF
    # The extract lands under <lib_dir>-tmp/onnxruntime/capi/; flatten it.
    mv "$LIB_DIR-tmp/onnxruntime/capi/"* "$LIB_DIR/"
    rm -rf "$LIB_DIR-tmp"
    ln -sf "$SO" "$LIB_DIR/libonnxruntime.so"
    ln -sf "$SO" "$LIB_DIR/libonnxruntime.so.1"
    echo "ort-lib: extracted to $LIB_DIR"
fi
sha256sum "$LIB_DIR/$SO"

# Machine-local cargo env (never committed): point ort-sys at the lib.
if [ -f "$CARGO_CONFIG" ] && grep -q "ORT_LIB_LOCATION" "$CARGO_CONFIG"; then
    echo "cargo env: ORT_LIB_LOCATION already in $CARGO_CONFIG"
else
    mkdir -p "$(dirname "$CARGO_CONFIG")"
    python3 - "$CARGO_CONFIG" "$LIB_DIR" <<'PYEOF'
import sys
path, lib_dir = sys.argv[1], sys.argv[2]
block = (
    "# Machine-local (this VM only, never committed): ONNX Runtime dylibs for `ort`.\n"
    "# The pyke CDN is Cloudflare-blocked for this VM's egress IP and\n"
    "# microsoft/onnxruntime is proxy-404, so ort-sys cannot download its\n"
    "# prebuilt binaries here. The 1.31.0 libs (exact match for ort 2.0.0-rc.15)\n"
    "# were extracted from the official PyPI `onnxruntime==1.31.0` wheel into\n"
    "# the path below (see Detag ADR-0096 / scripts/ort_lib_setup.sh).\n"
    "# CI does NOT need this file: GitHub Actions reaches the CDN directly.\n"
    "[env]\n"
    f'ORT_LIB_LOCATION = {{ value = "{lib_dir}" }}\n'
    'ORT_PREFER_DYNAMIC_LINK = { value = "1" }\n'
)
try:
    with open(path, encoding="utf-8") as f:
        existing = f.read()
except FileNotFoundError:
    existing = ""
if "ORT_LIB_LOCATION" in existing:
    print(f"cargo env: ORT_LIB_LOCATION already in {path}")
elif "[env]" in existing:
    # A table header may appear only once in TOML: insert the two
    # assignments directly under the existing [env] header.
    lines = existing.splitlines(keepends=True)
    for i, line in enumerate(lines):
        if line.strip() == "[env]":
            lines[i + 1:i + 1] = [
                f'ORT_LIB_LOCATION = {{ value = "{lib_dir}" }}\n',
                'ORT_PREFER_DYNAMIC_LINK = { value = "1" }\n',
            ]
            break
    with open(path, "w", encoding="utf-8") as f:
        f.writelines(lines)
    print(f"cargo env: added ORT_LIB_LOCATION under existing [env] in {path}")
else:
    with open(path, "a", encoding="utf-8") as f:
        if existing and not existing.endswith("\n"):
            f.write("\n")
        f.write(block)
    print(f"cargo env: appended [env] block to {path}")
PYEOF
fi
echo "ort-lib setup done"
