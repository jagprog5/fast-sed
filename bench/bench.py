#!/usr/bin/env python3
"""Benchmark GNU sed, fork-plain and fork-aot on the same workloads.

    python3 -I bench/bench.py [--reps N] [--only NAME[,NAME...]] [--quick]

Each workload runs N times per implementation (default 5). The harness
reports the median and minimum wall time. Before timing, it checks that each
implementation's output is byte-identical to GNU sed's. A mismatching
implementation is reported and its time is not counted.

Results are printed as a Markdown table and saved to bench/results.json.
Generated inputs go in bench/data/; they are deterministic and rebuilt when
missing.

Workloads are grouped by what they stress, which is what decides whether AOT
compilation can help:
  fixed    - per-run fixed cost (startup and compile): AOT expected to lose
  regex    - time spent inside glibc's regex engine: no difference expected
  dispatch - time spent running sed commands, not regex: where AOT could win
  compile  - very large scripts: AOT compile cost grows with script size
"""
import hashlib, json, os, statistics, subprocess, sys, time

HERE = os.path.dirname(os.path.abspath(__file__))
ROOT = os.path.dirname(HERE)
DATA = os.path.join(HERE, "data")
IMPLS = {
    "gnu": "/usr/bin/sed",
    "fork-plain": os.path.join(ROOT, "fork-plain", "target", "release", "sed"),
    "fork-aot": os.path.join(ROOT, "fork-aot", "target", "release", "sed"),
}
ENV = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8", "HOME": "/nonexistent"}


def data(name, gen):
    os.makedirs(DATA, exist_ok=True)
    p = os.path.join(DATA, name)
    if not os.path.exists(p):
        with open(p + ".tmp", "wb") as f:
            gen(f)
        os.rename(p + ".tmp", p)
    return p


def gen_text(lines):
    words = b"the quick brown fox jumps over the lazy dog lorem ipsum dolor sit amet".split()

    def g(f):
        x = 12345
        for i in range(1, lines + 1):
            parts = []
            for _ in range(10):
                x = (x * 1103515245 + 12345) & 0x7FFFFFFF
                parts.append(words[x % len(words)])
            f.write(b"%d: %s %d\n" % (i, b" ".join(parts), x % 100000))
    return g


def gen_script(f, n):
    # n commands: a mix of numeric addresses, y, hold ops and cheap s
    for i in range(n):
        k = i % 4
        if k == 0:
            f.write(b"%dp\n" % (i * 7 + 3))
        elif k == 1:
            f.write(b"/^%d:/s/x/y/\n" % i)
        elif k == 2:
            f.write(b"%d,%dy/abc/xyz/\n" % (i, i + 2))
        else:
            f.write(b"$!{x;x}\n")


def workloads(quick):
    big = data("text-1M.txt", gen_text(100_000 if quick else 1_000_000))
    mid = data("text-20k.txt", gen_text(20_000))
    one = data("one-line.txt", lambda f: f.write(b"hello world\n"))
    s1k = data("script-1k.sed", lambda f: gen_script(f, 1_000))
    s10k = data("script-10k.sed", lambda f: gen_script(f, 10_000))
    num_addrs = ";".join("%dp" % (i * 37 + 1) for i in range(300))
    dispatch_chain = ";".join(["x;x"] * 50)
    return [
        # name, group, args, input file
        ("startup: p on one line", "fixed", ["p"], one),
        ("startup: 20-command script", "fixed", ["-e", "s/a/b/;s/c/d/;/x/d;y/ab/ba/;h;G;x;x;" * 2 + "p"], one),
        ("s/fox/cat/", "regex", ["s/fox/cat/"], big),
        ("s/o/0/g", "regex", ["s/o/0/g"], big),
        ("ERE groups swap", "regex", ["-E", r"s/([a-z]+) ([a-z]+)/\2 \1/g"], big),
        ("backreference", "regex", [r"s/\(o\).*\1/X/"], big),
        ("-n /99/p", "regex", ["-n", "/99/p"], big),
        ("-n '$p' (read loop)", "dispatch", ["-n", "$p"], big),
        ("y/abc/xyz/", "dispatch", ["y/abcdefghij/jihgfedcba/"], big),
        ("300 numeric addresses", "dispatch", ["-n", num_addrs], big),
        ("x;x chain x50", "dispatch", ["-n", dispatch_chain + ";$p"], big),
        ("hold: 1h;1!H;$!d;x (slurp)", "dispatch", ["-n", "1h;1!H;${x;p}"], big),
        ("branch loop :a;N;$!ba", "dispatch", ["-n", ":a;N;$!ba;$p"], big),
        ("tac 1!G;h;$!d", "dispatch", ["1!G;h;$!d"], mid),
        ("1k-command script", "compile", ["-f", s1k], mid),
        ("10k-command script", "compile", ["-f", s10k], one),
    ]


def run(binary, args, inp):
    with open(inp, "rb") as f:
        t = time.perf_counter()
        p = subprocess.run([binary] + args, stdin=f, stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=ENV)
        dt = time.perf_counter() - t
    return dt, p.returncode, hashlib.sha256(p.stdout).hexdigest(), p.stderr


def main():
    reps, only, quick = 5, None, False
    a = sys.argv[1:]
    while a:
        x = a.pop(0)
        if x == "--reps":
            reps = int(a.pop(0))
        elif x == "--only":
            only = a.pop(0).split(",")
        elif x == "--quick":
            quick = True
    results = []
    for name, group, args, inp in workloads(quick):
        if only and not any(o in name for o in only):
            continue
        _, grc, ghash, gerr = run(IMPLS["gnu"], args, inp)
        row = {"name": name, "group": group, "times": {}}
        for impl, binary in IMPLS.items():
            if not os.path.exists(binary):
                row["times"][impl] = None
                continue
            _, rc, h, err = run(binary, args, inp)  # warm-up + correctness
            if (rc, h) != (grc, ghash):
                row["times"][impl] = "MISMATCH"
                continue
            ts = [run(binary, args, inp)[0] for _ in range(reps)]
            row["times"][impl] = {"median": statistics.median(ts), "min": min(ts)}
        results.append(row)
        print(name, {k: (v if not isinstance(v, dict) else round(v["median"], 4)) for k, v in row["times"].items()}, flush=True)
    with open(os.path.join(HERE, "results.json"), "w") as f:
        json.dump({"reps": reps, "quick": quick, "results": results}, f, indent=1)

    def cell(v):
        if v is None:
            return "n/a"
        if isinstance(v, str):
            return v
        return "%.3f s" % v["median"]

    def ratio(r):
        p, q = r["times"].get("fork-plain"), r["times"].get("fork-aot")
        if isinstance(p, dict) and isinstance(q, dict):
            return "%.2f×" % (p["median"] / q["median"])
        return "–"

    print("\n| workload | group | GNU sed | fork-plain | fork-aot | plain ÷ aot |")
    print("|---|---|---|---|---|---|")
    for r in results:
        t = r["times"]
        print("| %s | %s | %s | %s | %s | %s |" % (r["name"], r["group"], cell(t.get("gnu")), cell(t.get("fork-plain")), cell(t.get("fork-aot")), ratio(r)))
    print("\nMedian of %d runs. plain ÷ aot above 1 means AOT is faster." % reps)


if __name__ == "__main__":
    main()
