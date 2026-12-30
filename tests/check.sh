#!/bin/bash
# Runs every example and test with ./skein and compares what they do with the notes in them. Needs only gcc and bash:
#   tests/check.sh [jobs]
# The result is also written to check.txt.
cd "$(dirname "$0")/.." || exit 1
export SKEIN=${SKEIN:-$PWD/skein} SKEIN_CHECK=1 SKEIN_JOBS=1
[ -x "$SKEIN" ] || { echo "build it first: ./build.sh"; exit 1; }
t=$(mktemp -d); trap 'rm -rf "$t"' EXIT
export T=$t SKEIN_CACHE=$t/cache
ulimit -c 0
one() {
  f=$1; o=$T/$(echo "$f" | tr / _)
  notes() { sed -n "s|.*// $1: ||p" "$f"; }
  timeout 60 "$SKEIN" run "$f" > "$o.out" 2> "$o.err" < /dev/null; code=$?
  notes out > "$o.want"; notes error > "$o.error"; notes crash > "$o.crash"
  want=0; [ -s "$o.crash" ] && want=1; [ -s "$o.error" ] && want=2
  why=
  [ $code = $want ] || why="ended with $code, not $want"
  while IFS= read -r l; do grep -qF -- "$l" "$o.err" || why="did not say: $l"; done < <(cat "$o.crash")
  # Only in the message: the line of the program, which is shown below it, has the note too.
  while IFS= read -r l; do grep '^error: ' "$o.err" | grep -qF -- "$l" || why="did not say: $l"; done < "$o.error"
  if [ -s "$o.want" ] || [ "${f#examples}" = "$f" ]; then cmp -s "$o.out" "$o.want" || why="${why:+$why; }other output than expected"; fi
  if [ -n "$why" ]; then echo "FAIL $f: $why"; head -5 "$o.err" | sed 's/^/     /'; else echo "ok   $f"; fi
}
export -f one
{
  echo "$("$SKEIN" version), $(gcc --version | head -1)"
  uname -srm
  grep -m1 'model name' /proc/cpuinfo; echo "$(nproc) processors, $(free -m | awk '/Mem/ {print $2}') MB"
  ls examples/*.skein tests/ok/*.skein tests/crash/*.skein tests/err/*.skein | xargs -P "${1:-$(nproc)}" -I{} bash -c 'one {}' > "$t/all"
  grep -A5 '^FAIL' "$t/all" | grep -v '^ok'
  echo "$(grep -c '^ok' "$t/all") passed, $(grep -c '^FAIL' "$t/all") failed"
} | tee check.txt
! grep -q '^FAIL' "$t/all"
