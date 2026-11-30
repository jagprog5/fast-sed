/* The run-time support for sed scripts compiled to C (see aot/codegen.rs).
 *
 * The generated translation unit is: a few #defines, this file, the
 * script's data, and sed_run(), the script itself as straight-line C with
 * gotos. Only what compiled code makes faster lives here: the pattern and
 * hold spaces, addresses and ranges, branching, the buffer commands, plain
 * `s` and ASCII `y`. Everything else (input, output, the append queue,
 * a/i/c/r/R/e/F/l/=, `s` with case conversion, other `y`) calls back into
 * the interpreter, so it behaves the same by construction.
 *
 * The generated code defines before including this:
 *   DELIM         the line delimiter ('\n', or 0 with -z)
 *   NO_AUTOPRINT  -n
 *   POSIX_N       --posix (N on the last line prints nothing)
 *   NCMD          the number of commands (at least 1)
 *   TICK_EVERY    how often (in cycles) to call H.tick
 */
#define _GNU_SOURCE
#include <limits.h>
#include <regex.h>
#include <setjmp.h>
#include <stdlib.h>
#include <string.h>

struct buf; /* buf_t, below */

typedef struct sed_host {
    void *ctx;
    /* the next input line, appended to `dst` (growing it with `reserve`).
       flags: 1 = it ended with the delimiter (removed), 2 = a new file
       starts with -s / -i (reset line number, ranges, hold). returns 1, 0 at
       the end of the input, -1 on a fatal error */
    int (*read_into)(void *ctx, struct buf *dst, void (*reserve)(struct buf *, size_t), int *flags);
    int (*is_last)(void *ctx);  /* `$` */
    int (*at_eof)(void *ctx);   /* n/N: no further input */
    /* mode: OUT_RAW, OUT_LINE (adds the delimiter), OUT_NOLF (a line without one) */
    void (*out)(void *ctx, int fid, const char *p, size_t n, int mode);
    void (*dump)(void *ctx);    /* output the append queue */
    void (*fix_nl)(void *ctx);  /* q: complete a last line missing its newline */
    /* run command `cmd` in the interpreter (with the pattern space in and,
       if returned 2, out). 0: done, 2: done and the pattern space changed,
       -1: a fatal error */
    int (*slow)(void *ctx, int cmd, int last_rx, const char **ps, size_t *n, int *chomped, int *replaced);
    /* called every 1024 cycles: nonzero asks sed_run to return RUN_YIELD */
    int (*tick)(void *ctx);
    void (*oom)(void *ctx);
} sed_host;

#define OUT_RAW 0
#define OUT_LINE 1
#define OUT_NOLF 2

/* sed_run's results besides an exit status from q/Q (>= 0) */
#define RUN_DONE (-1)
#define RUN_NO_PREVIOUS_REGEX (-2)
#define RUN_INT_MAX (-4)
#define RUN_HOST_ERROR (-5)
#define RUN_YIELD (-6)

static sed_host H;
static jmp_buf FATAL;

typedef struct buf {
    char *p;
    size_t len, cap;
    int chomped;
} buf_t;

/* the pattern and hold spaces (and the output buffer of `s`) are reached
   through pointers, so that `x` and `s` swap pointers, not buffers: that
   stays cheap even in code tcc compiles, which inlines nothing */
static buf_t B_PS = {0, 0, 0, 1}, B_HS = {0, 0, 0, 1}, B_AUX = {0, 0, 0, 1};
static buf_t *PS = &B_PS, *HS = &B_HS, *AUX = &B_AUX;
static unsigned long LINE;
static int REPLACED;

/* range state, as the interpreter keeps it: active, closed (a range that
   started at a line number never starts again), and the end line of a
   +N / ~N range */
static unsigned char ACT[NCMD], CLO[NCMD];
static unsigned long ENDL[NCMD];

static void *xrealloc(void *p, size_t n) {
    void *r = realloc(p, n ? n : 1);
    if (!r) {
        H.oom(H.ctx);
        abort();
    }
    return r;
}

static void buf_reserve(buf_t *b, size_t n) {
    if (n > b->cap) {
        size_t c = b->cap ? b->cap : 128;
        while (c < n) c *= 2;
        b->p = xrealloc(b->p, c);
        b->cap = c;
    }
}
static void buf_set(buf_t *b, const char *p, size_t n) {
    buf_reserve(b, n);
    if (n) memmove(b->p, p, n);
    b->len = n;
}
static void buf_add(buf_t *b, const char *p, size_t n) {
    buf_reserve(b, b->len + n);
    if (n) memcpy(b->p + b->len, p, n);
    b->len += n;
}
static void buf_addc(buf_t *b, char c) {
    buf_reserve(b, b->len + 1);
    b->p[b->len++] = c;
}

