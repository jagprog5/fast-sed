//! Required literals: byte strings that every match of a regex must
//! contain, so a search can be skipped whenever they are absent. GNU sed
//! gets the same effect from gnulib's DFA matcher, which it runs before the
//! regex engine; this is a much smaller stand-in for the common cases.
//!
//! Two results: the best single string (`must_literal`), and the best small
//! set of strings at least one of which every match contains (`must_set`,
//! for alternations: `(fox|dog)` gives {fox, dog}). Both are only used for
//! case-sensitive patterns (the caller checks).
//!
//! The analysis is deliberately conservative: anything it isn't sure of
//! (brackets, anchors, `\w`, back-references, optional parts) counts as
//! "matches anything", which can only make the result weaker, never wrong.
//! A UTF-8 sequence is one atom (so `é*` cannot leave half a character
//! behind). Unusual syntax (a quantifier with nothing before it, an
//! unbalanced group, an interval it can't read) gives no result at all.

/// At most this many strings in a set (each is searched for separately),
/// and in sets built by joining alternatives.
const MAX_SET: usize = 8;
/// Strings are joined only up to this length.
const MAX_LEN: usize = 64;

/// What is known about the text a part of the pattern matches.
#[derive(Clone, Default)]
struct Info {
    /// it is always exactly one of these
    exact: Option<Vec<Vec<u8>>>,
    /// it always contains one of these
    req: Option<Vec<Vec<u8>>>,
    /// `x+`: what `x` matches exactly. Its first copy is adjacent to what
    /// comes before, and its last copy to what comes after.
    ends: Option<Vec<Vec<u8>>>,
}

impl Info {
    fn exact(v: Vec<Vec<u8>>) -> Info {
        Info { req: Some(v.clone()), exact: Some(v), ends: None }
    }
}

/// Better: a longer shortest string, then fewer strings.
fn better(a: &[Vec<u8>], b: &[Vec<u8>]) -> bool {
    let min = |s: &[Vec<u8>]| s.iter().map(|x| x.len()).min().unwrap_or(0);
    (min(a), std::cmp::Reverse(a.len())) > (min(b), std::cmp::Reverse(b.len()))
}

fn useful(s: &[Vec<u8>]) -> bool {
    !s.is_empty() && s.len() <= MAX_SET && s.iter().all(|x| !x.is_empty())
}

/// Every concatenation of one string of `a` and one of `b`.
fn cross(a: &[Vec<u8>], b: &[Vec<u8>]) -> Option<Vec<Vec<u8>>> {
    if a.len() * b.len() > MAX_SET {
        return None;
    }
    let mut out: Vec<Vec<u8>> = Vec::new();
    for x in a {
        for y in b {
            if x.len() + y.len() > MAX_LEN {
                return None;
            }
            let mut z = x.clone();
            z.extend_from_slice(y);
            if !out.contains(&z) {
                out.push(z);
            }
        }
    }
    Some(out)
}

struct Parser<'a> {
    p: &'a [u8],
    i: usize,
    ere: bool,
}

