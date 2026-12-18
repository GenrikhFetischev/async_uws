#!/bin/sh
# Common entry point for the pinned workspace and disposable upstream sources.
set -eu
python3 scripts/upgrade.py --check-only
if [ "$1" = thread ]; then
    exec sh scripts/tsan-debian.sh
fi
exec sh scripts/sanitize.sh "$1"
