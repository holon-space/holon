#!/usr/bin/env bash
# Runs every test_ file of scripts/android; no device is needed.
set -euo pipefail
cd "$(dirname "$0")/android"
exec uv run --no-project --with hypothesis --with pytest python -m pytest -q -p no:cacheprovider
