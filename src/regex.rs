//! Regular expressions through glibc's GNU regex API (re_compile_pattern /
//! re_search), configured so that matching behaves exactly as in GNU sed 4.9
//! (checked against it by the test suites). The configuration was written
//! from recalled knowledge of how GNU sed sets up glibc's regex, not copied
//! from its source.
//!
//! Also holds the small UTF-8 helpers used by the `y` command and case
//! conversion.

use crate::locale;
use std::cell::RefCell;
use std::ffi::{c_char, c_int, c_uint, c_ulong, CStr};

pub const NONE: usize = usize::MAX;

/// Characters that are raw (invalid UTF-8) bytes are encoded as RAW_BASE + byte.
const RAW_BASE: u32 = 0x110000;

#[derive(Debug, Clone)]
pub struct RegexError(pub String);

// ---------------------------------------------------------------------------
// glibc <regex.h>

const RE_SYNTAX_POSIX_BASIC: c_ulong = 0x10102c6;
const RE_SYNTAX_POSIX_EXTENDED: c_ulong = 0x3b2fc;
const RE_DOT_NEWLINE: c_ulong = 0x40;
const RE_DOT_NOT_NULL: c_ulong = 0x80;
const RE_HAT_LISTS_NOT_NEWLINE: c_ulong = 0x100;
const RE_LIMITED_OPS: c_ulong = 0x400;
const RE_UNMATCHED_RIGHT_PAREN_ORD: c_ulong = 0x20000;
const RE_NO_POSIX_BACKTRACKING: c_ulong = 0x40000;
const RE_NO_GNU_OPS: c_ulong = 0x80000;
const RE_ICASE: c_ulong = 0x400000;
const RE_NO_SUB: c_ulong = 0x2000000;

/// struct re_pattern_buffer: 64 bytes on 64-bit glibc. re_nsub is at offset
/// 48; the bitfields (can_be_null, regs_allocated:2, fastmap_accurate,
/// no_sub, not_bol, not_eol, newline_anchor) are in byte 56.
#[repr(C, align(8))]
struct PatternBuffer([u8; 64]);
const PB_FASTMAP: usize = 32;
const PB_NSUB: usize = 48;
const PB_BITS: usize = 56;
const BIT_NEWLINE_ANCHOR: u8 = 0x80;

#[repr(C)]
struct Registers {
    num_regs: c_uint,
    start: *mut c_int,
    end: *mut c_int,
}

extern "C" {
    static mut re_syntax_options: c_ulong;
    fn re_compile_pattern(pattern: *const c_char, length: usize, buffer: *mut PatternBuffer) -> *const c_char;
    fn re_search(
        buffer: *mut PatternBuffer,
        string: *const c_char,
        length: c_int,
        start: c_int,
        range: c_int,
        regs: *mut Registers,
    ) -> c_int;
    fn malloc(n: usize) -> *mut std::ffi::c_void;
}



/// The three levels of GNU sed's `posixicity`.
#[derive(Clone, Copy, PartialEq)]
pub enum Posix {
    /// default (GNU extensions)
    Extended,
    /// POSIXLY_CORRECT in the environment
    Correct,
    /// --posix
    Basic,
}

struct Compiled {
    pb: Box<PatternBuffer>,
    regs: Registers,
}

impl Compiled {
    fn new(pat: &[u8], syntax: c_ulong, newline_anchor: bool) -> Result<Compiled, String> {
        let mut pb = Box::new(PatternBuffer([0; 64]));
        // SAFETY: single threaded; the buffer is zeroed as re_compile_pattern
        // expects, with a 256-byte fastmap as GNU sed allocates.
        unsafe {
            let fm = malloc(256);
            pb.0[PB_FASTMAP..PB_FASTMAP + 8].copy_from_slice(&(fm as usize).to_ne_bytes());
            re_syntax_options = syntax;
            let err = re_compile_pattern(pat.as_ptr() as *const c_char, pat.len(), &mut *pb);
            if !err.is_null() {
                return Err(CStr::from_ptr(err).to_string_lossy().into_owned());
            }
        }
        // re_compile_pattern turns newline_anchor on; GNU sed sets it itself.
        if newline_anchor {
            pb.0[PB_BITS] |= BIT_NEWLINE_ANCHOR;
        } else {
            pb.0[PB_BITS] &= !BIT_NEWLINE_ANCHOR;
        }
        Ok(Compiled { pb, regs: Registers { num_regs: 0, start: std::ptr::null_mut(), end: std::ptr::null_mut() } })
    }

