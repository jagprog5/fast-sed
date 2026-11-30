//! Moving a running script from the interpreter to compiled code (aot/).
//!
//! Every run starts in the interpreter, so short runs pay nothing. When a
//! script that compiled code can speed up keeps running, its C is generated
//! (on this thread, well under a millisecond) and compiled on a background
//! thread while the interpreter carries on. At the next cycle boundary after
//! the code is ready, the run moves over: the hold space, line number, range
//! states and last regex are handed to the compiled code, which then reads
//! the rest of the input through the interpreter's own I/O (callbacks below).
//!
//! Tiers: first libtcc (bundled next to the executable, else the system's),
//! which compiles in a few ms; later, the same source compiled again with an
//! optimizing system compiler (-O2 -march=native). If compiling fails at any
//! point, the run simply stays where it is.
//!
//! A compile can't be interrupted: a run that ends while one is in progress
//! waits for it (see shutdown). So a compile only starts when it is expected
//! to pay for itself, and the slow optimizing one only once the first tier
//! has already saved more than it costs (see `Policy`), so that even waiting
//! for it at exit leaves the run ahead. If compiled code turns out slower
//! than the interpreter, the run moves back to the interpreter.
//!
//! SED_AOT (for testing): `off` never compiles; `at:N` compiles
//! synchronously and switches before line N+1; `at:N:M` also switches to the
//! optimizing tier after M lines (checked every cycle); `at:N:bM` moves back
//! to the interpreter after M lines instead, and `at:N:bM:K` then on to the
//! optimizing tier after K lines.

use super::*;
use crate::aot::codegen;
use std::ffi::{c_char, c_int, c_ulong, c_void};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// How often (in cycles) the interpreter and compiled code check the clock.
const TICK: u64 = 1024;

// ---------------------------------------------------------------------------
// running out of memory on the compile thread
//
// The allocator can't fail an allocation (Rust then aborts) or unwind out of
// it (undefined behaviour, and panics abort here anyway), so a compile thread
// whose allocation fails stops where it is and sleeps for good, after setting
// COMPILE_STUCK. Its compile simply never finishes: the run carries on where
// it is, as when a compile fails, and no other compile starts. If memory is
// really gone, the main thread's next allocation fails and does what GNU sed
// does (main.rs). The main thread never blocks on a compile thread without
// watching COMPILE_STUCK (see wait_for), and exiting ends the sleeping
// thread. It holds no lock the main thread needs: the only one, libtcc's, is
// taken by tier-1 compiles, and the main thread uses it only for tcc code it
// has loaded, which it never has while a tier-1 compile runs.

static COMPILE_STUCK: AtomicBool = AtomicBool::new(false);

/// SED_TEST_COMPILE_OOM=N (for testing): the compile thread's Nth allocation
/// fails. Checked by the allocator only while this is on.
pub(crate) static TEST_OOM: AtomicBool = AtomicBool::new(false);

