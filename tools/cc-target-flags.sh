#!/bin/sh
# The C compiler cargo hands to build scripts, with the target's ISA level applied.
#
# Why this exists: `pi-codemode` embeds QuickJS, a C interpreter, and `cc` compiles it for the
# generic x86-64 baseline (SSE2) unless told otherwise. Compiled for `x86-64-v2` - SSE4.2 and
# POPCNT, which every x86-64 CPU since roughly 2009 has - the engine runs a CPU-bound script about
# 20% faster: 454 ms -> 360 ms for the codemode benchmark's `compute` phase, which is pure
# interpreter throughput and nothing else. `-mtune=native` changes nothing measurable, and
# `-march=native` is no faster than v2 on this host, so v2 is the smallest level that pays.
#
# `-O2` measured worse than `-O3` and `-mtune=native` made no difference. `-funroll-loops` was tried
# and removed: it was worth 6% while the benchmark's script was 40% a tight arithmetic loop, but on
# the data work scripts actually do it is 0.6% and it costs 2.6% on the tool round-trip path (larger
# code in the promise and JSON paths), so it was not a good trade.
#
# A crate cannot pass a C flag to a dependency's build script, so `.cargo/config.toml` points `CC`
# here instead. The flag is added only when the target is `x86_64-unknown-linux-gnu`; every other
# target - ARM, wasm, a cross build - gets the compiler unchanged, because the flag is x86-only.
# It applies to every C dependency of the workspace, which on this target is QuickJS and the C parts
# of `ring` and `zstd-sys`; all of them are safe to build for v2, and the resulting binaries require
# an SSE4.2-capable CPU.
#
# Overrides:
#   PI_CC_MARCH=<level>  build for another level, e.g. `x86-64-v3` or `native`
#   PI_CC_MARCH=none     build for the generic baseline (a pre-2009 CPU, or a reproducible binary)
#   PI_CC=<compiler>     use another compiler (a `CC` you set yourself already wins over the config)
#
# Cargo tracks this script's *path*, not its content, so after editing it (or changing the level)
# remove the C crates' artefacts to have them rebuilt: `cargo clean -p rquickjs-sys` (and `-p ring`,
# `-p zstd-sys` if they are built for the same target).
set -u

real=${PI_CC:-cc}
level=${PI_CC_MARCH-x86-64-v2}

case "$level" in
"" | none) exec "$real" "$@" ;;
esac

case "${TARGET:-}" in
x86_64-unknown-linux-gnu) exec "$real" "$@" "-march=$level" ;;
esac

exec "$real" "$@"