    fn nsub(&self) -> usize {
        usize::from_ne_bytes(self.pb.0[PB_NSUB..PB_NSUB + 8].try_into().unwrap())
    }

    /// re_search over `t[..len]` starting at `start`. Returns the match
    /// start and fills the registers when `regs`.
    fn search(&mut self, t: &[u8], start: usize, regs: bool) -> Option<usize> {
        let len = t.len();
        let rp: *mut Registers = if regs { &mut self.regs } else { std::ptr::null_mut() };
        // SAFETY: the pattern was compiled; registers are managed by glibc
        // (REGS_UNALLOCATED at first, then reallocated by glibc).
        let r = unsafe {
            re_search(
                &mut *self.pb,
                t.as_ptr() as *const c_char,
                len as c_int,
                start as c_int,
                (len - start) as c_int,
                rp,
            )
        };
        if r >= 0 {
            Some(r as usize)
        } else {
            None
        }
    }

    fn caps(&self, out: &mut Vec<usize>, offset: usize) {
        for i in 0..self.regs.num_regs as usize {
            // SAFETY: glibc allocated num_regs entries.
            let (s, e) = unsafe { (*self.regs.start.add(i), *self.regs.end.add(i)) };
            if s < 0 || e < 0 {
                out.push(NONE);
                out.push(NONE);
            } else {
                out.push(s as usize + offset);
                out.push(e as usize + offset);
            }
        }
    }
}

pub struct Regex {
    pat: Vec<u8>,
    syntax: c_ulong,
    multiline: bool,
    /// line delimiter of the input (b'\n', or 0 with -z)
    delim: u8,
    begline: bool,
    /// the pattern is a plain ASCII string with no regex syntax, so its
    /// leftmost-longest match is its first occurrence: found without the
    /// regex engine (see is_plain_literal)
    literal: bool,
    endline: bool,
    nsub: usize,
    /// compiled with RE_NO_SUB (addresses), as GNU sed does
    nosub: bool,
    rx: RefCell<Compiled>,
    /// the same pattern with subexpressions, compiled on demand
    rx_sub: RefCell<Option<Compiled>>,
    /// a copy that cannot match across a newline, for whole-buffer
    /// pre-searches (compiled on demand; inner None: failed to compile)
    rx_block: RefCell<Option<Option<Compiled>>>,
    /// a literal every match contains (see must.rs); None: unknown
    must: Option<crate::must::Needle>,
    /// or: literals at least one of which every match contains (empty:
    /// unknown)
    any: Vec<crate::must::Needle>,
}

/// The regex syntax bits that give GNU sed's matching behaviour.
fn syntax_bits(ere: bool, icase: bool, multiline: bool, posix: Posix, nosub: bool) -> c_ulong {
    let mut s = if ere { RE_SYNTAX_POSIX_EXTENDED } else { RE_SYNTAX_POSIX_BASIC };
    s &= !RE_DOT_NOT_NULL;
    s |= RE_NO_POSIX_BACKTRACKING;
    match posix {
        Posix::Extended => s &= !RE_UNMATCHED_RIGHT_PAREN_ORD,
        Posix::Correct => s |= RE_UNMATCHED_RIGHT_PAREN_ORD,
        Posix::Basic => {
            s |= RE_UNMATCHED_RIGHT_PAREN_ORD | RE_NO_GNU_OPS;
            if !ere {
                s |= RE_LIMITED_OPS;
            }
        }
    }
    if icase {
        s |= RE_ICASE;
    }
    if nosub {
        s |= RE_NO_SUB;
    }
    if multiline {
        s &= !RE_DOT_NEWLINE;
        s |= RE_HAT_LISTS_NOT_NEWLINE;
    }
    s
}

