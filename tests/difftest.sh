#!/usr/bin/env bash
# Differential test: run every case in cases.txt against GNU sed and our sed,
# comparing stdout, stderr, exit status and any files the case leaves behind.
# Usage: tests/difftest.sh <sed-binary> [cases-file]   (default cases: cases.txt)
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
OURS=${1:?usage: difftest.sh <sed-binary> [cases-file]}
CASES=${2:-$HERE/cases.txt}
GNU=${GNU_SED:-/usr/bin/sed}
OURS=$(realpath "$OURS")
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
pass=0; fail=0
setup() {
  rm -rf "$1"; mkdir -p "$1"; cd "$1"
  printf 'one\ntwo\nthree\nfour\nfive\n' > f5
  printf 'a\nb\n' > ab
  printf 'c\nd\n' > cd
  printf 'x' > nonl
  : > empty
  printf 'hello world\nfoo bar baz\n\nHELLO World\nlast line\n' > text
  printf 'r1\nr2\nr3\n' > rf
}
while IFS= read -r line || [ -n "$line" ]; do
  case "$line" in ''|'#'*) continue;; esac
  for impl in gnu ours; do
    if [ $impl = gnu ]; then S=$GNU; else S=$OURS; fi
    d="$WORK/$impl"; setup "$d"
    SED="$S" timeout 10 bash -c "$line" > "$WORK/$impl.out" 2> "$WORK/$impl.err"
    echo "rc=$?" >> "$WORK/$impl.out"
    # strip the program path from error messages
    sed -i "s|$S|sed|g" "$WORK/$impl.err" "$WORK/$impl.out"
    (cd "$d" && for f in $(ls | sort); do echo "== $f"; od -c "$f" | head -20; done) > "$WORK/$impl.files"
    cd "$WORK"
  done
  if cmp -s gnu.out ours.out && cmp -s gnu.err ours.err && cmp -s gnu.files ours.files; then
    pass=$((pass+1))
  else
    fail=$((fail+1))
    echo "FAIL: $line"
    diff <(cat gnu.out; echo '--stderr--'; cat gnu.err; echo '--files--'; cat gnu.files) \
         <(cat ours.out; echo '--stderr--'; cat ours.err; echo '--files--'; cat ours.files) | head -${DIFFLINES:-12} | sed 's/^/    /'
  fi
done < "$CASES"
echo "passed: $pass  failed: $fail"
[ $fail -eq 0 ]