impl Parser<'_> {
    /// Alternatives, up to the end of the group (or pattern).
    fn alt(&mut self, depth: usize) -> Option<Info> {
        let mut branches = vec![self.concat(depth)?];
        while self.at_bar() {
            self.i += if self.ere { 1 } else { 2 };
            branches.push(self.concat(depth)?);
        }
        if branches.len() == 1 {
            return branches.pop();
        }
        let mut info = Info { exact: Some(Vec::new()), req: Some(Vec::new()), ends: None };
        for b in branches {
            for (have, add) in [(&mut info.exact, b.exact), (&mut info.req, b.req)] {
                match (have.as_mut(), add) {
                    (Some(h), Some(a)) => {
                        for x in a {
                            if !h.contains(&x) {
                                h.push(x);
                            }
                        }
                        if h.len() > MAX_SET {
                            *have = None;
                        }
                    }
                    _ => *have = None,
                }
            }
        }
        Some(info)
    }

    fn at_bar(&self) -> bool {
        let r = &self.p[self.i..];
        if self.ere { r.first() == Some(&b'|') } else { r.starts_with(b"\\|") }
    }

    fn at_close(&self) -> bool {
        let r = &self.p[self.i..];
        if self.ere { r.first() == Some(&b')') } else { r.starts_with(b"\\)") }
    }

    /// A sequence of quantified atoms, up to `|`, the end of the group, or
    /// the end of the pattern.
    fn concat(&mut self, depth: usize) -> Option<Info> {
        let mut parts: Vec<Info> = Vec::new();
        while self.i < self.p.len() && !self.at_bar() && !self.at_close() {
            let atom = self.atom(depth)?;
            let (optional, repeat) = self.quantifier()?;
            parts.push(if optional {
                Info::default()
            } else if repeat {
                Info { exact: None, req: atom.req.clone(), ends: atom.exact }
            } else {
                atom
            });
        }
        // join adjacent exact parts; the best of the joined runs and of the
        // other parts' required sets is required
        let mut best: Option<Vec<Vec<u8>>> = None;
        let consider = |s: &Option<Vec<Vec<u8>>>, best: &mut Option<Vec<Vec<u8>>>| {
            if let Some(s) = s {
                if useful(s) && best.as_ref().map_or(true, |b| better(s, b)) {
                    *best = Some(s.clone());
                }
            }
        };
        let mut run: Option<Vec<Vec<u8>>> = Some(vec![Vec::new()]);
        let mut whole: Option<Vec<Vec<u8>>> = Some(vec![Vec::new()]);
        for part in &parts {
            whole = match (&whole, &part.exact) {
                (Some(w), Some(e)) => cross(w, e),
                _ => None,
            };
            match &part.exact {
                Some(e) => {
                    let joined = run.as_ref().and_then(|r| cross(r, e));
                    if joined.is_none() {
                        // too many or too long: keep what was joined so far,
                        // and start again from this part
                        consider(&run, &mut best);
                    }
                    run = joined.or_else(|| Some(e.clone()));
                }
                None => {
                    // `x+` contributes its ends to the runs on both sides
                    if let (Some(r), Some(e)) = (&run, &part.ends) {
                        consider(&cross(r, e), &mut best);
                    }
                    consider(&run, &mut best);
                    consider(&part.req, &mut best);
                    run = part.ends.clone().or(Some(vec![Vec::new()]));
                }
            }
        }
        consider(&run, &mut best);
        Some(Info { req: best.or_else(|| whole.clone().filter(|w| useful(w))), exact: whole, ends: None })
    }

    fn atom(&mut self, depth: usize) -> Option<Info> {
        let p = self.p;
        let i = self.i;
        let unknown = Info::default();
        match p[i] {
            b'\\' => {
                let d = *p.get(i + 1)?;
                self.i += 2;
                match d {
                    b'.' | b'*' | b'[' | b']' | b'^' | b'$' | b'\\' | b'/' => Some(Info::exact(vec![vec![d]])),
                    b'(' | b')' | b'|' | b'{' | b'}' | b'+' | b'?' if self.ere => Some(Info::exact(vec![vec![d]])),
                    b'(' => {
                        let inner = self.alt(depth + 1)?;
                        if !p[self.i..].starts_with(b"\\)") {
                            return None;
                        }
                        self.i += 2;
                        Some(inner)
                    }
                    // \{ \+ \? (BRE quantifiers) in atom position, or a
                    // stray \) or \|: unusual, give up
                    b'{' | b'+' | b'?' | b')' | b'|' => None,
                    // \w \s \b \< \> \` \' \1-\9 and the like
                    _ => Some(unknown),
                }
            }
            b'[' => {
                // skip a bracket expression: `]` first is literal, and
                // [: :] [. .] [= =] may contain `]`
                let mut j = i + 1;
                if p.get(j) == Some(&b'^') {
                    j += 1;
                }
                if p.get(j) == Some(&b']') {
                    j += 1;
                }
                loop {
                    match p.get(j)? {
                        b']' => break,
                        b'[' if matches!(p.get(j + 1), Some(b':') | Some(b'.') | Some(b'=')) => {
                            let k = p[j + 1];
                            j += 2;
                            while !(p.get(j)? == &k && p.get(j + 1) == Some(&b']')) {
                                j += 1;
                            }
                            j += 2;
                        }
                        _ => j += 1,
                    }
                }
                self.i = j + 1;
                Some(unknown)
            }
            // anchors are literal characters in some BRE positions: either
            // way, "anything" is safe
            b'.' | b'^' | b'$' => {
                self.i += 1;
                Some(unknown)
            }
            b'*' => None, // a quantifier in atom position (BRE: a literal)
            b'(' if self.ere => {
                self.i += 1;
                let inner = self.alt(depth + 1)?;
                if p.get(self.i) != Some(&b')') {
                    return None;
                }
                self.i += 1;
                Some(inner)
            }
            b')' | b'|' | b'{' | b'+' | b'?' if self.ere => None,
            c => {
                let n = utf8_len(c).min(p.len() - i);
                self.i += n;
                Some(Info::exact(vec![p[i..i + n].to_vec()]))
            }
        }
    }

    /// (optional, repeats) for the quantifiers after an atom, folded
    /// together. None: an interval it can't read.
    fn quantifier(&mut self) -> Option<(bool, bool)> {
        let (mut optional, mut repeat) = (false, false);
        loop {
            let r = &self.p[self.i..];
            let (opt, rep, n) = if r.first() == Some(&b'*') {
                (true, true, 1)
            } else if self.ere {
                match r.first() {
                    Some(b'?') => (true, false, 1),
                    Some(b'+') => (false, true, 1),
                    Some(b'{') => (true, true, interval(&r[1..], b"}")? + 1),
                    _ => break,
                }
            } else {
                match r {
                    [b'\\', b'?', ..] => (true, false, 2),
                    [b'\\', b'+', ..] => (false, true, 2),
                    [b'\\', b'{', ..] => (true, true, interval(&r[2..], b"\\}")? + 2),
                    _ => break,
                }
            };
            optional |= opt;
            repeat |= rep;
            self.i += n;
        }
        Some((optional, repeat))
    }
}

