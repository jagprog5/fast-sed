#!/usr/bin/env python3
"""Random differential fuzzing of the required-literal pre-filters (src/must.rs)
against GNU sed: patterns made of words, alternatives, groups, quantifiers and
brackets, used as `s` commands (the skip-ahead path, for s-only scripts) and as
addresses (the line-by-line pre-filter, and compiled code under SED_AOT=at:1),
on inputs long enough for the skip-ahead to work.

Usage: tests/plain/litfuzz.py [iterations] [seed] [sed]  (SED_AOT is passed on)"""
import os
import random
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
OURS = os.path.join(HERE, "..", "..", "target", "release", "sed")
GNU = shutil.which("sed")
WORDS = ["fox", "dog", "the", "cat", "a", "ab", "ba", "fo", "ox", "x", "é", "日本", "do", "g"]
OTHER = [".", "[a-z]", "[^ ]", "[[:digit:]]", "\\w", "^", "$", "\\b", " "]


def gen(ere, depth):
    """A random pattern: a concatenation of atoms, maybe with alternatives."""
    o, c, bar = ("(", ")", "|") if ere else ("\\(", "\\)", "\\|")
    parts = []
    for _ in range(random.randint(1, 4)):
        r = random.random()
        if r < 0.25 and depth < 2:
            atom = o + gen(ere, depth + 1) + c
        elif r < 0.75:
            atom = random.choice(WORDS)
        else:
            atom = random.choice(OTHER)
        if atom not in ("^", "$", "\\b") and random.random() < 0.3:
            q = ["*", "+", "?", "{2}", "{1,2}", "{0,1}"] if ere else ["*", "\\+", "\\?", "\\{2\\}", "\\{1,2\\}"]
            atom += random.choice(q)
        parts.append(atom)
    s = "".join(parts)
    while random.random() < 0.35 and depth < 2:
        s += bar + gen(ere, depth + 1)
    return s


def line():
    n = random.randint(0, 8)
    return " ".join(random.choice(WORDS + ["xyz", "12", "dogs", "foxes"]) for _ in range(n))


def run(prog, args, data, env):
    try:
        p = subprocess.run([prog] + args, input=data, capture_output=True, timeout=10, env=env)
    except subprocess.TimeoutExpired:
        return None
    return p.returncode, p.stdout, p.stderr.replace(prog.encode(), b"sed")


def main():
    iters = int(sys.argv[1]) if len(sys.argv) > 1 else 1000
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else 1
    ours = os.path.abspath(sys.argv[3] if len(sys.argv) > 3 else OURS)
    random.seed(seed)
    base = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": "C.UTF-8"}
    fails = 0
    done = 0
    for it in range(iters):
        ere = random.random() < 0.5
        pat = gen(ere, 0)
        if "/" in pat:
            continue
        kind = random.choice(["s", "s2", "addr", "addr-n"])
        if kind == "s":
            script = f"s/{pat}/<&>/{random.choice(['', 'g', '2'])}"
        elif kind == "s2":
            script = f"s/{pat}/<&>/g;s/{gen(ere, 1)}/[&]/"
        elif kind == "addr":
            script = f"/{pat}/s/^/>/;3,5y/abc/ABC/"
        else:
            script = f"/{pat}/p"
        args = (["-E"] if ere else []) + (["-n"] if kind == "addr-n" else [])
        if random.random() < 0.15:
            args.append("--posix")
        args.append(script)
        # long enough (and with long enough runs of non-matching lines) for
        # the skip-ahead's block search
        lines = [line() for _ in range(random.randint(1, 300))]
        data = ("\n".join(lines) + ("\n" if random.random() < 0.9 else "")).encode()
        g = run(GNU, args, data, base)
        if g is None:
            continue
        env = dict(base)
        for k in ("SED_AOT", "CC", "LD_PRELOAD", "ASAN_OPTIONS", "UBSAN_OPTIONS"):
            if k in os.environ:
                env[k] = os.environ[k]
        o = run(ours, args, data, env)
        done += 1
        if o != g:
            fails += 1
            if fails <= 10:
                print(f"MISMATCH (iteration {it}): {args!r}")
                print(f"  gnu:  {g[0]} {g[1][:200]!r} {g[2][:200]!r}")
                print(f"  ours: {o and o[0]} {o and o[1][:200]!r} {o and o[2][:200]!r}")
    print(f"literal fuzz: {done - fails}/{done} matched (seed {seed})")
    sys.exit(1 if fails else 0)


if __name__ == "__main__":
    main()