impl Regex {
    /// `pat` is the regex text as glibc gets it, after the parser's
    /// delimiter and escape processing. `needed_sub`: whether the caller
    /// needs subexpressions (false for addresses).
    pub fn new(
        pat: &[u8],
        ere: bool,
        icase: bool,
        multiline: bool,
        posix: Posix,
        null_data: bool,
        needed_sub: bool,
    ) -> Result<Regex, RegexError> {
        let delim = if null_data { 0 } else { b'\n' };
        let syntax = syntax_bits(ere, icase, multiline, posix, !needed_sub);
        let rx = Compiled::new(pat, syntax, delim == b'\n' && multiline).map_err(RegexError)?;
        // required literals (must.rs): case-sensitive patterns only, and not
        // for a --posix BRE, where \| \+ \? are plain characters
        let analyze = !icase && (ere || !matches!(posix, Posix::Basic));
        let literal = !icase && is_plain_literal(pat, ere);
        Ok(Regex {
            pat: pat.to_vec(),
            syntax,
            multiline,
            delim,
            begline: pat == b"^",
            literal,
            endline: pat == b"$",
            nsub: rx.nsub(),
            nosub: !needed_sub,
            rx: RefCell::new(rx),
            rx_sub: RefCell::new(None),
            rx_block: RefCell::new(None),
            must: if literal {
                Some(crate::must::Needle::new(pat.to_vec()))
            } else if analyze {
                crate::must::must_literal(pat, ere).map(crate::must::Needle::new)
            } else {
                None
            },
            any: if !analyze { Vec::new() } else { crate::must::must_set(pat, ere).unwrap_or_default().into_iter().map(crate::must::Needle::new).collect() },
        })
    }

    /// Whether `block_search` gives a safe answer for this pattern: no
    /// backreferences, no buffer anchors (\` \'), not GNU's special `^`/`$`,
    /// and newline-delimited input.
    pub fn block_search_ok(&self) -> bool {
        if self.begline || self.endline || self.delim != b'\n' {
            return false;
        }
        let p = &self.pat;
        let mut i = 0;
        while i + 1 < p.len() {
            if p[i] == b'\\' {
                let c = p[i + 1];
                if c == b'`' || c == b'\'' || c.is_ascii_digit() {
                    return false;
                }
                i += 2;
            } else {
                i += 1;
            }
        }
        true
    }

    /// Start of the first possible match in `block`, a run of whole
    /// newline-terminated lines. The copy of the pattern used here cannot
    /// match across a newline and treats newlines as line boundaries, so every
    /// line that would match on its own is found (extra candidates are fine:
    /// the caller then processes those lines normally). None: no line in the
    /// block can match.
    pub fn block_search(&self, block: &[u8]) -> Option<usize> {
        if let Some(m) = &self.must {
            // every match contains it, so its first occurrence is in (or
            // before) the first line that could match
            return m.find(block);
        }
        if !self.any.is_empty() {
            // the first occurrence of any of them
            return self.any.iter().filter_map(|n| n.find(block)).min();
        }
        let mut cell = self.rx_block.borrow_mut();
        if cell.is_none() {
            let syn = (self.syntax | RE_NO_SUB | RE_HAT_LISTS_NOT_NEWLINE) & !RE_DOT_NEWLINE;
            *cell = Some(Compiled::new(&self.pat, syn, true).ok());
        }
        match cell.as_mut().unwrap() {
            Some(rx) => rx.search(block, 0, false),
            None => Some(0),
        }
    }

    pub fn ngroups(&self) -> usize {
        self.nsub
    }

    /// What compiled code needs to compile the same regex in C (aot/):
    /// the pattern, the syntax bits (without RE_NO_SUB: compiled code always
    /// asks for registers), M, the required literal if known, whether it is
    /// a plain literal, and the set of literals one of which is required.
    pub fn c_spec(&self) -> (&[u8], u64, bool, Option<&[u8]>, bool, Vec<&[u8]>) {
        let any = self.any.iter().map(|n| &n.bytes[..]).collect();
        (&self.pat, (self.syntax & !RE_NO_SUB) as u64, self.multiline, self.must.as_ref().map(|n| &n.bytes[..]), self.literal, any)
    }

    /// Address matching: no registers needed (GNU passes none).
    pub fn is_match(&self, text: &[u8]) -> bool {
        let mut none = Vec::new(); // stays unallocated: no registers asked for
        self.run(text, 0, false, &mut none)
    }

    /// Search from `from`, behaving as GNU sed's matching does. Returns capture slots (2
    /// per group, group 0 = whole match, NONE when unset).
    /// Fills `caps` (reused by the caller across calls, so that searching
    /// allocates nothing in the steady state, as GNU sed's reuse of the
    /// regex registers does). Returns whether there was a match.
    pub fn search_into(&self, buf: &[u8], from: usize, caps: &mut Vec<usize>) -> bool {
        self.run(buf, from, true, caps)
    }

