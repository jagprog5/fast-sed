//! Parsing of sed scripts into a flat command list.

use crate::regex::{normalize_regex, parse_radix, Posix, Regex};
use std::collections::HashMap;
use std::rc::Rc;

/// A regex reference; `None` means "the last regex used" (empty regex).
#[derive(Clone)]
pub struct Re {
    pub re: Option<Rc<Regex>>,
    /// `/regex/` as printed by --debug.
    pub disp: Vec<u8>,
}

/// Render a regex the way GNU sed's --debug does: newline as `\n`,
/// backslash doubled, `/` escaped.
fn regex_disp(pat: &[u8]) -> Vec<u8> {
    let mut o = vec![b'/'];
    let mut i = 0;
    while i < pat.len() {
        let c = pat[i];
        if c == b'\\' && i + 1 < pat.len() && pat[i + 1] == b'n' {
            o.extend_from_slice(b"\\n");
            i += 2;
            continue;
        }
        match c {
            b'\n' => o.extend_from_slice(b"\\n"),
            b'\\' => o.extend_from_slice(b"\\\\"),
            b'/' => o.extend_from_slice(b"\\/"),
            _ => o.push(c),
        }
        i += 1;
    }
    o.push(b'/');
    o
}

#[derive(Clone)]
pub enum Addr {
    Line(usize),
    Last,
    Regex(Re),
    Step(usize, usize),
    Zero,
}

#[derive(Clone)]
pub enum Addr2 {
    Line(usize),
    Last,
    Regex(Re),
    Plus(usize),
    Tilde(usize),
}

pub enum Repl {
    Lit(Vec<u8>),
    Group(usize),
    CaseUpper,
    CaseLower,
    OneUpper,
    OneLower,
    CaseEnd,
}

pub struct Subst {
    pub re: Re,
    pub repl: Vec<Repl>,
    pub global: bool,
    pub nth: usize,
    /// 0: no `p`; 1: `p`; 2: `p` after `e` (the order of the two matters)
    pub print: usize,
    pub eval: bool,
    pub wfile: Option<usize>,
    /// the highest group the replacement refers to
    pub max_group: usize,
}

pub enum Kind {
    BlockStart(usize),
    BlockEnd,
    LineNum,
    Append(Vec<u8>),
    Insert(Vec<u8>),
    Change(Vec<u8>),
    Branch(usize),
    BranchIf(usize),
    BranchIfNot(usize),
    Label,
    Delete,
    DeleteFirst,
    Exec(Vec<u8>),
    FileName,
    Get,
    GetAppend,
    Hold,
    HoldAppend,
    List(Option<usize>),
    Next,
    NextAppend,
    Print,
    PrintFirst,
    Quit(i32),
    QuitSilent(i32),
    ReadFile(Vec<u8>),
    ReadLine(usize),
    Subst(Box<Subst>),
    Write(usize),
    WriteFirst(usize),
    Exchange,
    /// `L`: accepted by the parser, fails when executed (GNU 4.9)
    BadL,
    Translit(HashMap<u32, u32>),
    Zap,
    Nop,
}

pub struct Cmd {
    pub a1: Option<Addr>,
    pub a2: Option<Addr2>,
    pub negate: bool,
    pub kind: Kind,
    /// Canonical form of the command for --debug.
    pub disp: Vec<u8>,
}

pub struct Script {
    pub cmds: Vec<Cmd>,
    /// Output file names for w/W/s///w, by index.
    pub wfiles: Vec<Vec<u8>>,
    /// The output files, opened while parsing (None: /dev/stdout, /dev/stderr).
    pub whandles: std::cell::RefCell<Vec<Option<std::fs::File>>>,
    /// Input file names for R, by index.
    pub rfiles: Vec<Vec<u8>>,
    pub quiet: bool,
    /// Location used for the runtime "no previous regular expression" error.
    pub last_loc: String,
}

/// Where a chunk of the script came from (for error messages).
pub enum Origin {
    Expr(usize),
    File(String),
}

pub struct Chunk {
    pub start: usize,
    pub origin: Origin,
    /// -E / --posix / --sandbox as they were when this piece was given
    pub ere: bool,
    /// 0: GNU extensions, 1: POSIXLY_CORRECT, 2: --posix
    pub posix: u8,
    pub sandbox: bool,
}

/// Whole-run options (per-piece ones such as -E are in `Chunk`).
pub struct Options {
    pub null_data: bool,
}

pub struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    chunks: &'a [Chunk],
    opts: &'a Options,
    cmds: Vec<Cmd>,
    wfiles: Vec<Vec<u8>>,
    whandles: Vec<Option<std::fs::File>>,
    rfiles: Vec<Vec<u8>>,
    labels: HashMap<Vec<u8>, usize>,
    jumps: Vec<(usize, Vec<u8>)>,
    blocks: Vec<(usize, usize)>,
    seen_regex: bool,
    /// Raw argument of the command being parsed (label, number, file name),
    /// for --debug display.
    last_arg: Vec<u8>,
    /// Display parts of the s/y command being parsed.
    last_disp: Vec<u8>,
    cmd_start: usize,
    /// parse only up to the end (no final checks): used to report errors in
    /// earlier pieces before a later -f file fails to open
    partial: bool,
}

pub struct ParseError {
    pub msg: String,
    pub status: i32,
}

type PResult<T> = Result<T, ParseError>;

fn is_space(c: u8) -> bool {
    c == b' ' || c == b'\t' || c == b'\r' || c == 0x0b || c == 0x0c
}