/* ------------------------------------------------------------------ */
/* input and output */

static void rt_out_ps(int fid) { H.out(H.ctx, fid, PS->p, PS->len, PS->chomped ? OUT_LINE : OUT_NOLF); }

static void rt_reset_ranges(void);

/* for the host's reader, which writes the line straight into PS */
static void rt_reserve(buf_t *b, size_t n) {
    buf_reserve(b, n);
}

static int rt_read(int append) {
    int fl;
    size_t keep = PS->len;
    if (append) buf_addc(PS, DELIM);
    else PS->len = 0;
    int r = H.read_into(H.ctx, PS, rt_reserve, &fl);
    if (r < 0) longjmp(FATAL, 3);
    if (!r) {
        /* nothing read: the pattern space is as it was */
        PS->len = keep;
        return 0;
    }
    if (fl & 2) {
        LINE = 0;
        HS->len = 0; /* GNU sed keeps the hold space's missing-newline state */
        rt_reset_ranges();
    }
    LINE++;
    REPLACED = 0;
    PS->chomped = fl & 1;
    return 1;
}

static int rt_is_last(void) { return H.is_last(H.ctx); }

/* q: autoprint, the append queue, and the newline a last line was missing */
static void rt_quit(void) {
    if (!NO_AUTOPRINT) rt_out_ps(0);
    H.dump(H.ctx);
    H.fix_nl(H.ctx);
}

/* ------------------------------------------------------------------ */
/* buffer commands */

/* P and W: up to the first delimiter */
static void rt_P(int fid) {
    char *d = PS->len ? memchr(PS->p, DELIM, PS->len) : 0;
    if (d)
        H.out(H.ctx, fid, PS->p, (size_t)(d - PS->p), OUT_LINE);
    else
        rt_out_ps(fid);
}

/* D: 1 if the cycle restarts, 0 if it acts as d */
static int rt_D(void) {
    char *d = PS->len ? memchr(PS->p, DELIM, PS->len) : 0;
    if (!d) return 0;
    size_t k = (size_t)(d - PS->p) + 1;
    memmove(PS->p, PS->p + k, PS->len - k);
    PS->len -= k;
    return 1;
}

static void rt_g(void) {
    buf_set(PS, HS->p, HS->len);
    PS->chomped = HS->chomped;
}
/* G and H: the destination takes the source's missing-newline state, as in GNU sed */
static void rt_G(void) {
    buf_addc(PS, DELIM);
    buf_add(PS, HS->p, HS->len);
    PS->chomped = HS->chomped;
}
static void rt_h(void) {
    buf_set(HS, PS->p, PS->len);
    HS->chomped = PS->chomped;
}
static void rt_H(void) {
    buf_addc(HS, DELIM);
    buf_add(HS, PS->p, PS->len);
    HS->chomped = PS->chomped;
}
static void rt_x(void) {
    buf_t *t = PS;
    PS = HS;
    HS = t;
}
static void rt_z(void) { PS->len = 0; }

/* y with an ASCII-only map: a byte table */
static void rt_y_bytes(const unsigned char *tab) {
    for (size_t i = 0; i < PS->len; i++) PS->p[i] = (char)tab[(unsigned char)PS->p[i]];
}

/* everything else: the interpreter runs the command */
static int LAST_RX_ID = -1;
static void rt_slow(int cmd) {
    const char *p = PS->p ? PS->p : "";
    size_t n = PS->len;
    int ch = PS->chomped, rep = 0;
    int r = H.slow(H.ctx, cmd, LAST_RX_ID, &p, &n, &ch, &rep);
    if (r < 0) longjmp(FATAL, 3);
    if (r == 2) buf_set(PS, p, n);
    PS->chomped = ch;
    if (rep) REPLACED = 1;
}

/* ------------------------------------------------------------------ */
/* regexes */

typedef struct {
    const char *pat;
    size_t len;
    unsigned long syntax; /* the interpreter's syntax bits, without RE_NO_SUB */
    int mline;
    /* a literal every match contains (must.rs); 0: unknown */
    const char *must;
    size_t mustlen;
    /* the pattern is that literal, a plain ASCII string: matching it is
       finding it, without the regex engine */
    int literal;
    int id;
    /* or: literals at least one of which every match contains (must.rs) */
    const char *const *any;
    const size_t *anylen;
    int nany;
    struct re_pattern_buffer rb;
    struct re_registers regs;
} rx_t;

static rx_t *LAST_RX;

static const char *rx_compile(rx_t *r) {
    memset(&r->rb, 0, sizeof r->rb);
    memset(&r->regs, 0, sizeof r->regs);
    r->rb.fastmap = xrealloc(0, 256);
    re_syntax_options = r->syntax;
    const char *e = re_compile_pattern(r->pat, r->len, &r->rb);
    if (e) return e;
    /* re_compile_pattern turns newline_anchor on; GNU sed sets it for M only */
    r->rb.newline_anchor = DELIM == '\n' && r->mline;
    return 0;
}

