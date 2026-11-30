//! Translates the interpreter's parsed script to C: runtime.c, the script's
//! data, and `sed_run`, in which every command is a labelled block and the
//! control flow (addresses, ranges, branches, cycle restarts) is plain gotos.
//!
//! The generated code mirrors the interpreter command for command (same
//! indices, same range state) so that a run can move from one to the other
//! at a cycle boundary. Commands that compiled code wouldn't make faster, or
//! whose details are subtle, call back into the interpreter (`rt_slow`).

use crate::exec::Config;
use crate::regex::Regex;
use crate::script::{Addr, Addr2, Kind, Repl, Script};
use std::fmt::Write;
use std::rc::Rc;

const RUNTIME: &str = include_str!("runtime.c");

/// The C source, and the regexes in the order of its RX table (a regex's
/// index there is the `last_rx` id used in the state handover).
pub struct Generated {
    pub source: String,
    pub regexes: Vec<Rc<Regex>>,
}

/// Whether compiling can make this script faster: it must spend time on
/// something compiled code does better than the interpreter (line-number
/// and `$` addresses, ranges, branches, buffer commands, `y`...). Scripts
/// of plain `s` and regex addresses are bound by the regex engine, which
/// both share. Not with --debug (its trace comes from the interpreter) or
/// -u (meant for interactive use).
pub fn worthwhile(script: &Script, cfg: &Config) -> bool {
    if cfg.debug || cfg.unbuffered || script.cmds.is_empty() {
        return false;
    }
    script.cmds.iter().any(|c| {
        let cheap_addr = matches!(c.a1, Some(Addr::Line(_)) | Some(Addr::Last) | Some(Addr::Step(..))) || c.a2.is_some();
        cheap_addr || !matches!(c.kind, Kind::Subst(_) | Kind::Nop | Kind::Label | Kind::BlockStart(_) | Kind::BlockEnd)
    })
}

/// A C string literal for arbitrary bytes.
fn lit(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() + 2);
    s.push('"');
    for &c in b {
        if c.is_ascii_alphanumeric() || c == b' ' || c == b'_' {
            s.push(c as char);
        } else {
            write!(s, "\\{:03o}", c).unwrap();
        }
    }
    s.push('"');
    s
}

struct Rx {
    list: Vec<Rc<Regex>>,
}

impl Rx {
    /// `&RX[i]` for a regex (registered on first use), or 0 for the empty
    /// regex (the last one used).
    fn ptr(&mut self, re: &Option<Rc<Regex>>) -> String {
        match re {
            None => "0".into(),
            Some(r) => {
                let i = match self.list.iter().position(|x| Rc::ptr_eq(x, r)) {
                    Some(i) => i,
                    None => {
                        self.list.push(r.clone());
                        self.list.len() - 1
                    }
                };
                format!("&RX[{}]", i)
            }
        }
    }
}

fn a1_expr(rx: &mut Rx, a: &Addr) -> String {
    match a {
        Addr::Line(n) => format!("(LINE == {}UL)", n),
        Addr::Last => "rt_is_last()".into(),
        Addr::Zero => "0".into(),
        Addr::Step(f, 0) => format!("(LINE == {}UL)", f),
        Addr::Step(f, s) => format!("(LINE >= {f}UL && (LINE - {f}UL) % {s}UL == 0)"),
        Addr::Regex(re) => format!("rt_match({})", rx.ptr(&re.re)),
    }
}

