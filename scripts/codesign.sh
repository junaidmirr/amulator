#!/usr/bin/env bash
set -euo pipefail

if [[ $# -lt 1 ]]; then
    echo "Usage: $0 <path-to-binary>" >&2
    exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ENTITLEMENTS="${SCRIPT_DIR}/../entitlements.plist"
BINARY="$1"

if [[ ! -f "${BINARY}" ]]; then
    echo "Binary not found: ${BINARY}" >&2
    exit 1
fi

codesign --entitlements "${ENTITLEMENTS}" --force -s - "${BINARY}"
echo "Signed ${BINARY} with com.apple.security.hypervisor"