std::thread_local! {
    /// the allocations left before the test failure (0: none planned)
    static TEST_OOM_LEFT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// The allocator's test hook (see TEST_OOM): should this allocation fail?
pub(crate) fn test_alloc_fails() -> bool {
    TEST_OOM_LEFT
        .try_with(|left| match left.get() {
            0 => false,
            1 => true,
            n => {
                left.set(n - 1);
                false
            }
        })
        .unwrap_or(false)
}

/// An allocation failed off the main thread (only compile threads exist):
/// sleep for good (see above). Allocates nothing.
pub(crate) fn compile_thread_out_of_memory() -> ! {
    COMPILE_STUCK.store(true, Ordering::SeqCst);
    loop {
        std::thread::sleep(Duration::from_secs(3600));
    }
}

/// Waits for a compile thread to end, unless it is stuck (see above): then
/// the handle is dropped, detaching it. Never blocks on a stuck thread.
fn wait_for(h: std::thread::JoinHandle<()>) {
    loop {
        if h.is_finished() {
            let _ = h.join();
            return;
        }
        if COMPILE_STUCK.load(Ordering::SeqCst) {
            return;
        }
        std::thread::sleep(Duration::from_micros(200));
    }
}

/// The numbers the tier decisions use. Speedups are deliberately
/// conservative lower bounds of what was measured on the benchmarks.
mod policy {
    use std::time::Duration;
    /// Expected libtcc compile time (measured: 2.5-5.5 ms).
    pub const TIER1_COST: Duration = Duration::from_millis(4);
    /// Expected optimizing compile time: this many times libtcc's actual
    /// compile time (measured: 19-64x), and at least TIER2_MIN_COST.
    pub const TIER2_COST_RATIO: u32 = 60;
    pub const TIER2_MIN_COST: Duration = Duration::from_millis(150);
    /// libtcc code vs the interpreter (measured: 2-6x on scripts worth
    /// compiling), and optimized code vs libtcc code (measured: 1.7-5x).
    pub const TIER1_SPEEDUP: f64 = 3.0;
    pub const TIER2_SPEEDUP: f64 = 1.5;
    /// Interpreting at least this long before judging its speed.
    pub const MIN_SAMPLE: Duration = Duration::from_millis(1);
    /// Input of unknown size (a pipe): compile only after running this long.
    /// The run is then expected to go on about as long again, and if it ends
    /// at once instead, waiting for libtcc costs at most an eighth more.
    pub const UNKNOWN_SIZE_WAIT: Duration = Duration::from_millis(32);
    /// The optimizing compile, when the input's size is known (and the
    /// script has no q): the rest of the run must be expected to save this
    /// many times what it costs.
    pub const TIER2_MARGIN: f64 = 2.0;
    /// Input of unknown size: libtcc code must already have saved this many
    /// times its cost, or the run must have gone on for UNKNOWN_SIZE_RUNS
    /// times its cost (then, if it ends at once, waiting adds at most an
    /// eighth).
    pub const TIER2_BANKED: f64 = 2.0;
    pub const UNKNOWN_SIZE_RUNS: f64 = 8.0;
    /// After this long in libtcc code, it must be this much faster than the
    /// interpreter was, or the run moves back to the interpreter.
    pub const JUDGE_AFTER: Duration = Duration::from_millis(8);
    pub const MIN_GAIN: f64 = 1.1;
}

/// runtime.c's buf_t: a buffer compiled code owns (allocated with malloc).
#[repr(C)]
struct CBuf {
    p: *mut u8,
    len: usize,
    cap: usize,
    chomped: c_int,
}

/// runtime.c's rt_reserve: grows a buf_t to hold at least n bytes (its own
/// allocator, so that this side never allocates or frees its memory).
type ReserveFn = extern "C" fn(*mut CBuf, usize);

#[repr(C)]
struct SedHost {
    ctx: *mut c_void,
    read_into: extern "C" fn(*mut c_void, *mut CBuf, ReserveFn, *mut c_int) -> c_int,
    is_last: extern "C" fn(*mut c_void) -> c_int,
    at_eof: extern "C" fn(*mut c_void) -> c_int,
    out: extern "C" fn(*mut c_void, c_int, *const u8, usize, c_int),
    dump: extern "C" fn(*mut c_void),
    fix_nl: extern "C" fn(*mut c_void),
    slow: extern "C" fn(*mut c_void, c_int, c_int, *mut *const u8, *mut usize, *mut c_int, *mut c_int) -> c_int,
    tick: extern "C" fn(*mut c_void) -> c_int,
    oom: extern "C" fn(*mut c_void),
}

#[repr(C)]
struct SedState {
    hs: *const u8,
    hslen: usize,
    hs_chomped: c_int,
    line: c_ulong,
    act: *mut u8,
    clo: *mut u8,
    endl: *mut c_ulong,
    last_rx: c_int,
}

type InitFn = unsafe extern "C" fn(*const SedHost, *mut c_int, *mut *const c_char) -> c_int;
/// sed_run(ctx): `ctx` is the Exec, passed on every call (see aot_run)
type RunFn = unsafe extern "C" fn(*mut c_void) -> c_int;
type ImportFn = unsafe extern "C" fn(*const SedState);
type ExportFn = unsafe extern "C" fn(*mut SedState);
type ReleaseFn = unsafe extern "C" fn();

const RUN_DONE: c_int = -1;
const RUN_NO_PREVIOUS_REGEX: c_int = -2;
const RUN_INT_MAX: c_int = -4;
const RUN_HOST_ERROR: c_int = -5;
const RUN_YIELD: c_int = -6;

const OUT_LINE: c_int = 1;
const OUT_NOLF: c_int = 2;

/// Compiled, loaded and initialised code.
struct Loaded {
    _lib: c_aot_compile::Library,
    run: RunFn,
    import: ImportFn,
    export: ExportFn,
    /// frees the code's buffers and regexes (see Drop)
    release: ReleaseFn,
    tier: u8,
    /// which compiler produced it
    kind: String,
}

// The calls into a Loaded go through the methods below, whose borrows make
// the compiler check what the C side needs: a version is initialised (load
// makes a Loaded only after sed_init succeeds), never runs while a Handover
// still points into its hold space (run takes &mut self, export lends &self
// to the Handover), and is freed (Drop) only when neither is going on.

impl Loaded {
    fn is_tcc(&self) -> bool {
        self.kind.to_lowercase().contains("tcc")
    }

    /// Runs the code from a cycle boundary. `ctx` must be the Exec, used by
    /// nothing else until this returns (see aot_run).
    unsafe fn run(&mut self, ctx: *mut c_void) -> c_int {
        // SAFETY: initialised code; ctx as the caller guarantees
        unsafe { (self.run)(ctx) }
    }

    /// The code's state at a cycle boundary. The range state is written into
    /// `ranges`; the hold space stays the code's, lent to the Handover.
    fn export<'a>(&'a self, ranges: &'a mut Ranges) -> Handover<'a> {
        let mut raw = SedState {
            hs: std::ptr::null(),
            hslen: 0,
            hs_chomped: 0,
            line: 0,
            act: ranges.act.as_mut_ptr(),
            clo: ranges.clo.as_mut_ptr(),
            endl: ranges.endl.as_mut_ptr(),
            last_rx: -1,
        };
        // SAFETY: initialised code; the arrays hold NCMD entries (Ranges)
        unsafe { (self.export)(&mut raw) };
        Handover { raw, _from: std::marker::PhantomData }
    }

    /// Takes the state over (the code copies the hold space).
    fn import(&mut self, h: &Handover<'_>) {
        // SAFETY: initialised code; the Handover's pointers are valid
        unsafe { (self.import)(&h.raw) }
    }
}

impl Drop for Loaded {
    /// Unloading the code doesn't free what it allocated (the pattern and
    /// hold spaces, the regexes): it does that first.
    fn drop(&mut self) {
        // SAFETY: initialised code, not running (that borrows it) and not
        // lending its hold space (likewise); _lib is dropped after this
        unsafe { (self.release)() }
    }
}

/// The range state of a handover, one entry per command (NCMD).
struct Ranges {
    act: Vec<u8>,
    clo: Vec<u8>,
    endl: Vec<c_ulong>,
}

/// A run's state at a cycle boundary, between the interpreter and compiled
/// code or two compiled versions. It borrows the hold space from where it
/// came from (and the range state's arrays), so that can't be freed or
/// changed while the state is on its way.
struct Handover<'a> {
    raw: SedState,
    _from: std::marker::PhantomData<&'a [u8]>,
}