/// Convert escape sequences in text for a/i/c: backslash removal plus the
/// GNU escapes.
pub fn text_escapes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len());
    let mut i = 0;
    while i < raw.len() {
        let c = raw[i];
        if c == b'\\' && i + 1 < raw.len() {
            let e = raw[i + 1];
            i += 2;
            if let Some((bytes, used)) = common_escape(e, raw, i) {
                out.extend_from_slice(&bytes);
                i += used;
            } else {
                out.push(e);
            }
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

/// Common GNU escapes: \a \f \n \r \t \v \cX \dNNN \oNNN \xHH.
/// `e` is the char after the backslash, `rest` starts at `i`.
/// Returns produced bytes and number of extra bytes consumed after `e`.
pub fn common_escape(e: u8, s: &[u8], i: usize) -> Option<(Vec<u8>, usize)> {
    match e {
        b'a' => Some((vec![7], 0)),
        b'f' => Some((vec![12], 0)),
        b'n' => Some((vec![b'\n'], 0)),
        b'r' => Some((vec![b'\r'], 0)),
        b't' => Some((vec![b'\t'], 0)),
        b'v' => Some((vec![11], 0)),
        b'c' => {
            if i < s.len() {
                Some((vec![s[i].to_ascii_uppercase() ^ 0x40], 1))
            } else {
                None
            }
        }
        b'd' => parse_radix(s, i, 10, 3).map(|(v, l)| (vec![v as u8], l)),
        b'o' => parse_radix(s, i, 8, 3).map(|(v, l)| (vec![v as u8], l)),
        b'x' => parse_radix(s, i, 16, 2).map(|(v, l)| (vec![v as u8], l)),
        _ => None,
    }
}

impl<'a> Parser<'a> {
    pub fn new(s: &'a [u8], chunks: &'a [Chunk], opts: &'a Options) -> Self {
        Parser {
            s,
            i: 0,
            chunks,
            opts,
            cmds: Vec::new(),
            wfiles: Vec::new(),
            whandles: Vec::new(),
            rfiles: Vec::new(),
            labels: HashMap::new(),
            jumps: Vec::new(),
            blocks: Vec::new(),
            seen_regex: false,
            last_arg: Vec::new(),
            last_disp: Vec::new(),
            cmd_start: 0,
            partial: false,
        }
    }

    fn location(&self, pos: usize) -> String {
        let mut idx = 0;
        for (k, c) in self.chunks.iter().enumerate() {
            if c.start <= pos {
                idx = k;
            }
        }
        let c = &self.chunks[idx];
        match &c.origin {
            Origin::Expr(n) => format!("-e expression #{}, char {}", n, pos - c.start),
            Origin::File(name) => {
                let end = pos.min(self.s.len());
                let line = self.s[c.start..end].iter().filter(|&&b| b == b'\n').count() + 1;
                format!("file {} line {}", name, line)
            }
        }
    }

    /// --posix: GNU extensions are disabled while parsing.
    fn posix(&self) -> bool {
        self.chunk().posix == 2
    }

    fn chunk(&self) -> &Chunk {
        let mut idx = 0;
        for (k, c) in self.chunks.iter().enumerate() {
            if c.start <= self.cmd_start {
                idx = k;
            }
        }
        &self.chunks[idx]
    }

    fn bad(&self, msg: &str) -> ParseError {
        ParseError { msg: format!("{}: {}", self.location(self.i), msg), status: 1 }
    }

    fn peek(&self) -> Option<u8> {
        self.s.get(self.i).copied()
    }

    fn getc(&mut self) -> Option<u8> {
        let c = self.s.get(self.i).copied();
        if c.is_some() {
            self.i += 1;
        }
        c
    }

    fn skip_ws(&mut self) {
        while let Some(c) = self.peek() {
            if is_space(c) {
                self.i += 1;
            } else {
                break;
            }
        }
    }

    pub fn set_partial(&mut self) {
        self.partial = true;
    }

    pub fn parse(mut self) -> PResult<Script> {
        let mut quiet = false;
        if self.s.starts_with(b"#n") {
            quiet = true;
        }
        loop {
            // skip whitespace, newlines and semicolons
            while let Some(c) = self.peek() {
                if is_space(c) || c == b'\n' || c == b';' {
                    self.i += 1;
                } else {
                    break;
                }
            }
            if self.peek().is_none() {
                break;
            }
            self.parse_command()?;
        }
        if self.partial {
            return Err(ParseError { msg: String::new(), status: 0 });
        }
        if let Some(&(_, at)) = self.blocks.last() {
            let mut idx = 0;
            for (k, c) in self.chunks.iter().enumerate() {
                if c.start < at {
                    idx = k;
                }
            }
            let c = &self.chunks[idx];
            let loc = match &c.origin {
                Origin::Expr(n) => format!("-e expression #{}, char 0", n),
                Origin::File(name) => {
                    let line = self.s[c.start..at].iter().filter(|&&b| b == b'\n').count() + 1;
                    format!("file {} line {}", name, line)
                }
            };
            return Err(ParseError { msg: format!("{}: unmatched `{{'", loc), status: 1 });
        }
        for (ci, label) in std::mem::take(&mut self.jumps) {
            let target = if label.is_empty() {
                self.cmds.len()
            } else {
                match self.labels.get(&label) {
                    Some(&t) => t,
                    None => {
                        return Err(ParseError {
                            msg: format!(
                                "can't find label for jump to `{}'",
                                String::from_utf8_lossy(&label)
                            ),
                            status: 4,
                        })
                    }
                }
            };
            match &mut self.cmds[ci].kind {
                Kind::Branch(t) | Kind::BranchIf(t) | Kind::BranchIfNot(t) => *t = target,
                _ => unreachable!(),
            }
        }
        Ok(Script {
            cmds: self.cmds,
            wfiles: self.wfiles,
            whandles: std::cell::RefCell::new(self.whandles),
            rfiles: self.rfiles,
            quiet,
            last_loc: String::new(),
        })
    }

    /// A decimal number. Too many digits wrap around (modulo 2^64), as GNU
    /// sed's in_integer does, rather than stopping at the maximum.
    fn parse_number(&mut self) -> Option<usize> {
        let s = self.i;
        let mut v: usize = 0;
        while let Some(c) = self.peek() {
            if c.is_ascii_digit() {
                v = v.wrapping_mul(10).wrapping_add((c - b'0') as usize);
                self.i += 1;
            } else {
                break;
            }
        }
        if self.i == s {
            None
        } else {
            Some(v)
        }
    }

    fn parse_regex_addr(&mut self, delim: u8) -> PResult<Re> {
        let pat = match self.match_slash(delim, true) {
            Some(p) => p,
            None => return Err(self.bad("unterminated address regex")),
        };
        let mut icase = false;
        let mut ml = false;
        if !self.posix() {
            loop {
                let save = self.i;
                self.skip_ws();
                match self.peek() {
                    Some(b'I') => {
                        icase = true;
                        self.i += 1;
                    }
                    Some(b'M') => {
                        ml = true;
                        self.i += 1;
                    }
                    _ => {
                        self.i = save;
                        break;
                    }
                }
            }
        }
        let mut re = self.compile_regex(&pat, icase, ml, false)?;
        if icase {
            re.disp.push(b'I');
        }
        if ml {
            re.disp.push(b'M');
        }
        Ok(re)
    }

    fn compile_regex(&mut self, pat: &[u8], icase: bool, ml: bool, needed_sub: bool) -> PResult<Re> {
        if pat.is_empty() {
            if icase || ml {
                return Err(self.bad("cannot specify modifiers on empty regexp"));
            }
            return Ok(Re { re: None, disp: b"//".to_vec() });
        }
        self.seen_regex = true;
        let posix = match self.chunk().posix {
            0 => Posix::Extended,
            1 => Posix::Correct,
            _ => Posix::Basic,
        };
        let norm = normalize_regex(pat);
        match Regex::new(&norm, self.chunk().ere, icase, ml, posix, self.opts.null_data, needed_sub) {
            Ok(r) => Ok(Re { re: Some(Rc::new(r)), disp: regex_disp(pat) }),
            Err(e) => Err(self.bad(&e.0)),
        }
    }

    fn parse_addr1(&mut self) -> PResult<Option<Addr>> {
        match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let n = self.parse_number().unwrap();
                if self.peek() == Some(b'~') && !self.posix() {
                    self.i += 1;
                    self.skip_ws();
                    let step = self.parse_number().unwrap_or(0);
                    if step == 0 {
                        return Ok(Some(if n == 0 { Addr::Zero } else { Addr::Line(n) }));
                    }
                    return Ok(Some(Addr::Step(n, step)));
                }
                if n == 0 {
                    return Ok(Some(Addr::Zero));
                }
                Ok(Some(Addr::Line(n)))
            }
            Some(b'$') => {
                self.i += 1;
                Ok(Some(Addr::Last))
            }
            Some(b'/') => {
                self.i += 1;
                Ok(Some(Addr::Regex(self.parse_regex_addr(b'/')?)))
            }
            Some(b'\\') => {
                self.i += 1;
                match self.getc() {
                    Some(d) if d != b'\n' && d != b'\\' => {
                        Ok(Some(Addr::Regex(self.parse_regex_addr(d)?)))
                    }
                    _ => Err(self.bad("unexpected `,'")),
                }
            }
            Some(b'+') | Some(b'~') => {
                self.i += 1;
                let _ = self.parse_number();
                Err(self.bad("invalid usage of +N or ~N as first address"))
            }
            _ => Ok(None),
        }
    }

    fn parse_addr2(&mut self) -> PResult<Option<Addr2>> {
        match self.peek() {
            Some(c) if c.is_ascii_digit() => {
                let n = self.parse_number().unwrap();
                Ok(Some(Addr2::Line(n)))
            }
            Some(b'+') | Some(b'~') if !self.posix() => {
                let c = self.getc().unwrap();
                self.skip_ws();
                // GNU in_integer: a missing number is 0
                let n = self.parse_number().unwrap_or(0);
                Ok(Some(if c == b'+' { Addr2::Plus(n) } else { Addr2::Tilde(n) }))
            }
            Some(b'$') => {
                self.i += 1;
                Ok(Some(Addr2::Last))
            }
            Some(b'/') => {
                self.i += 1;
                Ok(Some(Addr2::Regex(self.parse_regex_addr(b'/')?)))
            }
            Some(b'\\') => {
                self.i += 1;
                match self.getc() {
                    Some(d) if d != b'\n' && d != b'\\' => {
                        Ok(Some(Addr2::Regex(self.parse_regex_addr(d)?)))
                    }
                    _ => Err(self.bad("unexpected `,'")),
                }
            }
            _ => Ok(None),
        }
    }

    /// After a command: only whitespace, then ; newline # } or EOF.
    fn end_of_cmd(&mut self) -> PResult<()> {
        self.skip_ws();
        match self.peek() {
            None | Some(b'\n') | Some(b';') => {
                if self.peek().is_some() {
                    self.i += 1;
                }
                Ok(())
            }
            Some(b'#') | Some(b'}') => Ok(()),
            Some(_) => {
                self.i += 1;
                Err(self.bad("extra characters after command"))
            }
        }
    }

    fn read_label(&mut self) -> Vec<u8> {
        self.skip_ws();
        let mut v = Vec::new();
        while let Some(c) = self.peek() {
            if c == b'\n' || c == b';' || c == b'}' || c == b'#' || is_space(c) {
                break;
            }
            v.push(c);
            self.i += 1;
        }
        v
    }

    fn read_filename(&mut self) -> Vec<u8> {
        self.skip_ws();
        let mut v = Vec::new();
        while let Some(c) = self.peek() {
            if c == b'\n' {
                break;
            }
            v.push(c);
            self.i += 1;
        }
        v
    }

    /// Register an output file. GNU opens (truncates) it right away, while
    /// parsing, so open errors come before later syntax errors.
    fn wfile(&mut self, name: Vec<u8>) -> PResult<usize> {
        if let Some(p) = self.wfiles.iter().position(|n| *n == name) {
            return Ok(p);
        }
        let handle = if name == b"/dev/stdout" || name == b"/dev/stderr" {
            None
        } else {
            match std::fs::File::create(crate::exec::os_path(&name)) {
                Ok(f) => Some(f),
                Err(e) => {
                    return Err(ParseError {
                        msg: format!(
                            "couldn't open file {}: {}",
                            String::from_utf8_lossy(&name),
                            crate::exec::errstr(&e)
                        ),
                        status: 4,
                    })
                }
            }
        };
        self.wfiles.push(name);
        self.whandles.push(handle);
        Ok(self.wfiles.len() - 1)
    }

    /// Read text argument of a/i/c (GNU semantics).
    fn read_text(&mut self) -> PResult<Vec<u8>> {
        self.skip_ws();
        let mut raw = Vec::new();
        match self.getc() {
            None => return Err(self.bad("expected \\ after `a', `c' or `i'")),
            Some(b'\\') => match self.getc() {
                None => return Ok(Vec::new()),
                Some(b'\n') => {}
                // one-liner `a\text`: the char is kept raw (a backslash
                // here combines with the following char as an escape)
                Some(c) => raw.push(c),
            },
            Some(_) => {
                if self.posix() {
                    return Err(self.bad("expected \\ after `a', `c' or `i'"));
                }
                self.i -= 1
            }
        }
        loop {
            match self.getc() {
                None => break,
                Some(b'\n') => break,
                Some(b'\\') => match self.getc() {
                    None => break,
                    Some(c) => {
                        raw.push(b'\\');
                        raw.push(c);
                    }
                },
                Some(c) => raw.push(c),
            }
        }
        raw.push(b'\n');
        Ok(text_escapes(&raw))
    }

    /// Read a delimited section (regex or replacement). Returns None if
    /// unterminated. For regexes, bracket expressions are copied verbatim.
    fn match_slash(&mut self, delim: u8, regex: bool) -> Option<Vec<u8>> {
        let mut b = Vec::new();
        loop {
            let c = self.getc()?;
            if c == b'\n' {
                // (in a replacement too, a newline must be escaped)
                self.i -= 1;
                return None;
            }
            if c == delim {
                return Some(b);
            }
            if c == b'\\' {
                let c2 = self.getc()?;
                if c2 == delim {
                    if !regex && c2 == b'&' {
                        b.push(b'\\');
                    }
                    b.push(c2);
                } else if c2 == b'\n' {
                    if regex {
                        b.push(b'\\');
                        b.push(b'n');
                    } else {
                        b.push(b'\n');
                    }
                } else if c2 == b'n' && regex {
                    b.push(b'\\');
                    b.push(b'n');
                } else {
                    b.push(b'\\');
                    b.push(c2);
                }
                continue;
            }
            if c == b'[' && regex {
                // copy a bracket expression verbatim
                b.push(c);
                if self.peek() == Some(b'^') {
                    b.push(b'^');
                    self.i += 1;
                }
                if self.peek() == Some(b']') {
                    b.push(b']');
                    self.i += 1;
                }
                let mut ok = false;
                while let Some(x) = self.peek() {
                    if x == b'\n' {
                        break;
                    }
                    if x == b'[' {
                        if let Some(&k) = self.s.get(self.i + 1) {
                            if k == b':' || k == b'=' || k == b'.' {
                                // copy through closing k]
                                let mut j = self.i + 2;
                                let mut found = None;
                                while j + 1 < self.s.len() && self.s[j] != b'\n' {
                                    if self.s[j] == k && self.s[j + 1] == b']' {
                                        found = Some(j + 2);
                                        break;
                                    }
                                    j += 1;
                                }
                                match found {
                                    Some(end) => {
                                        b.extend_from_slice(&self.s[self.i..end]);
                                        self.i = end;
                                        continue;
                                    }
                                    // GNU's delimiter scan skips the whole
                                    // [: :] item; unclosed means unterminated
                                    None => {
                                        while self.i < self.s.len() && self.s[self.i] != b'\n' {
                                            self.i += 1;
                                        }
                                        return None;
                                    }
                                }
                            }
                        }
                    }
                    b.push(x);
                    self.i += 1;
                    if x == b']' {
                        ok = true;
                        break;
                    }
                }
                if !ok {
                    return None;
                }
                continue;
            }
            b.push(c);
        }
    }

    fn parse_command(&mut self) -> PResult<()> {
        // options in effect are those of the piece the command starts in
        self.cmd_start = self.i;
        let a1 = self.parse_addr1()?;
        let mut a2 = None;
        if a1.is_some() {
            self.skip_ws();
            if self.peek() == Some(b',') {
                self.i += 1;
                self.skip_ws();
                a2 = self.parse_addr2()?;
                if a2.is_none() {
                    if self.peek().is_some() {
                        self.i += 1;
                    }
                    return Err(self.bad("unexpected `,'"));
                }
            }
        }
        self.skip_ws();
        let mut negate = false;
        if self.peek() == Some(b'!') {
            self.i += 1;
            negate = true;
            if let Some(Addr::Zero) = a1 {
                // GNU checks line 0 right after reading the `!`
                if self.posix() || !matches!(a2, Some(Addr2::Regex(_))) {
                    return Err(self.bad("invalid usage of line address 0"));
                }
            }
            self.skip_ws();
            while self.peek() == Some(b'!') {
                self.i += 1;
                return Err(self.bad("multiple `!'s"));
            }
        }
        let c = match self.getc() {
            Some(c) => c,
            None => return Err(self.bad("missing command")),
        };
        if let Some(Addr::Zero) = a1 {
            if self.posix() || (!matches!(a2, Some(Addr2::Regex(_))) && !(a2.is_none() && c == b'r')) {
                return Err(self.bad("invalid usage of line address 0"));
            }
        }
        let has_addr = a1.is_some();
        let one_addr_only = |p: &Self| -> PResult<()> {
            if a2.is_some() {
                Err(p.bad("command only uses one address"))
            } else {
                Ok(())
            }
        };
        if self.posix() {
            if matches!(c, b'e' | b'F' | b'v' | b'z' | b'L' | b'Q' | b'T' | b'R' | b'W') {
                return Err(self.bad(&format!("unknown command: `{}'", c as char)));
            }
            if matches!(c, b'=' | b'a' | b'i' | b'l' | b'q' | b'r') {
                one_addr_only(self)?;
            }
        }
        let kind = match c {
            b'\n' | b';' => {
                self.i -= 1;
                return Err(self.bad("missing command"));
            }
            b'#' => {
                if has_addr {
                    return Err(self.bad("comments don't accept any addresses"));
                }
                while let Some(x) = self.peek() {
                    if x == b'\n' {
                        break;
                    }
                    self.i += 1;
                }
                return Ok(());
            }
            b'{' => {
                self.blocks.push((self.cmds.len(), self.i));
                let disp = cmd_disp(&a1, &a2, negate, b"{");
                self.cmds.push(Cmd { a1, a2, negate, kind: Kind::BlockStart(0), disp });
                return Ok(());
            }
            b'}' => {
                if self.blocks.is_empty() {
                    return Err(self.bad("unexpected `}'"));
                }
                if has_addr || negate {
                    return Err(self.bad("`}' doesn't want any addresses"));
                }
                let (open, _) = self.blocks.pop().unwrap();
                let here = self.cmds.len();
                self.cmds[open].kind = Kind::BlockStart(here + 1);
                self.cmds.push(Cmd { a1: None, a2: None, negate: false, kind: Kind::BlockEnd, disp: b"}".to_vec() });
                self.end_of_cmd()?;
                return Ok(());
            }
            b':' => {
                if has_addr {
                    return Err(self.bad(": doesn't want any addresses"));
                }
                let label = self.read_label();
                if label.is_empty() {
                    return Err(self.bad("\":\" lacks a label"));
                }
                self.last_arg = label.clone();
                self.labels.insert(label, self.cmds.len());
                Kind::Label
            }
            b'=' => {
                self.end_of_cmd()?;
                Kind::LineNum
            }
            b'a' | b'i' | b'c' => {
                let t = self.read_text()?;
                match c {
                    b'a' => Kind::Append(t),
                    b'i' => Kind::Insert(t),
                    _ => Kind::Change(t),
                }
            }
            b'b' | b't' | b'T' => {
                let label = self.read_label();
                self.last_arg = label.clone();
                self.jumps.push((self.cmds.len(), label));
                if self.peek() == Some(b';') {
                    self.i += 1;
                }
                match c {
                    b'b' => Kind::Branch(0),
                    b't' => Kind::BranchIf(0),
                    _ => Kind::BranchIfNot(0),
                }
            }
            b'd' => {
                self.end_of_cmd()?;
                Kind::Delete
            }
            b'D' => {
                self.end_of_cmd()?;
                Kind::DeleteFirst
            }
            b'e' => {
                if self.chunk().sandbox {
                    return Err(self.bad("e/r/w commands disabled in sandbox mode"));
                }
                let cmd = self.read_filename();
                if self.peek() == Some(b'\n') {
                    self.i += 1;
                }
                Kind::Exec(cmd)
            }
            b'F' => {
                self.end_of_cmd()?;
                Kind::FileName
            }
            b'g' => {
                self.end_of_cmd()?;
                Kind::Get
            }
            b'G' => {
                self.end_of_cmd()?;
                Kind::GetAppend
            }
            b'h' => {
                self.end_of_cmd()?;
                Kind::Hold
            }
            b'H' => {
                self.end_of_cmd()?;
                Kind::HoldAppend
            }
            b'l' | b'L' => {
                let n = if self.posix() {
                    None
                } else {
                    self.skip_ws();
                    self.parse_number()
                };
                self.last_arg = n.map(|n| n.to_string().into_bytes()).unwrap_or_default();
                self.end_of_cmd()?;
                if c == b'L' {
                    // GNU 4.9 parses L but no longer implements it
                    Kind::BadL
                } else {
                    Kind::List(n)
                }
            }
            b'n' => {
                self.end_of_cmd()?;
                Kind::Next
            }
            b'N' => {
                self.end_of_cmd()?;
                Kind::NextAppend
            }
            b'p' => {
                self.end_of_cmd()?;
                Kind::Print
            }
            b'P' => {
                self.end_of_cmd()?;
                Kind::PrintFirst
            }
            b'q' | b'Q' => {
                one_addr_only(self)?;
                let n = if self.posix() {
                    None
                } else {
                    self.skip_ws();
                    self.parse_number()
                };
                self.last_arg = n.map(|n| n.to_string().into_bytes()).unwrap_or_default();
                // the exit status as GNU sed has it: the number as a C int
                // (its low 32 bits), where -1 means no status (0)
                let n = match n.unwrap_or(0) as u32 as i32 {
                    -1 => 0,
                    n => n,
                };
                self.end_of_cmd()?;
                if c == b'q' {
                    Kind::Quit(n)
                } else {
                    Kind::QuitSilent(n)
                }
            }
            b'r' | b'R' | b'w' | b'W' => {
                if self.chunk().sandbox {
                    return Err(self.bad("e/r/w commands disabled in sandbox mode"));
                }
                let name = self.read_filename();
                if name.is_empty() {
                    return Err(self.bad("missing filename in r/R/w/W commands"));
                }
                self.last_arg = name.clone();
                match c {
                    b'r' => Kind::ReadFile(name),
                    b'R' => {
                        let idx = match self.rfiles.iter().position(|n| *n == name) {
                            Some(p) => p,
                            None => {
                                self.rfiles.push(name);
                                self.rfiles.len() - 1
                            }
                        };
                        Kind::ReadLine(idx)
                    }
                    b'w' => Kind::Write(self.wfile(name)?),
                    _ => Kind::WriteFirst(self.wfile(name)?),
                }
            }
            b's' => self.parse_subst()?,
            b'x' => {
                self.end_of_cmd()?;
                Kind::Exchange
            }
            b'y' => self.parse_translit()?,
            b'z' => {
                self.end_of_cmd()?;
                Kind::Zap
            }
            b'v' => {
                let v = self.read_label();
                if !v.is_empty() && version_newer(&v) {
                    return Err(self.bad("expected newer version of sed"));
                }
                if self.peek() == Some(b';') {
                    self.i += 1;
                }
                Kind::Nop
            }
            _ => {
                return Err(self.bad(&format!("unknown command: `{}'", c as char)));
            }
        };
        let body = self.kind_disp(c, &kind);
        let disp = cmd_disp(&a1, &a2, negate, &body);
        self.cmds.push(Cmd { a1, a2, negate, kind, disp });
        Ok(())
    }

    /// Canonical text of a command (without its address) for --debug.
    fn kind_disp(&mut self, c: u8, kind: &Kind) -> Vec<u8> {
        let arg = std::mem::take(&mut self.last_arg);
        let with_arg = |name: &[u8], sep: &[u8]| -> Vec<u8> {
            let mut d = name.to_vec();
            if !arg.is_empty() {
                d.extend_from_slice(sep);
                d.extend_from_slice(&arg);
            }
            d
        };
        match kind {
            Kind::Subst(_) | Kind::Translit(_) => std::mem::take(&mut self.last_disp),
            Kind::Append(t) | Kind::Insert(t) | Kind::Change(t) => {
                let mut d = vec![c, b'\\'];
                d.extend_from_slice(t);
                d
            }
            Kind::Exec(cmd) => {
                let mut d = b"e ".to_vec();
                d.extend_from_slice(cmd);
                if !cmd.is_empty() {
                    d.push(b'\n');
                }
                d
            }
            Kind::Label => with_arg(b":", b""),
            Kind::Branch(_) | Kind::BranchIf(_) | Kind::BranchIfNot(_) => with_arg(&[c], b" "),
            Kind::List(_) | Kind::Quit(_) | Kind::QuitSilent(_) => with_arg(&[c], b" "),
            Kind::ReadFile(_) | Kind::ReadLine(_) => with_arg(&[c], b" "),
            Kind::Write(_) | Kind::WriteFirst(_) => with_arg(&[c], b""),
            _ => vec![c],
        }
    }

    fn parse_subst(&mut self) -> PResult<Kind> {
        let delim = match self.getc() {
            Some(d) if d != b'\n' && d != b'\\' => d,
            _ => {
                if self.peek().is_some() {
                    self.i += 1;
                }
                return Err(self.bad("unterminated `s' command"));
            }
        };
        let pat = match self.match_slash(delim, true) {
            Some(p) => p,
            None => return Err(self.bad("unterminated `s' command")),
        };
        let rep = match self.match_slash(delim, false) {
            Some(p) => p,
            None => return Err(self.bad("unterminated `s' command")),
        };
        let (repl, max_group) = parse_replacement(&rep);
        let mut global = false;
        let mut nth: Option<usize> = None;
        let mut print = 0;
        let mut eval = false;
        let mut icase = false;
        let mut ml = false;
        let mut wfile = None;
        loop {
            match self.peek() {
                Some(b'g') => {
                    self.i += 1;
                    if global {
                        return Err(self.bad("multiple `g' options to `s' command"));
                    }
                    global = true;
                }
                Some(b'p') => {
                    self.i += 1;
                    if print > 0 {
                        return Err(self.bad("multiple `p' options to `s' command"));
                    }
                    print = if eval { 2 } else { 1 };
                }
                Some(b'e') if !self.posix() => {
                    self.i += 1;
                    if self.chunk().sandbox {
                        return Err(self.bad("e/r/w commands disabled in sandbox mode"));
                    }
                    eval = true;
                }
                Some(b'i') | Some(b'I') if !self.posix() => {
                    self.i += 1;
                    icase = true;
                }
                Some(b'm') | Some(b'M') if !self.posix() => {
                    self.i += 1;
                    ml = true;
                }
                Some(c) if c.is_ascii_digit() => {
                    if nth.is_some() {
                        self.i += 1;
                        return Err(self.bad("multiple number options to `s' command"));
                    }
                    let n = self.parse_number().unwrap();
                    if n == 0 {
                        return Err(self.bad("number option to `s' command may not be zero"));
                    }
                    nth = Some(n);
                }
                Some(b'w') => {
                    self.i += 1;
                    if self.chunk().sandbox {
                        return Err(self.bad("e/r/w commands disabled in sandbox mode"));
                    }
                    let name = self.read_filename();
                    if name.is_empty() {
                        return Err(self.bad("missing filename in r/R/w/W commands"));
                    }
                    wfile = Some(self.wfile(name)?);
                    break;
                }
                None | Some(b'\n') | Some(b';') | Some(b'#') | Some(b'}') => break,
                Some(c) if is_space(c) => self.i += 1,
                Some(_) => {
                    self.i += 1;
                    return Err(self.bad("unknown option to `s'"));
                }
            }
        }
        // GNU reads the end of the command before compiling the regex,
        // which shows in error positions.
        if wfile.is_none() {
            self.end_of_cmd()?;
        }
        let re = self.compile_regex(&pat, icase, ml, true)?;
        {
            let mut d = b"s".to_vec();
            d.extend_from_slice(&re.disp);
            d.extend_from_slice(&repl_disp(&repl));
            d.push(b'/');
            if icase {
                d.push(b'i');
            }
            if ml {
                d.push(b'm');
            }
            if global {
                d.push(b'g');
            }
            if eval {
                d.push(b'e');
            }
            if print > 0 {
                d.push(b'p');
            }
            if let Some(n) = nth {
                d.extend_from_slice(n.to_string().as_bytes());
            }
            if let Some(w) = wfile {
                d.push(b'w');
                d.extend_from_slice(&self.wfiles[w]);
            }
            self.last_disp = d;
        }
        if let Some(r) = &re.re {
            if max_group > r.ngroups() && self.chunk().posix == 0 {
                return Err(self.bad(&format!("invalid reference \\{} on `s' command's RHS", max_group)));
            }
        }
        Ok(Kind::Subst(Box::new(Subst {
            re,
            repl,
            global,
            nth: nth.unwrap_or(1),
            print,
            eval,
            wfile,
            max_group,
        })))
    }

    fn parse_translit(&mut self) -> PResult<Kind> {
        let delim = match self.getc() {
            Some(d) if d != b'\n' && d != b'\\' => d,
            _ => return Err(self.bad("unterminated `y' command")),
        };
        let src = match self.match_slash(delim, false) {
            Some(p) => p,
            None => return Err(self.bad("unterminated `y' command")),
        };
        let dst = match self.match_slash(delim, false) {
            Some(p) => p,
            None => return Err(self.bad("unterminated `y' command")),
        };
        let a = y_chars(&src);
        let b = y_chars(&dst);
        {
            let mut d = b"y/".to_vec();
            for &c in &a {
                crate::regex::encode(c, &mut d);
            }
            d.push(b'/');
            for &c in &b {
                crate::regex::encode(c, &mut d);
            }
            d.push(b'/');
            self.last_disp = d;
        }
        if a.len() != b.len() {
            return Err(self.bad("strings for `y' command are different lengths"));
        }
        let mut map = HashMap::new();
        for (x, y) in a.into_iter().zip(b) {
            if crate::locale::utf8() {
                // multibyte path: the first mapping of a character wins
                map.entry(x).or_insert(y);
            } else {
                // byte table: later mappings overwrite
                map.insert(x, y);
            }
        }
        self.end_of_cmd()?;
        Ok(Kind::Translit(map))
    }
}

