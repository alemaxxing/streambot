#!/usr/bin/env bash
# Release builds of one profile change each, from an empty target dir.
# Baseline is the default release profile (opt-level=3, lto=off, codegen-units=16,
# panic=unwind, strip=none). Timings are wall clock of `cargo build --release --locked`.
set -euo pipefail
ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
cd "$ROOT"
mkdir -p perf/bin perf/results
OUT="perf/results/builds.jsonl"
: >"$OUT"

record() {
  local name="$1" dir="$2" start="$3" end="$4" ec="$5"
  local bin="$dir/release/streambot"
  local bytes=0
  if [[ -f "$bin" ]]; then
    bytes=$(wc -c <"$bin")
    cp -f "$bin" "perf/bin/$name"
  fi
  python3 - "$name" "$start" "$end" "$ec" "$bytes" <<'PY'
import json, sys
name, start, end, ec, nbytes = sys.argv[1:]
print(json.dumps({
    "name": name,
    "exit": int(ec),
    "elapsed_sec": round(float(end) - float(start), 3),
    "bytes": int(nbytes),
}))
PY
}

build() {
  local name="$1"
  shift
  local dir="$ROOT/target-perf/$name"
  rm -rf "$dir"
  echo "BUILD $name" >&2
  local start end ec
  start=$(date +%s.%N)
  set +e
  env CARGO_TARGET_DIR="$dir" "$@" cargo build --release --locked >"/tmp/build-$name.log" 2>&1
  ec=$?
  set -e
  end=$(date +%s.%N)
  record "$name" "$dir" "$start" "$end" "$ec" | tee -a "$OUT"
}

# Default release profile, cold target dir, deps already in the cargo registry.
build baseline

build lto-thin CARGO_PROFILE_RELEASE_LTO=thin
build lto-fat CARGO_PROFILE_RELEASE_LTO=fat
build codegen-units-1 CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
build opt-s CARGO_PROFILE_RELEASE_OPT_LEVEL=s
build opt-z CARGO_PROFILE_RELEASE_OPT_LEVEL=z
build panic-abort CARGO_PROFILE_RELEASE_PANIC=abort

echo "STRIP baseline binary" >&2
start=$(date +%s.%N)
strip -o "$ROOT/perf/bin/strip" "$ROOT/perf/bin/baseline"
end=$(date +%s.%N)
bytes=$(wc -c <"$ROOT/perf/bin/strip")
python3 - "$start" "$end" "$bytes" <<'PY' | tee -a "$OUT"
import json, sys
start, end, nbytes = sys.argv[1:]
print(json.dumps({
    "name": "strip",
    "exit": 0,
    "elapsed_sec": round(float(end) - float(start), 3),
    "bytes": int(nbytes),
    "note": "llvm/binutils strip of the baseline binary; no recompile",
}))
PY