impl<'a> Handover<'a> {
    /// The interpreter's state.
    fn from_interp(hs: &'a [u8], hs_nl: bool, line: usize, ranges: &'a mut Ranges, last_rx: c_int) -> Handover<'a> {
        let raw = SedState {
            hs: hs.as_ptr(),
            hslen: hs.len(),
            hs_chomped: hs_nl as c_int,
            line: line as c_ulong,
            act: ranges.act.as_mut_ptr(),
            clo: ranges.clo.as_mut_ptr(),
            endl: ranges.endl.as_mut_ptr(),
            last_rx,
        };
        Handover { raw, _from: std::marker::PhantomData }
    }

    fn hs(&self) -> &'a [u8] {
        if self.raw.hslen == 0 {
            &[]
        } else {
            // SAFETY: hs/hslen describe a hold space borrowed for 'a
            unsafe { std::slice::from_raw_parts(self.raw.hs, self.raw.hslen) }
        }
    }
}

enum Mode {
    Auto,
    /// tests: switch before line `.0 + 1`, then to tier 2 after `.1` lines,
    /// or back to the interpreter after `.2` lines
    At(u64, Option<u64>, Option<u64>),
}

/// Time and input spent, for judging speeds.
#[derive(Default, Clone, Copy)]
struct Spent {
    time: Duration,
    bytes: u64,
}

impl Spent {
    /// bytes per second, once there is enough of a sample
    fn rate(&self) -> Option<f64> {
        (self.time >= policy::MIN_SAMPLE && self.bytes > 0).then(|| self.bytes as f64 / self.time.as_secs_f64())
    }
}

pub(super) struct Aot<'a> {
    mode: Mode,
    script: &'a Script,
    cfg: &'a Config,
    tick: u64,
    /// the C source and its regex table, generated when first needed (so
    /// runs that never compile don't pay for it)
    gen: Option<codegen::Generated>,
    /// the input's size, if known and if the script can't stop early (q, Q)
    total: Option<u64>,
    /// the previous check: when, and how much input had been read
    last: (Instant, u64),
    started: Instant,
    /// time and input spent in the interpreter, in libtcc code, and in
    /// optimized code
    interp: Spent,
    tier1: Spent,
    tier2: Spent,
    /// estimated time libtcc code has saved so far, vs the interpreter
    saved: f64,
    /// libtcc's actual compile time
    tier1_cost: Option<Duration>,
    pending: Option<(u8, Instant, mpsc::Receiver<Result<(c_aot_compile::Library, String), String>>)>,
    /// the compiled version running now, if any: its tier, and whether
    /// libtcc made it (the version itself is aot_run's, out of the
    /// callbacks' reach)
    running: Option<(u8, bool)>,
    next: Option<Loaded>,
    tier1_tried: bool,
    tier2_tried: bool,
    /// compiled code was slower: move back to the interpreter (from libtcc
    /// code, the optimizing tier may still be tried later)
    back: bool,
    /// the tiers whose speed has been judged (once each, see poll)
    judged: [bool; 3],
    /// an error raised in a callback, returned once the compiled code stops
    error: Option<RuntimeError>,
    /// the background compile (see shutdown)
    worker: Option<std::thread::JoinHandle<()>>,
    trace: bool,
}

