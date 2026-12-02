#!/usr/bin/env bash
set -euo pipefail

# Builds, ad-hoc signs with com.apple.security.hypervisor, and runs all HVF guest tests
# on a local macOS Intel host (hosted CI runners lack nested virtualization).

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/.." && pwd)"
cd "${REPO_ROOT}"

echo "==> Building release amulator CLI..."
cargo build --release -p amulator-cli
./scripts/codesign.sh target/release/amulator

echo "==> Building release hvf_guest test binary..."
BIN="$(cargo test --release -p amulator-vmm --test hvf_guest --no-run --message-format=json \
    | python3 -c "import sys, json
for line in sys.stdin:
    d = json.loads(line)
    if d.get('reason') == 'compiler-artifact' and d.get('target', {}).get('name') == 'hvf_guest':
        print(d['executable'])")"

./scripts/codesign.sh "${BIN}"

echo "==> Running signed HVF guest tests (serialized)..."
"${BIN}" --test-threads=1 "$@"
