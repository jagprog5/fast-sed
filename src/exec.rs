//! Execution of a parsed sed script over the input stream.

use crate::locale::repl_case;
use crate::regex::{decode, encode, Regex, NONE};
use crate::script::{Addr, Addr2, Cmd, Kind, Re, Repl, Script, Subst};
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::rc::Rc;

pub struct Config {
    pub quiet: bool,
    pub separate: bool,
    pub in_place: Option<Vec<u8>>, // Some(suffix) when -i given ("" = no backup)
    pub null_data: bool,
    pub unbuffered: bool,
    pub line_len: usize,
    pub posix: bool,
    pub follow_symlinks: bool,
    pub debug: bool,
}


pub fn os_path(name: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(std::ffi::OsStr::from_bytes(name))
}

fn show(name: &[u8]) -> String {
    String::from_utf8_lossy(name).into_owned()
}

/// Human-readable message for an io::Error, matching strerror() style.
pub fn errstr(e: &io::Error) -> String {
    let s = e.to_string();
    // Rust appends " (os error N)"
    match s.find(" (os error") {
        Some(p) => s[..p].to_string(),
        None => s,
    }
}

// ---------------------------------------------------------------------------
// Input

static READ_FATAL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

struct Source {
    name: Vec<u8>,
    reader: BufReader<Box<dyn Read>>,
    is_stdin: bool,
}

pub struct Input {
    files: Vec<Vec<u8>>,
    next: usize,
    cur: Option<Source>,
    /// a later file opened to answer `$` (its data is still unread)
    ready: Option<Source>,
    delim: u8,
    separate: bool,
    in_place: bool,
    follow_symlinks: bool,
    /// -u: read minimal amounts (one byte at a time), like GNU's unbuffered
    /// stdio, so that input meant for another process is not consumed
    unbuffered: bool,
    pub status: i32,
    eof_reached: bool,
    /// A read error occurred: GNU sed stops with exit status 4.
    pub fatal: bool,
    /// name of the most recently opened input (what `F` prints)
    pub last_opened: Vec<u8>,
    /// bytes of input read as records so far (for compiled code's tiers)
    pub consumed: u64,
    /// stdin's one reader, while no input source holds it (an input `-`
    /// takes it and gives it back): `R /dev/stdin` shares it with the
    /// input, as GNU sed shares its stdin FILE
    stdin: Option<BufReader<Box<dyn Read>>>,
}

/// Where the input reader puts a record: the interpreter's own buffers, or
/// compiled code's pattern space (exec/compiled.rs), so that a line is copied
/// only once, from the read buffer to where it is used.
pub trait Sink {
    /// start the record (anything already there before it is kept)
    fn clear(&mut self);
    fn put(&mut self, b: &[u8]);
    /// bytes of the record so far
    fn written(&self) -> usize;
}

impl Sink for Vec<u8> {
    fn clear(&mut self) {
        Vec::clear(self)
    }
    #[inline]
    fn put(&mut self, b: &[u8]) {
        self.extend_from_slice(b)
    }
    fn written(&self) -> usize {
        self.len()
    }
}

/// glibc's re_search takes an int length (GNU sed checks this too).
fn check_len(buf: &[u8]) -> Result<(), RuntimeError> {
    if buf.len() >= i32::MAX as usize {
        return Err(RuntimeError("regex input buffer length larger than INT_MAX".into(), 4));
    }
    Ok(())
}

enum RFile {
    File(BufReader<File>),
    /// `R /dev/stdin` reading from the input's own stdin reader (GNU sed,
    /// unless POSIXLY_CORRECT or --posix)
    SharedStdin,
    /// ... and with POSIXLY_CORRECT or --posix, a reader of its own
    Stdin(BufReader<RawStdin>),
}

/// fd 0 without Rust's internal stdin buffer, so that only what our own
/// reader buffers is read ahead (needed for -u and for seeking back).
/// (A duplicate of fd 0, which shares its file offset; None if fd 0 is
/// closed, which reading then reports, as reading fd 0 would.)
struct RawStdin(Option<File>);

impl RawStdin {
    fn new() -> RawStdin {
        RawStdin(stdin_file())
    }
}

/// fd 0 was closed when sed started (see main.rs): Rust's runtime put
/// /dev/null there, but reading stdin must fail as reading fd 0 would.
fn stdin_closed() -> bool {
    crate::STDIN_CLOSED.load(std::sync::atomic::Ordering::Relaxed)
}

/// fd 0 as a File of its own (a duplicate: closing it leaves fd 0 open, and
/// the two share the file offset, so reading and seeking it is reading and
/// seeking stdin). None if fd 0 is closed.
fn stdin_file() -> Option<File> {
    use std::os::fd::AsFd;
    if stdin_closed() {
        return None;
    }
    io::stdin().as_fd().try_clone_to_owned().ok().map(File::from)
}

impl Read for RawStdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(f) = self.0.as_mut() else {
            return Err(io::Error::from_raw_os_error(9)); // EBADF
        };
        loop {
            match f.read(buf) {
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                r => return r,
            }
        }
    }
}

impl Input {
    pub fn new(files: Vec<Vec<u8>>, delim: u8, separate: bool, in_place: bool, follow: bool, unbuffered: bool) -> Input {
        Input {
            files,
            next: 0,
            cur: None,
            ready: None,
            delim,
            separate,
            in_place,
            follow_symlinks: follow,
            unbuffered,
            status: 0,
            eof_reached: false,
            fatal: false,
            last_opened: b"-".to_vec(),
            consumed: 0,
            stdin: None,
        }
    }

    /// The input's total size in bytes, when all of it is in regular files
    /// (stdin: from its current offset). None for pipes, terminals and
    /// anything that can't be checked.
    pub fn known_size(&self) -> Option<u64> {
        use std::io::Seek;
        let mut total = 0u64;
        for name in &self.files {
            if name == b"-" && !self.in_place {
                let mut f = stdin_file()?;
                let m = f.metadata().ok()?;
                if !m.is_file() {
                    return None;
                }
                // (where stdin is now: the offset is shared)
                let at = f.stream_position().ok()?;
                total += m.len().saturating_sub(at);
            } else {
                let m = std::fs::metadata(os_path(name)).ok()?;
                if !m.is_file() {
                    return None;
                }
                total += m.len();
            }
        }
        Some(total)
    }

    fn source(&mut self, name: Vec<u8>, r: Box<dyn Read>, is_stdin: bool) -> Source {
        self.last_opened = name.clone();
        Source { name, reader: self.new_reader(r), is_stdin }
    }

    /// The reader for an input (and stdin's: Input::stdin, open_next).
    ///
    /// Read-ahead on a pipe differs from GNU sed, deliberately. Reading 64 KB
    /// at a time, sed may consume more of a pipe than GNU sed, whose stdio
    /// reads the pipe's block size (4 KB). That shows only when sed stops
    /// early (q, Q, an error) and another program then reads the same stdin,
    /// as in `seq 100000 | (sed 1q; cat)`: cat continues at line 1860 here,
    /// at line 1042 after GNU sed. Both lose the lines read ahead; the idiom
    /// is unreliable with GNU sed too (its amount depends on stdio's buffer),
    /// and the ways that work behave as in GNU sed: -u reads one byte at a
    /// time, and a seekable stdin is seeked back at exit (release_stdin).
    /// Reading 4 KB from pipes to match was measured 6-10% slower on pipe
    /// input, and 50% slower for skip_ahead, so it isn't done.
    fn new_reader(&self, r: Box<dyn Read>) -> BufReader<Box<dyn Read>> {
        let cap = if self.unbuffered { 1 } else { 65536 };
        BufReader::with_capacity(cap, r)
    }

    /// stdin's reader, wherever it is now (made on first use)
    fn stdin_reader(&mut self) -> &mut BufReader<Box<dyn Read>> {
        if self.cur.as_ref().is_some_and(|s| s.is_stdin) {
            return &mut self.cur.as_mut().unwrap().reader;
        }
        if self.ready.as_ref().is_some_and(|s| s.is_stdin) {
            return &mut self.ready.as_mut().unwrap().reader;
        }
        if self.stdin.is_none() {
            self.stdin = Some(self.new_reader(Box::new(RawStdin::new())));
        }
        self.stdin.as_mut().unwrap()
    }

