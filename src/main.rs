//! sed - stream editor. A reimplementation of GNU sed 4.9 in Rust.

mod aot;
mod exec;
mod locale;
mod must;
mod regex;
mod script;

use exec::{errstr, Config, Exec};
use script::{Chunk, Options, Origin, Parser};
use std::io::Read;
use std::os::unix::ffi::OsStringExt;
use std::sync::atomic::{AtomicBool, Ordering};

const USAGE: &str = "\
Usage: %PROG% [OPTION]... {script-only-if-no-other-script} [input-file]...

  -n, --quiet, --silent
                 suppress automatic printing of pattern space
      --debug
                 annotate program execution
  -e script, --expression=script
                 add the script to the commands to be executed
  -f script-file, --file=script-file
                 add the contents of script-file to the commands to be executed
  --follow-symlinks
                 follow symlinks when processing in place
  -i[SUFFIX], --in-place[=SUFFIX]
                 edit files in place (makes backup if SUFFIX supplied)
  -l N, --line-length=N
                 specify the desired line-wrap length for the `l' command
  --posix
                 disable all GNU extensions.
  -E, -r, --regexp-extended
                 use extended regular expressions in the script
                 (for portability use POSIX -E).
  -s, --separate
                 consider files as separate rather than as a single,
                 continuous long stream.
      --sandbox
                 operate in sandbox mode (disable e/r/w commands).
  -u, --unbuffered
                 load minimal amounts of data from the input files and flush
                 the output buffers more often
  -z, --null-data
                 separate lines by NUL characters
      --help     display this help and exit
      --version  output version information and exit

If no -e, --expression, -f, or --file option is given, then the first
non-option argument is taken as the sed script to interpret.  All
remaining arguments are names of input files; if no input files are
specified, then the standard input is read.

GNU sed home page: <https://www.gnu.org/software/sed/>.
General help using GNU software: <https://www.gnu.org/gethelp/>.
";
const HELP_TAIL: &str = "Report bugs at: <https://github.com/jagprog5/fast-sed/issues>.\n";

const VERSION: &str = "\
sed (GNU sed) 4.9
This is fast-sed, an independent reimplementation of GNU sed 4.9 in Rust:
an interpreter on top of glibc's regex engine, which compiles long runs to
native code. It is not GNU sed and contains no GNU sed code.
License GPLv3+: GNU GPL version 3 or later <https://gnu.org/licenses/gpl.html>.
This is free software: you are free to change and redistribute it.
There is NO WARRANTY, to the extent permitted by law.
";

/// argv[0], which GNU sed uses in all its messages
pub fn prog() -> &'static str {
    use std::sync::OnceLock;
    static P: OnceLock<String> = OnceLock::new();
    P.get_or_init(|| std::env::args_os().next().map(|a| a.to_string_lossy().into_owned()).unwrap_or_else(|| "sed".into()))
}

fn usage_error() -> ! {
    eprint!("{}", USAGE.replace("%PROG%", prog()));
    exit_closing_stdout(1);
}

// ---------------------------------------------------------------------------
// stdin, stdout or stderr closed when sed starts (`sed p <&-`, `sed p >&-`),
// and SIGPIPE as inherited
//
// Rust's runtime replaces a closed fd 0, 1 or 2 with /dev/null before main
// runs (so that files opened later can't take their place), which makes a
// closed stdin look like an empty one and a closed stdout like one that
// works. GNU sed reports both. A function in .init_array runs earlier than
// that (the C runtime calls it before main), and records which were closed.
// /dev/null stays in place; reading stdin then fails (exec.rs), and so does
// closing stdout at the end (exit_closing_stdout), as in GNU sed.

/// fd 0 was closed when sed started.
pub static STDIN_CLOSED: AtomicBool = AtomicBool::new(false);
/// fd 1 was closed when sed started.
pub static STDOUT_CLOSED: AtomicBool = AtomicBool::new(false);
/// fd 2 was closed when sed started (only `w /dev/stderr` shows it: error
/// messages are lost either way).
pub static STDERR_CLOSED: AtomicBool = AtomicBool::new(false);
/// SIGPIPE was inherited as ignored (Rust's runtime ignores it too, so this
/// must be seen before it runs).
static SIGPIPE_IGNORED: AtomicBool = AtomicBool::new(false);

const SIGPIPE: i32 = 13;
const SIG_DFL: usize = 0;
const SIG_IGN: usize = 1;

extern "C" fn record_closed_fds() {
    const F_GETFD: i32 = 1;
    // SAFETY: fcntl(F_GETFD) only reads a descriptor's flags; -1 (EBADF):
    // the descriptor isn't open
    let closed = |fd| unsafe { fcntl(fd, F_GETFD) } == -1;
    STDIN_CLOSED.store(closed(0), Ordering::Relaxed);
    STDOUT_CLOSED.store(closed(1), Ordering::Relaxed);
    STDERR_CLOSED.store(closed(2), Ordering::Relaxed);
    // SAFETY: signal() swaps SIGPIPE's disposition, which is put back at
    // once: this only reads what was inherited (no other thread exists)
    let inherited = unsafe { signal(SIGPIPE, SIG_IGN) };
    unsafe { signal(SIGPIPE, inherited) };
    SIGPIPE_IGNORED.store(inherited == SIG_IGN, Ordering::Relaxed);
}

#[used]
#[link_section = ".init_array"]
static RECORD_CLOSED_FDS: extern "C" fn() = record_closed_fds;

/// Exits, after closing stdout as GNU sed does on its normal exit paths: if
/// stdout was closed from the start, that fails, which is reported, and the
/// status becomes 4.
fn exit_closing_stdout(code: i32) -> ! {
    if STDOUT_CLOSED.load(Ordering::Relaxed) {
        eprintln!("{}: couldn't close stdout: Bad file descriptor", prog());
        std::process::exit(4);
    }
    std::process::exit(code);
}

fn die(msg: &str, code: i32) -> ! {
    eprintln!("{}: {}", crate::prog(), msg);
    std::process::exit(code);
}

extern "C" {
    fn signal(signum: i32, handler: usize) -> usize;
}

const LONG_OPTS: &[(&str, u8)] = &[
    // (name, kind): 0 = no arg, 1 = required arg, 2 = optional arg.
    // Same order as GNU sed's getopt table (it shows in ambiguity errors).
    ("binary", 0),
    ("regexp-extended", 0),
    ("debug", 0),
    ("in-place", 2),
    ("expression", 1),
    ("file", 1),
    ("line-length", 1),
    ("null-data", 0),
    ("zero-terminated", 0),
    ("quiet", 0),
    ("posix", 0),
    ("silent", 0),
    ("sandbox", 0),
    ("separate", 0),
    ("unbuffered", 0),
    ("version", 0),
    ("help", 0),
    ("follow-symlinks", 0),
];

enum ScriptPiece {
    // (text, ere, posix, sandbox): GNU compiles each piece when it is seen
    Expr(Vec<u8>, bool, u8, bool),
    File(Vec<u8>, bool, u8, bool),
}

/// The system allocator, except that running out of memory ends sed the way
/// GNU sed's xalloc_die does (output flushed, the in-place temporary file
/// removed, "memory exhausted", exit 1), not with Rust's abort.
struct Alloc;

unsafe impl std::alloc::GlobalAlloc for Alloc {
    unsafe fn alloc(&self, l: std::alloc::Layout) -> *mut u8 {
        if test_fail() {
            alloc_failed();
        }
        let p = unsafe { std::alloc::System.alloc(l) };
        if p.is_null() {
            alloc_failed();
        }
        p
    }
    unsafe fn alloc_zeroed(&self, l: std::alloc::Layout) -> *mut u8 {
        if test_fail() {
            alloc_failed();
        }
        let p = unsafe { std::alloc::System.alloc_zeroed(l) };
        if p.is_null() {
            alloc_failed();
        }
        p
    }
    unsafe fn dealloc(&self, p: *mut u8, l: std::alloc::Layout) {
        unsafe { std::alloc::System.dealloc(p, l) }
    }
    unsafe fn realloc(&self, p: *mut u8, l: std::alloc::Layout, n: usize) -> *mut u8 {
        if test_fail() {
            alloc_failed();
        }
        let q = unsafe { std::alloc::System.realloc(p, l, n) };
        if q.is_null() {
            alloc_failed();
        }
        q
    }
}

/// SED_TEST_COMPILE_OOM (see exec/compiled.rs): one relaxed load unless on.
#[inline(always)]
fn test_fail() -> bool {
    exec::TEST_OOM.load(std::sync::atomic::Ordering::Relaxed) && exec::test_alloc_fails()
}

/// An allocation failed. On the main thread (the only one whose thread id
/// is the process id), sed ends as GNU sed does; any other thread is a
/// background compile, which stops for good instead, leaving the main
/// thread's data alone (see exec/compiled.rs).
#[cold]
#[inline(never)]
fn alloc_failed() -> ! {
    // SAFETY: plain syscalls, no preconditions
    if unsafe { gettid() != getpid() } {
        exec::compile_thread_out_of_memory();
    }
    out_of_memory()
}

#[global_allocator]
static GLOBAL: Alloc = Alloc;

extern "C" {
    fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    fn _exit(status: i32) -> !;
    fn gettid() -> i32;
    fn getpid() -> i32;
}

/// Out of memory, on the main thread: allocates nothing.
pub fn out_of_memory() -> ! {
    static ONCE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if !ONCE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        exec::oom_cleanup();
        // stderr is unbuffered: writing to it allocates nothing
        use std::io::Write;
        let mut err = std::io::stderr();
        let _ = err.write_all(prog().as_bytes());
        let _ = err.write_all(b": memory exhausted\n");
    }
    // SAFETY: ends the process without running anything that could allocate
    unsafe { _exit(1) }
}

fn main() {
    // SIGPIPE as inherited, as in a C program: Rust's runtime sets it to
    // ignored before main, so it goes back to the default (die silently)
    // unless it was ignored already (then a closed pipe is a write error,
    // exit status 4, as in GNU sed). See record_closed_fds.
    if !SIGPIPE_IGNORED.load(Ordering::Relaxed) {
        // SAFETY: SIG_DFL for SIGPIPE, before any other thread exists
        unsafe {
            signal(SIGPIPE, SIG_DFL);
        }
    }
    locale::init();
    // the program name for messages, made now: running out of memory later
    // must print it without allocating
    let _ = prog();
    let args: Vec<Vec<u8>> = std::env::args_os().skip(1).map(|a| a.into_vec()).collect();

    let mut pieces: Vec<ScriptPiece> = Vec::new();
    let mut files: Vec<Vec<u8>> = Vec::new();
    let mut cfg = Config {
        quiet: false,
        separate: false,
        in_place: None,
        null_data: false,
        unbuffered: false,
        line_len: 70,
        posix: std::env::var_os("POSIXLY_CORRECT").is_some(),
        follow_symlinks: false,
        debug: false,
    };
    let mut ere = false;
    let mut sandbox = false;
    let mut posix_opt = false;
    let posix_level = |opt: bool| -> u8 {
        if opt {
            2
        } else if std::env::var_os("POSIXLY_CORRECT").is_some() {
            1
        } else {
            0
        }
    };

    let mut i = 0;
    let mut only_files = false;
    let posixly = std::env::var_os("POSIXLY_CORRECT").is_some();
    let set_line_len = |v: &[u8], cfg: &mut Config| {
        // GNU uses atoi(): leading blanks, optional sign, digits; else 0
        let mut k = 0;
        while k < v.len() && (v[k] == b' ' || (9..=13).contains(&v[k])) {
            k += 1;
        }
        let neg = k < v.len() && v[k] == b'-';
        if k < v.len() && (v[k] == b'-' || v[k] == b'+') {
            k += 1;
        }
        let mut n: usize = 0;
        while k < v.len() && v[k].is_ascii_digit() {
            n = n.saturating_mul(10).saturating_add((v[k] - b'0') as usize);
            k += 1;
        }
        cfg.line_len = if neg { 0 } else { n };
    };
    while i < args.len() {
        let a = &args[i];
        i += 1;
        if only_files || a.len() < 2 || a[0] != b'-' {
            files.push(a.clone());
            if posixly {
                // POSIXLY_CORRECT: options end at the first operand
                only_files = true;
            }
            continue;
        }
        if a == b"--" {
            only_files = true;
            continue;
        }
        if a.starts_with(b"--") {
            let body = &a[2..];
            let (name, val) = match body.iter().position(|&c| c == b'=') {
                Some(p) => (&body[..p], Some(body[p + 1..].to_vec())),
                None => (body, None),
            };
            let name_s = String::from_utf8_lossy(name).into_owned();
            let exact: Vec<_> = LONG_OPTS.iter().filter(|(n, _)| *n == name_s).collect();
            let cands: Vec<_> = if !exact.is_empty() {
                exact
            } else {
                LONG_OPTS.iter().filter(|(n, _)| n.starts_with(&name_s)).collect()
            };
            if cands.is_empty() {
                eprintln!("{}: unrecognized option '{}'", crate::prog(), String::from_utf8_lossy(a));
                usage_error();
            }
            // quiet/silent are the same option: not ambiguous between them
            let same = |a: &str, b: &str| {
                fn k(n: &str) -> &str {
                    match n {
                        "silent" => "quiet",
                        "zero-terminated" => "null-data",
                        _ => n,
                    }
                }
                k(a) == k(b)
            };
            if cands.len() > 1 && !cands.iter().all(|(n, _)| same(n, cands[0].0)) {
                let list: Vec<String> = cands.iter().map(|(n, _)| format!(" '--{}'", n)).collect();
                eprintln!("{}: option '{}' is ambiguous; possibilities:{}", crate::prog(),
                    String::from_utf8_lossy(&a[..2 + name.len()]),
                    list.concat()
                );
                usage_error();
            }
            let (lname, kind) = *cands[0];
            let val = match kind {
                0 => {
                    if val.is_some() {
                        eprintln!("{}: option '--{}' doesn't allow an argument", crate::prog(), lname);
                        usage_error();
                    }
                    None
                }
                1 => match val {
                    Some(v) => Some(v),
                    None => {
                        if i < args.len() {
                            i += 1;
                            Some(args[i - 1].clone())
                        } else {
                            eprintln!("{}: option '--{}' requires an argument", crate::prog(), lname);
                            usage_error();
                        }
                    }
                },
                _ => val,
            };
            match lname {
                "quiet" | "silent" => cfg.quiet = true,
                "debug" => cfg.debug = true,
                "expression" => pieces.push(ScriptPiece::Expr(val.unwrap(), ere, posix_level(posix_opt), sandbox)),
                "file" => pieces.push(ScriptPiece::File(val.unwrap(), ere, posix_level(posix_opt), sandbox)),
                "follow-symlinks" => cfg.follow_symlinks = true,
                "in-place" => {
                    cfg.in_place = Some(val.unwrap_or_default());
                    cfg.separate = true;
                }
                "line-length" => set_line_len(&val.unwrap(), &mut cfg),
                "null-data" | "zero-terminated" => cfg.null_data = true,
                "posix" => {
                    cfg.posix = true;
                    posix_opt = true;
                }
                "regexp-extended" => ere = true,
                "separate" => cfg.separate = true,
                "sandbox" => sandbox = true,
                "unbuffered" => cfg.unbuffered = true,
                "binary" => {}
                "help" => {
                    print!("{}{}", USAGE.replace("%PROG%", prog()), HELP_TAIL);
                    exit_closing_stdout(0);
                }
                "version" => {
                    print!("{}", VERSION);
                    exit_closing_stdout(0);
                }
                _ => unreachable!(),
            }
            continue;
        }
        // short options cluster
        let mut k = 1;
        while k < a.len() {
            let c = a[k];
            k += 1;
            match c {
                b'n' => cfg.quiet = true,
                b'r' | b'E' => ere = true,
                b's' => cfg.separate = true,
                b'u' => cfg.unbuffered = true,
                b'z' => cfg.null_data = true,
                b'b' => {}
                b'i' => {
                    cfg.in_place = Some(a[k..].to_vec());
                    cfg.separate = true;
                    k = a.len();
                }
                b'e' | b'f' | b'l' => {
                    let val = if k < a.len() {
                        let v = a[k..].to_vec();
                        k = a.len();
                        v
                    } else if i < args.len() {
                        i += 1;
                        args[i - 1].clone()
                    } else {
                        eprintln!("{}: option requires an argument -- '{}'", crate::prog(), c as char);
                        usage_error();
                    };
                    match c {
                        b'e' => pieces.push(ScriptPiece::Expr(val, ere, posix_level(posix_opt), sandbox)),
                        b'f' => pieces.push(ScriptPiece::File(val, ere, posix_level(posix_opt), sandbox)),
                        _ => set_line_len(&val, &mut cfg),
                    }
                }
                _ => {
                    eprintln!("{}: invalid option -- '{}'", crate::prog(), c as char);
                    usage_error();
                }
            }
        }
    }

    if pieces.is_empty() {
        if files.is_empty() {
            usage_error();
        }
        pieces.push(ScriptPiece::Expr(files.remove(0), ere, posix_level(posix_opt), sandbox));
    }

    // Assemble the script text.
    let mut text: Vec<u8> = Vec::new();
    let mut chunks: Vec<Chunk> = Vec::new();
    let mut nexpr = 0;
    let mut last_loc = String::new();
    for p in pieces {
        let start = text.len();
        match p {
            ScriptPiece::Expr(e, pe, pp, ps) => {
                nexpr += 1;
                chunks.push(Chunk { start, origin: Origin::Expr(nexpr), ere: pe, posix: pp, sandbox: ps });
                last_loc = format!("-e expression #{}, char 0", nexpr);
                text.extend_from_slice(&e);
                text.push(b'\n');
            }
            ScriptPiece::File(f, pe, pp, ps) => {
                let mut data = Vec::new();
                let r = if f == b"-" {
                    std::io::stdin().read_to_end(&mut data).map(|_| ())
                } else {
                    std::fs::File::open(exec::os_path(&f)).and_then(|mut fh| fh.read_to_end(&mut data).map(|_| ()))
                };
                if let Err(e) = r {
                    // GNU compiles pieces as it meets them: an error in an
                    // earlier piece is reported first
                    if !chunks.is_empty() {
                        let mut t = text.clone();
                        if t.last() == Some(&b'\n') {
                            t.pop();
                        }
                        let opts = Options { null_data: cfg.null_data };
                        let mut p = Parser::new(&t, &chunks, &opts);
                        p.set_partial();
                        if let Err(pe) = p.parse() {
                            if !pe.msg.is_empty() {
                                die(&pe.msg, pe.status);
                            }
                        }
                    }
                    die(&format!("couldn't open file {}: {}", String::from_utf8_lossy(&f), errstr(&e)), 4);
                }
                let fname = String::from_utf8_lossy(&f).into_owned();
                last_loc = format!(
                    "file {} line {}",
                    fname,
                    data.iter().filter(|&&b| b == b'\n').count() + 1
                );
                chunks.push(Chunk { start, origin: Origin::File(fname), ere: pe, posix: pp, sandbox: ps });
                text.extend_from_slice(&data);
                // a script file always ends its last command (a pending
                // `a\` text does not continue into the next piece)
                text.push(b'\n');
            }
        }
    }
    // Drop the final separator newline so `a foo` style text and error
    // positions behave as in GNU sed (the text gets its newline anyway).
    if text.last() == Some(&b'\n') {
        text.pop();
    }

    let opts = Options { null_data: cfg.null_data };
    let parser = Parser::new(&text, &chunks, &opts);
    let mut script = match parser.parse() {
        Ok(s) => s,
        Err(e) => die(&e.msg, e.status),
    };
    script.last_loc = last_loc;
    if script.quiet {
        cfg.quiet = true;
    }
    if cfg.in_place.is_some() && files.is_empty() {
        die("no input files", 4);
    }
    let _ = cfg.debug;

    let mut ex = match Exec::new(&script, &cfg, files) {
        Ok(e) => e,
        Err(exec::RuntimeError(m, c)) => die(&m, c),
    };
    let code = ex.run();
    // (a fatal error ends GNU sed without closing stdout)
    if ex.failed() {
        std::process::exit(code);
    }
    exit_closing_stdout(code);
}