impl<'a> Aot<'a> {
    /// For a script compiled code can help (see codegen::worthwhile).
    pub(super) fn new(script: &'a Script, cfg: &'a Config, input: &Input) -> Option<Box<Aot<'a>>> {
        let mode = match std::env::var("SED_AOT").ok().as_deref() {
            Some("off") => return None,
            Some(s) if s.starts_with("at:") => {
                let mut it = s[3..].split(':');
                let n = it.next()?.parse().ok()?;
                match it.next() {
                    None => Mode::At(n, None, None),
                    Some(m) => match m.strip_prefix('b') {
                        // at:N:bM, at:N:bM:K
                        Some(b) => {
                            let later = match it.next() {
                                Some(k) => Some(k.parse().ok()?),
                                None => None,
                            };
                            Mode::At(n, later, Some(b.parse().ok()?))
                        }
                        None => Mode::At(n, Some(m.parse().ok()?), None),
                    },
                }
            }
            _ => Mode::Auto,
        };
        if !codegen::worthwhile(script, cfg) {
            return None;
        }
        let may_stop = script.cmds.iter().any(|c| matches!(c.kind, Kind::Quit(_) | Kind::QuitSilent(_)));
        let total = if may_stop || !matches!(mode, Mode::Auto) { None } else { input.known_size() };
        let tick = if matches!(mode, Mode::At(_, Some(_), _) | Mode::At(_, _, Some(_))) { 1 } else { TICK };
        let now = Instant::now();
        Some(Box::new(Aot {
            mode,
            script,
            cfg,
            tick,
            gen: None,
            total,
            last: (now, 0),
            started: now,
            interp: Spent::default(),
            tier1: Spent::default(),
            tier2: Spent::default(),
            saved: 0.0,
            tier1_cost: None,
            pending: None,
            running: None,
            next: None,
            tier1_tried: false,
            tier2_tried: false,
            back: false,
            judged: [false; 3],
            error: None,
            worker: None,
            trace: std::env::var_os("SED_AOT_TRACE").is_some(),
        }))
    }

    fn start(&mut self, tier: u8) {
        let (script, cfg, tick) = (self.script, self.cfg, self.tick);
        let source = self.gen.get_or_insert_with(|| codegen::generate(script, cfg, tick)).source.clone();
        let (tx, rx) = mpsc::channel();
        if tier == 1 {
            self.tier1_tried = true;
        } else {
            self.tier2_tried = true;
        }
        if let Some(old) = self.worker.take() {
            wait_for(old); // finished (its result was collected), or stuck
        }
        if COMPILE_STUCK.load(Ordering::SeqCst) {
            // memory ran out in a compile: no more of them
            return;
        }
        if self.trace {
            eprintln!("sed: compiling (tier {}) after {:?}", tier, self.started.elapsed());
        }
        let fail_at: u64 = std::env::var("SED_TEST_COMPILE_OOM").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
        if fail_at > 0 {
            TEST_OOM.store(true, Ordering::SeqCst);
        }
        let spawned = std::thread::Builder::new().name(format!("sed-cc{}", tier)).spawn(move || {
            TEST_OOM_LEFT.with(|left| left.set(fail_at));
            let _ = tx.send(compile(&source, tier));
        });
        if let Ok(handle) = spawned {
            self.pending = Some((tier, Instant::now(), rx));
            self.worker = Some(handle);
        }
    }

    /// Waits for (blocking) or polls a running compile.
    fn collect(&mut self, ctx: *mut c_void, block: bool) {
        let Some((tier, began, rx)) = &self.pending else { return };
        let r = if block {
            // (never blocking on a stuck compile: see COMPILE_STUCK)
            loop {
                match rx.recv_timeout(Duration::from_millis(1)) {
                    Ok(r) => break Ok(r),
                    Err(mpsc::RecvTimeoutError::Disconnected) => break Err(()),
                    Err(mpsc::RecvTimeoutError::Timeout) if COMPILE_STUCK.load(Ordering::SeqCst) => break Err(()),
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
            }
        } else {
            match rx.try_recv() {
                Ok(r) => Ok(r),
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => Err(()),
            }
        };
        let (tier, took) = (*tier, began.elapsed());
        self.pending = None;
        match r {
            Ok(Ok((lib, kind))) => match load(lib, ctx, tier, kind) {
                Some(l) => {
                    if self.trace {
                        eprintln!("sed: compiled ({}, tier {}) in {:?}, after {:?}", l.kind, tier, took, self.started.elapsed());
                    }
                    if tier == 1 {
                        self.tier1_cost = Some(took);
                    }
                    self.next = Some(l);
                }
                None => {
                    if self.trace {
                        eprintln!("sed: compiled code failed to initialise (tier {})", tier);
                    }
                }
            },
            Ok(Err(e)) => {
                if self.trace {
                    eprintln!("sed: compiling failed (tier {}): {}", tier, e);
                }
            }
            Err(()) => {
                if self.trace {
                    eprintln!("sed: compiling failed (tier {}): no result", tier);
                }
            }
        }
    }

    /// How much longer the run is expected to go on at `rate`: from the
    /// input left if its size is known, else as long again as so far.
    fn remaining(&self, consumed: u64, rate: f64) -> f64 {
        match self.total {
            Some(t) => t.saturating_sub(consumed) as f64 / rate,
            None => self.started.elapsed().as_secs_f64(),
        }
    }

    /// Start libtcc? Only if the time it is expected to save in the rest of
    /// the run is more than it costs (it is waited for if the run ends first).
    fn want_tier1(&self, consumed: u64) -> bool {
        let Some(rate) = self.interp.rate() else { return false };
        if self.total.is_none() && self.started.elapsed() < policy::UNKNOWN_SIZE_WAIT {
            return false;
        }
        let cost = policy::TIER1_COST.as_secs_f64();
        let left = self.remaining(consumed, rate);
        (left - cost) * (1.0 - 1.0 / policy::TIER1_SPEEDUP) >= cost
    }

    /// Start the optimizing compiler, from libtcc code (`tier_now` 1) or
    /// from the interpreter? Only if the rest of the run is expected to
    /// repay it by a margin. When the input's size is known, the rest of the
    /// run is too; otherwise, only once waiting for it at exit can't undo
    /// what was gained: libtcc code has already saved a multiple of its cost,
    /// or the run has gone on for long enough that the wait is a small part.
    fn want_tier2(&self, consumed: u64, tier_now: u8) -> bool {
        let rate = if tier_now == 1 { self.tier1.rate() } else { self.interp.rate() };
        let Some(rate) = rate else { return false };
        let ratio = self.tier1_cost.unwrap_or(policy::TIER1_COST) * policy::TIER2_COST_RATIO;
        let cost = ratio.max(policy::TIER2_MIN_COST).as_secs_f64();
        if self.total.is_none()
            && self.saved < policy::TIER2_BANKED * cost
            && self.started.elapsed().as_secs_f64() < policy::UNKNOWN_SIZE_RUNS * cost
        {
            return false;
        }
        let left = self.remaining(consumed, rate);
        (left - cost) * (1.0 - 1.0 / policy::TIER2_SPEEDUP) >= policy::TIER2_MARGIN * cost
    }

    /// The periodic check, from the interpreter or from compiled code, with
    /// the lines and bytes of input read so far: starts and collects
    /// compiles. Returns whether to switch now: to compiled code once it is
    /// ready, or (with `back` set) back to the interpreter.
    fn poll(&mut self, ctx: *mut c_void, lines: u64, consumed: u64) -> bool {
        let tier_now = self.running.map_or(0, |(tier, _)| tier);
        match self.mode {
            Mode::Auto => {
                // account for the time since the last check, in the tier
                // that ran it
                let now = Instant::now();
                let spent = Spent { time: now - self.last.0, bytes: consumed.saturating_sub(self.last.1) };
                self.last = (now, consumed);
                match tier_now {
                    0 => {
                        self.interp.time += spent.time;
                        self.interp.bytes += spent.bytes;
                    }
                    _ => {
                        let t = if tier_now == 1 { &mut self.tier1 } else { &mut self.tier2 };
                        t.time += spent.time;
                        t.bytes += spent.bytes;
                        if let Some(rate) = self.interp.rate() {
                            self.saved += spent.bytes as f64 / rate - spent.time.as_secs_f64();
                        }
                    }
                }
                // once, after JUDGE_AFTER in a compiled tier: is it faster?
                let spent_here = if tier_now == 1 { self.tier1 } else { self.tier2 };
                let t = tier_now as usize;
                if tier_now > 0 && !self.judged[t] && self.pending.is_none() && spent_here.time >= policy::JUDGE_AFTER {
                    self.judged[t] = true;
                    if let (Some(r0), Some(r1)) = (self.interp.rate(), spent_here.rate()) {
                        if r1 < r0 * policy::MIN_GAIN {
                            if self.trace {
                                eprintln!("sed: compiled code is slower ({:.0} vs {:.0} MB/s): back to the interpreter", r1 / 1e6, r0 / 1e6);
                            }
                            self.back = true;
                            if tier_now == 2 {
                                self.tier2_tried = true;
                            }
                            self.next = None;
                            return true;
                        }
                    }
                }
                if self.pending.is_none() && self.next.is_none() && !self.back {
                    // the optimizing compiler first, if it is worth it already
                    // (then libtcc would only be a detour)
                    let tcc_now = tier_now == 1 && self.running.is_some_and(|(_, tcc)| tcc);
                    if (tier_now == 0 || tcc_now) && !self.tier2_tried && self.want_tier2(consumed, tier_now) {
                        self.tier1_tried = true;
                        self.start(2);
                    } else if tier_now == 0 && !self.tier1_tried && self.want_tier1(consumed) {
                        self.start(1);
                    }
                }
                self.collect(ctx, false);
            }
            Mode::At(n, m, back) => {
                if tier_now == 0 && !self.tier1_tried && lines >= n {
                    self.start(1);
                    self.collect(ctx, true);
                } else if tier_now == 1 && !self.judged[1] && back.is_some_and(|b| lines >= b) {
                    // (judged: so that this happens once)
                    self.judged[1] = true;
                    self.back = true;
                    if m.is_none() {
                        self.tier2_tried = true;
                    }
                    return true;
                } else if tier_now == 0 && back.is_some() && self.tier1_tried && !self.tier2_tried && m.is_some_and(|m| lines >= m) {
                    // at:N:bM:K: from the interpreter to the optimizing tier
                    self.start(2);
                    self.collect(ctx, true);
                } else if tier_now == 1 && back.is_none() && !self.tier2_tried && m.is_some_and(|m| lines >= m) {
                    self.start(2);
                    self.collect(ctx, true);
                }
            }
        }
        self.next.is_some()
    }
}