/// The length of `m`, `m,` or `m,n` (digits) and the closing `end`, or None.
/// (Every interval counts as optional: `{0}` and `{,n}` are.)
fn interval(r: &[u8], end: &[u8]) -> Option<usize> {
    let body = r.iter().position(|&b| !(b.is_ascii_digit() || b == b','))?;
    if !r[body..].starts_with(end) || r[..body].iter().filter(|&&b| b == b',').count() > 1 {
        return None;
    }
    Some(body + end.len())
}

fn analyze(pat: &[u8], ere: bool) -> Option<Vec<Vec<u8>>> {
    // a leading `*` (or `^*`) is a literal in BREs: an edge case, skip it
    if pat.first() == Some(&b'*') || pat.starts_with(b"^*") {
        return None;
    }
    let mut ps = Parser { p: pat, i: 0, ere };
    let info = ps.alt(0)?;
    if ps.i != pat.len() {
        return None; // a stray closing group
    }
    info.req.filter(|s| useful(s))
}

/// The best single string every match contains. `pat` is the pattern as
/// passed to glibc (after GNU sed's escape processing); `ere` selects
/// extended syntax.
pub fn must_literal(pat: &[u8], ere: bool) -> Option<Vec<u8>> {
    match analyze(pat, ere) {
        Some(mut s) if s.len() == 1 => s.pop(),
        _ => None,
    }
}

/// A set of two or more strings, at least one of which every match
/// contains (when no single string is known to be required).
pub fn must_set(pat: &[u8], ere: bool) -> Option<Vec<Vec<u8>>> {
    analyze(pat, ere).filter(|s| s.len() > 1)
}