extern "C" {
    fn strverscmp(a: *const std::ffi::c_char, b: *const std::ffi::c_char) -> std::ffi::c_int;
}

/// Is the version required by `v` newer than this sed (4.9)?
fn version_newer(v: &[u8]) -> bool {
    let mut a = v.to_vec();
    a.push(0);
    let b = b"4.9\0";
    unsafe { strverscmp(a.as_ptr() as *const _, b.as_ptr() as *const _) > 0 }
}

fn addr_disp(a1: &Option<Addr>, a2: &Option<Addr2>) -> Vec<u8> {
    let mut d = Vec::new();
    match a1 {
        None => return d,
        Some(Addr::Line(n)) => d.extend_from_slice(n.to_string().as_bytes()),
        Some(Addr::Last) => d.push(b'$'),
        Some(Addr::Zero) => d.push(b'0'),
        Some(Addr::Step(a, b)) => d.extend_from_slice(format!("{}~{}", a, b).as_bytes()),
        Some(Addr::Regex(re)) => d.extend_from_slice(&re.disp),
    }
    if let Some(a2) = a2 {
        d.push(b',');
        match a2 {
            Addr2::Line(n) => d.extend_from_slice(n.to_string().as_bytes()),
            Addr2::Last => d.push(b'$'),
            Addr2::Plus(n) => d.extend_from_slice(format!("+{}", n).as_bytes()),
            Addr2::Tilde(n) => d.extend_from_slice(format!("~{}", n).as_bytes()),
            Addr2::Regex(re) => d.extend_from_slice(&re.disp),
        }
    }
    d
}