/// The candidate compilers of a tier, then compiling `source` with the first
/// that works. Runs on the background thread.
fn compile(source: &str, tier: u8) -> Result<(c_aot_compile::Library, String), String> {
    use c_aot_compile::{Candidate, Compiler};
    let test = "#define _GNU_SOURCE\n#include <regex.h>\n#include <setjmp.h>\nC_AOT_EXPORT int c_aot_test(void) { return RE_SYNTAX_POSIX_BASIC ? 0 : 1; }\n";
    let mut list = Vec::new();
    if tier == 1 {
        // the bundled libtcc (tcc/ next to the executable), the system's,
        // tcc as a program; then whatever compiler there is
        if let Some(dir) = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("tcc"))) {
            list.push(Candidate::tcc_library(dir.join("libtcc.so")));
        }
        list.push(Candidate::tcc_library("libtcc.so"));
        list.push(Candidate::executable("tcc"));
        list.extend(c_aot_compile::memory_first_candidates(None));
    } else {
        // optimizing compilers only (fast_candidates ends with tcc: drop it)
        list.extend(c_aot_compile::fast_candidates(None).into_iter().filter(|c| !format!("{:?}", c).to_lowercase().contains("tcc")));
    }
    let list: Vec<Candidate> = list.into_iter().map(|c| c.with_test(test)).collect();
    let compiler = Compiler::resolve(&list).map_err(|e| e.to_string())?;
    let kind = format!("{:?}", compiler.kind());
    let kind = if kind.to_lowercase().contains("tcc") { format!("libtcc {}", compiler.path().display()) } else { format!("{} {}", kind, compiler.path().display()) };
    compiler.compile(source).map(|lib| (lib, kind)).map_err(|e| e.to_string())
}

