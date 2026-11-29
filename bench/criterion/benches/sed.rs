//! Criterion benchmarks: GNU sed vs fork-plain vs fork-aot.
//!
//! Run from bench/criterion:  cargo bench --bench sed [-- <filter>]
//!
//! Groups:
//!   startup/<script>        1-line input; scripts of 1..1000 commands.
//!                           Measures fixed per-run cost, including AOT compile.
//!   normal/<workload>       usual workloads on a ~70 MB file.
//!   steady/<workload>/<size> streaming workloads at 1 MB, 100 MB, 1 GB and
//!                           2 GB, reported as bytes/s. bench/analyze.py fits
//!                           time = startup + size/throughput to these.
//!
//! Every (implementation, workload, input) is first checked to produce output
//! byte-identical to GNU sed. A mismatch aborts the benchmark run.
//!
//! Environment:
//!   SED_BENCH_BINS=name=path,...   the implementations (GNU sed is always
//!                                  first, as "gnu"); default: gnu and
//!                                  this repository's dist/sed (or
//!                                  target/release/sed)
//!   SED_BENCH_SIZES=1M,100M,1G,2G  steady-state sizes

use criterion::{criterion_group, criterion_main, BenchmarkId, Criterion, Throughput};
use std::fs::File;
use std::io::{BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn impls() -> Vec<(String, PathBuf)> {
    let r = root();
    let mut all = vec![("gnu".to_string(), PathBuf::from("/usr/bin/sed"))];
    match std::env::var("SED_BENCH_BINS") {
        Ok(spec) => {
            for item in spec.split(',').filter(|s| !s.is_empty()) {
                let (name, path) = item.split_once('=').expect("SED_BENCH_BINS: name=path,...");
                all.push((name.to_string(), PathBuf::from(path)));
            }
        }
        Err(_) => {
            let dist = r.join("dist/sed");
            all.push(("sed".to_string(), if dist.exists() { dist } else { r.join("target/release/sed") }));
        }
    }
    all.into_iter().filter(|(_, p)| p.exists()).collect()
}

fn data_dir() -> PathBuf {
    let d = root().join("bench/data");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// Deterministic text lines, about 70 bytes each.
fn write_lines(w: &mut impl Write, n: u64, mut x: u64) -> u64 {
    const WORDS: [&str; 15] = [
        "the", "quick", "brown", "fox", "jumps", "over", "lazy", "dog", "lorem", "ipsum", "dolor", "sit", "amet",
        "abc", "xyz",
    ];
    let mut line = String::new();
    for i in 1..=n {
        line.clear();
        line.push_str(&i.to_string());
        line.push(':');
        for _ in 0..10 {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            line.push(' ');
            line.push_str(WORDS[(x >> 33) as usize % WORDS.len()]);
        }
        line.push(' ');
        line.push_str(&((x >> 40) % 100000).to_string());
        line.push('\n');
        w.write_all(line.as_bytes()).unwrap();
    }
    x
}

/// A file of at least `bytes` bytes, made of whole lines.
fn text_file(bytes: u64) -> PathBuf {
    let p = data_dir().join(format!("crit-{}.txt", bytes));
    if p.exists() {
        return p;
    }
    let tmp = p.with_extension("tmp");
    let mut w = BufWriter::with_capacity(1 << 20, File::create(&tmp).unwrap());
    let mut written = 0u64;
    let mut x = 42;
    while written < bytes {
        let chunk = ((bytes - written) / 70).clamp(1, 100_000);
        x = write_lines(&mut w, chunk, x);
        w.flush().unwrap();
        written = std::fs::metadata(&tmp).unwrap().len();
    }
    drop(w);
    std::fs::rename(&tmp, &p).unwrap();
    p
}

fn script_file(n: usize) -> PathBuf {
    let p = data_dir().join(format!("crit-script-{}.sed", n));
    if !p.exists() {
        let mut s = String::new();
        for i in 0..n {
            match i % 4 {
                0 => s += &format!("{}p\n", i * 7 + 3),
                1 => s += &format!("/^{}:/s/x/y/\n", i),
                2 => s += &format!("{},{}y/abc/xyz/\n", i, i + 2),
                _ => s += "$!{x;x}\n",
            }
        }
        std::fs::write(&p, s).unwrap();
    }
    p
}

fn one_line() -> PathBuf {
    let p = data_dir().join("crit-one-line.txt");
    if !p.exists() {
        std::fs::write(&p, "hello world\n").unwrap();
    }
    p
}

/// Run once, discarding output; returns nothing. Used for timing.
fn run_null(bin: &Path, args: &[String], input: &Path) {
    let st = Command::new(bin)
        .args(args)
        .stdin(File::open(input).unwrap())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C.UTF-8")
        .status()
        .unwrap();
    assert!(st.code().is_some(), "{} was killed", bin.display());
}

/// FNV-1a hash of a run's stdout plus its exit code, streamed so 2 GB
/// outputs don't need to fit in memory.
fn run_hash(bin: &Path, args: &[String], input: &Path) -> (u64, Option<i32>) {
    let mut child = Command::new(bin)
        .args(args)
        .stdin(File::open(input).unwrap())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("LC_ALL", "C.UTF-8")
        .spawn()
        .unwrap();
    let mut out = child.stdout.take().unwrap();
    let mut h: u64 = 0xcbf29ce484222325;
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = out.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        for &b in &buf[..n] {
            h ^= b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    (h, child.wait().unwrap().code())
}

fn verify(name: &str, args: &[String], input: &Path) {
    let gnu = run_hash(Path::new("/usr/bin/sed"), args, input);
    for (n, bin) in impls() {
        if n == "gnu" {
            continue;
        }
        let got = run_hash(&bin, args, input);
        assert_eq!(got, gnu, "{}: output of {} differs from GNU sed on {}", name, n, input.display());
    }
}

fn s(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

fn startup(c: &mut Criterion) {
    let input = one_line();
    let mut g = c.benchmark_group("startup");
    g.sample_size(30).measurement_time(Duration::from_secs(10)).warm_up_time(Duration::from_secs(2));
    let mut cases: Vec<(String, Vec<String>)> = vec![("1-cmd".into(), s(&["p"]))];
    for n in [20usize, 100, 1000] {
        cases.push((format!("{}-cmd", n), vec!["-f".into(), script_file(n).display().to_string()]));
    }
    for (name, args) in &cases {
        verify(name, args, &input);
        for (impl_name, bin) in impls() {
            g.bench_with_input(BenchmarkId::new(name.as_str(), &impl_name), &args, |b, a| b.iter(|| run_null(&bin, a, &input)));
        }
    }
    g.finish();
}

fn normal_workloads() -> Vec<(&'static str, Vec<String>)> {
    let addrs: Vec<String> = (0..300).map(|i| format!("{}p", i * 37 + 1)).collect();
    vec![
        ("subst", s(&["s/fox/cat/"])),
        ("subst-g", s(&["s/o/0/g"])),
        ("ere-groups", s(&["-E", r"s/([a-z]+) ([a-z]+)/\2 \1/g"])),
        ("backref", s(&[r"s/\(o\).*\1/X/"])),
        ("print-match", s(&["-n", "/99/p"])),
        ("y", s(&["y/abcdefghij/jihgfedcba/"])),
        ("300-addresses", vec!["-n".into(), addrs.join(";")]),
        ("x-chain-50", vec!["-n".into(), format!("{};$p", vec!["x;x"; 50].join(";"))]),
        ("hold-append", s(&["-n", "H;${x;s/\\n/,/g;p}"])),
        ("join-loop", s(&["-n", ":a;N;$!ba;$p"])),
    ]
}

/// choose's pathological case for sed: many short lines (1 to 1,000,000)
fn small_lines() -> PathBuf {
    let p = data_dir().join("crit-seq-1M.txt");
    if !p.exists() {
        let mut w = BufWriter::new(File::create(&p).unwrap());
        for i in 1..=1_000_000u32 {
            writeln!(w, "{}", i).unwrap();
        }
    }
    p
}

fn normal_small(c: &mut Criterion) {
    let input = small_lines();
    let bytes = std::fs::metadata(&input).unwrap().len();
    let mut g = c.benchmark_group("normal-small-lines");
    g.sample_size(20).measurement_time(Duration::from_secs(5)).throughput(Throughput::Bytes(bytes));
    for (name, args) in [("subst-nomatch", s(&["s/test/banana/g"])), ("subst-digit", s(&["s/7/X/g"])), ("delete-match", s(&["/5/d"])), ("addresses", s(&["-n", "1~3p;$p"]))] {
        verify(name, &args, &input);
        for (impl_name, bin) in impls() {
            g.bench_with_input(BenchmarkId::new(name, &impl_name), &args, |b, a| b.iter(|| run_null(&bin, a, &input)));
        }
    }
    g.finish();
}

fn normal(c: &mut Criterion) {
    let input = text_file(70 << 20);
    let bytes = std::fs::metadata(&input).unwrap().len();
    let mut g = c.benchmark_group("normal");
    g.sample_size(10).measurement_time(Duration::from_secs(15)).throughput(Throughput::Bytes(bytes));
    for (name, args) in normal_workloads() {
        verify(name, &args, &input);
        for (impl_name, bin) in impls() {
            g.bench_with_input(BenchmarkId::new(name, &impl_name), &args, |b, a| b.iter(|| run_null(&bin, a, &input)));
        }
    }
    g.finish();
}

fn parse_size(t: &str) -> u64 {
    let (n, mul) = match t.chars().last().unwrap() {
        'K' => (&t[..t.len() - 1], 1u64 << 10),
        'M' => (&t[..t.len() - 1], 1 << 20),
        'G' => (&t[..t.len() - 1], 1 << 30),
        _ => (t, 1),
    };
    n.parse::<u64>().unwrap() * mul
}

fn steady(c: &mut Criterion) {
    let sizes: Vec<u64> = std::env::var("SED_BENCH_SIZES")
        .unwrap_or_else(|_| "1M,100M,1G,2G".into())
        .split(',')
        .map(parse_size)
        .collect();
    // streaming only: nothing accumulates in pattern/hold space
    let addrs: Vec<String> = (0..50).map(|i| format!("{}p", i * 37 + 1)).collect();
    let work: Vec<(&str, Vec<String>)> = vec![
        // regex-bound: both forks call glibc's regex engine
        ("regex", s(&["-E", r"s/([a-z]+) (fox|dog)/\2 \1/g;s/[0-9]+$/N/"])),
        // command-bound, no regex: addresses, y, hold-space swaps, branches
        ("no-regex", vec!["-n".into(), format!("{};y/abc/xyz/;x;x;h;x;$!bx;p;:x", addrs.join(";"))]),
        // pure I/O
        ("passthrough", s(&["p"])),
    ];
    for (name, args) in work {
        let mut g = c.benchmark_group(format!("steady/{}", name));
        g.sample_size(10).warm_up_time(Duration::from_millis(1)).measurement_time(Duration::from_secs(1));
        for &size in &sizes {
            let input = text_file(size);
            let bytes = std::fs::metadata(&input).unwrap().len();
            verify(name, &args, &input);
            g.throughput(Throughput::Bytes(bytes));
            for (impl_name, bin) in impls() {
                g.bench_with_input(BenchmarkId::new(&impl_name, size), &args, |b, a| b.iter(|| run_null(&bin, a, &input)));
            }
        }
        g.finish();
    }
}

criterion_group!(benches, startup, normal, normal_small, steady);
criterion_main!(benches);