/// C statements that set `m` for command `i`, as Exec::matches does
/// (before `!` is applied).
fn address(rx: &mut Rx, i: usize, a1: &Addr, a2: Option<&Addr2>, posix: bool) -> String {
    let Some(a2) = a2 else {
        return format!("m = {};", a1_expr(rx, a1));
    };
    let active = match a2 {
        Addr2::Line(n) => format!("if (LINE >= {n}UL) {{ ACT[{i}] = 0; CLO[{i}] = 1; }} m = LINE <= {n}UL;"),
        Addr2::Plus(_) | Addr2::Tilde(_) => format!("if (LINE >= ENDL[{i}]) {{ ACT[{i}] = 0; CLO[{i}] = 1; }} m = 1;"),
        Addr2::Last => format!("if (rt_is_last()) {{ ACT[{i}] = 0; CLO[{i}] = 1; }} m = 1;"),
        Addr2::Regex(re) => format!("if (rt_match({})) {{ ACT[{i}] = 0; CLO[{i}] = 1; }} m = 1;", rx.ptr(&re.re)),
    };
    // range_start: a first line number already passed still starts the range
    let a1_line = match a1 {
        Addr::Line(n) => Some(*n),
        _ => None,
    };
    let mut start = format!("int st = {};", a1_expr(rx, a1));
    if let (Some(n), false) = (a1_line, posix) {
        let past_end = match a2 {
            Addr2::Line(m) => format!(" && !(LINE > {m}UL)"),
            _ => String::new(),
        };
        write!(start, " if (!st && !CLO[{i}] && LINE > {n}UL{past_end}) st = 1;").unwrap();
    }
    let begin = match a2 {
        Addr2::Line(n) => format!("if ({n}UL > LINE) ACT[{i}] = 1; else CLO[{i}] = 1;"),
        Addr2::Plus(n) => {
            if *n > 0 {
                format!("ACT[{i}] = 1; ENDL[{i}] = LINE + {n}UL;")
            } else {
                format!("CLO[{i}] = 1;")
            }
        }
        Addr2::Tilde(n) => {
            if *n > 0 {
                format!("ACT[{i}] = 1; ENDL[{i}] = LINE + {n}UL - LINE % {n}UL;")
            } else {
                format!("CLO[{i}] = 1;")
            }
        }
        Addr2::Last => format!("if (!rt_is_last()) ACT[{i}] = 1; else CLO[{i}] = 1;"),
        Addr2::Regex(_) => format!("ACT[{i}] = 1;"),
    };
    let closed_line = if a1_line.is_some() { format!("if (CLO[{i}]) m = 0; else ") } else { String::new() };
    format!("if (ACT[{i}]) {{ {active} }} else {closed_line}{{ {start} if (!st) m = 0; else {{ m = 1; {begin} }} }}")
}

