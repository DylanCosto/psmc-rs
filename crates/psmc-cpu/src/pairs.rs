//! The equivalent E-step of [`crate::linear`] for two records at once, for CPUs with AVX-512.
//!
//! The scans over the states are chains of additions that wait for one another, so one record leaves most of the
//! arithmetic units idle. Here one 512-bit vector holds the four state segments of both records. Every lane does the
//! operations of `linear` in the same order, so each record's counts have the same bits. The shorter record goes on with
//! missing sites; what those gave is thrown away where the record really ends, before its own backward pass begins.
use crate::linear::Result;
use psmc_core::{
    hmm::Counts,
    math::ln,
    model::Model,
    structured::{Margins, StructuredModel},
};
use std::arch::x86_64::*;

/// Sites whose messages are kept at a time. It does not change any result.
const BLOCK: usize = 64;
const MISSING: u8 = 2;
const ROWS: usize = 8;

/// The state segments of two records.
#[repr(C, align(64))]
#[derive(Clone, Copy)]
struct Pair([f64; 8]);
const ZERO: Pair = Pair([0.; 8]);

pub(crate) fn available() -> bool {
    is_x86_feature_detected!("avx512f")
}

struct Factors {
    l: Vec<Pair>,
    u: Vec<Pair>,
    d: Vec<Pair>,
    q: Vec<Pair>,
    diag: Vec<Pair>,
    initial: Vec<Pair>,
    /// For the symbols x and y of the two records, row `3 * x + y`.
    emission: Vec<Pair>,
}

impl Factors {
    fn new(model: &Model, factors: &StructuredModel, segment: usize) -> Self {
        let pack = |low: &[f64], high: &[f64]| {
            let mut out = vec![ZERO; segment];
            for (half, source) in [low, high].into_iter().enumerate() {
                for (k, &x) in source.iter().enumerate() {
                    out[k % segment].0[half * 4 + k / segment] = x;
                }
            }
            out
        };
        let f = factors.message_factors();
        let rows: Vec<_> = model.emission.chunks_exact(model.n).collect();
        let mut emission = Vec::with_capacity(9 * segment);
        for low in &rows {
            for high in &rows {
                emission.extend(pack(low, high));
            }
        }
        Self {
            l: pack(f.lower, f.lower),
            u: pack(f.upper, f.upper),
            d: pack(f.delta, f.delta),
            q: pack(f.q_aux, f.q_aux),
            diag: pack(f.diagonal, f.diagonal),
            initial: pack(&model.initial, &model.initial),
            emission,
        }
    }
}

#[inline(always)]
fn load(v: &Pair) -> __m512d {
    // SAFETY: a `Pair` is 64 aligned bytes; only functions with AVX-512F call this.
    unsafe { _mm512_load_pd(v.0.as_ptr()) }
}
#[inline(always)]
fn store(v: &mut Pair, x: __m512d) {
    // SAFETY: as for `load`.
    unsafe { _mm512_store_pd(v.0.as_mut_ptr(), x) }
}

/// What the segments before each one add to its prefix: 0, a, a + b, (a + b) + c in each half.
#[target_feature(enable = "avx512f")]
fn before(t: __m512d) -> __m512d {
    let a = _mm512_maskz_permutex_pd::<0b00_00_00_00>(0b1110_1110, t);
    let b = _mm512_maskz_permutex_pd::<0b01_01_01_01>(0b1100_1100, t);
    let c = _mm512_maskz_permutex_pd::<0b10_10_10_10>(0b1000_1000, t);
    _mm512_add_pd(_mm512_add_pd(a, b), c)
}
/// The same for the suffixes, from the last segment down.
#[target_feature(enable = "avx512f")]
fn after(t: __m512d) -> __m512d {
    let a = _mm512_maskz_permutex_pd::<0b11_11_11_11>(0b0111_0111, t);
    let b = _mm512_maskz_permutex_pd::<0b10_10_10_10>(0b0011_0011, t);
    let c = _mm512_maskz_permutex_pd::<0b01_01_01_01>(0b0001_0001, t);
    _mm512_add_pd(_mm512_add_pd(a, b), c)
}
/// The sum of each half's segments, in each of its lanes.
#[target_feature(enable = "avx512f")]
fn sum(t: __m512d) -> __m512d {
    let a = _mm512_permutex_pd::<0b00_00_00_00>(t);
    let b = _mm512_permutex_pd::<0b01_01_01_01>(t);
    let c = _mm512_permutex_pd::<0b10_10_10_10>(t);
    let d = _mm512_permutex_pd::<0b11_11_11_11>(t);
    _mm512_add_pd(_mm512_add_pd(_mm512_add_pd(a, b), c), d)
}