    /// `R /dev/stdin`: the next record from stdin, through the input's reader
    pub fn read_stdin_record(&mut self, buf: &mut Vec<u8>) -> io::Result<usize> {
        let delim = self.delim;
        self.stdin_reader().read_until(delim, buf)
    }

    /// An input source is done with: stdin's reader goes back for later use.
    /// (cold, out of line: it stays out of the read loop it is called from)
    #[cold]
    #[inline(never)]
    fn retire_cur(&mut self) {
        if let Some(src) = self.cur.take() {
            self.retire(src);
        }
    }

    /// (the same, for any source)
    #[cold]
    #[inline(never)]
    fn retire(&mut self, src: Source) {
        if src.is_stdin {
            self.stdin = Some(src.reader);
        }
    }

    fn open_next(&mut self) -> Option<Source> {
        while self.next < self.files.len() {
            let name = self.files[self.next].clone();
            self.next += 1;
            if name == b"-" && !self.in_place {
                // the one stdin reader, with whatever it has read ahead
                let reader = match self.stdin.take() {
                    Some(r) => r,
                    None => self.new_reader(Box::new(RawStdin::new())),
                };
                self.last_opened = name.clone();
                return Some(Source { name, reader, is_stdin: true });
            }
            let mut path = os_path(&name);
            if self.in_place && self.follow_symlinks {
                if let Ok(p) = std::fs::canonicalize(&path) {
                    path = p;
                }
            }
            if self.in_place {
                match std::fs::metadata(&path) {
                    Ok(m) if !m.is_file() => {
                        // fatal, as in GNU sed: the files after it are left
                        // as they are
                        eprintln!("{}: couldn't edit {}: not a regular file", crate::prog(), show(&name));
                        self.fatal = true;
                        self.next = self.files.len();
                        return None;
                    }
                    _ => {}
                }
            }
            match File::open(&path) {
                Ok(f) => {
                    if let Ok(m) = f.metadata() {
                        if m.is_dir() {
                            eprintln!("{}: read error on {}: Is a directory", crate::prog(), show(&name));
                            self.fatal = true;
                            self.next = self.files.len();
                            return None;
                        }
                    }
                    let name = if self.in_place { path.as_os_str().as_encoded_bytes().to_vec() } else { name };
                    return Some(self.source(name, Box::new(f), false));
                }
                Err(e) => {
                    eprintln!("{}: can't read {}: {}", crate::prog(), show(&name), errstr(&e));
                    self.status = 2;
                }
            }
        }
        None
    }

    /// Reads the next record into `buf` (cleared first, its allocation
    /// reused). Some(ended with the delimiter), None at the end.
    fn read_rec<S: Sink>(src: &mut Source, delim: u8, buf: &mut S) -> Option<bool> {
        buf.clear();
        // read_until, but splitting with glibc's memchr
        let res = (|| -> io::Result<Option<bool>> {
            loop {
                let avail = match src.reader.fill_buf() {
                    Ok(b) => b,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                };
                if avail.is_empty() {
                    return Ok(if buf.written() == 0 { None } else { Some(false) });
                }
                match crate::must::memchr_byte(delim, avail) {
                    Some(i) => {
                        buf.put(&avail[..i]);
                        src.reader.consume(i + 1);
                        return Ok(Some(true));
                    }
                    None => {
                        let n = avail.len();
                        buf.put(avail);
                        src.reader.consume(n);
                    }
                }
            }
        })();
        match res {
            Ok(r) => r,
            Err(e) => {
                // (GNU sed calls stdin "stdin" here)
                let name = if src.is_stdin { "stdin".to_string() } else { show(&src.name) };
                eprintln!("{}: read error on {}: {}", crate::prog(), name, errstr(&e));
                READ_FATAL.store(true, std::sync::atomic::Ordering::Relaxed);
                None
            }
        }
    }

    /// Does the source have more data? (peeks, like GNU's getc/ungetc)
    fn has_data(src: &mut Source) -> bool {
        match src.reader.fill_buf() {
            Ok(b) => !b.is_empty(),
            Err(_) => false,
        }
    }

    /// Read the next record. Returns (record, Some(filename) if a new file
    /// started with this record).
    fn read<S: Sink>(&mut self, buf: &mut S) -> Option<(bool, Option<Vec<u8>>)> {
        let mut new_file: Option<Vec<u8>> = None;
        loop {
            if READ_FATAL.load(std::sync::atomic::Ordering::Relaxed) {
                return None;
            }
            if let Some(src) = self.cur.as_mut() {
                if let Some(nl) = Self::read_rec(src, self.delim, buf) {
                    self.consumed += buf.written() as u64 + nl as u64;
                    return Some((nl, new_file));
                }
                self.retire_cur();
            }
            let next = match self.ready.take() {
                Some(src) => Some(src),
                None => self.open_next(),
            };
            match next {
                Some(src) => {
                    new_file = Some(src.name.clone());
                    self.cur = Some(src);
                }
                None => {
                    self.eof_reached = true;
                    return None;
                }
            }
        }
    }

    /// Is the current line the last one (of the file when separate)?
    fn is_last(&mut self) -> bool {
        if let Some(src) = self.cur.as_mut() {
            if Self::has_data(src) {
                return false;
            }
        }
        if self.separate {
            return true;
        }
        if self.ready.is_some() {
            return false;
        }
        while let Some(mut src) = self.open_next() {
            if Self::has_data(&mut src) {
                self.ready = Some(src);
                return false;
            }
            self.retire(src);
        }
        true
    }

    /// Is there no further input at all (n/N at end)?
    fn at_eof(&mut self) -> bool {
        if self.in_place || self.separate {
            // GNU: n/N do not cross file boundaries with -s/-i
            return self.is_last();
        }
        let save = self.separate;
        self.separate = false;
        let r = self.is_last();
        self.separate = save;
        r
    }

