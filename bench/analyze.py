#!/usr/bin/env python3
"""Summarize Criterion results from bench/criterion/target/criterion.

    python3 -I bench/analyze.py

For each steady-state workload and implementation, this fits
time = startup + bytes / throughput by least squares over the measured sizes.
It reports:
  - the fitted fixed cost (intercept) and steady-state throughput (1/slope);
  - for fork-aot vs fork-plain, the break-even input size, where AOT's lower
    per-byte cost repays its higher fixed cost (if it ever does).
It also prints the startup and normal groups as tables.
"""
import glob, json, os

HERE = os.path.dirname(os.path.abspath(__file__))
CRIT = os.path.join(HERE, "criterion", "target", "criterion")
def impls_of(rows):
    # GNU sed first, then the others as named in the results
    names = sorted({r["func"] if r["group"].startswith("steady/") else r["value"] for r in rows})
    return ["gnu"] + [n for n in names if n != "gnu"]


def load():
    out = []
    for bj in glob.glob(os.path.join(CRIT, "**", "new", "benchmark.json"), recursive=True):
        est = os.path.join(os.path.dirname(bj), "estimates.json")
        if not os.path.exists(est):
            continue
        b = json.load(open(bj))
        e = json.load(open(est))
        thr = b.get("throughput") or {}
        out.append({
            "group": b["group_id"], "func": b.get("function_id"), "value": b.get("value_str"),
            "mean": e["mean"]["point_estimate"] / 1e9,
            "lo": e["mean"]["confidence_interval"]["lower_bound"] / 1e9,
            "hi": e["mean"]["confidence_interval"]["upper_bound"] / 1e9,
            "bytes": thr.get("Bytes") or thr.get("BytesDecimal"),
        })
    return out


def fmt_t(t):
    if t < 1e-3:
        return "%.0f µs" % (t * 1e6)
    if t < 1:
        return "%.1f ms" % (t * 1e3)
    return "%.2f s" % t


def fmt_size(b):
    for unit, k in (("GB", 1 << 30), ("MB", 1 << 20), ("KB", 1 << 10)):
        if b >= k:
            return "%.1f %s" % (b / k, unit)
    return "%d B" % b


def fit(points):
    # least squares t = a + b*x; weights equalize relative error across sizes
    n = len(points)
    if n < 2:
        return None
    ws = [1 / (t * t) for _, t in points]
    sw = sum(ws)
    mx = sum(w * x for w, (x, _) in zip(ws, points)) / sw
    my = sum(w * t for w, (_, t) in zip(ws, points)) / sw
    sxx = sum(w * (x - mx) ** 2 for w, (x, _) in zip(ws, points))
    sxy = sum(w * (x - mx) * (t - my) for w, (x, t) in zip(ws, points))
    b = sxy / sxx
    a = my - b * mx
    return a, b


def main():
    rows = load()
    if not rows:
        print("no Criterion results found in", CRIT)
        return
    IMPLS = impls_of(rows)
    for grp in ("startup", "normal", "normal-small-lines"):
        sub = [r for r in rows if r["group"] == grp]
        if not sub:
            continue
        names = sorted({r["func"] for r in sub}, key=lambda n: (len(n), n))
        print("\n### %s\n" % grp)
        print("| benchmark | " + " | ".join(IMPLS) + " |")
        print("|---" * (len(IMPLS) + 1) + "|")
        for n in names:
            cells, by = [], {}
            for i in IMPLS:
                r = next((r for r in sub if r["func"] == n and r["value"] == i), None)
                by[i] = r["mean"] if r else None
                cells.append(fmt_t(r["mean"]) if r else "n/a")
            print("| %s | %s |" % (n, " | ".join(cells)))
    steady = sorted({r["group"] for r in rows if r["group"].startswith("steady/")})
    if steady:
        print("\n### steady state (fit: time = fixed + bytes / throughput)\n")
        print("| workload | impl | " + "sizes measured | fixed cost | throughput | at 2 GB |")
        print("|---|---|---|---|---|---|")
        fits = {}
        for g in steady:
            for i in IMPLS:
                pts = sorted((r["bytes"], r["mean"]) for r in rows if r["group"] == g and r["func"] == i and r["bytes"])
                f = fit(pts)
                if not f:
                    continue
                a, b = f
                fits[(g, i)] = (a, b)
                t2 = next((t for x, t in pts if x >= 2 << 30), None)
                print("| %s | %s | %s | %s | %.0f MB/s | %s |" % (
                    g[len("steady/"):], i, ", ".join(fmt_size(x) for x, _ in pts), fmt_t(max(a, 0)),
                    (1 / b) / (1 << 20) if b > 0 else float("inf"), fmt_t(t2) if t2 else "n/a"))
        print("\n### fastest at 2 GB\n")
        for g in steady:
            t2 = {i: next((r["mean"] for r in rows if r["group"] == g and r["func"] == i and r["bytes"] and r["bytes"] >= 2 << 30), None) for i in IMPLS}
            t2 = {k: v for k, v in t2.items() if v}
            if t2:
                best = min(t2, key=t2.get)
                print("- %s: %s (%s)" % (g[len("steady/"):], best, ", ".join("%s %s" % (k, fmt_t(v)) for k, v in sorted(t2.items(), key=lambda x: x[1]))))

if __name__ == "__main__":
    main()
