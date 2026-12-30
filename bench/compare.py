#!/usr/bin/env python3
"""Compares Skein with Rust and Go: the best time of several runs, taking turns, and the memory of the same program.
    bench/compare.py [--runs N] [--skein PATH] [names...]
Build the Rust ones once before: cargo build --release --manifest-path bench/rust/Cargo.toml"""
import os, subprocess, sys, tempfile, time
here = os.path.dirname(os.path.abspath(__file__))
args, runs, skein = sys.argv[1:], 5, os.path.join(here, "../skein")
while args and args[0].startswith("--"):
    if args[0] == "--runs": runs = int(args[1])
    elif args[0] == "--skein": skein = args[1]
    args = args[2:]
names = args or sorted(f[:-3] for f in os.listdir(here) if f.endswith(".go"))
def run(exe):
    # The memory is asked from a small program: a child of this one would start with the memory of Python.
    start = time.perf_counter()
    p = subprocess.run(["/usr/bin/time", "-f", "%M %U %S", exe], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    took = time.perf_counter() - start
    kb, user, system = p.stderr.decode().split("\n")[-2].split()
    return took, int(kb) / 1024, float(user) + float(system), p.returncode, p.stdout
print(f"{'':10} {'time in ms':>30} {'memory in MB':>30} {'processor in ms':>30}")
print(f"{'':10} " + " ".join(f"{k:>9}" for k in ["skein", "rust", "go"] * 3))
bad = []
with tempfile.TemporaryDirectory() as t:
    for n in names:
        exes = {"skein": f"{t}/{n}"}
        subprocess.run([skein, "build", f"{here}/{n}.skein", "-o", exes["skein"]], check=True)
        if os.path.exists(f"{here}/rust/target/release/{n}"): exes["rust"] = f"{here}/rust/target/release/{n}"
        if os.path.exists(f"{here}/{n}.go"):
            subprocess.run(["go", "build", "-o", f"{t}/{n}.go", f"{here}/{n}.go"], check=True)
            exes["go"] = f"{t}/{n}.go"
        best, outs = {k: [1e9, 1e9, 1e9] for k in exes}, {}
        for _ in range(runs):
            for k, e in exes.items():
                *got, status, out = run(e)
                if status: sys.exit(f"{n}: {k} failed")
                outs[k] = out
                best[k] = [min(a, b) for a, b in zip(best[k], got)]
        if n != "processes" and len(set(outs.values())) > 1: print(n, "gives different results:", outs)
        cell = lambda k, i, f: f"{best[k][i] * f:9.1f}" if k in best else " " * 9
        print(f"{n:10} " + " ".join(cell(k, i, f) for i, f in ((0, 1000), (1, 1), (2, 1000)) for k in ("skein", "rust", "go")), flush=True)
        for i, what in enumerate(["time", "memory"]):
            for k in best:
                if k != "skein" and best["skein"][i] > best[k][i] * 1.03: bad.append(f"{n}: {what} {best['skein'][i] / best[k][i]:.2f}x of {k}")
print("\nbehind by more than 3%:" if bad else "\nnowhere behind by more than 3%")
print("\n".join(bad))