    /// At exit, give back to stdin what was read ahead but not used, so the
    /// next process sharing it continues right after the last line sed
    /// consumed, as GNU sed does. Only possible
    /// on seekable input; -u avoids reading ahead on pipes.
    pub fn release_stdin(&mut self) {
        // (there is one stdin reader: an input source holds it, or Input does)
        use std::io::Seek;
        let held = [self.cur.as_ref(), self.ready.as_ref()].into_iter().flatten().filter(|s| s.is_stdin).map(|s| &s.reader);
        for reader in held.chain(self.stdin.as_ref()) {
            let n = reader.buffer().len();
            if n > 0 {
                // (seeking the duplicate moves stdin: the offset is shared;
                // a pipe can't seek, which is ignored)
                if let Some(mut f) = stdin_file() {
                    let _ = f.seek(io::SeekFrom::Current(-(n as i64)));
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Output

pub struct Out {
    w: Box<dyn Write>,
    missing_nl: bool,
    flush_each: bool,
    /// what write errors call it: "stdout", a `w` file's name, ...
    name: String,
    /// a `w` file: GNU sed calls it "<unknown>" when its final flush fails
    w_file: bool,
}

impl Out {
    fn new(w: Box<dyn Write>, flush_each: bool, name: &str) -> Out {
        Out { w, missing_nl: false, flush_each, name: name.to_string(), w_file: false }
    }
}

/// Where a write error happened, which GNU sed's message tells apart.
#[derive(Clone, Copy)]
enum Failed {
    /// writing (a buffer filled up): "couldn't write items to NAME"
    Write,
    /// flushing after a line (-u, a terminal): "couldn't flush NAME"
    LineFlush,
    /// the flush at the end: "couldn't flush NAME" (`w` files: "<unknown>")
    FinalFlush,
}

enum AppendItem {
    Text(Vec<u8>),
    File(Vec<u8>),
}

struct InPlace {
    target: PathBuf,
    temp: PathBuf,
    /// `temp` for unlink(2), made in advance: out_of_memory can't allocate
    temp_c: std::ffi::CString,
    out_idx: usize,
}

// Out of memory: GNU sed flushes what it has written, removes the file it was
// editing in place, says "memory exhausted" and exits 1. main's allocator
// calls oom_cleanup for that; it allocates nothing.
static OOM_EXEC: std::sync::atomic::AtomicPtr<std::ffi::c_void> = std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());

extern "C" {
    fn unlink(path: *const std::ffi::c_char) -> i32;
}

/// Flushes the running Exec's outputs and removes its in-place temporary
/// file, without allocating. Only called just before the process exits.
pub fn oom_cleanup() {
    let p = OOM_EXEC.swap(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst) as *mut Exec<'static>;
    if p.is_null() {
        return;
    }
    // SAFETY: the Exec registered itself for its whole run (see run) and the
    // process exits right after this; nothing else runs meanwhile
    let e = unsafe { &mut *p };
    for o in e.outs.iter_mut() {
        let _ = o.w.flush();
    }
    if let Some(ip) = &e.in_place {
        // SAFETY: a NUL-terminated path
        unsafe { unlink(ip.temp_c.as_ptr()) };
    }
}

pub struct Exec<'a> {
    script: &'a Script,
    cfg: &'a Config,
    input: Input,
    outs: Vec<Out>,
    /// index into outs used as "standard output" (0 or an in-place temp)
    cur_out: usize,
    wmap: Vec<usize>,
    /// R files, opened before processing starts (GNU opens them while
    /// parsing); None: could not be opened
    rfiles: Vec<Option<RFile>>,
    ps: Vec<u8>,
    hs: Vec<u8>,
    nl: bool,
    hs_nl: bool,
    line: usize,
    active: Vec<bool>,
    /// the range ended (a range with a line-number start never restarts)
    closed: Vec<bool>,
    end: Vec<usize>,
    last_re: Option<Rc<Regex>>,
    append: Vec<AppendItem>,
    tflag: bool,
    quit: Option<i32>,
    filename: Vec<u8>,
    in_place: Option<InPlace>,
    delim: u8,
    status: i32,
    temp_counter: usize,
    dbg_depth: usize,
    exec_ran: Vec<bool>,
    /// Skip-ahead: when the script consists only of unaddressed `s`
    /// commands, lines in which none of these regexes can match pass through
    /// unchanged, so they are copied from the input buffer to the output in
    /// bulk instead of being run through the cycle one by one.
    skip: Vec<Rc<Regex>>,
    /// reused buffers, so the steady state allocates nothing: the next
    /// input line, regex registers, and the output of `s`
    line_buf: Vec<u8>,
    /// set when a read started a new input file (for `0r` with -s/-i)
    file_started: bool,
    caps_buf: Vec<usize>,
    sub_buf: Vec<u8>,
    /// lines to process normally before trying to skip again
    skip_wait: usize,
    skip_backoff: usize,
    /// compiled code to move the run to, when the script is worth compiling
    aot: Option<Box<compiled::Aot<'a>>>,
    /// cycles run by the interpreter (for the compiled-code checks)
    cycles: u64,
    /// per command, for the dispatch loop: the line number a lone, plain
    /// line-number address matches (NOT_LINE_ONLY otherwise), and where to
    /// go when it doesn't match (past a block)
    line_only: Vec<(usize, usize)>,
    /// per `y` command whose characters are all single bytes: a byte table
    ytab: Vec<Option<Box<[u8; 256]>>>,
    /// the run ended with a fatal error (see failed)
    failed: bool,
}

const NOT_LINE_ONLY: usize = usize::MAX;

/// Skips shorter than this (before a candidate line) count as unproductive.
const SKIP_MIN_LINES: usize = 8;

/// What happens after a command (see exec_cmd).
mod compiled;
pub(crate) use compiled::{compile_thread_out_of_memory, test_alloc_fails, TEST_OOM};

enum Step {
    Next,
    Goto(usize),
    End(End),
}

enum End {
    AutoPrint,
    NoPrint,
    /// `c`: like NoPrint, but --debug reports the end of the cycle
    Changed,
    Restart,
    QuitSilent,
}

pub struct RuntimeError(pub String, pub i32);

impl<'a> Exec<'a> {
    pub fn new(script: &'a Script, cfg: &'a Config, files: Vec<Vec<u8>>) -> Result<Exec<'a>, RuntimeError> {
        use std::io::IsTerminal;
        let delim = if cfg.null_data { 0 } else { b'\n' };
        let stdout_tty = io::stdout().is_terminal();
        let mut outs = vec![
            Out::new(Box::new(io::BufWriter::with_capacity(65536, io::stdout())), cfg.unbuffered || stdout_tty, "stdout"),
            // (fd 2 closed when sed started: writing to it fails, as in GNU
            // sed, instead of going to Rust's /dev/null; see main.rs)
            if crate::STDERR_CLOSED.load(std::sync::atomic::Ordering::Relaxed) {
                Out::new(Box::new(ClosedFd), true, "stderr")
            } else {
                Out::new(Box::new(io::stderr()), true, "stderr")
            },
        ];
        let mut wmap = Vec::new();
        let mut handles = script.whandles.borrow_mut();
        for (k, name) in script.wfiles.iter().enumerate() {
            if name == b"/dev/stdout" {
                wmap.push(0);
            } else if name == b"/dev/stderr" {
                wmap.push(1);
            } else {
                let f = handles[k].take().expect("output file opened by the parser");
                let mut o = Out::new(Box::new(io::BufWriter::new(f)), cfg.unbuffered, &show(name));
                o.w_file = true;
                outs.push(o);
                wmap.push(outs.len() - 1);
            }
        }
        drop(handles);
        let n = script.cmds.len();
        let mut active = vec![false; n];
        for (i, c) in script.cmds.iter().enumerate() {
            if let Some(Addr::Zero) = c.a1 {
                active[i] = true;
            }
        }
        let files = if files.is_empty() { vec![b"-".to_vec()] } else { files };
        let separate = cfg.separate || cfg.in_place.is_some();
        let mut skip = Vec::new();
        if !cfg.debug && !cfg.null_data && !cfg.unbuffered && n > 0 {
            for c in &script.cmds {
                match &c.kind {
                    Kind::Nop => {}
                    Kind::Subst(s) if c.a1.is_none() && c.a2.is_none() => match &s.re.re {
                        Some(r) if r.block_search_ok() => skip.push(r.clone()),
                        _ => {
                            skip.clear();
                            break;
                        }
                    },
                    _ => {
                        skip.clear();
                        break;
                    }
                }
            }
        }
        let skip_on = !skip.is_empty();
        let input = Input::new(files, delim, separate, cfg.in_place.is_some(), cfg.follow_symlinks, cfg.unbuffered);
        let aot = if skip_on { None } else { compiled::Aot::new(script, cfg, &input) };
        Ok(Exec {
            script,
            cfg,
            input,
            outs,
            cur_out: 0,
            wmap,
            rfiles: script
                .rfiles
                .iter()
                .map(|name| {
                    if name == b"/dev/stdin" && !cfg.posix {
                        Some(RFile::SharedStdin)
                    } else if name == b"/dev/stdin" {
                        Some(RFile::Stdin(BufReader::new(RawStdin::new())))
                    } else {
                        File::open(os_path(name)).ok().map(|f| RFile::File(BufReader::new(f)))
                    }
                })
                .collect(),
            ps: Vec::new(),
            hs: Vec::new(),
            nl: true,
            hs_nl: true,
            line: 0,
            active,
            closed: vec![false; n],
            end: vec![0; n],
            last_re: None,
            append: Vec::new(),
            tflag: false,
            quit: None,
            filename: b"-".to_vec(),
            in_place: None,
            delim,
            status: 0,
            temp_counter: 0,
            dbg_depth: 0,
            exec_ran: vec![false; n],
            skip,
            line_buf: Vec::new(),
            file_started: false,
            caps_buf: Vec::new(),
            sub_buf: Vec::new(),
            skip_wait: 0,
            skip_backoff: 0,
            aot,
            cycles: 0,
            line_only: script
                .cmds
                .iter()
                .enumerate()
                .map(|(i, c)| match (&c.a1, &c.a2, c.negate) {
                    (Some(Addr::Line(n)), None, false) if *n != NOT_LINE_ONLY => {
                        (*n, if let Kind::BlockStart(end) = c.kind { end } else { i + 1 })
                    }
                    _ => (NOT_LINE_ONLY, i + 1),
                })
                .collect(),
            ytab: script.cmds.iter().map(|c| if let Kind::Translit(m) = &c.kind { byte_table(m) } else { None }).collect(),
            failed: false,
        })
    }

    /// See `skip`. Copies the longest run of whole lines at the front of the
    /// input buffer in which no script regex can match straight to the
    /// output (nothing under -n), counting them as read. Stops before the
    /// first line that might match, which is then read and run normally.
    fn skip_ahead(&mut self) {
        if self.skip.is_empty() || !self.append.is_empty() {
            return;
        }
        if self.skip_wait > 0 {
            self.skip_wait -= 1;
            return;
        }
        loop {
            let src = match self.input.cur.as_mut() {
                Some(s) => s,
                None => return,
            };
            let buf = match src.reader.fill_buf() {
                Ok(b) => b,
                Err(_) => return,
            };
            let last = match buf.iter().rposition(|&b| b == b'\n') {
                Some(p) => p,
                None => return,
            };
            let region = &buf[..=last];
            let mut skip_end = region.len();
            for re in &self.skip {
                if skip_end == 0 {
                    break;
                }
                if let Some(p) = re.block_search(&region[..skip_end]) {
                    if p < skip_end {
                        skip_end = region[..p].iter().rposition(|&b| b == b'\n').map_or(0, |q| q + 1);
                    }
                }
            }
            if skip_end == 0 {
                // nothing to skip right here: back off, so that scripts
                // matching on most lines don't pay for useless searches
                self.skip_backoff = (self.skip_backoff * 2).clamp(1, 1024);
                self.skip_wait = self.skip_backoff;
                return;
            }
            let chunk = &region[..skip_end];
            let lines = crate::must::count_nl(chunk);
            self.line += lines;
            if lines < SKIP_MIN_LINES && skip_end < region.len() {
                // a short skip doesn't repay the search: treat it like none
                self.skip_backoff = (self.skip_backoff * 2).clamp(1, 1024);
                self.skip_wait = self.skip_backoff;
            } else {
                self.skip_backoff = 0;
            }
            if !self.cfg.quiet {
                let idx = self.cur_out;
                let o = &mut self.outs[idx];
                let mut r = Ok(());
                if o.missing_nl {
                    o.missing_nl = false;
                    r = o.w.write_all(&[self.delim]);
                }
                if r.is_ok() {
                    r = o.w.write_all(chunk);
                }
                let mut how = Failed::Write;
                if r.is_ok() && o.flush_each {
                    how = Failed::LineFlush;
                    r = o.w.flush();
                }
                if let Err(e) = r {
                    self.write_failed(idx, e, how);
                }
            }
            let whole = skip_end == region.len();
            src.reader.consume(skip_end);
            if !whole {
                return;
            }
        }
    }

    // ---------------- output helpers ----------------

    fn wr(&mut self, idx: usize, data: &[u8]) {
        let o = &mut self.outs[idx];
        let mut r = Ok(());
        if o.missing_nl {
            o.missing_nl = false;
            r = o.w.write_all(&[self.delim]);
        }
        if r.is_ok() {
            r = o.w.write_all(data);
        }
        let mut how = Failed::Write;
        if r.is_ok() && o.flush_each {
            how = Failed::LineFlush;
            r = o.w.flush();
        }
        if let Err(e) = r {
            self.write_failed(idx, e, how);
        }
    }

    /// Output a "line": data followed by the delimiter if `nl`.
    fn wr_line(&mut self, idx: usize, data: &[u8], nl: bool) {
        let delim = self.delim;
        let o = &mut self.outs[idx];
        let mut r = Ok(());
        if o.missing_nl {
            o.missing_nl = false;
            r = o.w.write_all(&[delim]);
        }
        if r.is_ok() {
            r = o.w.write_all(data);
        }
        if r.is_ok() {
            if nl {
                r = o.w.write_all(&[delim]);
            } else {
                o.missing_nl = true;
            }
        }
        let mut how = Failed::Write;
        if r.is_ok() && o.flush_each {
            how = Failed::LineFlush;
            r = o.w.flush();
        }
        if let Err(e) = r {
            self.write_failed(idx, e, how);
        }
    }

    /// i/c text ends with the line delimiter (NUL under -z).
    fn text_out(&self, t: &[u8]) -> Vec<u8> {
        let mut v = t.to_vec();
        if self.delim != b'\n' && v.last() == Some(&b'\n') {
            *v.last_mut().unwrap() = self.delim;
        }
        v
    }

    /// A write to output `idx` failed: sed ends with status 4, as GNU sed's
    /// panic() does. Its message names the output and what failed; then what
    /// the other outputs still hold is written out (as C's exit() does for
    /// GNU sed's streams, ignoring errors), and the file being edited in
    /// place is left untouched (its temporary file removed).
    /// (cold, out of line: it stays out of the write path it is called from)
    #[cold]
    #[inline(never)]
    fn write_failed(&mut self, idx: usize, e: io::Error, how: Failed) -> ! {
        let o = &self.outs[idx];
        let what = match how {
            Failed::Write => format!("couldn't write items to {}", o.name),
            Failed::LineFlush => format!("couldn't flush {}", o.name),
            Failed::FinalFlush if o.w_file => "couldn't flush <unknown>".to_string(),
            Failed::FinalFlush => format!("couldn't flush {}", o.name),
        };
        eprintln!("{}: {}: {}", crate::prog(), what, errstr(&e));
        self.flush_quietly();
        if let Some(ip) = self.in_place.take() {
            let _ = std::fs::remove_file(&ip.temp);
        }
        std::process::exit(4);
    }

    /// Flushes every output, ignoring errors (on the way out after an error).
    fn flush_quietly(&mut self) {
        for o in self.outs.iter_mut() {
            let _ = o.w.flush();
        }
    }

    fn fix_missing_nl(&mut self, idx: usize) {
        if self.outs[idx].missing_nl {
            self.wr(idx, b"");
        }
    }

    /// Flushes every output (`w` files first, then stdout, as GNU sed does
    /// at the end); a failure ends sed (write_failed).
    fn flush_all(&mut self) {
        let n = self.outs.len();
        for idx in (2..n).chain([0, 1]) {
            if let Err(e) = self.outs[idx].w.flush() {
                self.write_failed(idx, e, Failed::FinalFlush);
            }
        }
    }

    fn dump_append(&mut self) {
        if self.append.is_empty() {
            return;
        }
        let items = std::mem::take(&mut self.append);
        let out = self.cur_out;
        for it in items {
            match it {
                AppendItem::Text(t) => self.wr(out, &t),
                AppendItem::File(name) => {
                    // GNU fixes up a missing newline before trying the file
                    self.fix_missing_nl(out);
                    let mut data = Vec::new();
                    // (`r /dev/stdin` too: GNU sed opens the path, so stdin
                    // that is a regular file is read again from its start)
                    let ok = match File::open(os_path(&name)) {
                        Ok(mut f) => f.read_to_end(&mut data).is_ok(),
                        Err(_) => false,
                    };
                    if ok && !data.is_empty() {
                        self.wr(out, &data);
                    }
                }
            }
        }
    }

    // ---------------- in-place ----------------

    fn finish_in_place(&mut self) {
        // everything must be in the temporary file before it replaces the
        // file: if the last of it can't be written, that is fatal, and the
        // file is left untouched (write_failed removes the temporary file),
        // as in GNU sed
        if let Some(idx) = self.in_place.as_ref().map(|ip| ip.out_idx) {
            if let Err(e) = self.outs[idx].w.flush() {
                self.write_failed(idx, e, Failed::FinalFlush);
            }
        }
        if let Some(ip) = self.in_place.take() {
            let o = std::mem::replace(&mut self.outs[ip.out_idx], Out::new(Box::new(io::sink()), false, ""));
            drop(o);
            if let Some(suffix) = &self.cfg.in_place {
                if !suffix.is_empty() {
                    let backup = backup_name(&ip.target, suffix);
                    if let Err(e) = std::fs::rename(&ip.target, &backup) {
                        // fatal in GNU sed: the file is left untouched. The
                        // message first, then the outputs, ignoring errors
                        // (GNU sed's panic() and exit())
                        let _ = std::fs::remove_file(&ip.temp);
                        eprintln!("{}: cannot rename {}: {}", crate::prog(), ip.target.display(), errstr(&e));
                        self.flush_quietly();
                        std::process::exit(4);
                    }
                }
            }
            if let Err(e) = std::fs::rename(&ip.temp, &ip.target) {
                eprintln!("{}: cannot rename {}: {}", crate::prog(), ip.temp.display(), errstr(&e));
                self.status = 4;
            }
            self.cur_out = 0;
        }
    }

    fn start_in_place(&mut self, name: &[u8]) -> Result<(), RuntimeError> {
        let target = os_path(name);
        let dir = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        let pid = std::process::id();
        loop {
            self.temp_counter += 1;
            let temp = dir.join(format!("sed{}x{}", pid, self.temp_counter));
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&temp) {
                Ok(f) => {
                    if let Ok(m) = std::fs::metadata(&target) {
                        let _ = f.set_permissions(m.permissions());
                    }
                    self.outs.push(Out::new(Box::new(io::BufWriter::new(f)), false, &temp.display().to_string()));
                    let idx = self.outs.len() - 1;
                    self.cur_out = idx;
                    let temp_c = std::ffi::CString::new(temp.as_os_str().as_encoded_bytes()).unwrap_or_default();
                    self.in_place = Some(InPlace { target, temp, temp_c, out_idx: idx });
                    return Ok(());
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => {
                    return Err(RuntimeError(
                        format!("couldn't open temporary file {}: {}", temp.display(), errstr(&e)),
                        4,
                    ))
                }
            }
        }
    }

    // ---------------- reading ----------------

    /// Read next line into pattern space (replace or append). Returns false at EOF.
    fn read_pattern_space(&mut self, append: bool) -> Result<bool, RuntimeError> {
        let mut line = std::mem::take(&mut self.line_buf);
        let rec_nl = match self.next_record(&mut line) {
            Ok(Some(nl)) => nl,
            r => {
                self.line_buf = line;
                return r.map(|_| false);
            }
        };
        if append {
            self.ps.push(self.delim);
            self.ps.extend_from_slice(&line);
            self.line_buf = line;
        } else {
            // the old pattern space becomes the next read buffer
            self.line_buf = std::mem::replace(&mut self.ps, line);
        }
        self.nl = rec_nl;
        self.tflag = false;
        Ok(true)
    }

    /// Reads the next record into `sink`, doing what starting a new input
    /// file involves (-i, -s), and counting the line. Ok(Some(whether it
    /// ended with the delimiter)), Ok(None) at the end of the input.
    fn next_record<S: Sink>(&mut self, sink: &mut S) -> Result<Option<bool>, RuntimeError> {
        let (rec_nl, newfile) = match self.input.read(sink) {
            Some(x) => x,
            None => {
                if self.input.fatal || READ_FATAL.load(std::sync::atomic::Ordering::Relaxed) {
                    if self.input.fatal {
                        // the next file couldn't be opened: the one before
                        // it was read to its end, and is finished first, as
                        // in GNU sed (a read error leaves it untouched)
                        self.finish_in_place();
                    }
                    return Err(RuntimeError(String::new(), 4));
                }
                return Ok(None);
            }
        };
        if let Some(name) = newfile {
            if self.cfg.in_place.is_some() {
                self.finish_in_place();
                self.start_in_place(&name)?;
            }
            if self.cfg.separate || self.cfg.in_place.is_some() {
                self.line = 0;
                // GNU reopens R files for each input file in this mode
                // (rewinding the same handle: under -i the file may have
                // been replaced meanwhile)
                for r in self.rfiles.iter_mut().flatten() {
                    if let RFile::File(f) = r {
                        use std::io::Seek;
                        let _ = f.seek(io::SeekFrom::Start(0));
                    }
                }
                // ... and starts each file with an empty hold space (whose
                // missing-newline state is kept)
                self.hs.clear();
                for (k, c) in self.script.cmds.iter().enumerate() {
                    self.closed[k] = false;
                    self.active[k] = matches!(c.a1, Some(Addr::Zero));
                }
            }
            self.filename = name;
            self.file_started = true;
        }
        self.line += 1;
        Ok(Some(rec_nl))
    }

    // ---------------- addresses ----------------

    fn resolve(&mut self, re: &Re) -> Result<Rc<Regex>, RuntimeError> {
        match &re.re {
            Some(r) => {
                self.last_re = Some(r.clone());
                Ok(r.clone())
            }
            None => match &self.last_re {
                Some(r) => Ok(r.clone()),
                None => Err(RuntimeError(
                    format!("{}: no previous regular expression", self.script.last_loc),
                    1,
                )),
            },
        }
    }

    fn match_a1(&mut self, a: &Addr) -> Result<bool, RuntimeError> {
        Ok(match a {
            Addr::Line(n) => self.line == *n,
            Addr::Last => self.input.is_last(),
            Addr::Zero => false,
            Addr::Step(first, step) => {
                if *step == 0 {
                    self.line == *first
                } else {
                    self.line >= *first && (self.line - first) % step == 0
                }
            }
            Addr::Regex(re) => {
                let r = self.resolve(re)?;
                check_len(&self.ps)?;
                r.is_match(&self.ps)
            }
        })
    }

    fn matches(&mut self, i: usize, cmd: &Cmd) -> Result<bool, RuntimeError> {
        let r = match (&cmd.a1, &cmd.a2) {
            (None, _) => true,
            (Some(a1), None) => self.match_a1(a1)?,
            (Some(a1), Some(a2)) => {
                if self.active[i] {
                    match a2 {
                        Addr2::Line(n) => {
                            // an absolute end line already passed (n/N)
                            // closes the range without matching
                            if self.line >= *n {
                                self.active[i] = false;
                                self.closed[i] = true;
                            }
                            self.line <= *n
                        }
                        Addr2::Plus(_) | Addr2::Tilde(_) => {
                            // a skipped +N/~N end still matches this once
                            if self.line >= self.end[i] {
                                self.active[i] = false;
                                self.closed[i] = true;
                            }
                            true
                        }
                        Addr2::Last => {
                            if self.input.is_last() {
                                self.active[i] = false;
                                self.closed[i] = true;
                            }
                            true
                        }
                        Addr2::Regex(re) => {
                            let r = self.resolve(re)?;
                            check_len(&self.ps)?;
                            if r.is_match(&self.ps) {
                                self.active[i] = false;
                                self.closed[i] = true;
                            }
                            true
                        }
                    }
                } else {
                    self.range_start(i, a1, a2)?
                }
            }
        };
        Ok(r != cmd.negate)
    }

    /// Does an inactive range start on this line? A first address that is a
    /// line number we have already passed still starts the range (GNU), as
    /// long as the range never ended and the line is not past an absolute
    /// second address.
    fn range_start(&mut self, i: usize, a1: &Addr, a2: &Addr2) -> Result<bool, RuntimeError> {
        let line = self.line;
        if self.closed[i] && matches!(a1, Addr::Line(_)) {
            // a range starting at a line number matches only once (even if
            // D restarts the cycle on that same line)
            return Ok(false);
        }
        let start = self.match_a1(a1)?
            || (!self.cfg.posix
                && !self.closed[i]
                && match a1 {
                    Addr::Line(n) => line > *n && !matches!(a2, Addr2::Line(m) if line > *m),
                    _ => false,
                });
        if !start {
            return Ok(false);
        }
        let mut one_line = false;
        match a2 {
            Addr2::Line(n) => {
                if *n > line {
                    self.active[i] = true;
                } else {
                    one_line = true;
                }
            }
            Addr2::Plus(n) => {
                if *n > 0 {
                    self.active[i] = true;
                    self.end[i] = line + n;
                } else {
                    one_line = true;
                }
            }
            Addr2::Tilde(n) => {
                if *n > 0 {
                    self.active[i] = true;
                    self.end[i] = line + n - line % n;
                } else {
                    one_line = true;
                }
            }
            Addr2::Last => {
                if !self.input.is_last() {
                    self.active[i] = true;
                } else {
                    one_line = true;
                }
            }
            Addr2::Regex(_) => self.active[i] = true,
        }
        if one_line {
            self.closed[i] = true;
        }
        Ok(true)
    }

    // ---------------- main loop ----------------

    pub fn run(&mut self) -> i32 {
        OOM_EXEC.store(self as *mut Exec<'a> as *mut std::ffi::c_void, std::sync::atomic::Ordering::SeqCst);
        let code = self.run_main();
        OOM_EXEC.store(std::ptr::null_mut(), std::sync::atomic::Ordering::SeqCst);
        code
    }

    /// Whether the run ended with a fatal error (as opposed to normally, or
    /// with q, or after an unreadable input file).
    pub fn failed(&self) -> bool {
        self.failed
    }

    fn run_main(&mut self) -> i32 {
        let code = match self.run_inner() {
            Ok(()) => self.quit.unwrap_or(0),
            Err(RuntimeError(msg, st)) => {
                self.failed = true;
                // a fatal error leaves the file being edited untouched
                if let Some(ip) = self.in_place.take() {
                    let _ = std::fs::remove_file(&ip.temp);
                    self.cur_out = 0;
                }
                // the message first, then what the outputs hold, ignoring
                // errors: GNU sed's panic() exits, and exit() flushes
                if !msg.is_empty() {
                    eprintln!("{}: {}", crate::prog(), msg);
                }
                st
            }
        };
        if let Some(a) = self.aot.as_mut() {
            a.shutdown();
        }
        if self.failed {
            self.flush_quietly();
        } else {
            self.finish_in_place();
            self.flush_all();
        }
        self.input.release_stdin();
        if code != 0 {
            return code;
        }
        if self.input.status != 0 {
            return self.input.status;
        }
        self.status
    }

    fn run_inner(&mut self) -> Result<(), RuntimeError> {
        let mut first = true;
        if self.cfg.debug {
            self.dbg_program();
        }
        while self.quit.is_none() {
            // at a cycle boundary: move to compiled code once it is ready
            if !first && self.aot.is_some() && self.append.is_empty() && self.aot_due() {
                if self.aot_run()? {
                    return Ok(());
                }
                // compiled code was slower: back to interpreting, from here
                continue;
            }
            if !first {
                self.skip_ahead();
            }
            if !self.read_pattern_space(false)? {
                break;
            }
            if self.cfg.debug {
                let name: Vec<u8> = if self.filename == b"-" { b"STDIN".to_vec() } else { self.filename.clone() };
                let mut l = b"INPUT:   '".to_vec();
                l.extend_from_slice(&name);
                l.extend_from_slice(format!("' line {}\n", self.line).as_bytes());
                self.dbg(&l);
                self.dbg_space(b"PATTERN: ", true);
            }
            // `0r file`: before the first line, and with -s/-i before the
            // first line of every file (as GNU sed does)
            let file_start = std::mem::take(&mut self.file_started) && (self.cfg.separate || self.cfg.in_place.is_some());
            if first || file_start {
                first = false;
                let script = self.script;
                for c in &script.cmds {
                    if let (Some(Addr::Zero), None, Kind::ReadFile(name)) = (&c.a1, &c.a2, &c.kind) {
                        self.append.push(AppendItem::File(name.clone()));
                    }
                }
                self.dump_append();
            }
            loop {
                let end = self.run_cycle()?;
                match end {
                    End::AutoPrint => {
                        if self.quit.is_none() {
                            self.dbg(b"END-OF-CYCLE:\n");
                        }
                        if !self.cfg.quiet {
                            let ps = std::mem::take(&mut self.ps);
                            self.wr_line(self.cur_out, &ps, self.nl);
                            self.ps = ps;
                        }
                        self.dump_append();
                        if self.quit.is_some() {
                            // `q` completes a last line lacking its newline
                            self.fix_missing_nl(self.cur_out);
                        }
                        break;
                    }
                    End::NoPrint => {
                        self.dump_append();
                        break;
                    }
                    End::Changed => {
                        self.dbg(b"END-OF-CYCLE:\n");
                        self.dump_append();
                        break;
                    }
                    End::QuitSilent => break,
                    End::Restart => {
                        // appends stay queued until the cycle really ends
                        if self.quit.is_some() {
                            break;
                        }
                        // restart without reading new input
                        if self.cfg.debug {
                            self.dbg_space(b"PATTERN: ", true);
                        }
                        continue;
                    }
                }
            }
        }
        Ok(())
    }

    /// Runs command `pc` (whose address matched). The body of run_cycle's
    /// loop, separate so that compiled code (aot/) can run single commands
    /// through it too.
    fn exec_cmd(&mut self, pc: usize) -> Result<Step, RuntimeError> {
        let script = self.script;
        let cmd = &script.cmds[pc];
        let out = self.cur_out;
        match &cmd.kind {
            Kind::BlockStart(_) | Kind::BlockEnd | Kind::Label | Kind::Nop => {}
            Kind::LineNum => {
                let mut s = self.line.to_string().into_bytes();
                s.push(self.delim);
                self.wr(out, &s);
            }
            // (GNU keeps the newline after `a` text even under -z)
            Kind::Append(t) => self.append.push(AppendItem::Text(t.clone())),
            Kind::Insert(t) => {
                let t = self.text_out(t);
                self.wr(out, &t)
            }
            Kind::Change(t) => {
                let in_range = cmd.a2.is_some() && self.active[pc];
                if !in_range || cmd.negate {
                    let t = self.text_out(t);
                    self.wr(out, &t);
                }
                return Ok(Step::End(End::Changed));
            }
            Kind::Branch(t) => {
                return Ok(Step::Goto(*t));
            }
            Kind::BranchIf(t) => {
                if self.tflag {
                    self.tflag = false;
                    return Ok(Step::Goto(*t));
                }
            }
            Kind::BranchIfNot(t) => {
                if !self.tflag {
                    return Ok(Step::Goto(*t));
                } else {
                    self.tflag = false;
                }
            }
            // (unlike D, --debug reports the end of cycle for d)
            Kind::Delete => return Ok(Step::End(End::Changed)),
            Kind::DeleteFirst => match self.ps.iter().position(|&b| b == self.delim) {
                None => return Ok(Step::End(End::NoPrint)),
                Some(p) => {
                    self.ps.drain(..=p);
                    return Ok(Step::End(End::Restart));
                }
            },
            Kind::Exec(c) => {
                if !c.is_empty() {
                    self.exec_ran[pc] = true;
                }
                self.flush_all();
                if c.is_empty() {
                    let mut o = run_shell(&self.ps);
                    if o.last() == Some(&b'\n') {
                        o.pop();
                    }
                    self.ps = o;
                } else {
                    let o = run_shell(c);
                    self.wr(out, &o);
                }
            }
            Kind::FileName => {
                // GNU prints the most recently opened input (a `$` test
                // may already have opened the next file)
                let mut s = self.input.last_opened.clone();
                s.push(self.delim);
                self.wr(out, &s);
            }
            Kind::Get => {
                self.ps.clone_from(&self.hs);
                self.nl = self.hs_nl;
            }
            Kind::GetAppend => {
                self.ps.push(self.delim);
                self.ps.extend_from_slice(&self.hs);
                self.nl = self.hs_nl;
            }
            Kind::Hold => {
                self.hs.clone_from(&self.ps);
                self.hs_nl = self.nl;
            }
            Kind::HoldAppend => {
                self.hs.push(self.delim);
                self.hs.extend_from_slice(&self.ps);
                self.hs_nl = self.nl;
            }
            Kind::List(n) => {
                let w = n.unwrap_or(self.cfg.line_len);
                let mut s = list_line(&self.ps, w, self.delim);
                *s.last_mut().unwrap() = self.delim;
                self.wr(out, &s);
            }
            Kind::Next => {
                if self.input.at_eof() {
                    // (the same with --posix, as in GNU sed: unlike N)
                    return Ok(Step::End(End::AutoPrint));
                }
                if !self.cfg.quiet {
                    let ps = std::mem::take(&mut self.ps);
                    self.wr_line(out, &ps, self.nl);
                    self.ps = ps;
                }
                self.dump_append();
                if !self.read_pattern_space(false)? {
                    return Ok(Step::End(End::NoPrint));
                }
            }
            Kind::NextAppend => {
                if self.input.at_eof() {
                    if self.cfg.posix {
                        return Ok(Step::End(End::NoPrint));
                    }
                    return Ok(Step::End(End::AutoPrint));
                }
                self.dump_append();
                if !self.read_pattern_space(true)? {
                    return Ok(Step::End(End::AutoPrint));
                }
            }
            Kind::Print => {
                let ps = std::mem::take(&mut self.ps);
                self.wr_line(out, &ps, self.nl);
                self.ps = ps;
            }
            Kind::PrintFirst => {
                let ps = std::mem::take(&mut self.ps);
                match ps.iter().position(|&b| b == self.delim) {
                    Some(p) => self.wr_line(out, &ps[..p], true),
                    None => self.wr_line(out, &ps, self.nl),
                }
                self.ps = ps;
            }
            Kind::Quit(n) => {
                self.quit = Some(*n);
                return Ok(Step::End(End::AutoPrint));
            }
            Kind::QuitSilent(n) => {
                self.quit = Some(*n);
                return Ok(Step::End(End::QuitSilent));
            }
            Kind::ReadFile(name) => self.append.push(AppendItem::File(name.clone())),
            Kind::ReadLine(idx) => {
                let idx = *idx;
                if let Some(r) = self.rfiles[idx].as_mut() {
                    let mut buf = Vec::new();
                    let res = match r {
                        RFile::File(f) => f.read_until(self.delim, &mut buf),
                        RFile::SharedStdin => self.input.read_stdin_record(&mut buf),
                        RFile::Stdin(f) => f.read_until(self.delim, &mut buf),
                    };
                    if let Ok(n) = res {
                        if n > 0 {
                            self.append.push(AppendItem::Text(buf));
                        }
                    }
                }
            }
            Kind::Subst(s) => self.do_subst(s)?,
            Kind::Write(idx) => {
                let o = self.wmap[*idx];
                let ps = std::mem::take(&mut self.ps);
                self.wr_line(o, &ps, self.nl);
                self.ps = ps;
            }
            Kind::WriteFirst(idx) => {
                let o = self.wmap[*idx];
                let ps = std::mem::take(&mut self.ps);
                match ps.iter().position(|&b| b == self.delim) {
                    Some(p) => self.wr_line(o, &ps[..p], true),
                    None => self.wr_line(o, &ps, self.nl),
                }
                self.ps = ps;
            }
            Kind::Exchange => {
                std::mem::swap(&mut self.ps, &mut self.hs);
                std::mem::swap(&mut self.nl, &mut self.hs_nl);
            }
            Kind::Translit(map) => {
                if let Some(t) = &self.ytab[pc] {
                    for b in self.ps.iter_mut() {
                        *b = t[*b as usize];
                    }
                    return Ok(Step::Next);
                }
                let mut o = Vec::with_capacity(self.ps.len());
                let mut i = 0;
                while i < self.ps.len() {
                    let (c, l) = decode(&self.ps, i);
                    match map.get(&c) {
                        Some(&d) => encode(d, &mut o),
                        None => o.extend_from_slice(&self.ps[i..i + l]),
                    }
                    i += l;
                }
                self.ps = o;
            }
            Kind::Zap => self.ps.clear(),
            Kind::BadL => return Err(RuntimeError("INTERNAL ERROR: Bad cmd L".into(), 4)),
        }
        Ok(Step::Next)
    }

    fn run_cycle(&mut self) -> Result<End, RuntimeError> {
        if !self.cfg.debug {
            return self.run_cycle_fast();
        }
        self.run_cycle_debug()
    }

    /// run_cycle without --debug: the same, with the commonest cases first.
    fn run_cycle_fast(&mut self) -> Result<End, RuntimeError> {
        let script = self.script;
        let cmds = &script.cmds;
        let n = cmds.len();
        let mut pc = 0;
        while pc < n {
            // a lone line-number address: one compare
            let (only, skip) = self.line_only[pc];
            if only != NOT_LINE_ONLY && only != self.line {
                pc = skip;
                continue;
            }
            let cmd = &cmds[pc];
            if (cmd.a1.is_none() && !cmd.negate) || only != NOT_LINE_ONLY {
                // matched; the simplest commands right here
                match &cmd.kind {
                    Kind::Exchange => {
                        std::mem::swap(&mut self.ps, &mut self.hs);
                        std::mem::swap(&mut self.nl, &mut self.hs_nl);
                        pc += 1;
                        continue;
                    }
                    Kind::Branch(t) => {
                        pc = *t;
                        continue;
                    }
                    Kind::BlockStart(_) | Kind::BlockEnd | Kind::Label | Kind::Nop => {
                        pc += 1;
                        continue;
                    }
                    _ => {}
                }
            } else if !self.matches(pc, cmd)? {
                pc = skip_past(cmd, pc);
                continue;
            }
            match self.exec_cmd(pc)? {
                Step::Next => pc += 1,
                Step::Goto(t) => pc = t,
                Step::End(e) => return Ok(e),
            }
        }
        Ok(End::AutoPrint)
    }

    fn run_cycle_debug(&mut self) -> Result<End, RuntimeError> {
        let script = self.script;
        let cmds = &script.cmds;
        let mut pc = 0;
        while pc < cmds.len() {
            let cmd = &cmds[pc];
            let debug = self.cfg.debug && !matches!(cmd.kind, Kind::Nop);
            if debug {
                if let Kind::BlockEnd = cmd.kind {
                    self.dbg_depth = self.dbg_depth.saturating_sub(1);
                }
                if self.exec_ran[pc] {
                    // GNU turns the newline ending an `e` command into the
                    // NUL that ends it for system(); later traces show that
                    let mut d = cmd.disp.clone();
                    if d.last() == Some(&b'\n') {
                        *d.last_mut().unwrap() = 0;
                    }
                    self.dbg_cmd(&d);
                } else {
                    self.dbg_cmd(&cmd.disp);
                }
            }
            if !self.matches(pc, cmd)? {
                pc = match cmd.kind {
                    Kind::BlockStart(end) => {
                        if debug {
                            // GNU sed reports the closing brace it jumps to
                            self.dbg_cmd(&cmds[end - 1].disp);
                        }
                        end
                    }
                    _ => pc + 1,
                };
                continue;
            }
            if debug {
                if let Kind::BlockStart(_) = cmd.kind {
                    self.dbg_depth += 1;
                }
            }
            match self.exec_cmd(pc)? {
                Step::Next => {}
                Step::Goto(t) => {
                    pc = t;
                    continue;
                }
                Step::End(e) => return Ok(e),
            }
            if debug {
                match cmd.kind {
                    Kind::Subst(_) | Kind::Translit(_) | Kind::GetAppend | Kind::Zap | Kind::Next | Kind::NextAppend => {
                        self.dbg_space(b"PATTERN: ", true)
                    }
                    // GNU sed 4.9 shows the hold space after `g`
                    Kind::Get | Kind::Hold | Kind::HoldAppend => self.dbg_space(b"HOLD:    ", false),
                    Kind::Exchange => {
                        self.dbg_space(b"PATTERN: ", true);
                        self.dbg_space(b"HOLD:    ", false);
                    }
                    _ => {}
                }
            }
            pc += 1;
        }
        Ok(End::AutoPrint)
    }

    // ---------------- --debug ----------------

    fn dbg(&mut self, data: &[u8]) {
        if !self.cfg.debug {
            return;
        }
        if let Err(e) = self.outs[0].w.write_all(data) {
            self.write_failed(0, e, Failed::Write);
        }
    }

    fn dbg_program(&mut self) {
        let mut o = b"SED PROGRAM:\n".to_vec();
        let mut depth = 0usize;
        for c in &self.script.cmds {
            match c.kind {
                Kind::Nop => continue,
                Kind::BlockEnd => depth = depth.saturating_sub(1),
                _ => {}
            }
            o.extend(std::iter::repeat(b' ').take(2 + 2 * depth));
            o.extend_from_slice(&c.disp);
            o.push(b'\n');
            if let Kind::BlockStart(_) = c.kind {
                depth += 1;
            }
        }
        self.dbg(&o);
    }

    fn dbg_cmd(&mut self, disp: &[u8]) {
        let mut o = b"COMMAND: ".to_vec();
        o.extend(std::iter::repeat(b' ').take(2 * self.dbg_depth));
        o.extend_from_slice(disp);
        o.push(b'\n');
        self.dbg(&o);
    }

    fn dbg_space(&mut self, label: &[u8], pattern: bool) {
        let mut o = label.to_vec();
        let data = if pattern { &self.ps } else { &self.hs };
        debug_escape(data, &mut o);
        o.push(b'\n');
        self.dbg(&o);
    }

    fn do_subst(&mut self, s: &Subst) -> Result<(), RuntimeError> {
        let re = self.resolve(&s.re)?;
        // (an explicit regex was checked by the parser; this is the empty
        // regex, and in POSIX mode GNU sed doesn't check: a missing group is
        // empty)
        if s.max_group > re.ngroups() && !self.cfg.posix {
            return Err(RuntimeError(
                format!("{}: invalid reference \\{} on `s' command's RHS", self.script.last_loc, s.max_group),
                1,
            ));
        }
        let ps = std::mem::take(&mut self.ps);
        let mut out = std::mem::take(&mut self.sub_buf);
        out.clear();
        let mut caps = std::mem::take(&mut self.caps_buf);
        let mut copy_from = 0;
        let mut pos = 0;
        let mut count = 0;
        let mut did = false;
        let mut prev_end: Option<usize> = None;
        while pos <= ps.len() {
            if let Err(e) = check_len(&ps) {
                self.ps = ps;
                self.sub_buf = out;
                self.caps_buf = caps;
                return Err(e);
            }
            if !re.search_into(&ps, pos, &mut caps) {
                break;
            }
            if self.cfg.debug && count == 0 && prev_end.is_none() {
                let mut o = b"MATCHED REGEX REGISTERS\n".to_vec();
                for g in 0..=re.ngroups() {
                    let (a, b) = (caps[2 * g], caps[2 * g + 1]);
                    if a == NONE || b == NONE {
                        break;
                    }
                    o.extend_from_slice(format!("  regex[{}] = {}-{} '", g, a, b).as_bytes());
                    o.extend_from_slice(&ps[a..b]);
                    o.extend_from_slice(b"'\n");
                }
                self.dbg(&o);
            }
            let (ms, me) = (caps[0], caps[1]);
            if ms == me && prev_end == Some(ms) {
                if ms >= ps.len() {
                    break;
                }
                // GNU sed moves on by one byte, even inside a multibyte
                // character; the regex decides whether a match may start
                // there (see `Regex::bytewise`).
                pos = ms + 1;
                continue;
            }
            count += 1;
            if count >= s.nth {
                out.extend_from_slice(&ps[copy_from..ms]);
                build_replacement(&mut out, &s.repl, &ps, &caps);
                copy_from = me;
                did = true;
                if !s.global {
                    break;
                }
            }
            prev_end = Some(me);
            if ms == me {
                if me >= ps.len() {
                    break;
                }
                pos = me + 1;
            } else {
                pos = me;
            }
        }
        self.caps_buf = caps;
        if !did {
            self.ps = ps;
            self.sub_buf = out;
            return Ok(());
        }
        out.extend_from_slice(&ps[copy_from..]);
        self.ps = out;
        // the old pattern space becomes the next output buffer
        self.sub_buf = ps;
        self.tflag = true;
        let out_idx = self.cur_out;
        if s.eval && s.print == 1 {
            let ps = std::mem::take(&mut self.ps);
            self.wr_line(out_idx, &ps, self.nl);
            self.ps = ps;
        }
        if s.eval {
            self.flush_all();
            let mut o = run_shell(&self.ps);
            if o.last() == Some(&b'\n') {
                o.pop();
            }
            self.ps = o;
        }
        if s.print == 2 || (s.print == 1 && !s.eval) {
            let ps = std::mem::take(&mut self.ps);
            self.wr_line(out_idx, &ps, self.nl);
            self.ps = ps;
        }
        if let Some(w) = s.wfile {
            let o = self.wmap[w];
            let ps = std::mem::take(&mut self.ps);
            self.wr_line(o, &ps, self.nl);
            self.ps = ps;
        }
        Ok(())
    }
}

/// GNU sed's debug_print_char: printable ASCII as is, a few C escapes, and
/// everything else as `\o` + octal of the (sign-extended) char.
/// Where a command whose address didn't match continues: past its block.
#[inline]
fn skip_past(cmd: &Cmd, pc: usize) -> usize {
    match cmd.kind {
        Kind::BlockStart(end) => end,
        _ => pc + 1,
    }
}

/// A `y` map as a byte table, when every character in it is a single byte:
/// ASCII in a UTF-8 locale (other bytes there are parts of multibyte
/// characters, or invalid, and stay as they are), any byte otherwise.
fn byte_table(m: &std::collections::HashMap<u32, u32>) -> Option<Box<[u8; 256]>> {
    let limit = if crate::locale::utf8() { 0x80 } else { 0x100 };
    if m.iter().any(|(&k, &v)| k >= limit || v >= limit) {
        return None;
    }
    let mut t = Box::new([0u8; 256]);
    for (i, b) in t.iter_mut().enumerate() {
        *b = i as u8;
    }
    for (&k, &v) in m {
        t[k as usize] = v as u8;
    }
    Some(t)
}

fn debug_escape(data: &[u8], o: &mut Vec<u8>) {
    for &b in data {
        if (0x20..0x7f).contains(&b) && b != b'\\' {
            o.push(b);
            continue;
        }
        o.push(b'\\');
        match b {
            7 => o.push(b'a'),
            12 => o.push(b'f'),
            b'\r' => o.push(b'r'),
            b'\t' => o.push(b't'),
            11 => o.push(b'v'),
            b'\n' => o.push(b'n'),
            b'\\' => o.push(b'\\'),
            _ => o.extend_from_slice(format!("o{:03o}", b as i8 as i32 as u32).as_bytes()),
        }
    }
}

/// An output whose descriptor was closed when sed started: every write fails.
struct ClosedFd;

impl Write for ClosedFd {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::Error::from_raw_os_error(9)) // EBADF
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}


/// GNU get_backup_file_name: each `*` in the suffix is replaced by the file
/// name as given (with its directory); without `*` the suffix is appended.
fn backup_name(target: &Path, suffix: &[u8]) -> PathBuf {
    let name = target.as_os_str().as_encoded_bytes();
    let mut v = Vec::new();
    if suffix.contains(&b'*') {
        for &c in suffix {
            if c == b'*' {
                v.extend_from_slice(name);
            } else {
                v.push(c);
            }
        }
    } else {
        v.extend_from_slice(name);
        v.extend_from_slice(suffix);
    }
    os_path(&v)
}

fn run_shell(cmd: &[u8]) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::process::CommandExt;
    let r = std::process::Command::new("/bin/sh")
        .arg0("sh")
        .arg("-c")
        .arg(std::ffi::OsStr::from_bytes(cmd))
        .stdin(std::process::Stdio::inherit())
        .stderr(std::process::Stdio::inherit())
        .output();
    match r {
        Ok(o) => o.stdout,
        Err(_) => Vec::new(),
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Case {
    None,
    Upper,
    Lower,
}

fn build_replacement(out: &mut Vec<u8>, parts: &[Repl], ps: &[u8], caps: &[usize]) {
    let mut mode = Case::None;
    let mut one = Case::None;
    let simple = !parts.iter().any(|p| !matches!(p, Repl::Lit(_) | Repl::Group(_)));
    for p in parts {
        let text: &[u8] = match p {
            Repl::Lit(b) => b,
            Repl::Group(n) => {
                // a group the regex doesn't have (POSIX mode) is empty
                if 2 * n + 1 >= caps.len() {
                    continue;
                }
                let (s, e) = (caps[2 * n], caps[2 * n + 1]);
                if s == NONE || e == NONE {
                    continue;
                }
                &ps[s..e]
            }
            Repl::CaseUpper => {
                mode = Case::Upper;
                one = Case::None;
                continue;
            }
            Repl::CaseLower => {
                mode = Case::Lower;
                one = Case::None;
                continue;
            }
            Repl::OneUpper => {
                one = Case::Upper;
                continue;
            }
            Repl::OneLower => {
                one = Case::Lower;
                continue;
            }
            Repl::CaseEnd => {
                mode = Case::None;
                one = Case::None;
                continue;
            }
        };
        if simple || (mode == Case::None && one == Case::None) {
            out.extend_from_slice(text);
            continue;
        }
        let mut i = 0;
        while i < text.len() {
            let (c, l) = decode(text, i);
            let how = if one != Case::None {
                let h = one;
                one = Case::None;
                h
            } else {
                mode
            };
            match how {
                Case::None => out.extend_from_slice(&text[i..i + l]),
                Case::Upper => encode(repl_case(c, true), out),
                Case::Lower => encode(repl_case(c, false), out),
            }
            i += l;
        }
    }
}

fn list_line(ps: &[u8], width: usize, delim: u8) -> Vec<u8> {
    let mut o = Vec::with_capacity(ps.len() + 8);
    let mut col = 0;
    for &b in ps {
        let rep: Vec<u8> = match b {
            b'\\' => b"\\\\".to_vec(),
            7 => b"\\a".to_vec(),
            8 => b"\\b".to_vec(),
            12 => b"\\f".to_vec(),
            b'\n' => b"\\n".to_vec(),
            b'\r' => b"\\r".to_vec(),
            b'\t' => b"\\t".to_vec(),
            11 => b"\\v".to_vec(),
            32..=126 => vec![b],
            _ => format!("\\{:03o}", b).into_bytes(),
        };
        if width > 0 && col + rep.len() > width - 1 {
            o.push(b'\\');
            o.push(delim);
            col = 0;
        }
        col += rep.len();
        o.extend_from_slice(&rep);
    }
    o.extend_from_slice(b"$\n");
    o
}