/// Looks up the entry points and initialises the code (compiles its regexes).
fn load(lib: c_aot_compile::Library, ctx: *mut c_void, tier: u8, kind: String) -> Option<Loaded> {
    // SAFETY: the types match the definitions in runtime.c / codegen.rs
    unsafe {
        let init: InitFn = *lib.get::<InitFn>(c"sed_init")?;
        let run: RunFn = *lib.get::<RunFn>(c"sed_run")?;
        let import: ImportFn = *lib.get::<ImportFn>(c"sed_import")?;
        let export: ExportFn = *lib.get::<ExportFn>(c"sed_export")?;
        let release: ReleaseFn = *lib.get::<ReleaseFn>(c"sed_release")?;
        let host = SedHost {
            // (only until the first run: sed_run sets it on every call)
            ctx,
            read_into: cb_read_into,
            is_last: cb_is_last,
            at_eof: cb_at_eof,
            out: cb_out,
            dump: cb_dump,
            fix_nl: cb_fix_nl,
            slow: cb_slow,
            tick: cb_tick,
            oom: cb_oom,
        };
        let mut bad: c_int = 0;
        let mut msg: *const c_char = std::ptr::null();
        if init(&host, &mut bad, &mut msg) != 0 {
            return None;
        }
        Some(Loaded { _lib: lib, run, import, export, release, tier, kind })
    }
}

impl Aot<'_> {
    /// At the end of the run: waits for a compile still in progress (a
    /// compile can't be interrupted safely), so that nothing outlives sed.
    /// The tier policy keeps that wait smaller than what compiling saved.
    pub(super) fn shutdown(&mut self) {
        if let Some(h) = self.worker.take() {
            if self.trace && !h.is_finished() {
                eprintln!("sed: waiting for a compile to finish");
            }
            wait_for(h);
        }
    }
}