    fn run(&self, buf: &[u8], from: usize, regs: bool, caps: &mut Vec<usize>) -> bool {
        if from > buf.len() {
            return false;
        }
        let ncaps = 2 * (self.nsub + 1);
        // Optimized handling of the patterns "^" and "$", as in GNU sed
        // (observable: e.g. `N;s/^/X/g` only touches the buffer start).
        if self.begline || self.endline {
            let offset = if self.endline {
                let p = if self.multiline { memchr(self.delim, &buf[from..]).map(|i| i + from) } else { None };
                p.unwrap_or(buf.len())
            } else if from == 0 {
                0
            } else if !self.multiline {
                return false;
            } else if buf[from - 1] == self.delim {
                from
            } else {
                match memchr(self.delim, &buf[from..]) {
                    Some(i) => i + from + 1,
                    None => return false,
                }
            };
            if regs {
                caps.clear();
                caps.resize(ncaps, NONE);
                caps[0] = offset;
                caps[1] = offset;
            }
            return true;
        }
        if self.literal {
            let Some(m) = &self.must else { return false };
            return match m.find(&buf[from..]) {
                Some(i) => {
                    if regs {
                        caps.clear();
                        caps.resize(ncaps, NONE);
                        caps[0] = from + i;
                        caps[1] = from + i + m.bytes.len();
                    }
                    true
                }
                None => false,
            };
        }
        // no match can start at or after `from` unless the required literal
        // occurs there (a cheap stand-in for GNU sed's DFA pre-filter)
        if let Some(m) = &self.must {
            if m.find(&buf[from..]).is_none() {
                return false;
            }
        }
        if !self.any.is_empty() && !self.any.iter().any(|n| n.find(&buf[from..]).is_some()) {
            return false;
        }
        let mut cell_sub;
        let mut cell;
        let rx: &mut Compiled = if regs && self.nosub {
            // an address regex reused by s//.../: GNU recompiles it with
            // subexpressions
            cell_sub = self.rx_sub.borrow_mut();
            if cell_sub.is_none() {
                let syn = self.syntax & !RE_NO_SUB;
                match Compiled::new(&self.pat, syn, self.delim == b'\n' && self.multiline) {
                    Ok(c) => *cell_sub = Some(c),
                    Err(_) => return false,
                }
            }
            cell_sub.as_mut().unwrap()
        } else {
            cell = self.rx.borrow_mut();
            &mut cell
        };
        caps.clear();
        if self.multiline && self.delim != b'\n' {
            // -z with M: glibc's newline_anchor only knows '\n', so GNU sed
            // searches each delimiter-separated line in turn.
            let mut beg = 0;
            if from > 0 {
                if let Some(p) = memrchr(self.delim, &buf[..from]) {
                    beg = p + 1;
                }
            }
            let mut start = from;
            loop {
                let end = memchr(self.delim, &buf[start..]).map(|i| i + start).unwrap_or(buf.len());
                if rx.search(&buf[beg..end], start - beg, regs).is_some() {
                    if regs {
                        rx.caps(caps, beg);
                    }
                    break;
                }
                if end == buf.len() {
                    return false;
                }
                beg = end + 1;
                start = end + 1;
            }
        } else {
            if rx.search(buf, from, regs).is_none() {
                return false;
            }
            if regs {
                rx.caps(caps, 0);
            }
        }
        if regs {
            caps.resize(ncaps.max(caps.len()), NONE);
        }
        true
    }
}

/// Whether `pat` (as given to glibc) is a plain string: printable ASCII or
/// newline, with none of the characters that mean something in a BRE
/// (`\ . [ ] * ^ $`) or, for an ERE, also `+ ? ( ) { } |`. Matching it is
/// finding it: ASCII can't match inside a multibyte character, there is no
/// case folding (the caller excludes I), and nothing can be empty.
fn is_plain_literal(pat: &[u8], ere: bool) -> bool {
    !pat.is_empty()
        && pat.iter().all(|&c| {
            (c == b'\n' || (0x20..0x7f).contains(&c))
                && !matches!(c, b'\\' | b'.' | b'[' | b']' | b'*' | b'^' | b'$')
                && !(ere && matches!(c, b'+' | b'?' | b'(' | b')' | b'{' | b'}' | b'|'))
        })
}

