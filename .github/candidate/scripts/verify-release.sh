#!/bin/sh
set -eu
cd "$(dirname "$0")/.."
export CARGO_NET_OFFLINE=true
exec python3 scripts/upgrade.py --release