impl Drop for Aot<'_> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl<'a> Exec<'a> {
    /// At a cycle boundary in the interpreter: every TICK cycles, check
    /// whether to compile, and whether compiled code is ready to take over.
    pub(super) fn aot_due(&mut self) -> bool {
        let Some(aot) = self.aot.as_mut() else { return false };
        self.cycles += 1;
        let every = if matches!(aot.mode, Mode::At(..)) { 1 } else { TICK };
        if self.cycles % every != 0 {
            return false;
        }
        let ctx = self as *mut Exec<'a> as *mut c_void;
        let (lines, consumed) = (self.line as u64, self.input.consumed);
        // poll only stores ctx for later callbacks; it doesn't call back
        let aot = self.aot.as_mut().unwrap();
        // (back: already in the interpreter)
        aot.poll(ctx, lines, consumed) && !aot.back
    }

    /// Runs the rest of the input in compiled code, from a cycle boundary.
    /// Ok(false): compiled code was slower, and the run continues in the
    /// interpreter, at a cycle boundary, with the state handed back.
    pub(super) fn aot_run(&mut self) -> Result<bool, RuntimeError> {
        let n = self.script.cmds.len().max(1);
        let mut ranges = Ranges { act: vec![0u8; n], clo: vec![0u8; n], endl: vec![0; n] };
        for i in 0..self.script.cmds.len() {
            ranges.act[i] = self.active[i] as u8;
            ranges.clo[i] = self.closed[i] as u8;
            ranges.endl[i] = self.end[i] as c_ulong;
        }
        let gen = self.aot.as_ref().and_then(|a| a.gen.as_ref());
        let last_rx = match (&self.last_re, gen) {
            (Some(r), Some(g)) => g.regexes.iter().position(|x| Rc::ptr_eq(x, r)).map_or(-1, |i| i as c_int),
            _ => -1,
        };
        // the version running now: here, out of the callbacks' reach (they
        // use self.aot, which only knows its tier)
        let mut running: Option<Loaded> = None;
        loop {
            let aot = self.aot.as_mut().unwrap();
            if aot.back {
                let cur = running.take().expect("compiled code running");
                let line;
                {
                    let h = cur.export(&mut ranges);
                    self.hs.clear();
                    self.hs.extend_from_slice(h.hs());
                    self.hs_nl = h.raw.hs_chomped != 0;
                    line = h.raw.line;
                    self.line = line as usize;
                    let rx = h.raw.last_rx;
                    self.last_re = (rx >= 0).then(|| aot.gen.as_ref().and_then(|g| g.regexes.get(rx as usize).cloned())).flatten();
                }
                for i in 0..self.script.cmds.len() {
                    self.active[i] = ranges.act[i] != 0;
                    self.closed[i] = ranges.clo[i] != 0;
                    self.end[i] = ranges.endl[i] as usize;
                }
                if aot.trace {
                    eprintln!("sed: back in the interpreter at line {}", line);
                }
                drop(cur);
                aot.running = None;
                // the handover (copying the hold space) isn't counted
                // as the interpreter's time
                aot.last = (Instant::now(), self.input.consumed);
                // the optimizing tier may still come
                aot.back = false;
                return Ok(false);
            }
            let mut next = aot.next.take().expect("compiled code ready");
            let line = match &running {
                // from one compiled version to the next
                Some(cur) => {
                    let h = cur.export(&mut ranges);
                    next.import(&h);
                    h.raw.line
                }
                // from the interpreter
                None => {
                    let h = Handover::from_interp(&self.hs, self.hs_nl, self.line, &mut ranges, last_rx);
                    next.import(&h);
                    h.raw.line
                }
            };
            if running.is_none() {
                // the interpreter's hold space was copied, and nothing uses
                // it until the state comes back (which fills it again): it
                // is freed meanwhile
                self.hs = Vec::new();
            }
            // the handover (copying the hold space) isn't counted as the
            // new code's time
            aot.last = (Instant::now(), self.input.consumed);
            if aot.trace {
                eprintln!("sed: switched to compiled code (tier {}) at line {}", next.tier, line);
            }
            aot.running = Some((next.tier, next.is_tcc()));
            // the previous version is freed and unloaded here
            let cur = running.insert(next);
            // the callbacks reach the Exec through this pointer while the
            // code runs: it is derived from this call's `self` (not from an
            // older borrow, as the ctx given at load time was), so that what
            // they do through it is visible here, past `self`'s noalias
            let ctx = self as *mut Exec<'a> as *mut c_void;
            // SAFETY: ctx is self, which is not used otherwise until run
            // returns
            let r = unsafe { cur.run(ctx) };
            match r {
                RUN_YIELD => continue,
                RUN_DONE => return Ok(true),
                RUN_NO_PREVIOUS_REGEX => {
                    self.last_re = None;
                    let none = Re { re: None, disp: Vec::new() };
                    return self.resolve(&none).map(|_| true);
                }
                RUN_INT_MAX => return Err(RuntimeError("regex input buffer length larger than INT_MAX".into(), 4)),
                RUN_HOST_ERROR => {
                    let err = self.aot.as_mut().and_then(|a| a.error.take());
                    return Err(err.unwrap_or(RuntimeError(String::new(), 4)));
                }
                code => {
                    self.quit = Some(code);
                    return Ok(true);
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// callbacks from compiled code

fn exec<'a>(ctx: *mut c_void) -> &'a mut Exec<'static> {
    // SAFETY: ctx is the Exec that loaded the code; compiled code runs on
    // its thread, inside aot_run, and calls back one function at a time
    unsafe { &mut *(ctx as *mut Exec<'static>) }
}

fn keep_error(e: &mut Exec<'_>, err: RuntimeError) -> c_int {
    if let Some(a) = e.aot.as_mut() {
        a.error = Some(err);
    }
    -1
}

/// The input reader writing straight into compiled code's pattern space,
/// after what is already there (see Sink).
struct CSink {
    buf: *mut CBuf,
    reserve: ReserveFn,
    /// where the record starts
    start: usize,
}

impl Sink for CSink {
    fn clear(&mut self) {
        // SAFETY: buf is compiled code's live buffer, for the whole callback
        unsafe { (*self.buf).len = self.start };
    }
    #[inline]
    fn put(&mut self, b: &[u8]) {
        // SAFETY: as above; reserve makes room (it may move the buffer, so
        // p is read after it), and nothing else uses the buffer meanwhile
        // (compiled code is waiting in this callback, on this thread)
        unsafe {
            let len = (*self.buf).len;
            (self.reserve)(self.buf, len + b.len());
            std::ptr::copy_nonoverlapping(b.as_ptr(), (*self.buf).p.add(len), b.len());
            (*self.buf).len = len + b.len();
        }
    }
    fn written(&self) -> usize {
        // SAFETY: as above
        unsafe { (*self.buf).len - self.start }
    }
}

/// The next input line, appended to `dst` (compiled code's pattern space).
/// flags: 1 = it ended with the delimiter, 2 = a new file starts (-s/-i).
/// Returns 1, 0 at the end of the input, -1 on a fatal error.
extern "C" fn cb_read_into(ctx: *mut c_void, dst: *mut CBuf, reserve: ReserveFn, flags: *mut c_int) -> c_int {
    let e = exec(ctx);
    // SAFETY: dst is compiled code's pattern space (see CSink)
    let mut sink = CSink { buf: dst, reserve, start: unsafe { (*dst).len } };
    let nl = match e.next_record(&mut sink) {
        Ok(Some(nl)) => nl,
        Ok(None) => return 0,
        Err(err) => return keep_error(e, err),
    };
    let reset = std::mem::take(&mut e.file_started) && (e.cfg.separate || e.cfg.in_place.is_some());
    if reset {
        // `0r file` before the first line of each file, as run_inner does
        let script = e.script;
        for c in &script.cmds {
            if let (Some(Addr::Zero), None, Kind::ReadFile(name)) = (&c.a1, &c.a2, &c.kind) {
                e.append.push(AppendItem::File(name.clone()));
            }
        }
        e.dump_append();
    }
    // SAFETY: valid out pointer
    unsafe {
        *flags = nl as c_int | ((reset as c_int) << 1);
    }
    1
}

extern "C" fn cb_is_last(ctx: *mut c_void) -> c_int {
    exec(ctx).input.is_last() as c_int
}

extern "C" fn cb_at_eof(ctx: *mut c_void) -> c_int {
    exec(ctx).input.at_eof() as c_int
}

extern "C" fn cb_out(ctx: *mut c_void, fid: c_int, p: *const u8, n: usize, mode: c_int) {
    let e = exec(ctx);
    let data = if n == 0 {
        &[][..]
    } else {
        // SAFETY: the C side passes a valid buffer of n bytes
        unsafe { std::slice::from_raw_parts(p, n) }
    };
    let idx = match fid {
        0 => e.cur_out,
        1 => 0,
        2 => 1,
        k => e.wmap[(k - 3) as usize],
    };
    match mode {
        OUT_LINE => e.wr_line(idx, data, true),
        OUT_NOLF => e.wr_line(idx, data, false),
        _ => e.wr(idx, data),
    }
}

extern "C" fn cb_dump(ctx: *mut c_void) {
    exec(ctx).dump_append();
}

extern "C" fn cb_fix_nl(ctx: *mut c_void) {
    let e = exec(ctx);
    e.fix_missing_nl(e.cur_out);
}

extern "C" fn cb_slow(
    ctx: *mut c_void,
    cmd: c_int,
    last_rx: c_int,
    ps: *mut *const u8,
    n: *mut usize,
    chomped: *mut c_int,
    replaced: *mut c_int,
) -> c_int {
    let e = exec(ctx);
    let pc = cmd as usize;
    let script = e.script;
    let kind = &script.cmds[pc].kind;
    let last = if last_rx >= 0 { e.aot.as_ref().and_then(|a| a.gen.as_ref()).and_then(|g| g.regexes.get(last_rx as usize).cloned()) } else { None };
    e.last_re = last;
    let uses_ps = matches!(kind, Kind::Subst(_) | Kind::Translit(_) | Kind::Exec(_) | Kind::List(_));
    if uses_ps {
        // SAFETY: the C side passes its pattern space
        let cur = unsafe { std::slice::from_raw_parts(*ps, *n) };
        e.ps.clear();
        e.ps.extend_from_slice(cur);
        // SAFETY: valid pointer
        e.nl = unsafe { *chomped } != 0;
    }
    e.tflag = false;
    let r = match kind {
        // the C side decided whether to print (it has the range state)
        Kind::Change(t) => {
            let t = e.text_out(t);
            let out = e.cur_out;
            e.wr(out, &t);
            Ok(Step::Next)
        }
        _ => e.exec_cmd(pc),
    };
    if let Err(err) = r {
        return keep_error(e, err);
    }
    // SAFETY: valid out pointers; e.ps stays put until the next callback
    unsafe {
        *replaced = e.tflag as c_int;
        if uses_ps {
            *ps = e.ps.as_ptr();
            *n = e.ps.len();
            *chomped = e.nl as c_int;
            return 2;
        }
    }
    0
}

extern "C" fn cb_tick(ctx: *mut c_void) -> c_int {
    let e = exec(ctx);
    let (lines, consumed) = (e.line as u64, e.input.consumed);
    let Some(aot) = e.aot.as_mut() else { return 0 };
    aot.poll(ctx, lines, consumed) as c_int
}

extern "C" fn cb_oom(_ctx: *mut c_void) {
    crate::out_of_memory();
}
