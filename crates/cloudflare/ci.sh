#!/usr/bin/env bash
# Build and deploy from Cloudflare's Workers Builds (Cloudflare builds each push itself; setup in README.md).
# Its build image has Node and npm but no Rust, so this installs the toolchain from rust-toolchain.toml, builds the
# assets and worker-build with the Makefile, then runs wrangler with the arguments given:
#   ./ci.sh deploy --env qa         (QA's deploy command; root directory crates/cloudflare)
#   ./ci.sh deploy                  (production's; refused until wrangler.toml sets routes)
#   ./ci.sh deploy --env qa --dry-run   (a local trial: builds everything, uploads nothing)
set -euo pipefail
cd "$(dirname "$0")/../.."
WRANGLER_VERSION=4.148.0

# Production serves only its custom domain (wrangler.toml `routes`): refuse until one is set, like the Makefile's
# cloudflare-deploy. Checked first so a misconfigured build fails before the long build.
if [[ "${1:-}" == deploy && " $* " != *" --env"* && " $* " != *" -e "* ]] \
  && ! grep -q '^routes' crates/cloudflare/wrangler.toml; then
  echo "Set production's domain (routes) in crates/cloudflare/wrangler.toml first; for QA use ./ci.sh deploy --env qa" >&2
  exit 1
fi

# rustup-init, pinned by version and checksum (rather than piping sh.rustup.rs into a shell). To update: the version
# from https://static.rust-lang.org/rustup/release-stable.toml, each sha256 from the binary itself.
RUSTUP_VERSION=1.29.3
if ! command -v cargo >/dev/null; then
  case "$(uname -m)" in
    x86_64) target=x86_64-unknown-linux-gnu sum=b1c8cb14e30889e7e2999e6b69e62d9e9b9ffc0f4df8180564d306d9680e6c55 ;;
    aarch64 | arm64) target=aarch64-unknown-linux-gnu sum=9f608c142e0e38a78957d0661ba1dfaf0b6fb37184cfaa4b9a0aa57af6184282 ;;
    *) echo "no pinned rustup-init for $(uname -m)" >&2 && exit 1 ;;
  esac
  # rustup-init is a multi-call binary that checks argv[0]: it must be named `rustup-init` (not `tmp.XXXXXX`).
  dir=$(mktemp -d)
  init="$dir/rustup-init"
  curl --proto '=https' --tlsv1.2 -sSfo "$init" "https://static.rust-lang.org/rustup/archive/$RUSTUP_VERSION/$target/rustup-init"
  echo "$sum  $init" | sha256sum -c - >/dev/null || { echo "rustup-init checksum mismatch" >&2; rm -rf "$dir"; exit 1; }
  chmod +x "$init"
  "$init" -y --profile minimal --default-toolchain none
  rm -rf "$dir"
  # shellcheck disable=SC1091
  . "${CARGO_HOME:-$HOME/.cargo}/env"
fi
rustup toolchain install # the toolchain, components and wasm target named in rust-toolchain.toml
make cloudflare-assets build/tools/bin/worker-build
cd crates/cloudflare
wrangler() { PATH="$PWD/../../build/tools/bin:$PATH" npx --yes "wrangler@$WRANGLER_VERSION" "$@"; }
# A real deploy first brings the accounts database's schema up to date (migrations/), in the same environment.
if [[ "${1:-}" == deploy && " $* " != *" --dry-run "* ]]; then
  env_args=()
  for ((i = 2; i <= $#; i++)); do
    if [[ "${!i}" == --env || "${!i}" == -e ]]; then
      j=$((i + 1))
      env_args=(--env "${!j}")
    fi
  done
  wrangler d1 migrations apply ACCOUNTS --remote ${env_args[@]+"${env_args[@]}"}
fi
wrangler "$@"
