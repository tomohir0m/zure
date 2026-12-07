//! Streaming comparison of subroutine traces.

use crate::compare::{err, passes, Tol};
use crate::fortran::UnitInfo;
use crate::numparse::parse_token;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader, Lines};
use std::path::Path;

struct Event {
    tag: char,
    name: String,
    vars: Vec<(String, Vec<f64>)>,
}

struct Reader {
    lines: Lines<BufReader<File>>,
    pending: Option<String>,
    limited: bool,
}

impl Reader {
    fn open(p: &Path) -> Result<Self> {
        let f = File::open(p).with_context(|| format!("no trace {}", p.display()))?;
        Ok(Self { lines: BufReader::new(f).lines(), pending: None, limited: false })
    }

    fn line(&mut self) -> Option<String> {
        self.pending.take().or_else(|| self.lines.next().and_then(|r| r.ok()))
    }

    fn next(&mut self) -> Option<Event> {
        let head = loop {
            let l = self.line()?;
            if l.starts_with("@L") {
                self.limited = true;
                return None;
            }
            if l.starts_with('@') {
                break l;
            }
        };
        let tag = head.chars().nth(1).unwrap_or('?');
        let name = head.get(2..).unwrap_or("").trim().to_string();
        let mut vars: Vec<(String, Vec<f64>)> = Vec::new();
        while let Some(l) = self.line() {
            if l.starts_with('@') {
                self.pending = Some(l);
                break;
            }
            let vals = |s: &str| -> Vec<f64> {
                s.split_whitespace().map(|t| parse_token(t).unwrap_or(f64::NAN)).collect()
            };
            if l.starts_with(char::is_whitespace) {
                if let Some(v) = vars.last_mut() {
                    v.1.extend(vals(&l));
                }
            } else {
                let mut it = l.splitn(2, char::is_whitespace);
                let label = it.next().unwrap_or("").to_string();
                vars.push((label, vals(it.next().unwrap_or(""))));
            }
        }
        Some(Event { tag, name, vars })
    }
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
    pub base: f64,
    pub target: f64,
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
    pub first_diff: Option<Hit>,
    pub first_significant: Option<Hit>,
    pub divergence: Option<String>,
    pub truncated: bool,
}

pub fn var_desc(label: &str) -> String {
    if let Some(r) = label.strip_prefix('=') {
        format!("result {r}")
    } else if let Some(r) = label.strip_prefix('/') {
        let (blk, name) = r.split_once('/').unwrap_or(("", r));
        format!("COMMON /{blk}/ {name}")
    } else {
        format!("arg {label}")
    }
}

fn index_str(k: usize, len: usize, dims: Option<&Vec<(i64, i64)>>) -> String {
    if len <= 1 {
        return String::new();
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
            return format!("({})", sub.join(","));
        }
    }
    format!("[{}]", k + 1)
}

pub fn compare(
    base: &Path,
    tgt: &Path,
    units: &HashMap<String, UnitInfo>,
    ulp_tol: u64,
    tol: &Tol,
) -> Result<TraceResult> {
    let mut ra = Reader::open(base)?;
    let mut rb = Reader::open(tgt)?;
    let mut res = TraceResult::default();
    let mut calls: HashMap<String, u64> = HashMap::new();
    let mut stack: Vec<(String, u64)> = Vec::new();
    loop {
        let (a, b) = match (ra.next(), rb.next()) {
            (None, None) => break,
            (Some(a), Some(b)) => (a, b),
            _ => {
                if !(ra.limited || rb.limited) {
                    res.divergence = Some(format!("trace length differs after {} records", res.records));
                }
                break;
            }
        };
        res.records += 1;
        if a.tag != b.tag || a.name != b.name {
            res.divergence = Some(format!(
                "call sequence diverges at record {}: baseline {} {} vs target {} {}",
                res.records,
                if a.tag == 'E' { "enter" } else { "leave" },
                a.name,
                if b.tag == 'E' { "enter" } else { "leave" },
                b.name
            ));
            break;
        }
        let call = if a.tag == 'E' {
            let c = calls.entry(a.name.clone()).or_insert(0);
            *c += 1;
            *c
        } else {
            stack.iter().rev().find(|s| s.0 == a.name).map(|s| s.1).unwrap_or(0)
        };
        let mut fd: Option<(usize, usize, usize)> = None; // var, idx, ndiff
        let mut sig: Option<(usize, usize, usize)> = None;
        let mut bad = false;
        for (vi, ((la, va), (lb, vb))) in a.vars.iter().zip(&b.vars).enumerate() {
            if la != lb || va.len() != vb.len() {
                res.divergence = Some(format!(
                    "record {}: {} {} has different shape",
                    res.records, a.name, la
                ));
                bad = true;
                break;
            }
            let mut first = None;
            let mut worst: Option<(usize, f64)> = None;
            let mut nd = 0;
            for i in 0..va.len() {
                let e = err(va[i], vb[i], tol.f32);
                if e.ulp > ulp_tol {
                    nd += 1;
                    first.get_or_insert(i);
                }
                if !passes(&e, tol) && worst.map_or(true, |w| e.rel > w.1) {
                    worst = Some((i, e.rel));
                }
            }
            if fd.is_none() {
                if let Some(i) = first {
                    fd = Some((vi, i, nd));
                }
            }
            if sig.is_none() {
                if let Some((i, _)) = worst {
                    sig = Some((vi, i, nd));
                }
            }
        }
        if bad {
            break;
        }
        let mk = |(vi, i, nd): (usize, usize, usize), stack: &[(String, u64)]| -> Hit {
            let (label, va) = &a.vars[vi];
            let vb = &b.vars[vi].1;
            let e = err(va[i], vb[i], tol.f32);
            let info = units.get(&a.name);
            let caller = stack.last().map(|s| s.0.clone());
            let (culprit, where_) = if a.tag == 'X' {
                (a.name.clone(), format!("inside {} (between entry and return)", a.name))
            } else {
                let c = caller.clone().unwrap_or_else(|| "main program".into());
                (c.clone(), format!("in {c}, before calling {}", a.name))
            };
            let mut st: Vec<String> = stack.iter().map(|s| format!("{}#{}", s.0, s.1)).collect();
            if a.tag == 'E' {
                st.push(format!("{}#{}", a.name, call));
            }
            Hit {
                record: res.records,
                unit: a.name.clone(),
                file: info.map(|u| u.file.clone()).unwrap_or_default(),
                call,
                at: if a.tag == 'E' { "entry".into() } else { "exit".into() },
                var: var_desc(label),
                index: index_str(i, va.len(), info.and_then(|u| u.dims.get(label))),
                base: va[i],
                target: vb[i],
                rel: e.rel,
                ulp: e.ulp,
                n_diff: nd,
                culprit,
                where_,
                stack: st,
            }
        };
        if res.first_diff.is_none() {
            if let Some(f) = fd {
                res.first_diff = Some(mk(f, &stack));
            }
        }
        if let Some(s) = sig {
            res.first_significant = Some(mk(s, &stack));
            break;
        }
        if a.tag == 'E' {
            stack.push((a.name.clone(), call));
        } else if let Some(p) = stack.iter().rposition(|s| s.0 == a.name) {
            stack.truncate(p);
        }
    }
    res.truncated = ra.limited || rb.limited;
    Ok(res)
}