/// One site forward; returns each record's scale in its lanes. `p` and `s` receive the scans.
#[target_feature(enable = "avx512f")]
fn forward(
    m: &Factors,
    previous: &[Pair],
    out: &mut [Pair],
    p: &mut [Pair],
    s: &mut [Pair],
    symbols: u8,
    first: bool,
) -> __m512d {
    let segment = m.l.len();
    let (previous, out) = (&previous[..segment], &mut out[..segment]);
    let (p, s) = (&mut p[..segment], &mut s[..segment]);
    let (l, u, d, q) = (&m.l[..], &m.u[..segment], &m.d[..segment], &m.q[..segment]);
    let (diag, initial) = (&m.diag[..segment], &m.initial[..segment]);
    let emission: &[Pair] = &m.emission[usize::from(symbols) * segment..][..segment];
    let mut pre = _mm512_setzero_pd();
    let mut suf = _mm512_setzero_pd();
    if !first {
        for i in 0..segment {
            let j = segment - 1 - i;
            let (ui, lj) = (load(&u[i]), load(&l[j]));
            store(&mut p[i], pre);
            pre = _mm512_add_pd(pre, _mm512_mul_pd(load(&previous[i]), ui));
            store(&mut s[j], suf);
            suf = _mm512_add_pd(suf, _mm512_mul_pd(load(&previous[j]), lj));
        }
        pre = before(pre);
        suf = after(suf);
    }
    let mut total = _mm512_setzero_pd();
    for i in 0..segment {
        let (di, qi, diagonal) = (load(&d[i]), load(&q[i]), load(&diag[i]));
        let x = if first {
            load(&initial[i])
        } else {
            let pv = _mm512_add_pd(pre, load(&p[i]));
            let sv = _mm512_add_pd(suf, load(&s[i]));
            store(&mut p[i], pv);
            store(&mut s[i], sv);
            _mm512_add_pd(
                _mm512_add_pd(
                    _mm512_mul_pd(di, pv),
                    _mm512_mul_pd(load(&previous[i]), diagonal),
                ),
                _mm512_mul_pd(qi, sv),
            )
        };
        let x = _mm512_mul_pd(load(&emission[i]), x);
        store(&mut out[i], x);
        total = _mm512_add_pd(total, x);
    }
    let scale = sum(total);
    let inverse = _mm512_div_pd(_mm512_set1_pd(1.), scale);
    for x in out {
        let scaled = _mm512_mul_pd(load(x), inverse);
        store(x, scaled);
    }
    scale
}

/// What a site's backward step reads of the forward pass.
struct Seen<'a> {
    forward: &'a [Pair],
    prefix: &'a [Pair],
    suffix: &'a [Pair],
    /// The symbols of the next site and of this one.
    next: u8,
    current: u8,
    scales: [f64; 2],
}

struct Scratch {
    x: Vec<Pair>,
    p: Vec<Pair>,
    s: Vec<Pair>,
}

/// One site backward, with its share of the counts.
#[target_feature(enable = "avx512f")]
fn backward(
    m: &Factors,
    seen: &Seen<'_>,
    next: &[Pair],
    out: &mut [Pair],
    scratch: &mut Scratch,
    counts: &mut [[Pair; ROWS]],
) {
    let segment = m.l.len();
    let (next, out, counts) = (
        &next[..segment],
        &mut out[..segment],
        &mut counts[..segment],
    );
    let (x, p, s) = (
        &mut scratch.x[..segment],
        &mut scratch.p[..segment],
        &mut scratch.s[..segment],
    );
    let (f, cp, cs) = (
        &seen.forward[..segment],
        &seen.prefix[..segment],
        &seen.suffix[..segment],
    );
    let (l, u, d, q) = (&m.l[..], &m.u[..segment], &m.d[..segment], &m.q[..segment]);
    let diag = &m.diag[..segment];
    let emission: &[Pair] = &m.emission[usize::from(seen.next) * segment..][..segment];
    for i in 0..segment {
        store(&mut x[i], _mm512_mul_pd(load(&emission[i]), load(&next[i])));
    }
    let mut pre = _mm512_setzero_pd();
    let mut suf = _mm512_setzero_pd();
    for i in 0..segment {
        let j = segment - 1 - i;
        let (qi, dj) = (load(&q[i]), load(&d[j]));
        store(&mut p[i], pre);
        pre = _mm512_add_pd(pre, _mm512_mul_pd(qi, load(&x[i])));
        store(&mut s[j], suf);
        suf = _mm512_add_pd(suf, _mm512_mul_pd(dj, load(&x[j])));
    }
    let [low, high] = seen.scales;
    let scale = _mm512_setr_pd(low, low, low, low, high, high, high, high);
    let inverse = _mm512_div_pd(_mm512_set1_pd(1.), scale);
    // For each symbol the lanes of the records that have it here.
    let lanes: [__mmask8; 3] = std::array::from_fn(|symbol| {
        let has = |x: u8| u8::from(usize::from(x) == symbol);
        (has(seen.current / 3) * 0x0f) | (has(seen.current % 3) * 0xf0)
    });
    pre = before(pre);
    suf = after(suf);
    for i in 0..segment {
        let (li, ui, di, qi) = (load(&l[i]), load(&u[i]), load(&d[i]), load(&q[i]));
        let diagonal = load(&diag[i]);
        let row = &mut counts[i];
        let xv = load(&x[i]);
        let fv = load(&f[i]);
        let pv = _mm512_add_pd(pre, load(&p[i]));
        let sv = _mm512_add_pd(suf, load(&s[i]));
        let bv = _mm512_mul_pd(
            _mm512_add_pd(
                _mm512_add_pd(_mm512_mul_pd(li, pv), _mm512_mul_pd(diagonal, xv)),
                _mm512_mul_pd(ui, sv),
            ),
            inverse,
        );
        store(&mut out[i], bv);
        let shares = [
            _mm512_mul_pd(_mm512_mul_pd(fv, diagonal), xv),
            _mm512_mul_pd(_mm512_mul_pd(fv, li), pv),
            _mm512_mul_pd(_mm512_mul_pd(fv, ui), sv),
            _mm512_mul_pd(_mm512_mul_pd(xv, qi), load(&cs[i])),
            _mm512_mul_pd(_mm512_mul_pd(xv, di), load(&cp[i])),
        ];
        for (count, share) in row.iter_mut().zip(shares) {
            let x = _mm512_add_pd(load(count), share);
            store(count, x);
        }
        let share = _mm512_mul_pd(_mm512_mul_pd(fv, bv), scale);
        for (count, lanes) in row[5..].iter_mut().zip(lanes) {
            let old = load(count);
            store(count, _mm512_mask_add_pd(old, lanes, old, share));
        }
    }
}