/* NULL is the empty regex: the last one used */
static rx_t *rx_get(rx_t *r) {
    if (!r) {
        r = LAST_RX;
        if (!r) longjmp(FATAL, 1);
    }
    LAST_RX = r;
    LAST_RX_ID = r->id;
    return r;
}

/* Searching, with GNU sed's behaviour, as the interpreter has it: a pattern
   that is exactly ^ or $ is answered without the regex engine, and with M
   and a delimiter other than newline (-z) the search runs line by line. */
static int rx_search(rx_t *r, const char *buf, size_t len, size_t start, int want_regs) {
    /* GNU sed panics here: re_search takes int lengths */
    if (len >= INT_MAX) longjmp(FATAL, 2);
    struct re_registers *regs = want_regs ? &r->regs : 0;
    r->rb.regs_allocated = REGS_REALLOCATE;
    if (r->literal) {
        const char *p = memmem(buf + start, len - start, r->must, r->mustlen);
        if (!p) return 0;
        if (regs) {
            if (!regs->start) {
                regs->start = xrealloc(0, sizeof(regoff_t));
                regs->end = xrealloc(0, sizeof(regoff_t));
                regs->num_regs = 1;
            }
            regs->start[0] = (regoff_t)(p - buf);
            regs->end[0] = (regoff_t)(p - buf + r->mustlen);
            for (size_t i = 1; i < regs->num_regs; i++) regs->start[i] = regs->end[i] = -1;
        }
        return 1;
    }
    int begline = r->len == 1 && r->pat[0] == '^';
    int endline = r->len == 1 && r->pat[0] == '$';
    if (begline || endline) {
        size_t offset;
        if (endline) {
            const char *p = 0;
            if (r->mline) p = memchr(buf + start, DELIM, len - start);
            offset = p ? (size_t)(p - buf) : len;
        } else if (start == 0) {
            offset = 0;
        } else if (!r->mline) {
            return 0;
        } else if (buf[start - 1] == DELIM) {
            offset = start;
        } else {
            const char *p = memchr(buf + start, DELIM, len - start);
            if (!p) return 0;
            offset = (size_t)(p - buf) + 1;
        }
        if (regs) {
            if (!regs->start) {
                regs->start = xrealloc(0, sizeof(regoff_t));
                regs->end = xrealloc(0, sizeof(regoff_t));
                regs->num_regs = 1;
            }
            regs->start[0] = regs->end[0] = (regoff_t)offset;
            for (size_t i = 1; i < regs->num_regs; i++) regs->start[i] = regs->end[i] = -1;
        }
        return 1;
    }
    /* no match can start at or after `start` unless the required literal
       occurs there (a cheap stand-in for GNU sed's DFA pre-filter) */
    if (r->must && !memmem(buf + start, len - start, r->must, r->mustlen)) return 0;
    if (r->nany) {
        int k = 0;
        while (k < r->nany && !memmem(buf + start, len - start, r->any[k], r->anylen[k])) k++;
        if (k == r->nany) return 0;
    }
    regoff_t ret;
    if (r->mline && DELIM != '\n') {
        const char *beg = buf, *st = buf + start, *e;
        if (start > 0) {
            const char *eol = memrchr(buf, DELIM, start);
            if (eol) beg = eol + 1;
        }
        for (;;) {
            e = memchr(st, DELIM, (size_t)(buf + len - st));
            if (!e) e = buf + len;
            ret = re_search(&r->rb, beg, (regoff_t)(e - beg), (regoff_t)(st - beg), (regoff_t)(e - st), regs);
            if (ret > -1) {
                ret += (regoff_t)(beg - buf);
                if (regs)
                    for (size_t i = 0; i < regs->num_regs; i++) {
                        if (regs->start[i] > -1) regs->start[i] += (regoff_t)(beg - buf);
                        if (regs->end[i] > -1) regs->end[i] += (regoff_t)(beg - buf);
                    }
                break;
            }
            if (e == buf + len) break;
            beg = st = e + 1;
        }
    } else {
        ret = re_search(&r->rb, buf, (regoff_t)len, (regoff_t)start, (regoff_t)(len - start), regs);
    }
    return ret > -1;
}

static int rt_match(rx_t *r) {
    r = rx_get(r);
    return rx_search(r, PS->p ? PS->p : "", PS->len, 0, 0);
}

/* ------------------------------------------------------------------ */
/* s without case conversion (the interpreter does the others) */

/* a replacement piece: literal text, or group `group` when >= 0 */
typedef struct {
    const char *p;
    size_t n;
    int group;
} rp_t;

