#!/bin/sh
# Builds sed and bundles libtcc next to it, so it can always compile scripts
# to native code, even on a machine with no C compiler.
#
#   ./build.sh        -> dist/sed and dist/tcc/
#
# Adapted from lib/c_aot_compile/c/examples/bundled-tcc/build.sh (the
# library's recipe for bundling libtcc). Needs: cargo, git, make, a C
# compiler, and network access to fetch tcc's source. The finished dist/
# needs none of them: copy it as it is, anywhere; sed finds tcc/ next to
# itself. Linux only (the libtcc it builds is a .so).
set -eu

# tcc at a pinned commit: mob@772dc70d (2026-11-26), the first whose libraries
# glibc 2.41+ loads (see the library's docs). Override with TCC_COMMIT.
TCC_URL=https://repo.or.cz/tinycc.git
TCC_COMMIT=${TCC_COMMIT:-772dc70df00f53461c526dddca42b63d1b7148c7}

here=$(cd "$(dirname "$0")" && pwd)
src="$here/build/tinycc"
dist="$here/dist"

# 1. sed itself
cargo build --release --manifest-path "$here/Cargo.toml"

# 2. tcc's source, at exactly that commit (the server hands out a commit by
#    hash only while it is a branch tip, so fetch branches and tags whole)
if [ ! -d "$src/.git" ]; then
  mkdir -p "$src"
  git -C "$src" init -q
  git -C "$src" remote add origin "$TCC_URL"
fi
if ! git -C "$src" rev-parse -q --verify "$TCC_COMMIT^{commit}" > /dev/null; then
  git -C "$src" fetch -q --tags origin '+refs/heads/*:refs/remotes/origin/*'
fi
commit=$(git -C "$src" rev-parse -q --verify "$TCC_COMMIT^{commit}" ||
  git -C "$src" rev-parse -q --verify "origin/$TCC_COMMIT^{commit}") || {
  echo "tcc: $TCC_COMMIT is not in $TCC_URL" >&2
  exit 1
}
git -C "$src" checkout -q -f --detach "$commit"
git -C "$src" clean -fdxq

# 3. libtcc as a shared object, plus its runtime archive
(cd "$src" && ./configure --disable-static > /dev/null && make -j"$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2)" > /dev/null)

# 4. the folder to ship: sed, and tcc/ with what libtcc needs beside it
rm -rf "$dist"
mkdir -p "$dist/tcc"
cp "$here/target/release/sed" "$dist/sed"
cp "$src/libtcc.so" "$src/libtcc1.a" "$dist/tcc/"
cp -R "$src/include" "$dist/tcc/include"
cp "$src/COPYING" "$dist/tcc/COPYING"
cat > "$dist/tcc/SOURCE.txt" <<TXT
libtcc (TinyCC) is licensed under the GNU LGPL 2.1, see COPYING.
Source: $TCC_URL
Commit: $commit
It is loaded at run time, never linked: replace libtcc.so with your own
build of tcc to change it.
TXT

echo "built $dist:"
ls -la "$dist" "$dist/tcc"
