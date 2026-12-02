#!/usr/bin/env bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
ADB="${ADB:-$(command -v adb 2>/dev/null || echo "$HOME/Library/Android/sdk/platform-tools/adb")}"
EMU="${EMU:-$ROOT/target/release/amulator}"
KERNEL="${KERNEL:-$ROOT/target/android/kernel}"
INITRD="${INITRD:-$ROOT/target/android/initrd.img}"
ISO="${ISO:-$ROOT/target/android/android-x86_64-9.0-r2.iso}"
BASE_DATA="${BASE_DATA:-$ROOT/target/android/data.img}"

CPUS=4
GPU="virgl"
RUNS=5
WARM_IMG="$ROOT/target/bench/data-warm.img"
OUT_FILE=""

while [[ $# -gt 0 ]]; do
  case "$1" in
    --cpus) CPUS="$2"; shift 2 ;;
    --gpu) GPU="$2"; shift 2 ;;
    --runs) RUNS="$2"; shift 2 ;;
    --warm-img) WARM_IMG="$2"; shift 2 ;;
    --out) OUT_FILE="$2"; shift 2 ;;
    *) echo "Unknown arg: $1" >&2; exit 2 ;;
  esac
done

mkdir -p "$ROOT/target/bench"
if [[ -z "$OUT_FILE" ]]; then
  OUT_FILE="$ROOT/target/bench/settings-cpus${CPUS}-${GPU}.txt"
fi

if [[ ! -x "$EMU" ]]; then
  echo "Emulator binary not found: $EMU" >&2
  exit 1
fi

EMU_PID=""
cleanup() {
  if [[ -n "$EMU_PID" ]] && kill -0 "$EMU_PID" 2>/dev/null; then
    kill "$EMU_PID" 2>/dev/null || true
    wait "$EMU_PID" 2>/dev/null || true
  fi
}
trap cleanup EXIT

wait_adb_boot() {
  local timeout=180
  local elapsed=0
  "$ADB" disconnect 127.0.0.1:5555 >/dev/null 2>&1 || true
  while (( elapsed < timeout )); do
    if ! kill -0 "$EMU_PID" 2>/dev/null; then
      echo "Emulator exited early" >&2
      return 1
    fi
    if "$ADB" connect 127.0.0.1:5555 >/dev/null 2>&1; then
      local state
      state="$("$ADB" -s 127.0.0.1:5555 shell getprop sys.boot_completed 2>/dev/null | tr -d '\r\n' || true)"
      if [[ "$state" == "1" ]]; then
        return 0
      fi
    fi
    sleep 1
    elapsed=$((elapsed + 1))
  done
  echo "Timed out waiting for Android boot" >&2
  return 1
}

stop_emulator() {
  "$ADB" -s 127.0.0.1:5555 shell reboot -p >/dev/null 2>&1 || true
  local waited=0
  while kill -0 "$EMU_PID" 2>/dev/null && (( waited < 20 )); do
    sleep 0.5
    waited=$((waited + 1))
  done
  if kill -0 "$EMU_PID" 2>/dev/null; then
    kill "$EMU_PID" 2>/dev/null || true
  fi
  wait "$EMU_PID" 2>/dev/null || true
  EMU_PID=""
}

start_emulator() {
  local data_img="$1"
  local cpus="$2"
  local log_file="$3"
  local hwaccel=1
  if [[ "$GPU" == "software" ]]; then
    hwaccel=0
  fi
  "$EMU" boot \
    --kernel "$KERNEL" \
    --initrd "$INITRD" \
    --disk "${ISO}:ro" \
    --disk "$data_img" \
    --ram 2G \
    --cpus "$cpus" \
    --transport pci \
    --gpu "$GPU" \
    --headless \
    --forward tcp:5555-:5555 \
    --cmdline "root=/dev/ram0 androidboot.selinux=permissive SRC=/ DATA=/dev/vdb HWACCEL=${hwaccel} VIRT_WIFI=0 console=ttyS0 nokaslr" \
    >"$log_file" 2>&1 &
  EMU_PID=$!
}

if [[ ! -f "$WARM_IMG" ]]; then
  echo "Warming benchmark data image at $WARM_IMG..."
  cp "$BASE_DATA" "$WARM_IMG"
  start_emulator "$WARM_IMG" 4 "$ROOT/target/bench/warm.log"
  wait_adb_boot
  sleep 30
  stop_emulator
  echo "Warm image ready."
fi

: > "$OUT_FILE"
echo "# Settings Scroll Benchmark: cpus=$CPUS gpu=$GPU runs=$RUNS date=$(date -Iseconds)" >> "$OUT_FILE"

