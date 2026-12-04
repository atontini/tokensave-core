#!/bin/sh
# Writes a Cargo manifest that builds engine-bench against one implementation.
# Usage: make-manifest.sh <baseline|core|cli> <implementation-root> <out-dir>
#   baseline: a checkout of the tokensave CLI before the extraction (b498556c)
#   core:     this repository
#   cli:      the tokensave CLI on feature/tokensave-core-integration
# The source is shared; the manifest renames the implementation to `engine`.
set -eu
impl=$1 root=$(cd "$2" && pwd) out=$3
here=$(cd "$(dirname "$0")" && pwd)
case $impl in
  core) package=tokensave-core ;;
  baseline|cli) package=tokensave ;;
  *) echo "unknown implementation: $impl" >&2; exit 2 ;;
esac
mkdir -p "$out"
cat > "$out/Cargo.toml" <<TOML
[package]
name = "engine-bench-$impl"
version = "0.1.0"
edition = "2021"
publish = false

[[bin]]
name = "engine-bench-$impl"
path = "$here/src/main.rs"

[dependencies]
engine = { package = "$package", path = "$root" }
tokio = { version = "1", features = ["full"] }
serde_json = "1"
sha2 = "0.11"
hex = "0.4"

[patch.crates-io]
libsql = { path = "$root/vendor/libsql" }

# Same release profile as the tokensave binary.
[profile.release]
lto = true
codegen-units = 1
TOML
cp "$root/Cargo.lock" "$out/Cargo.lock"
cp "$root/rust-toolchain.toml" "$out/rust-toolchain.toml"
