#!/bin/sh
# Best of 5 runs of each benchmark for Skein, Rust and Go, taking turns. Rust with Tokio has to be built once before:
#   cargo build --release --manifest-path bench/rust/Cargo.toml
# `run.sh sort words` runs only those.
cd "$(dirname "$0")" || exit 1
t=$(mktemp -d) || exit 1
trap 'rm -rf "$t"' EXIT
for n in ${@:-processes churn pingpong fib sieve nbody sort words trees text numbers closures objects matrix scan bytes hash points primes}; do
  ../skein build $n.skein -o "$t/$n.skein" || exit 1
  all=skein
  if [ -x rust/target/release/$n ]; then cp rust/target/release/$n "$t/$n.rust"; all="$all rust"; fi
  if [ -f $n.go ]; then go build -o "$t/$n.go" $n.go || exit 1; all="$all go"; fi
  for i in 1 2 3 4 5; do
    for k in $all; do /usr/bin/time -a -o "$t/$n.$k.txt" -f '%e s, %U user, %S system, %M KB' timeout 30 "$t/$n.$k" >> "$t/$n.$k.out"; done
  done
  for k in $all; do echo "$n $k: $(sort -n "$t/$n.$k.txt" | head -1)"; grep -h hops "$t/$n.$k.out" | sort -t' ' -k4n | head -1; done
done