RUN_IMG="$ROOT/target/bench/data-run.img"
for run in $(seq 1 "$RUNS"); do
  echo "=== Run $run/$RUNS (cpus=$CPUS, gpu=$GPU) ==="
  cp "$WARM_IMG" "$RUN_IMG"
  start_emulator "$RUN_IMG" "$CPUS" "$ROOT/target/bench/run-${run}.log"
  wait_adb_boot
  sleep 10

  "$ADB" -s 127.0.0.1:5555 shell am start -n com.android.settings/.Settings >/dev/null 2>&1
  sleep 3
  "$ADB" -s 127.0.0.1:5555 shell dumpsys gfxinfo com.android.settings reset >/dev/null 2>&1

  read -r T0 CPU0 < <(python3 -c '
import subprocess, time, sys
pid = sys.argv[1]
out = subprocess.check_output(["ps", "-o", "cputime=", "-p", pid], text=True).strip()
parts = out.split(":")
if len(parts) == 2:
    cpu = float(parts[0]) * 60 + float(parts[1])
elif len(parts) == 3:
    cpu = float(parts[0]) * 3600 + float(parts[1]) * 60 + float(parts[2])
else:
    cpu = 0.0
print(f"{time.monotonic():.6f} {cpu:.6f}")
' "$EMU_PID")

  for _ in 1 2 3 4; do
    "$ADB" -s 127.0.0.1:5555 shell input swipe 640 600 640 200 300 >/dev/null 2>&1
    sleep 0.4
  done
  sleep 0.5

  read -r T1 CPU1 < <(python3 -c '
import subprocess, time, sys
pid = sys.argv[1]
out = subprocess.check_output(["ps", "-o", "cputime=", "-p", pid], text=True).strip()
parts = out.split(":")
if len(parts) == 2:
    cpu = float(parts[0]) * 60 + float(parts[1])
elif len(parts) == 3:
    cpu = float(parts[0]) * 3600 + float(parts[1]) * 60 + float(parts[2])
else:
    cpu = 0.0
print(f"{time.monotonic():.6f} {cpu:.6f}")
' "$EMU_PID")

  GFX="$("$ADB" -s 127.0.0.1:5555 shell dumpsys gfxinfo com.android.settings | tr -d '\r')"
  stop_emulator

  HOST_CPU_PCT="$(python3 -c "t0,c0,t1,c1=$T0,$CPU0,$T1,$CPU1; print(f'{(c1-c0)/(t1-t0)*100:.1f}')")"
  {
    echo "--- RUN $run ---"
    echo "Host CPU %: $HOST_CPU_PCT"
    echo "$GFX" | grep -E "Total frames rendered:|Janky frames:|50th percentile:|90th percentile:|95th percentile:|99th percentile:" || true
  } >> "$OUT_FILE"
  grep -E "Host CPU %:|Total frames rendered:|Janky frames:|50th percentile:|90th percentile:|95th percentile:|99th percentile:" "$OUT_FILE" | tail -n 7
done

rm -f "$RUN_IMG"

python3 - "$OUT_FILE" <<'PY'
import re, statistics, sys

text = open(sys.argv[1]).read()
runs = text.split("--- RUN ")[1:]
metrics = {
    "frames": [],
    "jank_pct": [],
    "p50": [],
    "p90": [],
    "p95": [],
    "p99": [],
    "cpu_pct": [],
}
for r in runs:
    def grab(pat):
        m = re.search(pat, r)
        return float(m.group(1)) if m else None
    f = grab(r"Total frames rendered:\s*(\d+)")
    j = grab(r"Janky frames:\s*\d+\s*\(([0-9.]+)%\)")
    p50 = grab(r"50th percentile:\s*(\d+)ms")
    p90 = grab(r"90th percentile:\s*(\d+)ms")
    p95 = grab(r"95th percentile:\s*(\d+)ms")
    p99 = grab(r"99th percentile:\s*(\d+)ms")
    c = grab(r"Host CPU %:\s*([0-9.]+)")
    if None not in (f, j, p50, p90, p95, p99, c):
        metrics["frames"].append(f)
        metrics["jank_pct"].append(j)
        metrics["p50"].append(p50)
        metrics["p90"].append(p90)
        metrics["p95"].append(p95)
        metrics["p99"].append(p99)
        metrics["cpu_pct"].append(c)

print("\n=== SUMMARY (median [min .. max]) ===")
for k, vals in metrics.items():
    med = statistics.median(vals)
    print(f"{k:10s}: {med:.2f} [{min(vals):.2f} .. {max(vals):.2f}]  (n={len(vals)})")
PY
