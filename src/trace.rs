//! Streaming comparison of binary subroutine traces.

use crate::compare::{err, passes, Tol};
use crate::fortran::UnitInfo;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, ErrorKind, Read};
use std::path::{Path, PathBuf};

enum Data {
    Full { esz: usize, bytes: Vec<u8> },
    Digest(i64),
}

struct Var {
    label: String,
    code: i32,
    n: usize,
    /// element size in bytes
    esz: usize,
    data: Data,
}

struct Event {
    mode: i32,
    tag: char,
    name: String,
    vars: Vec<Var>,
}

struct Reader {
    r: BufReader<File>,
    path: PathBuf,
    pending: Option<i32>,
    limited: bool,
}

impl Reader {
    fn open(p: &Path) -> Result<Self> {
        let f = File::open(p).with_context(|| format!("no trace {}", p.display()))?;
        Ok(Self { r: BufReader::with_capacity(1 << 20, f), path: p.to_path_buf(), pending: None, limited: false })
    }

    fn i32(&mut self) -> Result<Option<i32>> {
        let mut b = [0u8; 4];
        match self.r.read_exact(&mut b) {
            Ok(()) => Ok(Some(i32::from_ne_bytes(b))),
            Err(e) if e.kind() == ErrorKind::UnexpectedEof => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn need(&mut self) -> Result<i32> {
        match self.i32()? {
            Some(v) => Ok(v),
            None => bail!("truncated trace {}", self.path.display()),
        }
    }

    fn bytes(&mut self, n: usize) -> Result<Vec<u8>> {
        if n > 1 << 34 {
            bail!("corrupt trace {}: record of {n} bytes", self.path.display());
        }
        let mut v = vec![0u8; n];
        self.r.read_exact(&mut v).with_context(|| format!("truncated trace {}", self.path.display()))?;
        Ok(v)
    }

    fn next(&mut self) -> Result<Option<Event>> {
        let m = match self.pending.take() {
            Some(m) => m,
            None => match self.i32()? {
                Some(m) => m,
                None => return Ok(None),
            },
        };
        match m {
            -3 => {
                self.limited = true;
                return Ok(None);
            }
            -1 => {}
            x => bail!("corrupt trace {}: unexpected marker {x}", self.path.display()),
        }
        let mode = self.need()?;
        let tag = char::from_u32(self.need()? as u32).unwrap_or('?');
        let nl = self.need()? as usize;
        let name = String::from_utf8_lossy(&self.bytes(nl)?).trim().to_string();
        let mut vars = Vec::new();
        loop {
            let Some(l) = self.i32()? else { break };
            if l <= 0 {
                self.pending = Some(l);
                break;
            }
            let label = String::from_utf8_lossy(&self.bytes(l as usize)?).to_string();
            let code = self.need()?;
            let n = self.need()?.max(0) as usize;
            let esz = self.need()?.max(0) as usize;
            let data = if mode == 2 {
                Data::Full { esz, bytes: self.bytes(n * esz)? }
            } else {
                Data::Digest(i64::from_ne_bytes(self.bytes(8)?.try_into().unwrap()))
            };
            vars.push(Var { label, code, n, esz, data });
        }
        Ok(Some(Event { mode, tag, name, vars }))
    }
}

/// Decode a full record into f64 values (complex: re, im interleaved).
fn values(v: &Var) -> Option<Vec<f64>> {
    let Data::Full { esz, bytes } = &v.data else { return None };
    let esz = *esz;
    let (w, f): (usize, fn(&[u8]) -> f64) = match (v.code, esz) {
        (1, 4) | (3, 8) => (4, |c| f32::from_ne_bytes(c.try_into().unwrap()) as f64),
        (1, 8) | (3, 16) => (8, |c| f64::from_ne_bytes(c.try_into().unwrap())),
        (2 | 4, 1) => (1, |c| c[0] as i8 as f64),
        (2 | 4, 2) => (2, |c| i16::from_ne_bytes(c.try_into().unwrap()) as f64),
        (2 | 4, 4) => (4, |c| i32::from_ne_bytes(c.try_into().unwrap()) as f64),
        (2 | 4, 8) => (8, |c| i64::from_ne_bytes(c.try_into().unwrap()) as f64),
        _ => return None,
    };
    Some(bytes.chunks_exact(w).map(f).collect())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Hit {
    pub record: u64,
    pub unit: String,
    pub file: String,
    pub call: u64,
    pub at: String,
    pub var: String,
    pub index: String,
    #[serde(with = "crate::compare::jf64")]
    pub base: f64,
    #[serde(with = "crate::compare::jf64")]
    pub target: f64,
    #[serde(with = "crate::compare::jf64")]
    pub rel: f64,
    pub ulp: u64,
    pub n_diff: usize,
    pub culprit: String,
    pub where_: String,
    pub stack: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TraceResult {
    pub records: u64,
    /// First record whose digest differs (digest pass).
    pub first_digest: Option<u64>,
    pub first_diff: Option<Hit>,
    pub first_significant: Option<Hit>,
    pub divergence: Option<String>,
    pub truncated: bool,
    /// records compared with values
    #[serde(default)]
    pub full: u64,
    /// largest relative difference over the records, from the first difference on
    #[serde(default)]
    pub growth: Option<Growth>,
}

/// How the difference grows: the largest difference, relative to the variable's largest value,
/// in each of equal spans of records `from..=to` (0 where nothing differs).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Growth {
    pub from: u64,
    pub to: u64,
    /// `Infinity` where a value became NaN or Inf on one side
    #[serde(with = "crate::compare::jf64v")]
    pub rel: Vec<f64>,
    /// first difference, on the scale of `rel` (0 if none is finite)
    #[serde(default)]
    pub first: f64,
    /// judged on finer spans than `rel`
    #[serde(default)]
    pub shape: Option<Shape>,
}

/// How the difference grows.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase", tag = "kind")]
pub enum Shape {
    /// stays within a decade of the first difference
    Flat,
    /// rises steadily over this many decades (rounding amplified)
    Steady { decades: f64 },
    /// jumps by this many decades around this record (a branch taken differently, a bug)
    Jump { decades: f64, record: u64 },
    /// a value becomes NaN or Inf on one side around this record
    NonFinite { record: u64 },
}

/// Shape of the largest difference per span of `width` records from record `from`.
fn shape_of(spans: &[f64], from: u64, width: u64) -> Option<Shape> {
    if let Some(j) = spans.iter().position(|v| v.is_infinite()) {
        return Some(Shape::NonFinite { record: from + j as u64 * width });
    }
    let first = spans.iter().position(|v| *v > 0.0)?;
    // running maximum, in decades
    let mut run = Vec::new();
    let mut m = 0.0f64;
    for v in &spans[first..] {
        m = m.max(*v);
        run.push(m.log10());
    }
    let rise = run.last()? - run[0];
    if rise < 1.0 {
        return Some(Shape::Flat);
    }
    let (j, d) = run.windows(2).enumerate().map(|(j, w)| (j + 1, w[1] - w[0])).fold((0, 0.0), |a, b| if b.1 > a.1 { b } else { a });
    if d >= 2.0 && d >= 0.6 * rise {
        return Some(Shape::Jump { decades: d, record: from + (first + j) as u64 * width });
    }
    Some(Shape::Steady { decades: rise })
}

/// Records read past the first significant difference to see how it grows.
const GROWTH_TAIL: u64 = 1_000_000;

/// Streaming maximum of the relative difference per span of records.
#[derive(Default)]
struct GrowthAcc {
    start: Option<u64>,
    width: u64,
    /// -1 for spans without a record (entries are not added)
    spans: Vec<f64>,
    last: u64,
}

/// Largest of spans, -1 if none was recorded.
fn span_max(v: &[f64]) -> f64 {
    v.iter().fold(-1.0f64, |m, x| m.max(*x))
}

impl GrowthAcc {
    fn add(&mut self, rec: u64, rel: f64) {
        let Some(st) = self.start.or((rel > 0.0).then_some(rec)) else { return };
        if self.start.is_none() {
            self.start = Some(st);
            self.width = 1;
        }
        let mut k = ((rec - st) / self.width) as usize;
        while k >= 1024 {
            // halve the resolution
            self.spans = self.spans.chunks(2).map(span_max).collect();
            self.width *= 2;
            k = ((rec - st) / self.width) as usize;
        }
        if self.spans.len() <= k {
            self.spans.resize(k + 1, -1.0);
        }
        self.spans[k] = self.spans[k].max(rel);
        self.last = rec;
    }

    fn finish(self, n: usize) -> Option<Growth> {
        let from = self.start?;
        let shape = shape_of(&self.spans, from, self.width);
        let first = self.spans.iter().cloned().find(|v| *v > 0.0 && v.is_finite()).unwrap_or(0.0);
        let k = self.spans.len();
        let rel: Vec<f64> = if k <= n { self.spans } else { (0..n).map(|j| span_max(&self.spans[j * k / n..(j + 1) * k / n])).collect() };
        // spans without a record are left out
        let rel = rel.into_iter().filter(|v| *v >= 0.0).collect();
        Some(Growth { from, to: self.last, rel, first, shape })
    }
}

/// Largest difference beyond `ulp_tol` in a record relative to its variable's largest value
/// on either side, so elements near zero do not dominate (0 if none; Infinity if a value is NaN
/// or Inf on one side only). For exits and loop records: entries hold uninitialized outputs.
fn record_rel(a: &Event, b: &Event, ulp_tol: u64, f32: bool) -> f64 {
    let mut m = 0.0f64;
    for (x, y) in a.vars.iter().zip(&b.vars) {
        if let (Some(va), Some(vb)) = (values(x), values(y)) {
            let scale = va.iter().chain(&vb).filter(|v| v.is_finite()).fold(0.0f64, |m, v| m.max(v.abs()));
            for (p, q) in va.iter().zip(&vb) {
                let e = err(*p, *q, f32);
                if e.ulp <= ulp_tol {
                    continue;
                }
                if !p.is_finite() || !q.is_finite() {
                    return f64::INFINITY;
                }
                let r = e.abs / scale;
                if scale > 0.0 && r.is_finite() {
                    m = m.max(r);
                }
            }
        }
    }
    m
}

pub fn var_desc(label: &str) -> String {
    if let Some(r) = label.strip_prefix('=') {
        format!("result {r}")
    } else if let Some(r) = label.strip_prefix('~') {
        format!("local {r}")
    } else if let Some(r) = label.strip_prefix('^') {
        format!("host {r}")
    } else if let Some((m, v)) = label.split_once("::") {
        format!("module {m} :: {v}")
    } else if let Some(r) = label.strip_prefix('/') {
        let (blk, name) = r.split_once('/').unwrap_or(("", r));
        format!("COMMON /{blk}/ {name}")
    } else {
        format!("arg {label}")
    }
}

fn index_str(k: usize, len: usize, complex: bool, dims: Option<&Vec<(i64, i64)>>) -> String {
    let (k, len, part) = if complex {
        (k / 2, len / 2, if k % 2 == 0 { ".re" } else { ".im" })
    } else {
        (k, len, "")
    };
    if len <= 1 {
        return part.to_string();
    }
    if let Some(d) = dims {
        let total: i64 = d.iter().map(|(l, h)| (h - l + 1).max(0)).product();
        if total as usize == len {
            let mut r = k as i64;
            let mut sub = Vec::new();
            for (l, h) in d {
                let ext = h - l + 1;
                sub.push((l + r % ext).to_string());
                r /= ext;
            }
            return format!("({}){part}", sub.join(","));
        }
    }
    format!("[{}]{part}", k + 1)
}

fn find_trace(base: &Path, rank: usize) -> PathBuf {
    let r = PathBuf::from(format!("{}.{rank}", base.display()));
    if r.exists() { r } else { base.to_path_buf() }
}

fn same_shape(a: &Event, b: &Event) -> Option<String> {
    if a.tag != b.tag || a.name != b.name {
        let w = |e: &Event| format!("{} {}", if e.tag == 'E' { "enter" } else { "leave" }, e.name);
        return Some(format!("call sequence diverges: baseline {} vs target {}", w(a), w(b)));
    }
    if a.vars.len() != b.vars.len() {
        return Some(format!("{}: different variables recorded", a.name));
    }
    for (x, y) in a.vars.iter().zip(&b.vars) {
        if x.label != y.label || x.n != y.n {
            return Some(format!("{} {}: different shape", a.name, x.label));
        }
    }
    None
}

/// Unit name and source line of a loop probe event (`UNIT@line`).
fn split_probe(name: &str) -> (&str, &str) {
    name.split_once('@').unwrap_or((name, ""))
}

/// How the events of two traces are paired.
pub enum Match {
    /// same sources: every event and variable in the same order
    Strict,
    /// rewritten sources: only units in both, variables matched by name
    Loose(Loose),
}

/// Pairing of a code (A) with its rewrite (B).
#[derive(Clone, Default)]
pub struct Loose {
    /// units in both, by A's names
    pub common: HashSet<String>,
    /// renamed units: B's name -> A's
    pub units: HashMap<String, String>,
    /// renamed variables: `UNIT:NAME` or `NAME` (B's) -> A's name
    pub vars: HashMap<String, String>,
    /// compare arrays of different sizes on their first elements when the smaller one holds
    /// this many (an assumed-size array)
    pub prefix: Option<usize>,
}

impl Loose {
    #[cfg(test)]
    pub fn new(common: HashSet<String>) -> Self {
        Self { common, ..Default::default() }
    }

    /// A's name of B's unit `u`; None for a B unit that keeps a name given to a renamed one
    /// (a compatibility wrapper around the new routine).
    pub fn unit<'a>(&'a self, u: &'a str) -> Option<&'a str> {
        match self.units.get(u) {
            Some(a) => Some(a),
            None if self.units.values().any(|a| a == u) => None,
            None => Some(u),
        }
    }

    /// B's variable key in A's names, inside A's unit `unit`; None for a B variable that keeps
    /// a name given to a renamed one.
    fn var(&self, unit: &str, key: &str) -> Option<String> {
        let (base, rest) = key.split_at(key.find('%').unwrap_or(key.len()));
        if base.is_empty() || base == "=" {
            return Some(key.to_string());
        }
        if let Some(a) = self.vars.get(&format!("{unit}:{base}")).or_else(|| self.vars.get(base)) {
            return Some(format!("{a}{rest}"));
        }
        let taken = self.vars.iter().any(|(k, a)| a == base && k.split_once(':').map_or(true, |(u, _)| u == unit));
        (!taken).then(|| key.to_string())
    }
}

/// Variable name without its storage: COMMON block, module, host, local. Function results
/// match whatever their names: `=R` -> `=`, `=R%X` -> `=%X`.
fn loose_key(label: &str) -> std::borrow::Cow<'_, str> {
    if let Some(r) = label.strip_prefix('=') {
        return match r.find('%') {
            Some(k) => format!("={}", &r[k..]).into(),
            None => "=".into(),
        };
    }
    let l = label.trim_start_matches(['^', '~']);
    let l = match l.strip_prefix('/') {
        Some(r) => r.split_once('/').map_or(r, |x| x.1),
        None => l,
    };
    l.split_once("::").map_or(l, |x| x.1).into()
}

/// First `n` elements of a full-value variable.
fn truncate(v: &mut Var, n: usize) {
    if let Data::Full { esz, bytes } = &mut v.data {
        bytes.truncate(n * *esz);
        v.n = n;
    }
}

/// Keep only the variables found in both events (same name, type, kind and size), in A's order.
fn align(a: &mut Event, b: &mut Event, l: &Loose) {
    let unit = split_probe(&a.name).0.to_string();
    let mut bv: Vec<Option<(String, Var)>> = b.vars.drain(..).map(|y| l.var(&unit, &loose_key(&y.label)).map(|k| (k, y))).collect();
    let mut va = Vec::new();
    for mut x in a.vars.drain(..) {
        let k = loose_key(&x.label);
        let same = |y: &Var| y.code == x.code && y.esz == x.esz;
        let j = bv.iter().position(|y| y.as_ref().is_some_and(|(yk, y)| same(y) && y.n == x.n && *yk == k));
        // an assumed-size array against the whole array: the elements both hold, values only
        let p = j.is_none().then_some(l.prefix).flatten().and_then(|p| {
            bv.iter().position(|y| {
                y.as_ref().is_some_and(|(yk, y)| {
                    same(y) && *yk == k && y.n != x.n && y.n.min(x.n) == p && matches!((&x.data, &y.data), (Data::Full { .. }, Data::Full { .. }))
                })
            })
        });
        if let Some(j) = j.or(p) {
            let (_, mut y) = bv[j].take().unwrap();
            let n = x.n.min(y.n);
            truncate(&mut x, n);
            truncate(&mut y, n);
            y.label = x.label.clone();
            va.push(x);
            b.vars.push(y);
        }
    }
    a.vars = va;
}

/// Two traces read side by side.
struct Pair {
    ra: Reader,
    rb: Reader,
    loose: Option<Loose>,
    /// events read from each trace, skipped ones included
    raw: (u64, u64),
}

impl Pair {
    fn open(base: &Path, tgt: &Path, rank: usize, m: &Match) -> Result<Self> {
        let loose = match m {
            Match::Strict => None,
            Match::Loose(l) => Some(l.clone()),
        };
        Ok(Self { ra: Reader::open(&find_trace(base, rank))?, rb: Reader::open(&find_trace(tgt, rank))?, loose, raw: (0, 0) })
    }

    /// Next event of a unit in both; B's units renamed to A's names.
    fn pull(r: &mut Reader, loose: &Option<Loose>, rename: bool, n: &mut u64) -> Result<Option<Event>> {
        loop {
            let Some(mut e) = r.next()? else { return Ok(None) };
            *n += 1;
            let Some(l) = loose else { return Ok(Some(e)) };
            let (u, line) = split_probe(&e.name);
            if rename {
                let Some(a) = l.unit(u) else { continue };
                if a != u {
                    e.name = match line {
                        "" => a.to_string(),
                        _ => format!("{a}@{line}"),
                    };
                }
            }
            if l.common.contains(split_probe(&e.name).0) {
                return Ok(Some(e));
            }
        }
    }

    fn next(&mut self) -> Result<(Option<Event>, Option<Event>)> {
        let mut a = Self::pull(&mut self.ra, &self.loose, false, &mut self.raw.0)?;
        let mut b = Self::pull(&mut self.rb, &self.loose, true, &mut self.raw.1)?;
        if let (Some(x), Some(y), Some(l)) = (a.as_mut(), b.as_mut(), &self.loose) {
            if x.tag == y.tag && x.name == y.name {
                align(x, y, l);
            }
        }
        Ok((a, b))
    }

    fn limited(&self) -> bool {
        self.ra.limited || self.rb.limited
    }
}

/// Where a digest record sits: unit, entry/exit/loop, call number, differing variables.
#[derive(Debug, Clone)]
pub struct DigestAt {
    pub unit: String,
    pub at: String,
    pub call: u64,
    pub vars: Vec<String>,
}

/// Describe record `k` of two digest traces.
pub fn describe(base: &Path, tgt: &Path, rank: usize, k: u64, m: &Match) -> Result<Option<DigestAt>> {
    let mut p = Pair::open(base, tgt, rank, m)?;
    let mut calls: HashMap<String, u64> = HashMap::new();
    let mut stack: Vec<u64> = Vec::new();
    let mut rec = 0u64;
    while let (Some(a), Some(b)) = p.next()? {
        rec += 1;
        let call = if a.tag == 'E' {
            let c = calls.entry(a.name.clone()).or_insert(0);
            *c += 1;
            *c
        } else {
            stack.last().copied().unwrap_or(0)
        };
        if rec == k {
            let (u, line) = split_probe(&a.name);
            // records of different calls (control flow diverged) have nothing to pair
            let same = a.tag == b.tag && a.name == b.name;
            let vars = a
                .vars
                .iter()
                .zip(&b.vars)
                .filter(|_| same)
                .filter(|(x, y)| match (&x.data, &y.data) {
                    (Data::Digest(p), Data::Digest(q)) => p != q,
                    (Data::Full { bytes: p, .. }, Data::Full { bytes: q, .. }) => p != q,
                    _ => true,
                })
                .map(|(x, _)| var_desc(&x.label))
                .collect();
            let at = match a.tag {
                'E' => "entry".to_string(),
                'L' => format!("after loop at line {line}"),
                _ => "exit".to_string(),
            };
            return Ok(Some(DigestAt { unit: u.to_string(), at, call, vars }));
        }
        if a.tag == 'E' {
            stack.push(call);
        } else if a.tag == 'X' {
            stack.pop();
        }
    }
    Ok(None)
}

pub struct Scan {
    pub first: Option<u64>,
    /// record numbers of `first` in each trace (they differ with loose pairing), for `--from`
    pub first_raw: Option<(u64, u64)>,
    pub divergence: Option<String>,
    pub records: u64,
    /// trace stopped at its limit
    pub truncated: bool,
}

/// Pass 1: first record whose digests differ.
///
/// A difference at a call's entry is held back: if the matching exit (and everything
/// in between) agrees, the differing input was never used (output-only argument,
/// uninitialized work array) and the scan goes on.
#[cfg(test)]
pub fn digest_scan(base: &Path, tgt: &Path, rank: usize) -> Result<Scan> {
    digest_scan_m(base, tgt, rank, &Match::Strict)
}

pub fn digest_scan_m(base: &Path, tgt: &Path, rank: usize, m: &Match) -> Result<Scan> {
    let mut p = Pair::open(base, tgt, rank, m)?;
    let mut rec = 0u64;
    let mut depth = 0usize;
    // (call depth, record, raw record numbers) of held-back entry differences
    let mut pend: Vec<(usize, u64, (u64, u64))> = Vec::new();
    // first difference: the earliest held-back entry, else this record
    let at = |pend: &[(usize, u64, (u64, u64))], rec: u64, raw: (u64, u64)| pend.first().map_or((rec, raw), |q| (q.1, q.2));
    let scan = |first: Option<(u64, (u64, u64))>, divergence: Option<String>, records: u64, truncated: bool| Scan {
        first: first.map(|f| f.0),
        first_raw: first.map(|f| f.1),
        divergence,
        records,
        truncated,
    };
    loop {
        let (a, b) = match p.next()? {
            (Some(a), Some(b)) => (a, b),
            (None, None) => return Ok(scan(pend.first().map(|q| (q.1, q.2)), None, rec, p.limited())),
            _ => {
                let lim = p.limited();
                let d = (!lim).then(|| format!("trace length differs after {rec} records"));
                return Ok(scan(pend.first().map(|q| (q.1, q.2)), d, rec, lim));
            }
        };
        rec += 1;
        if let Some(d) = same_shape(&a, &b) {
            return Ok(scan(Some(at(&pend, rec, p.raw)), Some(format!("record {rec}: {d}")), rec, false));
        }
        let differ = a.vars.iter().zip(&b.vars).any(|(x, y)| match (&x.data, &y.data) {
            (Data::Digest(p), Data::Digest(q)) => p != q,
            (Data::Full { bytes: p, .. }, Data::Full { bytes: q, .. }) => p != q,
            _ => true,
        });
        if a.tag == 'E' {
            if differ {
                pend.push((depth, rec, p.raw));
            }
            depth += 1;
        } else if a.tag == 'L' {
            if differ {
                return Ok(scan(Some(at(&pend, rec, p.raw)), None, rec, false));
            }
        } else {
            depth = depth.saturating_sub(1);
            if differ {
                return Ok(scan(Some(at(&pend, rec, p.raw)), None, rec, false));
            }
            if pend.last().is_some_and(|q| q.0 == depth) {
                pend.pop();
            }
        }
    }
}

/// Record number of call `call` of `unit` (its entry event).
pub fn find_call(path: &Path, rank: usize, unit: &str, call: u64) -> Result<Option<u64>> {
    let mut r = Reader::open(&find_trace(path, rank))?;
    let (mut rec, mut c) = (0u64, 0u64);
    while let Some(e) = r.next()? {
        rec += 1;
        if e.tag == 'E' && e.name == unit {
            c += 1;
            if c == call {
                return Ok(Some(rec));
            }
        }
    }
    Ok(None)
}

/// Loop checkpoints of one call of `unit` (full traces from its entry record on): the first
/// checkpoint (loop probe or exit) where a value differs between the builds and changed since
/// the previous checkpoint in either one. Values that differ but are not touched (unused input,
/// uninitialized work space) are skipped. Err(note) if no such checkpoint is found.
#[allow(clippy::too_many_arguments)]
pub fn loop_delta(
    base: &Path,
    tgt: &Path,
    rank: usize,
    unit: &str,
    call: u64,
    units: &HashMap<String, UnitInfo>,
    ulp_tol: u64,
    tol: &Tol,
    significant: bool,
) -> Result<std::result::Result<Hit, String>> {
    let mut ra = Reader::open(&find_trace(base, rank))?;
    let mut rb = Reader::open(&find_trace(tgt, rank))?;
    let mut rec = 0u64;
    let mut calls: HashMap<String, u64> = HashMap::new();
    let mut stack: Vec<(String, u64)> = Vec::new();
    // depth inside the call (0: not yet entered)
    let mut depth = 0usize;
    let mut prev: HashMap<String, (Vec<f64>, Vec<f64>)> = HashMap::new();
    loop {
        let (a, b) = match (ra.next()?, rb.next()?) {
            (Some(a), Some(b)) => (a, b),
            _ => {
                let lim = ra.limited || rb.limited;
                return Ok(Err(if lim { "trace window ended inside the call (raise locate.window)" } else { "call not found in trace" }.into()));
            }
        };
        rec += 1;
        if let Some(d) = same_shape(&a, &b) {
            return Ok(Err(format!("record {rec}: {d}")));
        }
        let c = if a.tag == 'E' {
            let c = calls.entry(a.name.clone()).or_insert(0);
            *c += 1;
            *c
        } else {
            stack.last().map_or(0, |s| s.1)
        };
        if a.tag == 'E' {
            stack.push((a.name.clone(), c));
            if depth > 0 {
                depth += 1;
            } else if a.name == unit && c == call {
                depth = 1;
            }
            continue;
        }
        let own = depth == 1 && (a.tag == 'X' || split_probe(&a.name).0 == unit);
        if a.tag == 'X' && depth != 1 {
            stack.pop();
            depth = depth.saturating_sub(1);
            continue;
        }
        if !own {
            continue;
        }
        if a.mode != 2 || b.mode != 2 {
            return Ok(Err("probe values not recorded in full".into()));
        }
        let mut hit: Option<(usize, usize, usize, Vec<f64>, Vec<f64>)> = None;
        // any difference at all, changed or not
        let mut any = false;
        for (vi, (x, y)) in a.vars.iter().zip(&b.vars).enumerate() {
            let (Some(va), Some(vb)) = (values(x), values(y)) else { continue };
            if va.len() != vb.len() {
                continue;
            }
            let scale = va.iter().filter(|v| v.is_finite()).fold(0.0f64, |m, v| m.max(v.abs()));
            let tiny = if tol.f32 { f32::MIN_POSITIVE as f64 } else { f64::MIN_POSITIVE };
            let p = prev.get(&x.label).filter(|p| p.0.len() == va.len());
            let (mut first, mut nd) = (None, 0);
            for i in 0..va.len() {
                let e = err(va[i], vb[i], tol.f32);
                let bad = if significant {
                    !(passes(&e, tol) || (tol.auto_abs && (e.abs <= tol.rel * scale || (va[i].abs() < tiny && vb[i].abs() < tiny))))
                } else {
                    e.ulp > ulp_tol
                };
                any |= bad;
                let changed = p.is_some_and(|p| p.0[i].to_bits() != va[i].to_bits() || p.1[i].to_bits() != vb[i].to_bits());
                if bad && changed {
                    nd += 1;
                    first.get_or_insert(i);
                }
            }
            if hit.is_none() {
                if let Some(i) = first {
                    hit = Some((vi, i, nd, va.clone(), vb.clone()));
                }
            }
            prev.insert(x.label.clone(), (va, vb));
        }
        if let Some((vi, i, nd, va, vb)) = hit {
            let x = &a.vars[vi];
            let line = split_probe(&a.name).1;
            let e = err(va[i], vb[i], tol.f32);
            let info = units.get(unit);
            let (at, where_) = if a.tag == 'X' {
                ("exit".to_string(), format!("inside {unit}, outside its top-level loops"))
            } else {
                (format!("after loop at line {line}"), format!("inside {unit}, in the loop starting at line {line}"))
            };
            return Ok(Ok(Hit {
                record: rec,
                unit: unit.to_string(),
                file: info.map(|u| u.file.clone()).unwrap_or_default(),
                call,
                at,
                var: var_desc(&x.label),
                index: index_str(i, va.len(), x.code == 3, info.and_then(|u| u.dims.get(&x.label))),
                base: va[i],
                target: vb[i],
                rel: e.rel,
                ulp: e.ulp,
                n_diff: nd,
                culprit: unit.to_string(),
                where_,
                stack: stack.iter().map(|s| format!("{}#{}", s.0, s.1)).collect(),
            }));
        }
        if a.tag == 'X' {
            return Ok(Err(if any {
                "differences at the exit were already there on entry".into()
            } else {
                format!("no difference in the probe build: the probes may change how {unit} is optimized")
            }));
        }
    }
}

/// Differing variables of one record: (label, first difference, first significant one).
struct Held {
    open: Option<usize>,
    vars: Vec<(String, Option<Hit>, Option<Hit>)>,
}

/// Whether a first difference / first significant one is already settled before `held`.
fn settled(res: &TraceResult, held: &[Held]) -> (bool, bool) {
    let closed = || held.iter().filter(|h| h.open.is_none()).flat_map(|h| h.vars.iter());
    (res.first_diff.is_some() || closed().any(|v| v.1.is_some()), res.first_significant.is_some() || closed().any(|v| v.2.is_some()))
}

/// Pass 2: compare full values (records written in full mode).
#[cfg(test)]
pub fn compare(
    base: &Path,
    tgt: &Path,
    rank: usize,
    units: &HashMap<String, UnitInfo>,
    ulp_tol: u64,
    tol: &Tol,
) -> Result<TraceResult> {
    compare_m(base, tgt, rank, units, ulp_tol, tol, &Match::Strict)
}

pub fn compare_m(
    base: &Path,
    tgt: &Path,
    rank: usize,
    units: &HashMap<String, UnitInfo>,
    ulp_tol: u64,
    tol: &Tol,
    m: &Match,
) -> Result<TraceResult> {
    let mut p = Pair::open(base, tgt, rank, m)?;
    let mut res = TraceResult::default();
    let mut calls: HashMap<String, u64> = HashMap::new();
    let mut stack: Vec<(String, u64)> = Vec::new();
    // differing records in order; an entry stays open (Some(depth)) until its exit
    let mut pend: Vec<Held> = Vec::new();
    let mut growth = GrowthAcc::default();
    // set when the result is settled: records and trace limit at that point
    let mut done: Option<(u64, bool)> = None;
    fn commit(res: &mut TraceResult, held: impl Iterator<Item = Held>) {
        for h in held {
            for (_, f, s) in h.vars {
                if res.first_diff.is_none() {
                    res.first_diff = f;
                }
                if res.first_significant.is_none() {
                    res.first_significant = s;
                }
            }
        }
    }
    let mut tail = 0u64;
    loop {
        let (a, b) = match p.next()? {
            (None, None) => break,
            (Some(a), Some(b)) => (a, b),
            _ => {
                if !p.limited() && done.is_none() {
                    res.divergence = Some(format!("trace length differs after {} records", res.records));
                }
                break;
            }
        };
        if let Some((n, _)) = done {
            // settled: only follow the growth of the difference
            tail += 1;
            if tail > GROWTH_TAIL || same_shape(&a, &b).is_some() {
                break;
            }
            if a.mode == 2 && b.mode == 2 && a.tag != 'E' {
                growth.add(n + tail, record_rel(&a, &b, ulp_tol, tol.f32));
            }
            continue;
        }
        res.records += 1;
        if let Some(d) = same_shape(&a, &b) {
            res.divergence = Some(format!("record {}: {d}", res.records));
            break;
        }
        if a.mode == 2 && b.mode == 2 && a.tag != 'E' {
            growth.add(res.records, record_rel(&a, &b, ulp_tol, tol.f32));
        }
        let call = if a.tag == 'E' {
            let c = calls.entry(a.name.clone()).or_insert(0);
            *c += 1;
            *c
        } else {
            stack.last().map(|s| s.1).unwrap_or(0)
        };
        if a.mode == 2 && b.mode == 2 {
            res.full += 1;
            // per variable: (index, number differing) beyond ulp_tol / beyond tolerance
            let mut cand: Vec<(usize, Option<(usize, usize)>, Option<(usize, usize)>)> = Vec::new();
            let mut dec: Vec<(Vec<f64>, Vec<f64>)> = Vec::new();
            for (vi, (x, y)) in a.vars.iter().zip(&b.vars).enumerate() {
                let (va, vb) = match (values(x), values(y)) {
                    (Some(p), Some(q)) => (p, q),
                    _ => {
                        // unknown precision: bitwise
                        let eq = matches!((&x.data, &y.data), (Data::Full { bytes: p, .. }, Data::Full { bytes: q, .. }) if p == q);
                        if !eq {
                            cand.push((vi, Some((usize::MAX, 1)), None));
                        }
                        dec.push((vec![], vec![]));
                        continue;
                    }
                };
                if va.len() != vb.len() {
                    res.divergence = Some(format!("record {}: {} size differs", res.records, x.label));
                    break;
                }
                let mut first = None;
                let mut worst: Option<(usize, f64)> = None;
                let mut nd = 0;
                // auto_abs: scale of this variable; subnormal/zero pairs (FTZ, uninitialized work arrays) pass
                let scale = va.iter().filter(|v| v.is_finite()).fold(0.0f64, |m, v| m.max(v.abs()));
                let tiny = if tol.f32 { f32::MIN_POSITIVE as f64 } else { f64::MIN_POSITIVE };
                for i in 0..va.len() {
                    let e = err(va[i], vb[i], tol.f32);
                    if e.ulp > ulp_tol {
                        nd += 1;
                        first.get_or_insert(i);
                    }
                    let ok = passes(&e, tol)
                        || (tol.auto_abs && (e.abs <= tol.rel * scale || (va[i].abs() < tiny && vb[i].abs() < tiny)));
                    if !ok && worst.map_or(true, |w| e.rel > w.1) {
                        worst = Some((i, e.rel));
                    }
                }
                if first.is_some() || worst.is_some() {
                    cand.push((vi, first.map(|i| (i, nd)), worst.map(|w| (w.0, nd))));
                }
                dec.push((va, vb));
            }
            if res.divergence.is_some() {
                break;
            }
            let mk = |(vi, i, nd): (usize, usize, usize), stack: &[(String, u64)]| -> Hit {
                let x = &a.vars[vi];
                let (va, vb) = &dec[vi];
                let (bv, tv) = if i == usize::MAX { (f64::NAN, f64::NAN) } else { (va[i], vb[i]) };
                let e = err(bv, tv, tol.f32);
                let (uname, line) = split_probe(&a.name);
                let info = units.get(uname);
                let (culprit, where_) = if a.tag == 'X' {
                    (a.name.clone(), format!("inside {} (between entry and return)", a.name))
                } else if a.tag == 'L' {
                    (uname.to_string(), format!("inside {uname}, in or before the loop starting at line {line}"))
                } else {
                    let c = stack.last().map(|s| s.0.clone()).unwrap_or_else(|| "main program".into());
                    (c.clone(), format!("in {c}, before calling {}", a.name))
                };
                let mut st: Vec<String> = stack.iter().map(|s| format!("{}#{}", s.0, s.1)).collect();
                if a.tag == 'E' {
                    st.push(format!("{}#{}", a.name, call));
                }
                Hit {
                    record: res.records,
                    unit: uname.to_string(),
                    file: info.map(|u| u.file.clone()).unwrap_or_default(),
                    call,
                    at: match a.tag {
                        'E' => "entry".into(),
                        'L' => format!("after loop at line {line}"),
                        _ => "exit".into(),
                    },
                    var: var_desc(&x.label),
                    index: if i == usize::MAX {
                        " (bitwise)".into()
                    } else {
                        index_str(i, va.len(), x.code == 3, info.and_then(|u| u.dims.get(&x.label)))
                    },
                    base: bv,
                    target: tv,
                    rel: e.rel,
                    ulp: e.ulp,
                    n_diff: nd,
                    culprit,
                    where_,
                    stack: st,
                }
            };
            if a.tag == 'X' {
                // entry differences of a variable that agrees at the exit were never used
                // (output-only argument, uninitialized work space): drop them
                let d = stack.len().saturating_sub(1);
                if let Some(k) = pend.iter().rposition(|h| h.open == Some(d)) {
                    let h = &mut pend[k];
                    h.open = None;
                    for v in &mut h.vars {
                        if let Some(c) = a.vars.iter().position(|x| x.label == v.0) {
                            let ex = cand.iter().find(|q| q.0 == c);
                            if ex.map_or(true, |q| q.1.is_none()) {
                                v.1 = None;
                            }
                            if ex.map_or(true, |q| q.2.is_none()) {
                                v.2 = None;
                            }
                        }
                    }
                    // an earlier settled hit wins anyway
                    let (ef, es) = settled(&res, &pend[..k]);
                    let h = &mut pend[k];
                    for v in &mut h.vars {
                        if ef {
                            v.1 = None;
                        }
                        if es {
                            v.2 = None;
                        }
                    }
                    h.vars.retain(|v| v.1.is_some() || v.2.is_some());
                    if h.vars.is_empty() {
                        pend.remove(k);
                    }
                }
            }
            if !cand.is_empty() {
                let entry = a.tag == 'E';
                let (ef, es) = if entry { (false, false) } else { settled(&res, &pend) };
                let vars: Vec<(String, Option<Hit>, Option<Hit>)> = cand
                    .iter()
                    .filter(|q| (q.1.is_some() && !ef) || (q.2.is_some() && !es))
                    .map(|&(vi, f, s)| {
                        let f = f.filter(|_| !ef).map(|(i, n)| mk((vi, i, n), &stack));
                        let s = s.filter(|_| !es).map(|(i, n)| mk((vi, i, n), &stack));
                        (a.vars[vi].label.clone(), f, s)
                    })
                    .collect();
                // entries are held until the matching exit (see digest_scan)
                if !vars.is_empty() {
                    pend.push(Held { open: entry.then_some(stack.len()), vars });
                }
            }
            // hits before the first open entry are final
            let k = pend.iter().position(|h| h.open.is_some()).unwrap_or(pend.len());
            commit(&mut res, pend.drain(..k));
            if res.first_significant.is_some() {
                done = Some((res.records, p.limited()));
                continue;
            }
        }
        if a.tag == 'E' {
            stack.push((a.name.clone(), call));
        } else if a.tag == 'X' {
            stack.pop();
        }
    }
    commit(&mut res, pend.into_iter());
    res.truncated = done.map_or(p.limited(), |d| d.1);
    res.growth = growth.finish(48);
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ev(out: &mut Vec<u8>, mode: i32, tag: u8, name: &str, vars: &[(&str, i32, &[f64])]) {
        let w = |o: &mut Vec<u8>, v: i32| o.extend(v.to_ne_bytes());
        w(out, -1);
        w(out, mode);
        w(out, tag as i32);
        w(out, name.len() as i32);
        out.extend(name.as_bytes());
        for (l, code, vals) in vars {
            w(out, l.len() as i32);
            out.extend(l.as_bytes());
            w(out, *code);
            let n = if *code == 3 { vals.len() / 2 } else { vals.len() };
            w(out, n as i32);
            w(out, if *code == 3 { 16 } else { 8 });
            if mode == 2 {
                for v in *vals {
                    out.extend(v.to_ne_bytes());
                }
            } else {
                let h = vals.iter().fold(1i64, |a, v| a.wrapping_mul(1_000_003) ^ v.to_bits() as i64);
                out.extend(h.to_ne_bytes());
            }
        }
    }

    #[test]
    fn locate_in_callee() {
        let dir = std::env::temp_dir().join(format!("zure_tr_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |p: &str, x: f64, mode: i32| {
            let mut b = Vec::new();
            ev(&mut b, mode, b'E', "MAIN2", &[]);
            ev(&mut b, mode, b'E', "CALC", &[("X", 1, &[1.0, 2.0])]);
            ev(&mut b, mode, b'X', "CALC", &[("X", 1, &[1.0, x]), ("C", 3, &[1.0, x])]);
            ev(&mut b, mode, b'X', "MAIN2", &[]);
            std::fs::write(dir.join(p), b).unwrap();
        };
        mk("a", 2.0, 1);
        mk("b", 2.5, 1);
        let sc = digest_scan(&dir.join("a"), &dir.join("b"), 0).unwrap();
        let (k, d) = (sc.first, sc.divergence);
        assert_eq!((k, d), (Some(3), None));
        mk("a", 2.0, 2);
        mk("b", 2.5, 2);
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let r = compare(&dir.join("a"), &dir.join("b"), 0, &HashMap::new(), 0, &tol).unwrap();
        let h = r.first_diff.unwrap();
        assert_eq!((h.unit.as_str(), h.at.as_str(), h.index.as_str()), ("CALC", "exit", "[2]"));
        assert_eq!(h.stack, vec!["MAIN2#1".to_string(), "CALC#1".to_string()]);
        assert_eq!(index_str(3, 4, true, None), "[2].im");
    }

    #[test]
    fn unused_entry_difference() {
        let dir = std::env::temp_dir().join(format!("zure_tr2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // W differs on entry (garbage); kept unless CALC's exit differs too
        let mk = |p: &str, w: f64, out: f64, y: f64, mode: i32| {
            let mut b = Vec::new();
            ev(&mut b, mode, b'E', "MAIN2", &[]);
            ev(&mut b, mode, b'E', "CALC", &[("W", 1, &[w])]);
            ev(&mut b, mode, b'X', "CALC", &[("W", 1, &[out])]);
            ev(&mut b, mode, b'E', "NEXT", &[("Y", 1, &[1.0])]);
            ev(&mut b, mode, b'X', "NEXT", &[("Y", 1, &[y])]);
            ev(&mut b, mode, b'X', "MAIN2", &[]);
            std::fs::write(dir.join(p), b).unwrap();
        };
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let pa = dir.join("a");
        let pb = dir.join("b");
        mk("a", 7.0, 5.0, 2.0, 1);
        mk("b", -3.0, 5.0, 2.5, 1);
        assert_eq!(digest_scan(&pa, &pb, 0).unwrap().first, Some(5));
        mk("a", 7.0, 5.0, 2.0, 2);
        mk("b", -3.0, 5.0, 2.5, 2);
        let h = compare(&pa, &pb, 0, &HashMap::new(), 0, &tol).unwrap().first_significant.unwrap();
        assert_eq!((h.unit.as_str(), h.at.as_str()), ("NEXT", "exit"));
        // exit differs too: the entry difference is reported
        mk("a", 7.0, 5.0, 2.0, 1);
        mk("b", -3.0, 6.0, 2.0, 1);
        assert_eq!(digest_scan(&pa, &pb, 0).unwrap().first, Some(2));
        mk("a", 7.0, 5.0, 2.0, 2);
        mk("b", -3.0, 6.0, 2.0, 2);
        let h = compare(&pa, &pb, 0, &HashMap::new(), 0, &tol).unwrap().first_significant.unwrap();
        assert_eq!((h.unit.as_str(), h.at.as_str()), ("CALC", "entry"));
    }

    #[test]
    fn unused_entry_per_variable() {
        let dir = std::env::temp_dir().join(format!("zure_tr5_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // VOL is garbage on entry and agrees on exit; M differs on exit
        let mk = |p: &str, vol: f64, m: f64| {
            let mut b = Vec::new();
            ev(&mut b, 2, b'E', "KERN", &[("VOL", 1, &[vol]), ("M", 1, &[1.0])]);
            ev(&mut b, 2, b'X', "KERN", &[("VOL", 1, &[4.0]), ("M", 1, &[m])]);
            std::fs::write(dir.join(p), b).unwrap();
        };
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        mk("a", -1.26e293, 2.0);
        mk("b", 0.0, f64::from_bits(2.0f64.to_bits() + 1));
        let r = compare(&pa, &pb, 0, &HashMap::new(), 0, &tol).unwrap();
        assert!(r.first_significant.is_none());
        let h = r.first_diff.unwrap();
        assert_eq!((h.at.as_str(), h.var.as_str()), ("exit", "arg M"));
        mk("b", 0.0, 2.5);
        let h = compare(&pa, &pb, 0, &HashMap::new(), 0, &tol).unwrap().first_significant.unwrap();
        assert_eq!((h.at.as_str(), h.var.as_str()), ("exit", "arg M"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn open_entry_holds_later_hits() {
        let dir = std::env::temp_dir().join(format!("zure_tr6_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // DRV gets garbage W (unused); inside it K drifts by 1 ULP, then by much
        let mk = |p: &str, w: f64, k1: f64, k2: f64| {
            let mut b = Vec::new();
            ev(&mut b, 2, b'E', "DRV", &[("W", 1, &[w])]);
            for k in [k1, k1, k2] {
                ev(&mut b, 2, b'E', "K", &[("Y", 1, &[1.0])]);
                ev(&mut b, 2, b'X', "K", &[("Y", 1, &[k])]);
            }
            ev(&mut b, 2, b'X', "DRV", &[("W", 1, &[0.0])]);
            std::fs::write(dir.join(p), b).unwrap();
        };
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        mk("a", 7.0, 2.0, 3.0);
        mk("b", -3.0, f64::from_bits(2.0f64.to_bits() + 1), 3.5);
        let r = compare(&pa, &pb, 0, &HashMap::new(), 0, &tol).unwrap();
        let (f, s) = (r.first_diff.unwrap(), r.first_significant.unwrap());
        assert_eq!((f.unit.as_str(), f.record, f.var.as_str()), ("K", 3, "arg Y"));
        assert_eq!((s.unit.as_str(), s.record), ("K", 7));
        std::fs::remove_dir_all(&dir).ok();
    }

    fn loose(units: &[&str]) -> Match {
        Match::Loose(Loose::new(units.iter().map(|u| u.to_string()).collect()))
    }

    #[test]
    fn growth_spans() {
        let mut g = GrowthAcc::default();
        g.add(1, 0.0);
        for r in 3..=5000u64 {
            g.add(r, r as f64);
        }
        let x = g.finish(48).unwrap();
        assert_eq!((x.from, x.to, x.rel.len()), (3, 5000, 48));
        assert_eq!(*x.rel.last().unwrap(), 5000.0);
        assert!(x.rel.windows(2).all(|w| w[0] <= w[1]));
        assert!(GrowthAcc::default().finish(48).is_none());
        assert!(matches!(x.shape, Some(Shape::Steady { decades }) if decades > 2.5 && decades < 3.3), "{:?}", x.shape);
        // exits only (every other record): no empty spans in between; NaN from record 9
        let mut g = GrowthAcc::default();
        for r in (2..=20u64).step_by(2) {
            g.add(r, if r < 9 { 1e-15 * r as f64 } else { f64::INFINITY });
        }
        let x = g.finish(48).unwrap();
        assert_eq!(x.rel.len(), 10);
        assert_eq!(x.shape, Some(Shape::NonFinite { record: 10 }));
        let j = serde_json::to_string(&x).unwrap();
        assert!(j.contains("\"Infinity\"") && j.contains("\"kind\":\"nonfinite\""), "{j}");
    }

    fn fv(l: &str, vals: &[f64]) -> Var {
        let bytes = vals.iter().flat_map(|v| v.to_ne_bytes()).collect();
        Var { label: l.into(), code: 1, n: vals.len(), esz: 8, data: Data::Full { esz: 8, bytes } }
    }

    #[test]
    fn record_rel_scale_and_non_finite() {
        let ev = |vars: Vec<Var>| Event { mode: 2, tag: 'X', name: "S".into(), vars };
        // a zero baseline is measured against the other side
        assert_eq!(record_rel(&ev(vec![fv("A", &[1.0, 0.0])]), &ev(vec![fv("A", &[1.0, 1e-15])]), 0, false), 1e-15);
        assert_eq!(record_rel(&ev(vec![fv("A", &[0.0])]), &ev(vec![fv("A", &[2.0])]), 0, false), 1.0);
        assert_eq!(record_rel(&ev(vec![fv("A", &[1.0])]), &ev(vec![fv("A", &[f64::NAN])]), 0, false), f64::INFINITY);
        assert_eq!(record_rel(&ev(vec![fv("A", &[f64::NAN])]), &ev(vec![fv("A", &[f64::NAN])]), 0, false), 0.0);
        assert_eq!(record_rel(&ev(vec![fv("A", &[f64::INFINITY])]), &ev(vec![fv("A", &[f64::INFINITY])]), 0, false), 0.0);
        for (p, q) in [(f64::INFINITY, f64::NEG_INFINITY), (f64::INFINITY, f64::NAN)] {
            assert_eq!(record_rel(&ev(vec![fv("A", &[p])]), &ev(vec![fv("A", &[q])]), 0, false), f64::INFINITY, "{p} {q}");
        }
    }

    #[test]
    fn loose_kept_old_names() {
        let mut l = Loose::new(["FOO".to_string()].into());
        l.units.insert("FOO_NEW".into(), "FOO".into());
        l.vars.insert("FOO:Z".into(), "X".into());
        assert_eq!((l.unit("FOO_NEW"), l.unit("FOO"), l.unit("BAR")), (Some("FOO"), None, Some("BAR")));
        assert_eq!(l.var("FOO", "Z"), Some("X".into()));
        // B's own X keeps the name given to Z: not paired
        assert_eq!(l.var("FOO", "X"), None);
        assert_eq!(l.var("OTHER", "X"), Some("X".into()));
    }

    #[test]
    fn growth_shapes() {
        assert_eq!(shape_of(&[1e-16, 2e-16, 1e-16], 1, 1), Some(Shape::Flat));
        let steady: Vec<f64> = (0..10).map(|k| 10f64.powi(k - 16)).collect();
        assert_eq!(shape_of(&steady, 1, 1), Some(Shape::Steady { decades: 9.0 }));
        assert_eq!(shape_of(&[0.0, 1e-16, 1e-16, 1e-6, 1e-6], 10, 2), Some(Shape::Jump { decades: 10.0, record: 16 }));
        assert_eq!(shape_of(&[0.0, 0.0], 1, 1), None);
    }

    #[test]
    fn loose_renames_and_assumed_size() {
        let dir = std::env::temp_dir().join(format!("zure_lo4_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        // DGEFA(A(*), IPVT) rewritten as LU_FACTOR(a(:), piv)
        let mut a = Vec::new();
        ev(&mut a, 2, b'E', "DGEFA", &[("A", 1, &[1.0]), ("IPVT", 1, &[0.0])]);
        ev(&mut a, 2, b'X', "DGEFA", &[("A", 1, &[2.0]), ("IPVT", 1, &[3.0])]);
        std::fs::write(&pa, a).unwrap();
        let mk = |x: f64, p: f64| {
            let mut b = Vec::new();
            ev(&mut b, 2, b'E', "LU_FACTOR", &[("A", 1, &[1.0, 5.0, 6.0]), ("PIV", 1, &[0.0])]);
            ev(&mut b, 2, b'X', "LU_FACTOR", &[("A", 1, &[x, 7.0, 8.0]), ("PIV", 1, &[p])]);
            b
        };
        let m = |prefix: Option<usize>| {
            let mut l = Loose::new(["DGEFA".to_string()].into());
            l.units.insert("LU_FACTOR".into(), "DGEFA".into());
            l.vars.insert("DGEFA:PIV".into(), "IPVT".into());
            l.prefix = prefix;
            Match::Loose(l)
        };
        std::fs::write(&pb, mk(2.0, 3.0)).unwrap();
        // without the option A is not paired; the elements both hold agree
        for p in [None, Some(1)] {
            let r = compare_m(&pa, &pb, 0, &HashMap::new(), 0, &tol, &m(p)).unwrap();
            assert!(r.divergence.is_none() && r.first_diff.is_none(), "{p:?}");
        }
        std::fs::write(&pb, mk(2.5, 3.0)).unwrap();
        assert!(compare_m(&pa, &pb, 0, &HashMap::new(), 0, &tol, &m(None)).unwrap().first_diff.is_none());
        let h = compare_m(&pa, &pb, 0, &HashMap::new(), 0, &tol, &m(Some(1))).unwrap().first_diff.unwrap();
        assert_eq!((h.unit.as_str(), h.var.as_str(), h.target), ("DGEFA", "arg A", 2.5));
        std::fs::write(&pb, mk(2.0, 4.0)).unwrap();
        let h = compare_m(&pa, &pb, 0, &HashMap::new(), 0, &tol, &m(None)).unwrap().first_diff.unwrap();
        assert_eq!(h.var, "arg IPVT");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loose_common_to_module() {
        let dir = std::env::temp_dir().join(format!("zure_lo1_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let mut a = Vec::new();
        ev(&mut a, 2, b'E', "STEP", &[("/STATE/T", 1, &[1.0])]);
        ev(&mut a, 2, b'X', "STEP", &[("/STATE/T", 1, &[2.0])]);
        std::fs::write(&pa, a).unwrap();
        let mut b = Vec::new();
        ev(&mut b, 2, b'E', "STEP", &[("STATE_M::T", 1, &[1.0])]);
        ev(&mut b, 2, b'X', "STEP", &[("STATE_M::T", 1, &[2.5])]);
        std::fs::write(&pb, b).unwrap();
        // strict: the labels differ
        assert!(compare(&pa, &pb, 0, &HashMap::new(), 0, &tol).unwrap().divergence.is_some());
        let r = compare_m(&pa, &pb, 0, &HashMap::new(), 0, &tol, &loose(&["STEP"])).unwrap();
        assert!(r.divergence.is_none());
        let h = r.first_significant.unwrap();
        assert_eq!((h.at.as_str(), h.var.as_str()), ("exit", "COMMON /STATE/ T"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loose_result_rename_and_extra_vars() {
        let dir = std::env::temp_dir().join(format!("zure_lo2_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        // A has a work array W the rewrite dropped; B has an extra intent(out) N
        let mut a = Vec::new();
        ev(&mut a, 1, b'E', "F", &[("X", 1, &[1.0]), ("W", 1, &[7.0, 8.0])]);
        ev(&mut a, 1, b'X', "F", &[("X", 1, &[1.0]), ("W", 1, &[0.0, 0.0]), ("=F", 1, &[3.0])]);
        std::fs::write(&pa, a).unwrap();
        let mk = |r: f64| {
            let mut b = Vec::new();
            ev(&mut b, 1, b'E', "F", &[("X", 1, &[1.0])]);
            ev(&mut b, 1, b'X', "F", &[("X", 1, &[1.0]), ("N", 2, &[4.0]), ("=RES", 1, &[r])]);
            std::fs::write(&pb, b).unwrap();
        };
        mk(3.0);
        let sc = digest_scan_m(&pa, &pb, 0, &loose(&["F"])).unwrap();
        assert_eq!((sc.first, sc.divergence), (None, None));
        mk(3.5);
        let sc = digest_scan_m(&pa, &pb, 0, &loose(&["F"])).unwrap();
        assert_eq!(sc.first, Some(2));
        let d = describe(&pa, &pb, 0, 2, &loose(&["F"])).unwrap().unwrap();
        assert_eq!((d.at.as_str(), d.vars.clone()), ("exit", vec!["result F".to_string()]));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn align_by_name_kind_and_component() {
        let var = |l: &str, code: i32, esz: usize| Var { label: l.into(), code, n: 1, esz, data: Data::Digest(0) };
        let mut a = Event { mode: 1, tag: 'X', name: "F".into(), vars: vec![var("N", 2, 4), var("=R%X", 1, 8), var("=R%Y", 1, 8)] };
        // fields declared the other way round, N made INTEGER(8)
        let mut b = Event { mode: 1, tag: 'X', name: "F".into(), vars: vec![var("=RES%Y", 1, 8), var("=RES%X", 1, 8), var("N", 2, 8)] };
        align(&mut a, &mut b, &Loose::default());
        let l = |e: &Event| e.vars.iter().map(|v| v.label.clone()).collect::<Vec<_>>();
        assert_eq!(l(&a), vec!["=R%X", "=R%Y"]);
        assert_eq!(b.vars.iter().map(|v| v.esz).collect::<Vec<_>>(), vec![8, 8]);
        assert_eq!(l(&a), l(&b));
    }

    #[test]
    fn loose_skips_new_helpers() {
        let dir = std::env::temp_dir().join(format!("zure_lo3_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        let mut a = Vec::new();
        ev(&mut a, 1, b'E', "MAIN2", &[]);
        ev(&mut a, 1, b'E', "CALC", &[("X", 1, &[1.0])]);
        ev(&mut a, 1, b'X', "CALC", &[("X", 1, &[2.0])]);
        ev(&mut a, 1, b'X', "MAIN2", &[]);
        std::fs::write(&pa, a).unwrap();
        // the rewrite split CALC: a new helper is called inside it, and the result drifts
        let mut b = Vec::new();
        ev(&mut b, 1, b'E', "MAIN2", &[]);
        ev(&mut b, 1, b'E', "CALC", &[("X", 1, &[1.0])]);
        ev(&mut b, 1, b'E', "HELPER", &[("Y", 1, &[1.0])]);
        ev(&mut b, 1, b'X', "HELPER", &[("Y", 1, &[2.5])]);
        ev(&mut b, 1, b'X', "CALC", &[("X", 1, &[2.5])]);
        ev(&mut b, 1, b'X', "MAIN2", &[]);
        std::fs::write(&pb, b).unwrap();
        let m = loose(&["MAIN2", "CALC"]);
        assert!(digest_scan(&pa, &pb, 0).unwrap().divergence.is_some());
        let sc = digest_scan_m(&pa, &pb, 0, &m).unwrap();
        assert_eq!((sc.first, sc.divergence), (Some(3), None));
        assert_eq!(sc.first_raw, Some((3, 5)));
        assert_eq!(loose_key("^H::Z%Q"), "Z%Q");
        assert_eq!((loose_key("=R%X"), loose_key("=RES")), ("=%X".into(), "=".into()));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loop_probe_events() {
        let dir = std::env::temp_dir().join(format!("zure_probe_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, g: f64| {
            let mut v = Vec::new();
            ev(&mut v, 2, b'E', "CALC", &[("X", 1, &[1.0])]);
            ev(&mut v, 2, b'L', "CALC@12", &[("~T", 1, &[g])]);
            ev(&mut v, 2, b'X', "CALC", &[("X", 1, &[g])]);
            let p = dir.join(name);
            std::fs::write(&p, v).unwrap();
            p
        };
        let (a, b) = (write("a", 1.0), write("b", 1.0 + 1e-15));
        let tol = Tol { abs: 0.0, rel: 1e-12, ulp: 0, f32: false, auto_abs: false };
        let r = compare(&a, &b, 0, &HashMap::new(), 0, &tol).unwrap();
        let h = r.first_diff.unwrap();
        assert_eq!((h.unit.as_str(), h.at.as_str(), h.call, h.var.as_str()), ("CALC", "after loop at line 12", 1, "local T"));
        let k = digest_scan(&a, &b, 0).unwrap().first;
        assert_eq!(k, Some(2));
        let d = describe(&a, &b, 0, 2, &Match::Strict).unwrap().unwrap();
        assert_eq!((d.unit.as_str(), d.at.as_str(), d.call), ("CALC", "after loop at line 12", 1));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn loop_delta_skips_untouched() {
        let dir = std::env::temp_dir().join(format!("zure_tr4_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // ~W(2) is garbage that differs but is never written; ~S is produced in loop 9;
        // a callee in between and a second call are ignored
        let mk = |p: &str, g: f64, s9: f64| {
            let mut b = Vec::new();
            let v = |w: &[f64], s: f64| -> Vec<(String, Vec<f64>)> { vec![("X".into(), vec![1.0]), ("~W".into(), w.to_vec()), ("~S".into(), vec![s])] };
            let put = |b: &mut Vec<u8>, tag: u8, name: &str, vars: &[(String, Vec<f64>)]| {
                let r: Vec<(&str, i32, &[f64])> = vars.iter().map(|(l, x)| (l.as_str(), 1, x.as_slice())).collect();
                ev(b, 2, tag, name, &r);
            };
            put(&mut b, b'E', "U", &[("X".into(), vec![1.0])]);
            put(&mut b, b'L', "U@0", &v(&[0.0, g], 0.0));
            put(&mut b, b'E', "V", &[]);
            put(&mut b, b'X', "V", &[("Y".into(), vec![g])]);
            put(&mut b, b'L', "U@4", &v(&[1.0, g], 0.0));
            put(&mut b, b'L', "U@9", &v(&[1.0, g], s9));
            put(&mut b, b'X', "U", &[("X".into(), vec![s9])]);
            std::fs::write(dir.join(p), b).unwrap();
        };
        let tol = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let (pa, pb) = (dir.join("a"), dir.join("b"));
        mk("a", 7.0, 2.0);
        mk("b", -3.0, 2.5);
        let h = loop_delta(&pa, &pb, 0, "U", 1, &HashMap::new(), 0, &tol, false).unwrap().unwrap();
        assert_eq!((h.at.as_str(), h.var.as_str()), ("after loop at line 9", "local S"));
        assert_eq!(find_call(&pa, 0, "V", 1).unwrap(), Some(3));
        // nothing produced in loops: the exit is reported
        mk("a", 7.0, 2.0);
        mk("b", -3.0, 2.0);
        let r = loop_delta(&pa, &pb, 0, "U", 1, &HashMap::new(), 0, &tol, false).unwrap();
        assert!(r.as_ref().is_err_and(|e| e.contains("probe build")), "{r:?}");
    }

}
