#!/bin/sh
# Builds Skein with nothing but a C compiler. The compiler is written in Skein, so a copy of it in C starts things off:
#   ./build.sh            makes ./skein
#   ./build.sh install    also puts it into ~/.local/bin, or into $PREFIX/bin
#   ./build.sh boot       writes that copy in C again, from ./skein
set -e
cd "$(dirname "$0")"
say() { echo "$@" >&2; }
if [ "$1" = boot ]; then
  ./skein c compiler/main.skein | gzip -9n > boot/skein.c.gz.new
  mv boot/skein.c.gz.new boot/skein.c.gz
  say "wrote boot/skein.c.gz"
  exit 0
fi
[ "$(uname -s) $(uname -m)" = "Linux x86_64" ] || { say "Skein needs Linux on x86-64. On Windows, use WSL2: see WINDOWS.md"; exit 1; }
cc=${CC:-cc}
command -v "$cc" > /dev/null || { say "Skein needs a C compiler: gcc 11 or later (on Debian and Ubuntu: sudo apt install gcc libc6-dev)"; exit 1; }
t=$(mktemp -d)
trap 'rm -rf "$t"' EXIT
say "1/2 the copy in C..."
gunzip -c boot/skein.c.gz > "$t/skein.c"
"$cc" -std=gnu11 -Og -w -fwrapv -fno-math-errno -fno-trapping-math -ffp-contract=off -ffixed-r15 -pthread "$t/skein.c" compiler/os.c -lm -o "$t/skein0"
say "2/2 the compiler, with that..."
SKEIN_CACHE=off "$t/skein0" build compiler/main.skein -o "$t/skein1"
mv "$t/skein1" skein
if [ "$1" = install ]; then
  to=${PREFIX:-$HOME/.local}/bin
  mkdir -p "$to"
  cp skein "$to/skein.new" && mv "$to/skein.new" "$to/skein"
  say "installed $to/skein"
fi
./skein version