/// The counts of two records, each as `linear::evaluate` gives them.
pub(crate) fn evaluate(
    model: &Model,
    records: [&[u8]; 2],
    factors: &StructuredModel,
) -> [Result; 2] {
    assert!(available(), "the kernel for pairs needs AVX-512F");
    assert!(
        records
            .iter()
            .all(|r| !r.is_empty() && r.iter().all(|&x| x <= 2))
    );
    // SAFETY: AVX-512F was found above; the function has no other condition.
    unsafe { run(model, records, factors) }
}

#[target_feature(enable = "avx512f")]
fn run(model: &Model, records: [&[u8]; 2], factors: &StructuredModel) -> [Result; 2] {
    let n = model.n;
    let segment = n.div_ceil(4);
    let m = Factors::new(model, factors, segment);
    let len = records[0].len().max(records[1].len());
    let site = |record: usize, at: usize| records[record].get(at).copied().unwrap_or(MISSING);
    let symbols: Vec<u8> = (0..len).map(|at| 3 * site(0, at) + site(1, at)).collect();
    let mut scales = vec![[0.; 2]; len + 1];
    let mut checkpoints = vec![ZERO; len.div_ceil(BLOCK) * segment];
    let mut previous = vec![ZERO; segment];
    let mut current = vec![ZERO; segment];
    let mut scratch = Scratch {
        x: vec![ZERO; segment],
        p: vec![ZERO; segment],
        s: vec![ZERO; segment],
    };
    for u in 1..=len {
        if (u - 1) % BLOCK == 0 {
            let at = (u - 1) / BLOCK * segment;
            checkpoints[at..at + segment].copy_from_slice(&previous);
        }
        let scale = forward(
            &m,
            &previous,
            &mut current,
            &mut scratch.p,
            &mut scratch.s,
            symbols[u - 1],
            u == 1,
        );
        let high = _mm512_extractf64x4_pd::<1>(scale);
        scales[u] = [_mm512_cvtsd_f64(scale), _mm256_cvtsd_f64(high)];
        std::mem::swap(&mut previous, &mut current);
    }

    let mut next = vec![ZERO; segment];
    let mut out = vec![ZERO; segment];
    let mut counts = vec![[ZERO; ROWS]; segment];
    let mut messages = vec![ZERO; (BLOCK + 2) * segment];
    let mut prefix = messages.clone();
    let mut suffix = messages.clone();
    // Where a record ends its own backward pass begins.
    let begin = |record: usize, next: &mut [Pair], counts: &mut [[Pair; ROWS]]| {
        let start = 1. / scales[records[record].len()][record];
        for i in 0..segment {
            for lane in 0..4 {
                let k = lane * segment + i;
                let at = record * 4 + lane;
                next[i].0[at] = start;
                let above = n.saturating_sub(k + 1) as f64 * 1e-25;
                let below = k as f64 * 1e-25;
                let tiny = [1e-25, below, above, above, below, 1e-25, 1e-25, 1e-25];
                for (row, value) in counts[i].iter_mut().zip(tiny) {
                    row.0[at] = value;
                }
            }
        }
    };
    for block in (0..len.div_ceil(BLOCK)).rev() {
        let start = block * BLOCK + 1;
        let end = (start + BLOCK - 1).min(len);
        messages[..segment].copy_from_slice(&checkpoints[block * segment..][..segment]);
        for u in start..=(end + 1).min(len) {
            let at = (u - start + 1) * segment;
            let (left, right) = messages.split_at_mut(at);
            forward(
                &m,
                &left[at - segment..],
                right,
                &mut prefix[at..],
                &mut suffix[at..],
                symbols[u - 1],
                u == 1,
            );
        }
        for u in (start..=end.min(len - 1)).rev() {
            for (record, sites) in records.iter().enumerate() {
                if sites.len() == u + 1 {
                    begin(record, &mut next, &mut counts);
                }
            }
            let at = (u - start + 1) * segment;
            let seen = Seen {
                forward: &messages[at..],
                prefix: &prefix[at + segment..],
                suffix: &suffix[at + segment..],
                next: symbols[u],
                current: symbols[u - 1],
                scales: scales[u],
            };
            backward(&m, &seen, &next, &mut out, &mut scratch, &mut counts);
            std::mem::swap(&mut next, &mut out);
        }
    }
    [0, 1].map(|record| {
        let sites = records[record];
        if sites.len() == 1 {
            begin(record, &mut next, &mut counts);
        }
        let mut result = Result {
            counts: Counts::zero(n),
            margins: Margins::new(n),
            likelihood: 0.,
            backward_check: 0.,
        };
        let mut product = 1.;
        for scale in &scales[1..=sites.len()] {
            product *= scale[record];
            if product < 1e-25 || product >= 1e25 {
                result.likelihood += ln(product);
                product = 1.;
            }
        }
        result.likelihood += ln(product);
        let symbol = usize::from(sites[0]);
        for k in 0..n {
            let (i, lane) = (k % segment, record * 4 + k / segment);
            let count = |row: usize| counts[i][row].0[lane];
            result.counts.a[k * n + k] = count(0);
            result.margins.lower_row[k] = count(1);
            result.margins.upper_row[k] = count(2);
            result.margins.lower_col[k] = count(3);
            result.margins.upper_col[k] = count(4);
            for z in 0..3 {
                result.counts.e[z * n + k] = count(5 + z);
            }
            result.counts.a0[k] =
                model.initial[k] * model.emission[symbol * n + k] * next[i].0[lane];
            result.backward_check += result.counts.a0[k];
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use psmc_core::{Pattern, Settings, rng::LegacyRng};

    fn bits(result: &Result) -> Vec<u64> {
        let (c, m) = (&result.counts, &result.margins);
        [
            &c.a,
            &c.e,
            &c.a0,
            &m.lower_row,
            &m.upper_row,
            &m.lower_col,
            &m.upper_col,
        ]
        .into_iter()
        .flatten()
        .chain([&result.likelihood, &result.backward_check])
        .map(|x| x.to_bits())
        .collect()
    }

    #[test]
    fn each_record_has_the_bits_it_has_alone() {
        if !available() {
            return;
        }
        for n in [4, 5, 7, 23, 28, 64, 65] {
            let settings = Settings {
                pattern: Pattern {
                    text: n.to_string(),
                    groups: vec![0; n],
                    n_free: 1,
                },
                max_t: 15.,
                alpha: 0.1,
                tr_ratio: 5.,
                ran_init: 0.,
                divergence: None,
                initial_params: None,
                explicit_times: None,
            };
            let mut model = Model::new(&settings, 20, 10000, &mut LegacyRng::new(42));
            let mut factors = StructuredModel::new(n);
            factors.update(&mut model, &settings);
            factors.materialize(&mut model);
            let record = |len: usize| -> Vec<u8> {
                (0..len)
                    .map(|i| match (i * 7919 + len * 31) % 101 {
                        0..6 => 1,
                        6..20 => 2,
                        _ if i % 700 > 600 => 2,
                        _ => 0,
                    })
                    .collect()
            };
            for lengths in [
                [1, 1],
                [1, 2],
                [3, 1],
                [63, 64],
                [66, 65],
                [2000, 1],
                [1500, 1500],
                [4097, 4096],
                [129, 3000],
            ] {
                let made = lengths.map(record);
                let records = [made[0].as_slice(), made[1].as_slice()];
                let alone = records
                    .map(|r| bits(&crate::linear::evaluate(&model, r, &factors, true, false)));
                let both = evaluate(&model, records, &factors).map(|r| bits(&r));
                assert!(alone == both, "{n} states, records of {lengths:?} sites");
            }
        }
    }
}