fn utf8_len(c: u8) -> usize {
    match c {
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

// ---------------------------------------------------------------------------
// Fast byte-search helpers, shared by the skip-ahead and the pre-filters.

unsafe extern "C" {
    fn memchr(s: *const std::ffi::c_void, c: i32, n: usize) -> *mut std::ffi::c_void;
    fn memmem(h: *const std::ffi::c_void, hl: usize, n: *const std::ffi::c_void, nl: usize) -> *mut std::ffi::c_void;
}

/// Rough byte frequency in text, most common first; unlisted bytes rank rarest.
const COMMON: &[u8] = b" etaoinsrhldcumfpgwybvkxjqz\n0123456789.,-ETAOINSRHLDCUMFPGWYBVKXJQZ'\"\t:;()/_!?=*+<>[]{}|&%$#@^~`\\";

fn rank(b: u8) -> usize {
    COMMON.iter().position(|&c| c == b).unwrap_or(COMMON.len())
}

/// A needle for `find`, with its rarest byte chosen once.
pub struct Needle {
    pub bytes: Vec<u8>,
    rare: usize,
}

impl Needle {
    pub fn new(bytes: Vec<u8>) -> Needle {
        let rare = (0..bytes.len()).max_by_key(|&i| (rank(bytes[i]), i)).unwrap_or(0);
        Needle { bytes, rare }
    }

    pub fn find(&self, h: &[u8]) -> Option<usize> {
        find_at(h, &self.bytes, self.rare)
    }
}

/// First occurrence of `n` in `h` (see find_at). Callers use Needle; this
/// is for the tests.
#[cfg(test)]
pub fn find(h: &[u8], n: &[u8]) -> Option<usize> {
    let k = (0..n.len()).max_by_key(|&i| (rank(n[i]), i)).unwrap_or(0);
    find_at(h, n, k)
}

/// First occurrence of `n` in `h`. Scans with memchr (SIMD) for the
/// needle's rarest byte (`n[k]`) and verifies each hit, falling back to
/// glibc's memmem when that byte turns out to be common in `h`, so it is
/// never much slower than memmem and is often an order of magnitude faster.
fn find_at(h: &[u8], n: &[u8], k: usize) -> Option<usize> {
    if n.is_empty() {
        return Some(0);
    }
    if n.len() > h.len() {
        return None;
    }
    let rare = n[k] as i32;
    let end = h.len() - (n.len() - 1 - k); // n[k] can't be at or after this
    let mut pos = k;
    let mut misses = 0usize;
    while pos < end {
        // SAFETY: pos < end <= h.len()
        let p = unsafe { memchr(h.as_ptr().add(pos) as _, rare, end - pos) };
        if p.is_null() {
            return None;
        }
        let at = p as usize - h.as_ptr() as usize;
        let cand = at - k;
        if &h[cand..cand + n.len()] == n {
            return Some(cand);
        }
        misses += 1;
        pos = at + 1;
        if misses > 16 && misses * 64 > pos {
            // the "rare" byte is common here: let memmem take over
            let from = cand + 1;
            // SAFETY: from <= h.len()
            let r = unsafe { memmem(h.as_ptr().add(from) as _, h.len() - from, n.as_ptr() as _, n.len()) };
            return if r.is_null() { None } else { Some(r as usize - h.as_ptr() as usize) };
        }
    }
    None
}

/// Position of the first `b` in `s` (glibc's SIMD memchr; Rust's own is
/// portable code and several times slower on long runs).
pub fn memchr_byte(b: u8, s: &[u8]) -> Option<usize> {
    // SAFETY: valid slice
    let p = unsafe { memchr(s.as_ptr() as _, b as i32, s.len()) };
    if p.is_null() {
        None
    } else {
        Some(p as usize - s.as_ptr() as usize)
    }
}

/// Number of `b'\n'` in `s`: byte-wide counters over 32-byte lanes, folded
/// every 255 rounds so they can't overflow; written so the compiler
/// vectorizes it (about 7x faster than `iter().filter().count()`).
pub fn count_nl(s: &[u8]) -> usize {
    let mut total = 0usize;
    let mut chunks = s.chunks_exact(32);
    let mut acc = [0u8; 32];
    let mut rounds = 0;
    for c in &mut chunks {
        for i in 0..32 {
            acc[i] += (c[i] == b'\n') as u8;
        }
        rounds += 1;
        if rounds == 255 {
            total += acc.iter().map(|&x| x as usize).sum::<usize>();
            acc = [0; 32];
            rounds = 0;
        }
    }
    total += acc.iter().map(|&x| x as usize).sum::<usize>();
    total + chunks.remainder().iter().filter(|&&b| b == b'\n').count()
}

#[cfg(test)]
mod tests {
    use super::must_literal as m;

    fn s(p: &str, ere: bool) -> Option<String> {
        m(p.as_bytes(), ere).map(|v| String::from_utf8_lossy(&v).into_owned())
    }

    #[test]
    fn literals() {
        assert_eq!(s("test", false), Some("test".into()));
        assert_eq!(s("^te.st$", false), Some("te".into()));
        assert_eq!(s("abc*d", false), Some("ab".into()));
        assert_eq!(s("ab\\+cd", false), Some("bcd".into())); // the last b is next to cd
        assert_eq!(s("a\\.b", false), Some("a.b".into()));
        assert_eq!(s("x\\(foo\\)yz", false), Some("xfooyz".into()));
        assert_eq!(s("[abc]hello", false), Some("hello".into()));
        assert_eq!(s("[]x]hello", false), Some("hello".into()));
        assert_eq!(s("[[:alpha:]]hello", false), Some("hello".into()));
        assert_eq!(s("a+b", false), Some("a+b".into()));
        assert_eq!(s("a+bc", true), Some("abc".into()));
        assert_eq!(s("(foo)?barbaz", true), Some("barbaz".into()));
        assert_eq!(s("ab{2}cd", true), Some("cd".into()));
        assert_eq!(s("ab\\{2\\}cd", false), Some("cd".into()));
        assert_eq!(s("aé*b", false), Some("a".into()));
        assert_eq!(s("héllo", false), Some("héllo".into()));
        assert_eq!(s("a\\|b", false), None);
        assert_eq!(s("a|b", true), None);
        assert_eq!(s("(a|b)cd", true), None); // the set {acd, bcd} is better
        assert_eq!(s("(a|b)xcd", true), None);
        assert_eq!(s("(a|.)cd", true), Some("cd".into()));
        assert_eq!(s("\\(a\\|.\\)cd", false), Some("cd".into()));
        assert_eq!(s("x*", false), None);
        assert_eq!(s(".*", false), None);
        assert_eq!(s("*a", false), None);
        assert_eq!(s("\\wfoo\\b", false), Some("foo".into()));
        assert_eq!(s("a?b", false), Some("a?b".into()));
        assert_eq!(s("a?b", true), Some("b".into()));
        assert_eq!(s("a**b", false), Some("b".into()));
        assert_eq!(s("[a", false), None);
        assert_eq!(s("a)", true), None);
        assert_eq!(s("(ab", true), None);
        assert_eq!(s("a{x}", true), None);
        assert_eq!(s("ab{2,3}cd", true), Some("cd".into()));
        assert_eq!(s("\\(*a\\)bc", false), None); // `*` after \( is a literal
    }

    fn set(p: &str, ere: bool) -> Option<Vec<String>> {
        super::must_set(p.as_bytes(), ere).map(|v| v.into_iter().map(|x| String::from_utf8_lossy(&x).into_owned()).collect())
    }

    #[test]
    fn sets() {
        let v = |a: &[&str]| Some(a.iter().map(|x| x.to_string()).collect::<Vec<_>>());
        assert_eq!(set("([a-z]+) (fox|dog)", true), v(&[" fox", " dog"]));
        assert_eq!(set("\\([a-z]*\\) \\(fox\\|dog\\)", false), v(&[" fox", " dog"]));
        assert_eq!(set("fox|dog", true), v(&["fox", "dog"]));
        assert_eq!(set("a\\|b", false), v(&["a", "b"]));
        assert_eq!(set("(a|b)cd", true), v(&["acd", "bcd"]));
        assert_eq!(set("(ab|cd)+x", true), v(&["abx", "cdx"]));
        assert_eq!(set("x(ab|cd)+", true), v(&["xab", "xcd"]));
        assert_eq!(set("foo|.", true), None); // `.` can be anything
        assert_eq!(set("foo|", true), None); // the empty match
        assert_eq!(set("(foo|bar)?baz", true), None); // the single "baz"
        assert_eq!(s("(foo|bar)?baz", true), Some("baz".into()));
        assert_eq!(set("a|b|c|d|e|f|g|h|i", true), None); // too many
        // joins are capped at 8 strings
        assert_eq!(set("(a|b)(c|d)(e|f)(g|h)", true), v(&["ace", "acf", "ade", "adf", "bce", "bcf", "bde", "bdf"]));
    }

    #[test]
    fn find_and_count() {
        use super::{count_nl, find};
        let mut h = Vec::new();
        for i in 0..5000 {
            h.extend_from_slice(format!("line {} the quick ssss fox{}\n", i, i % 7).as_bytes());
        }
        for n in [&b"fox3"[..], b"s", b"ssss f", b"line 4999", b"zzz", b"\nline 1 ", b""] {
            for st in [0usize, 1, 17, 1000, h.len() - 3] {
                let want = h[st..].windows(n.len().max(1)).position(|w| n.is_empty() || w == n);
                assert_eq!(find(&h[st..], n), if n.is_empty() { Some(0) } else { want }, "{:?} {}", n, st);
            }
        }
        for st in [0usize, 5, 31, 32, 33, 9000] {
            assert_eq!(count_nl(&h[st..]), h[st..].iter().filter(|&&b| b == b'\n').count());
        }
    }
}