typedef struct {
    rx_t *rx;
    const rp_t *parts;
    int nparts;
    unsigned long numb;
    int global, print, wfid;
} sub_t;

static void rt_subst(const sub_t *s) {
    rx_t *rx = rx_get(s->rx);
    const char *ps = PS->p ? PS->p : "";
    size_t len = PS->len, start = 0, prev_end = (size_t)-1;
    unsigned long count = 0;
    int did = 0;
    if (!rx_search(rx, ps, len, 0, 1)) return;
    AUX->len = 0;
    for (;;) {
        size_t so = (size_t)rx->regs.start[0], eo = (size_t)rx->regs.end[0];
        if (so == eo && so == prev_end) {
            /* an empty match right after the previous match does not count */
            if (so >= len) break;
            /* GNU sed steps over one byte here, even in a multibyte locale */
            buf_add(AUX, ps + start, so + 1 - start);
            start = so + 1;
            if (!rx_search(rx, ps, len, start, 1)) break;
            continue;
        }
        count++;
        buf_add(AUX, ps + start, so - start);
        if (count < s->numb) {
            buf_add(AUX, ps + so, eo - so);
        } else {
            for (int i = 0; i < s->nparts; i++) {
                const rp_t *r = &s->parts[i];
                if (r->group < 0) {
                    buf_add(AUX, r->p, r->n);
                } else {
                    size_t g = (size_t)r->group;
                    regoff_t gs = g < rx->regs.num_regs ? rx->regs.start[g] : -1;
                    regoff_t ge = g < rx->regs.num_regs ? rx->regs.end[g] : -1;
                    if (gs >= 0 && ge >= 0) buf_add(AUX, ps + gs, (size_t)(ge - gs));
                }
            }
            did = 1;
        }
        start = eo;
        prev_end = eo;
        if (did && !s->global) break;
        if (so == eo) {
            if (so >= len) break;
            buf_add(AUX, ps + so, 1);
            start = so + 1;
        }
        if (!rx_search(rx, ps, len, start, 1)) break;
    }
    if (!did) return;
    buf_add(AUX, ps + start, len - start);
    {
        buf_t *t = PS;
        int ch = PS->chomped;
        PS = AUX;
        AUX = t;
        PS->chomped = ch;
    }
    REPLACED = 1;
    if (s->print) rt_out_ps(0);
    if (s->wfid >= 0) rt_out_ps(s->wfid);
}

/* ------------------------------------------------------------------ */
/* state handover, between the interpreter and compiled code (and between
   two compiled versions), at a cycle boundary */

typedef struct {
    const char *hs;
    size_t hslen;
    int hs_chomped;
    unsigned long line;
    unsigned char *act, *clo;
    unsigned long *endl;
    int last_rx; /* -1: none */
} sed_state;

/* the script's regex table, set by sed_init */
static rx_t *RXT;
static int NRX;

C_AOT_EXPORT void sed_import(const sed_state *s) {
    buf_set(HS, s->hs, s->hslen);
    HS->chomped = s->hs_chomped;
    LINE = s->line;
    memcpy(ACT, s->act, NCMD);
    memcpy(CLO, s->clo, NCMD);
    memcpy(ENDL, s->endl, NCMD * sizeof ENDL[0]);
    LAST_RX = s->last_rx >= 0 && s->last_rx < NRX ? &RXT[s->last_rx] : 0;
    LAST_RX_ID = LAST_RX ? s->last_rx : -1;
}

/* fills everything but the arrays' storage, which the caller provides */
C_AOT_EXPORT void sed_export(sed_state *s) {
    s->hs = HS->p ? HS->p : "";
    s->hslen = HS->len;
    s->hs_chomped = HS->chomped;
    s->line = LINE;
    memcpy(s->act, ACT, NCMD);
    memcpy(s->clo, CLO, NCMD);
    memcpy(s->endl, ENDL, NCMD * sizeof ENDL[0]);
    s->last_rx = LAST_RX_ID;
}

/* before the code is unloaded (its state already exported): frees what it
   allocated, which unloading the code doesn't. Nothing runs it again. */
C_AOT_EXPORT void sed_release(void) {
    free(B_PS.p);
    free(B_HS.p);
    free(B_AUX.p);
    B_PS.p = B_HS.p = B_AUX.p = 0;
    B_PS.len = B_HS.len = B_AUX.len = B_PS.cap = B_HS.cap = B_AUX.cap = 0;
    for (int i = 0; i < NRX; i++) {
        regfree(&RXT[i].rb); /* (and its fastmap) */
        free(RXT[i].regs.start);
        free(RXT[i].regs.end);
        RXT[i].regs.start = RXT[i].regs.end = 0;
    }
    NRX = 0;
    LAST_RX = 0;
}

static unsigned TICKS;
