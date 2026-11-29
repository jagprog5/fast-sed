#!/usr/bin/env python3
"""Random differential fuzzing of the regex engine against GNU sed.
Usage: tests/fuzz.py [iterations] [seed]"""
import os
import random
import shutil
import subprocess
import sys

HERE = os.path.dirname(os.path.abspath(__file__))
OURS = os.path.join(HERE, "..", "..", "target", "release", "sed")
GNU = shutil.which("sed")

ERE_ATOMS = ["a", "b", "c", ".", "[ab]", "[^a]", "x", "\\w", "\\b", "^", "$", "\\<", "\\>", "é", "[é日]", "\\W"]
BRE_ATOMS = ["a", "b", "c", ".", "[ab]", "[^a]", "x", "\\w", "^", "$", "\\b", "é", "[^é]", "\\B"]


def gen_ere(depth, ngroups):
    parts = []
    for _ in range(random.randint(1, 4)):
        r = random.random()
        if r < 0.2 and depth < 3:
            inner, ngroups = gen_ere(depth + 1, ngroups + 1)
            atom = "(" + inner + ")"
        elif r < 0.25 and ngroups > 0:
            atom = "\\" + str(random.randint(1, ngroups))
        else:
            atom = random.choice(ERE_ATOMS)
        if atom not in ("^", "$", "\\b", "\\<", "\\>") and random.random() < 0.4:
            atom += random.choice(["*", "+", "?", "{1,2}", "{2}", "{0,1}"])
        parts.append(atom)
    s = "".join(parts)
    if random.random() < 0.2 and depth < 3:
        other, ngroups = gen_ere(depth + 1, ngroups)
        s = s + "|" + other
    return s, ngroups


def gen_bre(depth, ngroups):
    parts = []
    for _ in range(random.randint(1, 4)):
        r = random.random()
        if r < 0.2 and depth < 3:
            inner, ngroups = gen_bre(depth + 1, ngroups + 1)
            atom = "\\(" + inner + "\\)"
        elif r < 0.25 and ngroups > 0:
            atom = "\\" + str(random.randint(1, ngroups))
        else:
            atom = random.choice(BRE_ATOMS)
        if atom not in ("^", "$", "\\b") and random.random() < 0.4:
            atom += random.choice(["*", "\\+", "\\?", "\\{1,2\\}", "\\{2\\}"])
        parts.append(atom)
    s = "".join(parts)
    if random.random() < 0.2 and depth < 3:
        other, ngroups = gen_bre(depth + 1, ngroups)
        s = s + "\\|" + other
    return s, ngroups


def run(prog, args, data):
    try:
        p = subprocess.run([prog] + args, input=data, capture_output=True, timeout=10)
    except subprocess.TimeoutExpired:
        return None
    return p.returncode, p.stdout


def main():
    iters = int(sys.argv[1]) if len(sys.argv) > 1 else 2000
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else 1
    random.seed(seed)
    fails = 0
    for it in range(iters):
        ere = random.random() < 0.5
        pat, ng = gen_ere(0, 0) if ere else gen_bre(0, 0)
        if "/" in pat:
            continue
        refs = "".join(f"\\{k}" for k in range(1, min(ng, 9) + 1))
        flags = random.choice(["g", "", "2", "gI"])
        script = f"s/{pat}/[&|{refs}]/{flags}"
        lines = []
        for _ in range(4):
            lines.append("".join(random.choice(["a", "b", "c", "x", " ", "é", "日"]) for _ in range(random.randint(0, 9))))
        data = ("\n".join(lines) + "\n").encode()
        args = (["-E"] if ere else []) + [script]
        g = run(GNU, args, data)
        if g is None:
            # glibc's backtracking blew up; not a meaningful comparison
            continue
        o = run(os.path.abspath(OURS), args, data)
        if o is None:
            o = (-999, b"TIMEOUT")
        if g[0] != o[0] or (g[0] == 0 and g[1] != o[1]):
            fails += 1
            if fails <= 25:
                print(f"FAIL: {args!r} input={data!r}")
                print(f"  gnu:  {g!r}")
                print(f"  ours: {o!r}")
    print(f"{iters - fails}/{iters} fuzz cases agree")
    return 1 if fails else 0


if __name__ == "__main__":
    sys.exit(main())
