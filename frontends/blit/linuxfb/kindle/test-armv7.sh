#!/usr/bin/env bash
# Builds every test binary of blit-linuxfb for armv7 (NEON on) with cargo-armv7.sh and runs each in a
# linux/arm/v7 container, from the workspace root. Exits 2 naming each missing prerequisite (zig, the rustup
# target, timeout, the docker daemon) before any build; it never starts the docker daemon. A container run
# that outlives RUN_LIMIT_S is removed and fails the run. A container gets only the folders its tests read: the docker
# program on the Mac can keep files of a mounted folder open, and scripts/target-gc.py then refuses to delete there.
set -uo pipefail
TARGET=armv7-unknown-linux-musleabihf
IMAGE=alpine:3.20@sha256:d9e853e87e55526f6b2917df91a2115c36dd7c696a35be12163d44e6e2a4b6bc
# Over three times the longest per-binary run measured on a host with load above 20.
RUN_LIMIT_S=300
here=$(cd "$(dirname "$0")" && pwd)
crate=$(dirname "$here")
ws=$(cd "$crate/../../.." && pwd)
cd "$ws" || exit 1
echo "BASE: ${BASE:-unset}"
echo "TREE: $(jj log -r @ --no-graph -T commit_id)"
echo "STARTED: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "LOAD: $(uptime)"

missing=()
[ -n "${ZIG:-}" ] || command -v zig >/dev/null || missing+=("zig not on PATH and ZIG unset")
command -v timeout >/dev/null || missing+=("timeout not on PATH: install coreutils")
grep -qx "$TARGET" < <(rustup target list --installed) || missing+=("rustup target $TARGET not installed: rustup target add $TARGET")
docker info >/dev/null 2>&1 || missing+=("docker daemon not running: start OrbStack")
if [ ${#missing[@]} -gt 0 ]; then
    printf 'missing: %s\n' "${missing[@]}"
    exit 2
fi

shasum -a 256 "$crate"/src/*.rs
json=$(mktemp)
trap 'rm -f "$json"' EXIT
"$here/cargo-armv7.sh" test -p blit-linuxfb --no-run --message-format=json-render-diagnostics >"$json" \
    || { echo "armv7 build of the blit-linuxfb tests failed"; exit 1; }
bins=()
while IFS= read -r bin; do bins+=("$bin"); done < <(python3 -c '
import json, sys
crate = sys.argv[2] + "/"
for line in open(sys.argv[1]):
    m = json.loads(line)
    if m.get("reason") == "compiler-artifact" and m["profile"]["test"] and m["executable"] \
            and m["target"]["src_path"].startswith(crate):
        print(m["executable"])
' "$json" "$crate")
[ ${#bins[@]} -gt 0 ] || { echo "the armv7 build printed no test binary of blit-linuxfb"; exit 1; }

rc=0
for bin in "${bins[@]}"; do
    name=$(basename "$bin")
    kind=$(file -b "$bin")
    echo "=== $name: $kind"
    case $kind in *"ARM, EABI5"*) ;; *) echo "armv7 $name: FAILED (not an ARM EABI5 binary)"; rc=1; continue ;; esac
    container="blit-linuxfb-armv7-$$-$name"
    start=$SECONDS
    docker run -d --name "$container" --platform linux/arm/v7 \
        -v "$crate:$crate:ro" -v "$ws/assets/fonts:$ws/assets/fonts:ro" -v "$(dirname "$bin"):$(dirname "$bin"):ro" -w "$crate" \
        -e CARGO_MANIFEST_DIR="$crate" \
        "$IMAGE" sh -c 'uname -m; grep -m1 -ow neon /proc/cpuinfo || { echo "no neon in the container /proc/cpuinfo"; exit 3; }; exec "$0"' "$bin" \
        >/dev/null || { echo "armv7 $name: FAILED (docker run could not start the container)"; rc=1; continue; }
    # An attached docker client outlives timeout's SIGTERM, so the limit is on docker wait of a detached container.
    code=$(timeout -k 10 "$RUN_LIMIT_S" docker wait "$container")
    waited=$?
    secs=$((SECONDS - start))
    docker logs "$container" 2>&1
    docker rm -f "$container" >/dev/null || { echo "armv7 $name: FAILED (could not remove container $container)"; rc=1; }
    case $waited in
        0) if [ "$code" -eq 0 ]; then echo "armv7 $name: ok ($secs s)"; else echo "armv7 $name: FAILED (exit $code after $secs s)"; rc=1; fi ;;
        124 | 137) echo "armv7 $name: FAILED (time limit $RUN_LIMIT_S s)"; rc=1 ;;
        *) echo "armv7 $name: FAILED (docker wait exit $waited)"; rc=1 ;;
    esac
done
exit $rc