fn cmd_disp(a1: &Option<Addr>, a2: &Option<Addr2>, negate: bool, body: &[u8]) -> Vec<u8> {
    let mut d = addr_disp(a1, a2);
    if negate {
        d.push(b'!');
    }
    if !d.is_empty() {
        d.push(b' ');
    }
    d.extend_from_slice(body);
    d
}

/// Replacement as printed by GNU sed's --debug. GNU stores the replacement
/// as segments (literal prefix + optional group, each with a case-conversion
/// type) and prints a modifier whenever the type changes; this rebuilds the
/// same segments.
fn repl_disp(parts: &[Repl]) -> Vec<u8> {
    const UPPER: u8 = 1;
    const LOWER: u8 = 2;
    const UFIRST: u8 = 4;
    const LFIRST: u8 = 8;
    const ONE: u8 = UFIRST | LFIRST;
    let mut segs: Vec<(Vec<u8>, Option<usize>, u8)> = Vec::new();
    let mut ty = 0u8;
    let mut prefix = Vec::new();
    for p in parts {
        match p {
            Repl::Lit(b) => prefix.extend_from_slice(b),
            Repl::Group(n) => {
                segs.push((std::mem::take(&mut prefix), Some(*n), ty));
                ty &= !ONE;
            }
            _ => {
                segs.push((std::mem::take(&mut prefix), None, ty));
                ty = match p {
                    Repl::CaseUpper => UPPER,
                    Repl::CaseLower => LOWER,
                    Repl::OneUpper => (ty & !ONE) | UFIRST,
                    Repl::OneLower => (ty & !ONE) | LFIRST,
                    _ => 0,
                };
            }
        }
    }
    if !prefix.is_empty() {
        segs.push((prefix, None, ty));
    }
    let mut d = Vec::new();
    let mut last = 0u8;
    for (prefix, group, t) in segs {
        if t != last {
            d.extend_from_slice(match t {
                0 => b"\\E",
                UPPER => b"\\U",
                LOWER => b"\\L",
                _ if t & ONE == UFIRST => b"\\u",
                _ => b"\\l",
            });
            last = t;
        }
        d.extend_from_slice(&prefix);
        match group {
            Some(0) => d.push(b'&'),
            Some(n) => d.extend_from_slice(format!("\\{}", n).as_bytes()),
            None => {}
        }
    }
    d
}

