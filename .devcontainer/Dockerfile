# ci:     the tools and libraries that a build and test of the workspace needs
# runner: ci with the job script of the test machine; holds no login
# dev:    ci with the tools for work inside the container; no window can open in it

FROM ubuntu:26.04 AS ci
# The library list is that of .github/workflows/devex-gates.yml.
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      ca-certificates curl gdb git jq just python3 rustup util-linux \
      build-essential cmake pkg-config \
      libfontconfig1-dev libwayland-dev libxkbcommon-dev \
      libxcb1-dev libx11-dev libasound2-dev libudev-dev libssl-dev \
      libdrm-dev libgbm-dev libegl1-mesa-dev libpipewire-0.3-dev libclang-dev \
 && rm -rf /var/lib/apt/lists/*
ARG NEXTEST_VERSION=0.9.154
RUN case "$(uname -m)" in x86_64) os=linux ;; aarch64) os=linux-arm ;; *) exit 1 ;; esac \
 && curl -fsSL "https://get.nexte.st/$NEXTEST_VERSION/$os" -o /tmp/nextest.tar.gz \
 && tar xzf /tmp/nextest.tar.gz -C /usr/local/bin \
 && rm /tmp/nextest.tar.gz

FROM ci AS runner
RUN useradd --uid 1001 --create-home runner \
 && install -d -o runner -g runner /work
COPY --chmod=755 <<'JOB' /usr/local/bin/job
#!/bin/bash
# job <name> <commit> <command...>: runs the command on that public commit; log and exit code in /work/jobs/<name>.
set -uo pipefail
name=$1 commit=$2; shift 2
dir=/work/jobs/$name src=/work/holon
run() {
  set -e
  flock -n 9 || { echo "another job is running"; exit 75; }
  free=$(df --output=avail -BG /work | tail -1 | tr -dc 0-9)
  if [ "$free" -lt 60 ]; then
    echo "CLEAN: $free GB free, the build folder of earlier commits goes"
    rm -rf "$src/target"
  fi
  git init -q "$src"; cd "$src"
  git fetch -q --depth 1 https://github.com/holon-space/holon.git "$commit"
  git checkout -q --force FETCH_HEAD
  git clean -fdq
  echo "TREE: $(git rev-parse HEAD)"
  echo "COMMAND: $*"
  "$@"
}
( run "$@" ) >"$dir/log" 2>&1 9>/work/lock
rc=$?
echo "EXIT $rc" >>"$dir/log"
echo "$rc" >"$dir/rc"
JOB
USER runner
ENV HOME=/work/home CARGO_HOME=/work/cargo RUSTUP_HOME=/work/rustup PATH=/work/cargo/bin:/usr/local/bin:/usr/bin:/bin
WORKDIR /work

FROM ci AS dev
ARG USERNAME=vscode
RUN apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends \
      fd-find nodejs npm ripgrep sudo unzip xz-utils \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home --shell /bin/bash "$USERNAME" \
 && echo "$USERNAME ALL=(ALL) NOPASSWD:ALL" > "/etc/sudoers.d/$USERNAME"
# No jj: .jj and .git are masked in the container (devcontainer.json), version
# control happens on the host.
USER ${USERNAME}
ENV NPM_CONFIG_PREFIX=/home/${USERNAME}/.npm-global
ENV PATH=/home/${USERNAME}/.cargo/bin:/home/${USERNAME}/.npm-global/bin:${PATH}
COPY --chown=${USERNAME}:${USERNAME} rust-toolchain.toml /tmp/toolchain/
RUN cd /tmp/toolchain \
 && rustup show \
 && rustup component add rust-src rust-analyzer clippy rustfmt \
 && mkdir -p "$HOME/.cargo" "$HOME/.claude" "$NPM_CONFIG_PREFIX" \
 && npm install -g @anthropic-ai/claude-code