/// `tick`: how often (in cycles) compiled code calls back to check whether
/// to hand over to a newer compiled version.
pub fn generate(script: &Script, cfg: &Config, tick: u64) -> Generated {
    let n = script.cmds.len();
    let mut o = String::new();
    writeln!(o, "#define DELIM {}", if cfg.null_data { 0 } else { b'\n' }).unwrap();
    writeln!(o, "#define NO_AUTOPRINT {}", cfg.quiet as i32).unwrap();
    writeln!(o, "#define POSIX_N {}", cfg.posix as i32).unwrap();
    writeln!(o, "#define NCMD {}", n.max(1)).unwrap();
    writeln!(o, "#define TICK_EVERY {}", tick.max(1)).unwrap();
    o.push_str(RUNTIME);
    o.push_str("\n/* ---- the script ---- */\n");

    let mut rx = Rx { list: Vec::new() };
    let mut data = String::new();
    let mut subs = String::new();
    let mut nsub = 0;
    let mut body = String::new();
    let utf8 = crate::locale::utf8();

    for (i, c) in script.cmds.iter().enumerate() {
        writeln!(body, "L_{}:", i).unwrap();
        let skip = match c.kind {
            Kind::BlockStart(end) => end,
            _ => i + 1,
        };
        match &c.a1 {
            Some(a1) => {
                writeln!(body, "    {}", address(&mut rx, i, a1, c.a2.as_ref(), cfg.posix)).unwrap();
                writeln!(body, "    if ({}m) goto L_{};", if c.negate { "" } else { "!" }, skip).unwrap();
            }
            None if c.negate => writeln!(body, "    goto L_{};", skip).unwrap(),
            None => {}
        }
        let slow = format!("rt_slow({});", i);
        let b: String = match &c.kind {
            Kind::BlockStart(_) | Kind::BlockEnd | Kind::Label | Kind::Nop => String::new(),
            Kind::Change(_) => {
                let in_range = if c.a2.is_some() { format!("ACT[{i}]") } else { "0".into() };
                format!("if (!{in_range} || {}) {slow} goto end_cycle;", c.negate as i32)
            }
            Kind::Branch(t) => format!("goto L_{};", t),
            Kind::BranchIf(t) => format!("if (REPLACED) {{ REPLACED = 0; goto L_{}; }}", t),
            Kind::BranchIfNot(t) => format!("if (!REPLACED) goto L_{}; REPLACED = 0;", t),
            Kind::Delete => "goto end_cycle;".into(),
            Kind::DeleteFirst => "if (rt_D()) goto restart; goto end_cycle;".into(),
            Kind::Get => "rt_g();".into(),
            Kind::GetAppend => "rt_G();".into(),
            Kind::Hold => "rt_h();".into(),
            Kind::HoldAppend => "rt_H();".into(),
            // inline: tcc doesn't inline calls
            Kind::Exchange => "{ buf_t *t_ = PS; PS = HS; HS = t_; }".into(),
            Kind::Zap => "PS->len = 0;".into(),
            Kind::Next => "if (H.at_eof(H.ctx)) goto end_script; if (!NO_AUTOPRINT) rt_out_ps(0); H.dump(H.ctx); if (!rt_read(0)) goto end_cycle;".into(),
            Kind::NextAppend => "if (H.at_eof(H.ctx)) { if (POSIX_N) goto end_cycle; goto end_script; } H.dump(H.ctx); if (!rt_read(1)) goto end_script;".into(),
            Kind::Print => "rt_out_ps(0);".into(),
            Kind::PrintFirst => "rt_P(0);".into(),
            Kind::Write(w) => format!("rt_out_ps({});", 3 + w),
            Kind::WriteFirst(w) => format!("rt_P({});", 3 + w),
            // the exit status byte: an exit code can be negative (as in GNU
            // sed), and sed_run's negative returns mean something else
            Kind::Quit(code) => format!("rt_quit(); return {};", *code & 0xff),
            Kind::QuitSilent(code) => format!("return {};", *code & 0xff),
            Kind::Translit(map) if map.iter().all(|(&k, &v)| k < 0x80 && v < 0x80) || (!utf8 && map.iter().all(|(&k, &v)| k < 0x100 && v < 0x100)) => {
                let mut tab: Vec<u8> = (0..=255u8).collect();
                for (&k, &v) in map {
                    tab[k as usize] = v as u8;
                }
                write!(data, "static const unsigned char Y_{}[256] = {{", i).unwrap();
                for (j, v) in tab.iter().enumerate() {
                    if j % 32 == 0 {
                        data.push('\n');
                    }
                    write!(data, "{},", v).unwrap();
                }
                data.push_str("};\n");
                format!("rt_y_bytes(Y_{});", i)
            }
            Kind::Subst(s)
                if s.re.re.is_some()
                    && !s.eval
                    && s.repl.iter().all(|p| matches!(p, Repl::Lit(_) | Repl::Group(_))) =>
            {
                writeln!(data, "static const rp_t RP_{}[] = {{", i).unwrap();
                let mut np = 0;
                for p in &s.repl {
                    match p {
                        Repl::Lit(b) => writeln!(data, "  {{ {}, {}, -1 }},", lit(b), b.len()).unwrap(),
                        Repl::Group(g) => writeln!(data, "  {{ 0, 0, {} }},", g).unwrap(),
                        _ => unreachable!(),
                    }
                    np += 1;
                }
                data.push_str("  { 0, 0, -1 }\n};\n");
                let p = rx.ptr(&s.re.re);
                writeln!(
                    subs,
                    "  {{ {}, RP_{}, {}, {}UL, {}, {}, {} }},",
                    p,
                    i,
                    np,
                    s.nth,
                    s.global as i32,
                    (s.print != 0) as i32,
                    s.wfile.map(|w| w as i64 + 3).unwrap_or(-1)
                )
                .unwrap();
                nsub += 1;
                format!("rt_subst(&SUB[{}]);", nsub - 1)
            }
            // through the interpreter: =, a, i, r, R, e, F, l, L, s with case
            // conversion / e / the empty regex, y with other characters
            Kind::Subst(s) => {
                // an explicit regex becomes the last one used, as resolve() does
                match &s.re.re {
                    Some(_) => format!("rx_get({}); {slow}", rx.ptr(&s.re.re)),
                    None => slow,
                }
            }
            _ => slow,
        };
        if !b.is_empty() {
            writeln!(body, "    {}", b).unwrap();
        }
    }

    // data: regexes, replacement tables, y tables
    // the sets of required literals first (see must.rs)
    for (k, r) in rx.list.iter().enumerate() {
        let any = r.c_spec().5;
        if !any.is_empty() {
            let strs: Vec<String> = any.iter().map(|a| lit(a)).collect();
            let lens: Vec<String> = any.iter().map(|a| a.len().to_string()).collect();
            writeln!(o, "static const char *const ANY{k}[] = {{ {} }};\nstatic const size_t ANYLEN{k}[] = {{ {} }};", strs.join(", "), lens.join(", ")).unwrap();
        }
    }
    writeln!(o, "static rx_t RX[{}] = {{", rx.list.len() + 1).unwrap();
    for (k, r) in rx.list.iter().enumerate() {
        let (pat, syntax, mline, must, literal, any) = r.c_spec();
        let (mp, ml) = match must {
            Some(m) => (lit(m), m.len()),
            None => ("0".to_string(), 0),
        };
        let (ap, al) = if any.is_empty() { ("0".to_string(), "0".to_string()) } else { (format!("ANY{k}"), format!("ANYLEN{k}")) };
        writeln!(o, "  {{ {}, {}, {:#x}UL, {}, {}, {}, {}, {}, {}, {}, {} }},", lit(pat), pat.len(), syntax, mline as i32, mp, ml, literal as i32, k, ap, al, any.len()).unwrap();
    }
    o.push_str("};\n");
    o.push_str(&data);
    writeln!(o, "static const sub_t SUB[{}] = {{\n{}}};", nsub + 1, subs).unwrap();

    // ranges whose first address is 0 start active
    write!(o, "static const unsigned char ACT0[NCMD] = {{").unwrap();
    for c in &script.cmds {
        write!(o, "{},", (matches!(c.a1, Some(Addr::Zero)) && c.a2.is_some()) as i32).unwrap();
    }
    o.push_str(if n == 0 { "0};\n" } else { "};\n" });
    o.push_str("static void rt_reset_ranges(void) { memcpy(ACT, ACT0, NCMD); memset(CLO, 0, NCMD); memset(ENDL, 0, sizeof ENDL); }\n");

    writeln!(
        o,
        "C_AOT_EXPORT int sed_init(const sed_host *h, int *bad, const char **msg) {{\n  H = *h;\n  RXT = RX;\n  NRX = {};\n  for (int i = 0; i < NRX; i++) {{ const char *e = rx_compile(&RX[i]); if (e) {{ *bad = i; *msg = e; return -1; }} }}\n  rt_reset_ranges();\n  return 0;\n}}",
        rx.list.len()
    )
    .unwrap();

    o.push_str("C_AOT_EXPORT int sed_run(void *ctx) {\n  int m;\n  (void)m;\n  H.ctx = ctx;\n");
    o.push_str("  switch (setjmp(FATAL)) { case 0: break; case 1: return RUN_NO_PREVIOUS_REGEX; case 2: return RUN_INT_MAX; default: return RUN_HOST_ERROR; }\n");
    o.push_str("new_cycle:\n  if (++TICKS >= TICK_EVERY) { TICKS = 0; if (H.tick(H.ctx)) return RUN_YIELD; }\n  if (!rt_read(0)) return RUN_DONE;\nrestart:\n");
    o.push_str(&body);
    writeln!(o, "L_{}:", n).unwrap();
    o.push_str("end_script:\n  if (!NO_AUTOPRINT) rt_out_ps(0);\nend_cycle:\n  H.dump(H.ctx);\n  goto new_cycle;\n  goto restart;\n}\n");
    Generated { source: o, regexes: rx.list }
}