fn y_chars(s: &[u8]) -> Vec<u32> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if s[i] == b'\\' && i + 1 < s.len() {
            let e = s[i + 1];
            i += 2;
            if e == b'\\' {
                out.push('\\' as u32);
            } else if let Some((bytes, used)) = common_escape(e, s, i) {
                i += used;
                let mut k = 0;
                while k < bytes.len() {
                    let (c, l) = crate::regex::decode(&bytes, k);
                    out.push(c);
                    k += l;
                }
            } else {
                // `\&` kept from match_slash, or unknown escape: literal
                out.push(e as u32);
            }
        } else {
            let (c, l) = crate::regex::decode(s, i);
            out.push(c);
            i += l;
        }
    }
    out
}

/// Parse a replacement string into parts; returns (parts, max group ref).
fn parse_replacement(s: &[u8]) -> (Vec<Repl>, usize) {
    let mut parts = Vec::new();
    let mut lit = Vec::new();
    let mut maxg = 0;
    let mut i = 0;
    fn flush(lit: &mut Vec<u8>, parts: &mut Vec<Repl>) {
        if !lit.is_empty() {
            parts.push(Repl::Lit(std::mem::take(lit)));
        }
    }
    while i < s.len() {
        let c = s[i];
        if c == b'&' {
            flush(&mut lit, &mut parts);
            parts.push(Repl::Group(0));
            i += 1;
        } else if c == b'\\' && i + 1 < s.len() {
            let e = s[i + 1];
            i += 2;
            match e {
                b'0'..=b'9' => {
                    flush(&mut lit, &mut parts);
                    let n = (e - b'0') as usize;
                    maxg = maxg.max(n);
                    parts.push(Repl::Group(n));
                }
                b'L' | b'U' | b'l' | b'u' | b'E' => {
                    flush(&mut lit, &mut parts);
                    parts.push(match e {
                        b'L' => Repl::CaseLower,
                        b'U' => Repl::CaseUpper,
                        b'l' => Repl::OneLower,
                        b'u' => Repl::OneUpper,
                        _ => Repl::CaseEnd,
                    });
                }
                b'\n' => lit.push(b'\n'),
                // `\c` at the very end: GNU keeps the backslash
                b'c' if i >= s.len() => lit.push(b'\\'),
                _ => {
                    if let Some((bytes, used)) = common_escape(e, s, i) {
                        i += used;
                        lit.extend_from_slice(&bytes);
                    } else {
                        lit.push(e);
                    }
                }
            }
        } else {
            lit.push(c);
            i += 1;
        }
    }
    flush(&mut lit, &mut parts);
    (parts, maxg)
}
