#!/usr/bin/env bash
# The settings sync of a cmlw release: one static x86_64 Linux binary (musl, linked by the toolchain's own rust-lld),
# named cmlw-settings-sync-v<version>-x86_64-unknown-linux-musl. Called by .ci/release-pack.sh.
set -euo pipefail
: "${CIDR_RELEASE_DIR:?run by cidr release build}"
: "${CIDR_RELEASE_VERSION:?run by cidr release build}"
target=x86_64-unknown-linux-musl
root=$(git rev-parse --show-toplevel)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
git -C "$root" archive HEAD | tar -x -C "$work"
cd "$work"
export CARGO_TARGET_DIR="$work/target"

sysroot=$(rustc --print sysroot)
host=$(rustc -vV | sed -n 's/^host: //p')
cargo_home=${CARGO_HOME:-$HOME/.cargo}
# Build paths end up in panic messages and C objects: map every local prefix to a neutral one, so the binary names no machine.
remap=(--remap-path-prefix="$work=/src" --remap-path-prefix="$sysroot=/rustc")
for src in "$cargo_home"/registry/src/*/; do
  [ -d "$src" ] && remap+=(--remap-path-prefix="${src%/}=/cargo")
done
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER="$sysroot/lib/rustlib/$host/bin/rust-lld"
export CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_RUSTFLAGS="-C linker-flavor=ld.lld -C target-feature=+crt-static -C strip=symbols ${remap[*]}"
# The TLS library compiles C and assembly, for which the build uses the machine's C compiler.
export CC_x86_64_unknown_linux_musl="${CC_x86_64_unknown_linux_musl:-cc}"
export CFLAGS_x86_64_unknown_linux_musl="-ffile-prefix-map=$work=/src -ffile-prefix-map=${cargo_home}=/cargo"
cargo build --locked --release --target "$target"

out="$CIDR_RELEASE_DIR/cmlw-settings-sync-v${CIDR_RELEASE_VERSION}-$target"
install -m 0755 "$CARGO_TARGET_DIR/$target/release/cmlw-settings-sync" "$out"
kind=$(file -b "$out")
grep -q 'static' <<< "$kind" || { echo "the binary is not statically linked: $kind" >&2; exit 1; }
if grep -a -q -E "$work|$cargo_home|$sysroot" "$out"; then echo "a build path is left in the binary" >&2; exit 1; fi
# It must start and do a pass on an empty directory; the API address answers nothing.
run=$(env -i DATA_DIR="$work/none" API_URL=http://127.0.0.1:9 TOKEN_FILE=/dev/null CA_FILE= "$out" --once)
grep -q 'the data directory holds no files' <<< "$run" || { echo "the binary does not do a pass: $run" >&2; exit 1; }
