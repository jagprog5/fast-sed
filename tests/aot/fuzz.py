#!/usr/bin/env python3
"""Random differential testing: generate sed scripts from a grammar, run them
with GNU sed and with this sed on the same input, compare everything.

    python3 -I tests/fuzz.py [count] [seed]
"""
import os, random, shutil, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
OURS = os.path.abspath(os.path.join(HERE, "..", "..", "target", "release", "sed"))
GNU = "/usr/bin/sed"
ENV = {"PATH": "/usr/bin:/bin", "LC_ALL": "C.UTF-8"}
# the unified sed's backend switch, for testing compiled code (src/exec/compiled.rs)
# what selects and checks compiled code (e.g. a sanitizing CC) is passed on
for k in ("SED_AOT", "CC", "LD_PRELOAD", "ASAN_OPTIONS", "UBSAN_OPTIONS"):
    if k in os.environ:
        ENV[k] = os.environ[k]

INPUTS = [
    b"".join(b"line %d\n" % i for i in range(1, 16)),
    b"hello world\nfoo bar baz\nThe Quick Brown Fox\n  indented\ttab\n\nlast line",
    b"aaa\nabab\nbaaac\n\n\nxyz\nAbC\n",
    "café naïve\nÉcole\n".encode(),
]

R = random.Random()


def rx():
    atoms = ["a", "b", "o", "l", "x", ".", "[a-c]", "[^ ]", "\\(a\\)", "\\(l*\\)", "^", "$", "a*", "o\\+",
             "\\w", "\\s", "[[:upper:]]", "\\b", "e\\?", "\\n", "1", "[0-9]", "\\(.\\)\\1", "\\|"]
    s = "".join(R.choice(atoms) for _ in range(R.randint(0, 3)))
    if s.startswith("\\|") or s.endswith("\\|"):
        s = s.replace("\\|", "")
    return s


def repl(ngroups):
    parts = ["X", "&", "-", "\\n", "\\U", "\\L", "\\u", "\\l", "\\E", "<", ">", "\\t", "\\&", ""]
    if ngroups:
        parts += ["\\1"] * 2
    return "".join(R.choice(parts) for _ in range(R.randint(0, 4)))


def addr():
    c = R.random()
    if c < 0.3:
        return ""
    if c < 0.45:
        return str(R.randint(0, 6) or 1)
    if c < 0.55:
        return "$"
    if c < 0.7:
        return "/%s/%s" % (rx() or "a", R.choice(["", "", "I"]))
    if c < 0.78:
        return "%d~%d" % (R.randint(0, 3), R.randint(0, 3))
    a1 = R.choice([str(R.randint(1, 6)), "/%s/" % (rx() or "o"), "0"])
    a2 = R.choice([str(R.randint(1, 8)), "$", "/%s/" % (rx() or "e"), "+%d" % R.randint(0, 3), "~%d" % R.randint(0, 4)])
    if a1 == "0" and not a2.startswith("/"):
        a1 = "1"
    return a1 + "," + a2


def cmd(depth=0):
    c = R.random()
    simple = ["p", "d", "D", "n", "N", "g", "G", "h", "H", "x", "z", "=", "l", "P", "F"]
    if c < 0.35:
        r = rx()
        groups = r.count("\\(")
        flags = "".join(R.choice(["", "g", "p", "2", "I", "M"]) for _ in range(R.randint(0, 2)))
        # no repeated flags (those are errors, covered elsewhere)
        seen = []
        for f in flags:
            if f not in seen and not (f.isdigit() and any(x.isdigit() for x in seen)):
                seen.append(f)
        return "s/%s/%s/%s" % (r, repl(groups), "".join(seen))
    if c < 0.65:
        return R.choice(simple)
    if c < 0.7:
        return "y/abo/ABO/"
    if c < 0.75:
        return R.choice(["a foo", "i bar", "c baz"])
    if c < 0.8 and depth < 2:
        return "{" + ";".join(cmd(depth + 1) for _ in range(R.randint(1, 3))) + "}"
    if c < 0.83:
        return R.choice(["q", "Q", "q3"])
    if c < 0.86:
        return R.choice(["w out", "W out", "r f2", "R f2", "R out", "s/o/O/w out"])
    if c < 0.9:
        return R.choice(["bend", "tend", "Tend"])
    return R.choice(simple)


def script():
    cmds = []
    for _ in range(R.randint(1, 4)):
        a = addr()
        bang = "!" if a and R.random() < 0.2 else ""
        cmds.append(a + bang + cmd())
    s = ""
    for c in cmds:
        # a/i/c text runs to the end of the line
        s += c + ("\n" if c.endswith(("foo", "bar", "baz", "out", "f2")) else ";")
    if "end" in s:
        s += "\n:end"
    return s


def run(sed, args, data, files):
    d = tempfile.mkdtemp(prefix="sedfuzz")
    try:
        for name, content in files.items():
            with open(os.path.join(d, name), "wb") as f:
                f.write(content)
        try:
            p = subprocess.run([sed] + args, input=data, cwd=d, capture_output=True, timeout=10,
                               env=ENV)
        except subprocess.TimeoutExpired:
            return None
        err = p.stderr.replace(sed.encode(), b"sed")
        left = {}
        for name in sorted(os.listdir(d)):
            with open(os.path.join(d, name), "rb") as f:
                left[name] = f.read()
        return p.stdout, err, p.returncode, left
    finally:
        shutil.rmtree(d, ignore_errors=True)


def main():
    n = int(sys.argv[1]) if len(sys.argv) > 1 else 300
    seed = int(sys.argv[2]) if len(sys.argv) > 2 else 1
    R.seed(seed)
    fails = 0
    for i in range(n):
        s = script()
        opts = R.choice([[], [], ["-n"], ["-E"] if "\\(" not in s else [], ["-s"], ["-z"], ["-i"], ["-s", "-n"]])
        data = R.choice(INPUTS)
        files = {"f1": R.choice(INPUTS), "f2": R.choice(INPUTS)}
        operands = R.choice([[], ["f1"], ["f1", "f2"], ["f2", "-", "f1"]])
        if "-i" in opts and not operands:
            operands = ["f1"]
        args = opts + [s] + operands
        g = run(GNU, args, data, files)
        o = run(OURS, args, data, files)
        if g is None:
            continue
        if g != o:
            fails += 1
            print("FAIL %r\n  gnu:  %r\n  ours: %r" % (args, g, o))
    print("%d/%d random scripts match GNU sed" % (n - fails, n))
    sys.exit(1 if fails else 0)


main()
