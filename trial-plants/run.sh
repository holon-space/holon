#!/usr/bin/env bash
# The sweep of all planted faults of holon-file-sync. What it does and its switches: trial-plants/sweep.py.
set -euo pipefail
exec python3 trial-plants/sweep.py
