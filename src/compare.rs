//! Numeric comparison of program outputs.

use crate::numparse::Line;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tol {
    pub abs: f64,
    pub rel: f64,
    pub ulp: u64,
    pub f32: bool,
    #[serde(default)]
    pub auto_abs: bool,
}

impl Tol {
    pub fn from_cfg(c: &crate::config::Compare) -> Self {
        Self { abs: c.abs_tol, rel: c.rel_tol, ulp: c.ulp_tol, f32: c.precision == "f32", auto_abs: c.auto_abs }
    }
}

#[derive(Debug, Clone)]
pub struct Output {
    pub name: String,
    pub lines: Vec<Line>,
}

pub type RunData = Vec<Output>;

fn ord64(x: f64) -> i128 {
    let i = x.to_bits() as i64;
    if i < 0 { i64::MIN as i128 - i as i128 } else { i as i128 }
}

fn ord32(x: f32) -> i128 {
    let i = x.to_bits() as i32;
    if i < 0 { i32::MIN as i128 - i as i128 } else { i as i128 }
}

pub fn ulp_dist(a: f64, b: f64, f32: bool) -> u64 {
    if a.is_nan() || b.is_nan() {
        return if a.is_nan() && b.is_nan() { 0 } else { u64::MAX };
    }
    let d = if f32 { ord32(a as f32) - ord32(b as f32) } else { ord64(a) - ord64(b) };
    d.unsigned_abs().min(u64::MAX as u128) as u64
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Err {
    pub abs: f64,
    pub rel: f64,
    pub ulp: u64,
}

pub fn err(a: f64, b: f64, f32: bool) -> Err {
    if a == b || (a.is_nan() && b.is_nan()) {
        return Err::default();
    }
    let abs = (a - b).abs();
    let m = a.abs().max(b.abs());
    let rel = if abs.is_nan() || m.is_infinite() {
        f64::INFINITY
    } else if m > 0.0 {
        abs / m
    } else {
        0.0
    };
    Err { abs: if abs.is_nan() { f64::INFINITY } else { abs }, rel, ulp: ulp_dist(a, b, f32) }
}

pub fn passes(e: &Err, t: &Tol) -> bool {
    e.ulp == 0 || e.abs <= t.abs || e.rel <= t.rel || e.ulp <= t.ulp
}

/// f64 in JSON: non-finite values as "NaN", "Infinity", "-Infinity" (serde_json writes
/// null); null reads back as NaN.
pub mod jf64 {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &f64, s: S) -> Result<S::Ok, S::Error> {
        match *v {
            x if x.is_finite() => s.serialize_f64(x),
            x if x.is_nan() => s.serialize_str("NaN"),
            x if x > 0.0 => s.serialize_str("Infinity"),
            _ => s.serialize_str("-Infinity"),
        }
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum F {
        N(f64),
        S(String),
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<f64, D::Error> {
        Ok(match Option::<F>::deserialize(d)? {
            Some(F::N(x)) => x,
            Some(F::S(t)) if t == "Infinity" => f64::INFINITY,
            Some(F::S(t)) if t == "-Infinity" => f64::NEG_INFINITY,
            _ => f64::NAN,
        })
    }
}

/// `Vec<f64>` with non-finite values as in `jf64`.
pub mod jf64v {
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct J(#[serde(with = "super::jf64")] f64);

    pub fn serialize<S: Serializer>(v: &[f64], s: S) -> Result<S::Ok, S::Error> {
        s.collect_seq(v.iter().map(|x| J(*x)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<f64>, D::Error> {
        Ok(Vec::<J>::deserialize(d)?.into_iter().map(|j| j.0).collect())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VDiff {
    pub output: String,
    pub line: usize,
    pub col: usize,
    #[serde(with = "crate::compare::jf64")]
    pub base: f64,
    #[serde(with = "crate::compare::jf64")]
    pub target: f64,
    #[serde(with = "crate::compare::jf64")]
    pub abs: f64,
    #[serde(with = "crate::compare::jf64")]
    pub rel: f64,
    pub ulp: u64,
    #[serde(with = "crate::compare::jf64")]
    pub noise: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Diff {
    pub n_values: usize,
    pub n_differ: usize,
    /// Fail tolerance and not explained by noise.
    pub n_fail: usize,
    /// Fail tolerance but within noise floor.
    pub n_noise: usize,
    #[serde(with = "crate::compare::jf64")]
    pub max_abs: f64,
    #[serde(with = "crate::compare::jf64")]
    pub max_rel: f64,
    pub max_ulp: u64,
    pub structural: Option<String>,
    pub first_fail: Option<VDiff>,
    pub worst: Vec<VDiff>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Verdict {
    Baseline,
    Identical,
    Within,
    Noise,
    Zure,
    Failed,
}

impl Verdict {
    pub fn text(self) -> &'static str {
        match self {
            Verdict::Baseline => "baseline",
            Verdict::Identical => "✓ identical",
            Verdict::Within => "✓ within tolerance",
            Verdict::Noise => "~ within noise",
            Verdict::Zure => "✗ ZURE",
            Verdict::Failed => "! failed",
        }
    }
}

impl Diff {
    pub fn verdict(&self) -> Verdict {
        if self.structural.is_some() || self.n_fail > 0 {
            Verdict::Zure
        } else if self.n_noise > 0 {
            Verdict::Noise
        } else if self.n_differ > 0 {
            Verdict::Within
        } else {
            Verdict::Identical
        }
    }
}

const KEEP: usize = 20;

fn structural(base: &RunData, tgt: &RunData) -> Option<String> {
    for (bo, to) in base.iter().zip(tgt) {
        if bo.lines.len() != to.lines.len() {
            return Some(format!(
                "{}: {} vs {} numeric lines",
                bo.name,
                bo.lines.len(),
                to.lines.len()
            ));
        }
        for (bl, tl) in bo.lines.iter().zip(&to.lines) {
            if bl.skel != tl.skel || bl.nums.len() != tl.nums.len() {
                return Some(format!(
                    "{} line {}: text differs: `{}` vs `{}`",
                    bo.name, tl.no, bl.skel, tl.skel
                ));
            }
        }
    }
    if base.len() != tgt.len() {
        return Some("output count differs".into());
    }
    None
}

/// Per-value max |a-b| across equivalent runs, aligned with `base`.
pub fn noise_floor(base: &RunData, others: &[&RunData]) -> (Vec<f64>, Vec<String>) {
    let n: usize = base.iter().flat_map(|o| &o.lines).map(|l| l.nums.len()).sum();
    let mut floor = vec![0.0; n];
    let mut warn = Vec::new();
    for o in others {
        if let Some(s) = structural(base, o) {
            warn.push(s);
            continue;
        }
        let mut k = 0;
        for (bo, to) in base.iter().zip(o.iter()) {
            for (bl, tl) in bo.lines.iter().zip(&to.lines) {
                for (a, b) in bl.nums.iter().zip(&tl.nums) {
                    let d = if a == b { 0.0 } else { (a - b).abs() };
                    let d = if d.is_nan() { f64::INFINITY } else { d };
                    if d > floor[k] {
                        floor[k] = d;
                    }
                    k += 1;
                }
            }
        }
    }
    (floor, warn)
}

/// Max |value| per (output, line skeleton, column) of the baseline.
fn column_max(base: &RunData) -> HashMap<(usize, &str), Vec<f64>> {
    let mut m: HashMap<(usize, &str), Vec<f64>> = HashMap::new();
    for (oi, o) in base.iter().enumerate() {
        for l in &o.lines {
            let v = m.entry((oi, l.skel.as_str())).or_default();
            if v.len() < l.nums.len() {
                v.resize(l.nums.len(), 0.0);
            }
            for (c, x) in l.nums.iter().enumerate() {
                if x.is_finite() {
                    v[c] = v[c].max(x.abs());
                }
            }
        }
    }
    m
}

pub fn diff(base: &RunData, tgt: &RunData, tol: &Tol, noise: Option<&[f64]>, factor: f64) -> Diff {
    let mut d = Diff::default();
    d.structural = structural(base, tgt);
    let cmax = if tol.auto_abs { column_max(base) } else { HashMap::new() };
    let mut k = 0;
    for (oi, (bo, to)) in base.iter().zip(tgt).enumerate() {
        for (bl, tl) in bo.lines.iter().zip(&to.lines) {
            if bl.nums.len() != tl.nums.len() {
                break;
            }
            for (col, (&a, &b)) in bl.nums.iter().zip(&tl.nums).enumerate() {
                let idx = k;
                k += 1;
                d.n_values += 1;
                let e = err(a, b, tol.f32);
                if e.ulp == 0 {
                    continue;
                }
                d.n_differ += 1;
                d.max_abs = d.max_abs.max(e.abs);
                d.max_rel = d.max_rel.max(e.rel);
                d.max_ulp = d.max_ulp.max(e.ulp);
                let nf = noise.and_then(|n| n.get(idx).copied()).unwrap_or(0.0);
                let vd = VDiff {
                    output: bo.name.clone(),
                    line: tl.no,
                    col: col + 1,
                    base: a,
                    target: b,
                    abs: e.abs,
                    rel: e.rel,
                    ulp: e.ulp,
                    noise: nf,
                };
                let ok = passes(&e, tol)
                    || (tol.auto_abs && e.abs <= tol.rel * cmax.get(&(oi, bl.skel.as_str())).and_then(|m| m.get(col)).copied().unwrap_or(0.0));
                if !ok {
                    if nf > 0.0 && e.abs <= factor * nf {
                        d.n_noise += 1;
                    } else {
                        d.n_fail += 1;
                        if d.first_fail.is_none() {
                            d.first_fail = Some(vd.clone());
                        }
                    }
                }
                d.worst.push(vd);
                if d.worst.len() > KEEP * 8 {
                    sort_worst(&mut d.worst);
                }
            }
        }
    }
    sort_worst(&mut d.worst);
    d
}

fn sort_worst(v: &mut Vec<VDiff>) {
    v.sort_by(|a, b| b.rel.partial_cmp(&a.rel).unwrap_or(std::cmp::Ordering::Equal).then(b.ulp.cmp(&a.ulp)));
    v.truncate(KEEP);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_non_finite() {
        #[derive(Serialize, Deserialize)]
        struct T(#[serde(with = "jf64")] f64);
        let j = serde_json::to_string(&[T(f64::NAN), T(f64::INFINITY), T(f64::NEG_INFINITY), T(1.5)]).unwrap();
        assert_eq!(j, r#"["NaN","Infinity","-Infinity",1.5]"#);
        let v: Vec<T> = serde_json::from_str(r#"["NaN","Infinity","-Infinity",1.5,null]"#).unwrap();
        assert!(v[0].0.is_nan() && v[1].0 == f64::INFINITY && v[2].0 == f64::NEG_INFINITY && v[3].0 == 1.5 && v[4].0.is_nan());
    }
    use crate::numparse::parse_text;

    fn rd(s: &str) -> RunData {
        vec![Output { name: "stdout".into(), lines: parse_text(s, &[]) }]
    }

    #[test]
    fn ulp() {
        assert_eq!(ulp_dist(1.0, 1.0 + f64::EPSILON, false), 1);
        assert_eq!(ulp_dist(0.0, -0.0, false), 0);
        assert_eq!(ulp_dist(-f64::MIN_POSITIVE, f64::MIN_POSITIVE, false), 2 * (1u64 << 52));
    }

    #[test]
    fn verdicts() {
        let t = Tol { abs: 0.0, rel: 1e-10, ulp: 0, f32: false, auto_abs: false };
        let b = rd("x 1.0 2.0\n");
        assert_eq!(diff(&b, &rd("x 1.0 -0.0e0 2.0\n"), &t, None, 10.0).verdict(), Verdict::Zure);
        assert_eq!(diff(&b, &rd("x  1.0D0   2.00\n"), &t, None, 10.0).verdict(), Verdict::Identical);
        assert_eq!(diff(&b, &rd("x 1.00000000000001 2.0\n"), &t, None, 10.0).verdict(), Verdict::Within);
        assert_eq!(diff(&b, &rd("x 1.001 2.0\n"), &t, None, 10.0).verdict(), Verdict::Zure);
        let (nf, _) = noise_floor(&b, &[&rd("x 1.002 2.0\n")]);
        assert_eq!(diff(&b, &rd("x 1.001 2.0\n"), &t, Some(&nf), 1.0).verdict(), Verdict::Noise);
    }
}