fn memchr(b: u8, s: &[u8]) -> Option<usize> {
    s.iter().position(|&x| x == b)
}

fn memrchr(b: u8, s: &[u8]) -> Option<usize> {
    s.iter().rposition(|&x| x == b)
}

// ---------------------------------------------------------------------------
// Escape processing for regexes, as GNU sed behaves: escapes that produce a
// character are replaced by it, raw (a produced `.` is special, as in GNU
// sed); the rest is left for the regex compiler.

fn simple_escape(c: u8) -> Option<u8> {
    Some(match c {
        b'a' => 0x07,
        b'f' => 0x0c,
        b'n' => b'\n',
        b'r' => b'\r',
        b't' => b'\t',
        b'v' => 0x0b,
        _ => return None,
    })
}

pub fn normalize_regex(s: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' && i + 1 < s.len() {
            let c = s[i + 1];
            if let Some(x) = simple_escape(c) {
                out.push(x);
                i += 2;
                continue;
            }
            match c {
                b'c' if i + 2 < s.len() => {
                    out.push(s[i + 2].to_ascii_uppercase() ^ 0x40);
                    i += 3;
                    continue;
                }
                b'd' | b'o' | b'x' => {
                    let (radix, max) = match c {
                        b'd' => (10, 3),
                        b'o' => (8, 3),
                        _ => (16, 2),
                    };
                    match parse_radix(s, i + 2, radix, max) {
                        Some((v, used)) => {
                            out.push(v as u8);
                            i += 2 + used;
                        }
                        None => {
                            // GNU convert_number: no digits gives the letter
                            out.push(c);
                            i += 2;
                        }
                    }
                    continue;
                }
                _ => {}
            }
            out.push(b'\\');
            out.push(c);
            i += 2;
            continue;
        }
        out.push(s[i]);
        i += 1;
    }
    out
}

/// Parse up to `maxlen` digits in `radix` at `p[i..]`. Returns (value, len).
pub fn parse_radix(p: &[u8], i: usize, radix: u32, maxlen: usize) -> Option<(u32, usize)> {
    let mut v = 0u32;
    let mut l = 0;
    while l < maxlen && i + l < p.len() {
        match (p[i + l] as char).to_digit(radix) {
            Some(d) => {
                v = v * radix + d;
                l += 1;
            }
            None => break,
        }
    }
    if l == 0 {
        None
    } else {
        Some((v, l))
    }
}

// ---------------------------------------------------------------------------
// Character helpers (y command, case conversion)

/// Decode one character at `i`. Returns (char code, byte length).
/// In a non-UTF-8 locale every byte is a character.
#[inline]
pub fn decode(t: &[u8], i: usize) -> (u32, usize) {
    let b0 = t[i];
    if b0 < 0x80 || !locale::utf8() {
        return (b0 as u32, 1);
    }
    let (len, init) = if b0 & 0xE0 == 0xC0 {
        (2, (b0 & 0x1F) as u32)
    } else if b0 & 0xF0 == 0xE0 {
        (3, (b0 & 0x0F) as u32)
    } else if b0 & 0xF8 == 0xF0 {
        (4, (b0 & 0x07) as u32)
    } else {
        return (RAW_BASE + b0 as u32, 1);
    };
    if i + len > t.len() {
        return (RAW_BASE + b0 as u32, 1);
    }
    let mut c = init;
    for k in 1..len {
        let b = t[i + k];
        if b & 0xC0 != 0x80 {
            return (RAW_BASE + b0 as u32, 1);
        }
        c = (c << 6) | (b & 0x3F) as u32;
    }
    let min = match len {
        2 => 0x80,
        3 => 0x800,
        _ => 0x10000,
    };
    if c < min || c > 0x10FFFF || (0xD800..=0xDFFF).contains(&c) {
        return (RAW_BASE + b0 as u32, 1);
    }
    (c, len)
}

pub fn encode(c: u32, out: &mut Vec<u8>) {
    if c >= RAW_BASE {
        out.push((c - RAW_BASE) as u8);
    } else if !locale::utf8() {
        out.push(c as u8);
    } else if let Some(ch) = char::from_u32(c) {
        let mut buf = [0u8; 4];
        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
    }
}
