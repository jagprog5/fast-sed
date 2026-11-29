# fast-sed

GNU sed 4.9, vibecoded reimplementation in Rust.

- **Faster than GNU sed, or tied with it, in every known case.** See [Performance](#performance).
- **Significantly faster on large workloads,** where it compiles the script to native code while running, with
  [c_aot_compile](https://github.com/jagprog5/c_aot_compile).
- **Byte-identical to GNU sed** on every test: stdout, stderr, exit status and files written. That covers about 2,400
  hand-written cases and 12,500 random scripts, run in five execution modes.

## Quick start

```bash
git clone --recurse-submodules https://github.com/jagprog5/fast-sed
cd fast-sed
./build.sh          # builds dist/sed, with libtcc bundled in dist/tcc/
dist/sed 's/hello/world/' file.txt
```

`dist/` can be copied anywhere as it is. `dist/sed` finds `dist/tcc/` next to itself, so it can always compile, even on
a machine with no C compiler. A plain `cargo build --release` also works. Without the bundle, sed uses an installed
libtcc, `tcc` or `cc` when compiling, and interprets if there is none.

`build.sh` needs `cargo`, `git`, `make`, a C compiler and network access, to fetch tcc's source. It runs on Linux,
the only system sed supports: both the interpreter and the compiled code use glibc's regex engine.

## How it works

Every run starts in the **interpreter**, so a short run pays nothing extra. If the script is one that compiled code
speeds up, and the run is going to be long enough to repay compiling, sed moves it to native code in two tiers. All of
this happens without blocking:

1. **libtcc.** sed generates C for the script on the main thread, which takes well under a millisecond. A background
   thread compiles it with **libtcc**, in about 3 ms, while the interpreter carries on.
2. **At the next cycle boundary**, the run switches to the compiled code. The hold space, line number, range states and
   the last regex used are handed over. The compiled code then reads the rest of the input through the interpreter's
   own input and output layer, so files, `-i`, `-s` and `w` files are shared, not duplicated. Each line is copied
   once, from the read buffer straight into the compiled code's pattern space.
3. **An optimizing compiler.** Later, the same C is compiled again with `cc -O2 -march=native`, which takes 60–170 ms,
   and the run switches to that version at a cycle boundary in the same way.

**When to compile.** A compile can't be interrupted: if the input runs out while one is in progress, sed has to wait
for it to finish before it can exit. So sed starts a compile only when it can afford that: the time spent compiling,
plus any wait at exit, must never leave the run slower overall than GNU sed would have been. To judge that, it
measures the interpreter's speed as it goes, in bytes per second:

- **libtcc** starts as soon as the rest of the run is expected to save more than the compile costs, using conservative
  speedups. When the input size is known (regular files), that is after about a millisecond on a run long enough. For
  a pipe, or a script with `q`, the size can't be known, so sed waits until the run has gone on for 32 ms. If the run
  then ends at once, waiting for libtcc adds at most an eighth.
- **The optimizing compiler** starts when the rest of the run is expected to repay it twice over, straight from the
  interpreter if that's already the case. When the size is known, the rest of the run is too. For a pipe, it also
  waits until libtcc's code has saved twice its cost, or the run has gone on for 8 times that cost, so that waiting
  for it at exit can't undo the gain.
- **If the compiled code turns out slower** than the interpreter was, which happens for scripts that do little per
  line, the run moves back to the interpreter for good.

If a compile fails, the run stays where it is. Only one compile runs at a time.

**What gets compiled.** Scripts where the interpreter spends its time dispatching commands: line-number and `$`
addresses, ranges, branches, the hold space, `y`. Scripts made only of `s` commands and regex addresses are bound by
the regex engine, which both engines share, so they stay interpreted. So do runs under `--debug`, whose trace comes
from the interpreter, and `-u`, which is meant for interactive use.

**What compiled code does itself.** Addresses and ranges, branching, the buffer commands (`x h H g G z d D p P n N q
Q`), plain `s`, and ASCII `y`. Everything with subtle behaviour calls back into the interpreter's own code, so it
behaves the same by construction: input and output, the append queue, `a i c r R w W e F l =`, `s` with case
conversion, and other `y`.

Testing knobs: `SED_AOT=off` never compiles. `SED_AOT=at:N` compiles synchronously and switches before line N+1.
`SED_AOT=at:N:M` also moves to the optimizing tier after M lines. `SED_AOT=at:N:bM` moves back to the interpreter
after M lines instead, and `SED_AOT=at:N:bM:K` then on to the optimizing tier after K lines. `SED_AOT_TRACE=1` reports compiles, switches and decisions on stderr.

## Performance

Measured with Criterion (`bench/criterion`, summarized by `bench/analyze.py`) on an AMD Ryzen AI 7 350 with 12 GB of
memory, Linux 7.0, glibc 2.43 and gcc 15.2. Inputs are in the page cache, and output goes to `/dev/null`.

**Startup**, on a one-line input. Nothing is compiled, so startup is the interpreter's:

| script | GNU sed | this sed | speedup |
|---|---|---|---|
| 1 command | 896 µs | 890 µs | tie |
| 20 commands | 999 µs | 992 µs | tie |
| 100 commands | 1.3 ms | 1.1 ms | 1.1× |
| 1000 commands | 3.9 ms | 2.7 ms | 1.4× |

**Normal workloads**, on 70 MB of text (about 1 million lines):

| workload | GNU sed | this sed | speedup |
|---|---|---|---|
| `y/abcdefghij/jihgfedcba/` | 1.43 s | 56 ms | 25× |
| 300 line-number addresses | 562 ms | 128 ms | 4.4× |
| `s/o/0/g` | 419 ms | 162 ms | 2.6× |
| `s/fox/cat/` | 120 ms | 74 ms | 1.6× |
| `x;x` × 50 | 300 ms | 188 ms | 1.6× |
| `H;${x;s/\n/,/g;p}` | 143 ms | 83 ms | 1.7× |
| `/99/p` | 83 ms | 48 ms | 1.7× |
| `:a;N;$!ba;$p` | 54 ms | 46 ms | 1.2× |
| `s/\(o\).*\1/X/` (a back-reference) | 5.09 s | 5.02 s | tie |
| `s/([a-z]+) ([a-z]+)/\2 \1/g` | 4.62 s | 4.63 s | tie |

**Steady state**, from 1 MB to 2 GB. Each line is the fit `time = fixed cost + bytes / throughput` over the four
sizes, with the time measured at 2 GB:

| workload | GNU sed | this sed | at 2 GB |
|---|---|---|---|
| regex: `s/([a-z]+) (fox\|dog)/\2 \1/g;s/[0-9]+$/N/` | 22 MB/s | 28 MB/s | 91.5 s → 72.6 s |
| no regex: 50 addresses, `y`, hold space, a branch | 76 MB/s | 1,017 MB/s | 27.5 s → 1.8 s |
| passthrough: `p` | 1,206 MB/s | 1,976 MB/s | 1.71 s → 1.02 s |

**Is compiling worth it?** Yes, for scripts that do a lot per line, on runs long enough. These measurements are
separate from the Criterion run, comparing the interpreter alone (`SED_AOT=off`) with the default:

| workload | interpreter only | default (compiles) |
|---|---|---|
| no regex, 1 GB | 1.83 s | 0.89 s (gcc tier) |
| 300 line-number addresses, 100 MB | 656 ms | 174 ms (libtcc) |
| `x;x` × 50, 100 MB | 342 ms | 273 ms (libtcc) |

On short runs it is never used: the no-regex test on 1 MB takes 3.9 ms, which is too short to repay a compile, so
sed doesn't start one. On scripts that do little per line (`y`, hold-append), the compiled code is no faster than the
interpreter, and sed goes back to interpreting after its first 8 ms.

**Where it isn't faster than GNU sed:** four benchmarks are ties, within the run-to-run noise.

- **Startup with 1 or 20 commands:** about 0.9 ms, which is almost all process startup (the kernel and the dynamic
  loader).
- **The back-reference and `([a-z]+) ([a-z]+)` substitutions:** about 98% of the time is in glibc's `re_search` on
  lines that do match, so there is nothing to skip, and both programs make the same calls. Counted by `perf stat`,
  this sed executes slightly fewer instructions than GNU sed on the back-reference test (0.17% fewer). In the full
  run it measured 2.3% slower, and 1.4% faster when the pair was run again on its own.

## Project history

This started as a benchmark of whether c_aot_compile is useful. Two Rust reimplementations of GNU sed were written
independently, then brought to full parity with GNU sed and benchmarked against each other:

- **fork-plain:** an interpreter.
- **fork-aot:** compiles every script to C at start-up.

The forks themselves aren't kept: the repository's history was flattened into a single commit of the merged
project.

Its verdict: compiled code wins big on command-heavy scripts over large inputs, and loses on startup. This project
merges the two so that each run gets the best of both: the interpreter starts at once, and compiled code takes over
only when a run is long enough to repay compiling. Along the way the interpreter itself got much faster.
A version of c_aot_compile with cancellable compiles was tried, so that sed could exit mid-compile without waiting.
It was found unsafe and removed, which is why sed waits for a compile instead, and why it is careful about starting
one.

## Testing and benchmarking

```bash
tests/difftest.sh dist/sed tests/cases.txt          # and cases2.txt .. cases4.txt
python3 -I tests/plain/compare.py dist/sed
python3 -I tests/aot/compare.py dist/sed
(cd tests/aot && python3 -I fuzz.py 1500 1)          # random scripts, seed 1 (tests target/release/sed)
python3 -I tests/plain/litfuzz.py 1500 1 dist/sed   # random patterns for the required-literal pre-filters
SED_AOT=at:1 tests/difftest.sh dist/sed tests/cases.txt   # the same, through compiled code

cd bench/criterion && cargo bench --bench sed       # then: python3 -I bench/analyze.py
```

The benchmark compares GNU sed with `dist/sed`, or with any set of binaries given as
`SED_BENCH_BINS=name=path,...`. Its inputs are generated into `bench/data/`, up to 2 GB. They are deterministic and
safe to delete.

## Reproducibility

- **c_aot_compile:** pinned by the submodule at commit `000406e`, as published on GitHub. `git clone
  --recurse-submodules` checks out exactly that commit.
- **tcc:** `build.sh` builds it at the pinned commit `772dc70d` (`mob`, 2026-11-26). That is the first version whose
  libraries glibc 2.41 and later will load. The commit is also recorded in `dist/tcc/SOURCE.txt`.
- **Rust dependencies:** pinned by `Cargo.lock`.
- **The tests** compare against the system's GNU sed, version 4.9.

## License

Licensed under the GNU General Public License, version 3 or (at your option) any later version: the same license as
GNU sed. See [COPYING](COPYING).

This is an independent implementation, written by AI agents (Claude) to behave like GNU sed. It contains no GNU sed
code, and GNU sed's source was never downloaded or opened while writing it. Behaviour was established as a black box,
by running `/usr/bin/sed` and comparing outputs.

It could very well have been argued that this is a black-box reimplementation, free to carry any license. It keeps
GNU sed's license anyway: out of respect, and reverence, for the glorious GNU sed, whose behaviour every line here
sets out to reproduce, down to its error messages.

Its dependencies are compatible with the GPL: c_aot_compile and the Rust crates are MIT or Apache-2.0. The libtcc
bundle that `build.sh` puts in `dist/tcc/` is a separate component under its own license, the LGPL 2.1 (see
Limitations).

## Limitations

- **Linux with glibc only:** sed uses glibc's regex API and GNU extensions.
- **sed waits for a compile in progress when it exits.** A compile can't be interrupted safely, so sed joins it. The
  tier policy above keeps that wait smaller than what compiling has already saved, but a run can still end a little
  later than it would have without compiling. The worst case is a pipe whose input ends right after 32 ms: then the
  wait is about 3 ms.
- **A compiler can outlive a killed sed.** If sed is killed by a signal during the optimizing compile, the compiler
  program finishes on its own. Its private temporary directory is removed by a later compile's sweep (c_aot_compile
  removes leftovers older than 14 days). libtcc compiles in sed's own process and leaves nothing.
- **The libtcc bundle is LGPL 2.1.** `dist/tcc/` carries its license and source location, and is a plain folder that
  can be replaced, as the LGPL asks. sed doesn't link libtcc; it loads it at run time.
