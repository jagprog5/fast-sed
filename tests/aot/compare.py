#!/usr/bin/env python3
"""Differential tests: run each case with GNU sed and with this sed, in a fresh
directory holding the same fixture files, and compare stdout, stderr, the exit
status and every file left in the directory.

    python3 -I tests/compare.py [path/to/our/sed] [--gnu /usr/bin/sed] [-k substring]
"""
import os, shlex, shutil, subprocess, sys, tempfile

HERE = os.path.dirname(os.path.abspath(__file__))
CASES = os.path.join(HERE, "cases.txt")

FIXTURES = {
    "g1": b"a\nb\nc\n",
    "g2": b"d\ne\n",
    "nonl": b"x",
    "empty": b"",
    "rf": b"r1\nr2\n",
    "rfnonl": b"r1\nr2",
    "lines": b"".join(b"line %d\n" % i for i in range(1, 21)),
    "words": b"hello world\nfoo bar baz\nThe Quick Brown Fox\n  indented\ttab\n\nlast line\n",
    "utf8": "café naïve über\nÉcole straße\n".encode(),
    "bin": b"a\x00b\x01c\x7f\xff\n\x80\xc3\n",
    "z": b"one\x00two\x00three",
    "script.sed": b"s/a/A/\n/b/{\n  s/b/B/\n  p\n}\n",
    "bad.sed": b"p\ns/a\n",
    "ub.sed": b"p\n{p\n",
    "append.sed": b"1a\\\n  two\\\nthree\n$i\\\nlast\n",
    "trail.sed": b"1a\\\n",
    "hashn.sed": b"#n\n2p\n",
}


def parse_cases(path):
    """Each case is a shell command ($SED is the sed under test). A case
    continues on the next line while a quote is open."""
    cases = []
    cur, start = None, 0
    with open(path, encoding="utf-8") as f:
        for lineno, line in enumerate(f, 1):
            line = line.rstrip("\n")
            if cur is None:
                if not line.strip() or line.lstrip().startswith("##"):
                    continue
                cur, start = line, lineno
            else:
                cur += "\n" + line
            try:
                shlex.split(cur)
            except ValueError:
                continue
            cases.append((start, cur))
            cur = None
    if cur is not None:
        cases.append((start, cur))
    return cases


def run_one(sed, case, env):
    d = tempfile.mkdtemp(prefix="sedcmp")
    bindir = tempfile.mkdtemp(prefix="sedbin")
    os.symlink(sed, os.path.join(bindir, "sed"))
    try:
        for name, data in FIXTURES.items():
            with open(os.path.join(d, name), "wb") as f:
                f.write(data)
        e = dict(env)
        e["PATH"] = bindir + ":" + e["PATH"]
        e["SED"] = "sed"
        try:
            p = subprocess.run(["/bin/sh", "-c", case], cwd=d, env=e, capture_output=True, timeout=10)
        except subprocess.TimeoutExpired:
            return b"TIMEOUT", b"", -1, {}
        files = {}
        for root, _, names in os.walk(d):
            for n in names:
                full = os.path.join(root, n)
                rel = os.path.relpath(full, d)
                try:
                    with open(full, "rb") as f:
                        files[rel] = f.read()
                except OSError as ex:
                    files[rel] = repr(ex).encode()
        return p.stdout, p.stderr, p.returncode, files
    finally:
        shutil.rmtree(d, ignore_errors=True)
        shutil.rmtree(bindir, ignore_errors=True)


def main():
    args = sys.argv[1:]
    gnu = "/usr/bin/sed"
    filt = None
    ours = None
    while args:
        a = args.pop(0)
        if a == "--gnu":
            gnu = args.pop(0)
        elif a == "-k":
            filt = args.pop(0)
        else:
            ours = a
    if ours is None:
        ours = os.path.join(HERE, "..", "..", "target", "release", "sed")
    ours = os.path.abspath(ours)
    env = {"PATH": os.environ.get("PATH", "/usr/bin:/bin"), "LC_ALL": os.environ.get("LC_ALL", "C.UTF-8"), "HOME": "/nonexistent"}
    # the unified sed's backend switch, for testing compiled code (see src/exec/compiled.rs)
    # what selects and checks compiled code (e.g. a sanitizing CC) is passed on
    for k in ("SED_AOT", "CC", "LD_PRELOAD", "ASAN_OPTIONS", "UBSAN_OPTIONS"):
        if k in os.environ:
            env[k] = os.environ[k]
    cases = parse_cases(CASES)
    fails = 0
    n = 0
    for lineno, case in cases:
        if filt and filt not in case:
            continue
        n += 1
        g = run_one(gnu, case, env)
        o = run_one(ours, case, env)
        if g != o:
            fails += 1
            print(f"FAIL cases.txt:{lineno}: {case}")
            for label, a, b in (("stdout", g[0], o[0]), ("stderr", g[1], o[1]), ("status", g[2], o[2])):
                if a != b:
                    print(f"  {label}:\n    gnu:  {a!r}\n    ours: {b!r}")
            if g[3] != o[3]:
                for k in sorted(set(g[3]) | set(o[3])):
                    if g[3].get(k) != o[3].get(k):
                        print(f"  file {k}:\n    gnu:  {g[3].get(k)!r}\n    ours: {o[3].get(k)!r}")
    print(f"{n - fails}/{n} cases match GNU sed")
    sys.exit(1 if fails else 0)


main()
