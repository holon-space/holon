#!/usr/bin/env bash
# Runs every test_ file of scripts/android; no device is needed.
set -euo pipefail
cd "$(dirname "$0")/android"
# A fixed Python and packages as of one day, so that this file names every version that the tests get.
exec uv run --no-project --python 3.14.9 --exclude-newer 2026-12-27T00:00:00Z --with hypothesis --with pytest python -m pytest -q -p no:cacheprovider
