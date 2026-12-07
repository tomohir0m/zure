//! Orchestration: build matrix, noise floor, locate.

use crate::build::{self, compile_all, exe_name, link, Unit};
use crate::compare::{diff, noise_floor, Diff, RunData, Tol, Verdict};
use crate::config::{slug, Config};
use crate::fortran::{self, UnitInfo};
use crate::trace::{self, TraceResult};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

pub enum Ev {
    Log(String),
    Status(String, String),
    Result(BuildResult),
    Noise(f64),
    Locate(LocateReport),
    Done(Option<String>),
}

pub type Sink = Arc<dyn Fn(Ev) + Send + Sync>;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BuildResult {
    pub label: String,
    pub verdict: Verdict,
    pub diff: Option<Diff>,
    pub error: Option<String>,
    pub seconds: f64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Results {
    pub project: String,
    pub baseline: String,
    pub tol: Option<Tol>,
    pub noise_runs: usize,
    pub noise_max: f64,
    pub noise_warn: Vec<String>,
    pub builds: Vec<BuildResult>,
    pub locates: BTreeMap<String, LocateReport>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocateReport {
    pub target: String,
    pub baseline: String,
    pub verdict: Verdict,
    pub files: Vec<String>,
    pub files_note: Option<String>,
    pub trace: Option<TraceResult>,
    pub trace_note: Option<String>,
    pub hints: Vec<String>,
}

fn results_path(cfg: &Config) -> PathBuf {
    cfg.work_dir().join("results.json")
}

pub fn load_results(cfg: &Config) -> Option<Results> {
    let t = std::fs::read_to_string(results_path(cfg)).ok()?;
    serde_json::from_str(&t).ok()
}

fn save_results(cfg: &Config, r: &Results) -> Result<()> {
    std::fs::create_dir_all(cfg.work_dir())?;
    std::fs::write(results_path(cfg), serde_json::to_string_pretty(r)?)?;
    Ok(())
}

fn rel(cfg: &Config, p: &Path) -> String {
    p.strip_prefix(&cfg.root).unwrap_or(p).to_string_lossy().replace('\\', "/")
}

fn incs(cfg: &Config, srcs: &[PathBuf]) -> Vec<PathBuf> {
    let mut v = cfg.include_dirs();
    for s in srcs {
        if let Some(p) = s.parent() {
            if !v.iter().any(|x| x == p) {
                v.push(p.to_path_buf());
            }
        }
    }
    v
}

fn build_exe(cfg: &Config, i: usize, srcs: &[PathBuf], dir: &Path) -> Result<PathBuf> {
    let b = &cfg.builds[i];
    let cmd = cfg.compiler_cmd(&b.compiler);
    let units: Vec<Unit> = srcs.iter().map(|s| Unit { src: s, flags: &b.flags }).collect();
    let objs = compile_all(&cmd, &units, &dir.join("obj"), &incs(cfg, srcs))?;
    let exe = dir.join(exe_name());
    link(&cmd, &b.flags, &objs, &cfg.project.link_flags, &exe)?;
    Ok(exe)
}

fn jobs(cfg: &Config) -> usize {
    cfg.project
        .jobs
        .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2))
        .max(1)
}

pub fn run_all(cfg: &Config, sink: &Sink) -> Result<Results> {
    let srcs = fortran::module_order(&cfg.sources()?);
    let n = cfg.builds.len();
    let bi = cfg.baseline();
    let work = cfg.work_dir();
    let tol = Tol::from_cfg(&cfg.compare);
    sink(Ev::Log(format!("{} sources, {} builds", srcs.len(), n)));

    struct Out {
        exe: PathBuf,
        data: RunData,
        secs: f64,
    }
    let slots: Vec<Mutex<Option<Result<Out>>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..jobs(cfg).min(n) {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n {
                    break;
                }
                let label = cfg.label(i);
                let dir = work.join("build").join(slug(&label));
                sink(Ev::Status(label.clone(), "building".into()));
                let r = (|| -> Result<Out> {
                    let exe = build_exe(cfg, i, &srcs, &dir)?;
                    sink(Ev::Status(label.clone(), "running".into()));
                    let t0 = Instant::now();
                    let data = build::run(cfg, &exe, &dir.join("run0"), &cfg.builds[i].env)?;
                    Ok(Out { exe, data, secs: t0.elapsed().as_secs_f64() })
                })();
                if let Err(e) = &r {
                    sink(Ev::Log(format!("[{label}] {e:#}")));
                    sink(Ev::Status(label.clone(), "failed".into()));
                } else {
                    sink(Ev::Status(label.clone(), "done".into()));
                }
                *slots[i].lock().unwrap() = Some(r);
            });
        }
    });
    let outs: Vec<Result<Out>> =
        slots.into_iter().map(|m| m.into_inner().unwrap().unwrap_or_else(|| Err(anyhow!("not run")))).collect();

    let base = match &outs[bi] {
        Ok(o) => o,
        Err(e) => bail!("baseline {} failed: {e:#}", cfg.label(bi)),
    };

    // noise floor
    let mut extra: Vec<RunData> = Vec::new();
    for r in 1..cfg.noise.runs.max(1) {
        sink(Ev::Status(cfg.label(bi), format!("noise run {}", r + 1)));
        let dir = work.join("build").join(slug(&cfg.label(bi))).join(format!("run{r}"));
        match build::run(cfg, &base.exe, &dir, &cfg.builds[bi].env) {
            Ok(d) => extra.push(d),
            Err(e) => sink(Ev::Log(format!("noise run failed: {e:#}"))),
        }
    }
    let mut refs: Vec<&RunData> = extra.iter().collect();
    for nb in &cfg.noise.builds {
        if let Some(j) = cfg.index_of(nb) {
            if let Ok(o) = &outs[j] {
                refs.push(&o.data);
            }
        }
    }
    let (floor, warn) = noise_floor(&base.data, &refs);
    for w in &warn {
        sink(Ev::Log(format!("noise source not comparable: {w}")));
    }
    let noise_max = floor.iter().cloned().fold(0.0, f64::max);
    sink(Ev::Noise(noise_max));
    sink(Ev::Status(cfg.label(bi), "done".into()));

    let mut results = Results {
        project: cfg.name(),
        baseline: cfg.label(bi),
        tol: Some(tol.clone()),
        noise_runs: cfg.noise.runs,
        noise_max,
        noise_warn: warn,
        builds: vec![],
        locates: load_results(cfg).map(|r| r.locates).unwrap_or_default(),
    };
    for (i, o) in outs.iter().enumerate() {
        let label = cfg.label(i);
        let br = match o {
            Err(e) => BuildResult {
                label,
                verdict: Verdict::Failed,
                diff: None,
                error: Some(format!("{e:#}")),
                seconds: 0.0,
            },
            Ok(o) if i == bi => BuildResult {
                label,
                verdict: Verdict::Baseline,
                diff: None,
                error: None,
                seconds: o.secs,
            },
            Ok(o) => {
                let d = diff(&base.data, &o.data, &tol, Some(&floor), cfg.noise.factor);
                BuildResult { label, verdict: d.verdict(), diff: Some(d), error: None, seconds: o.secs }
            }
        };
        sink(Ev::Result(br.clone()));
        results.builds.push(br);
    }
    results.locates.retain(|k, _| results.builds.iter().any(|b| &b.label == k));
    save_results(cfg, &results)?;
    Ok(results)
}

fn wild(p: &str, s: &str) -> bool {
    let p: Vec<char> = p.to_ascii_uppercase().chars().collect();
    let s: Vec<char> = s.to_ascii_uppercase().chars().collect();
    fn m(p: &[char], s: &[char]) -> bool {
        match (p.first(), s.first()) {
            (None, None) => true,
            (Some('*'), _) => m(&p[1..], s) || (!s.is_empty() && m(p, &s[1..])),
            (Some('?'), Some(_)) => m(&p[1..], &s[1..]),
            (Some(a), Some(b)) if a == b => m(&p[1..], &s[1..]),
            _ => false,
        }
    }
    m(&p, &s)
}

pub fn locate(cfg: &Config, target: &str, sink: &Sink) -> Result<LocateReport> {
    let bi = cfg.baseline();
    let ti = cfg.index_of(target).ok_or_else(|| anyhow!("unknown build: {target}"))?;
    if ti == bi {
        bail!("{target} is the baseline");
    }
    let (bl, tl) = (cfg.label(bi), cfg.label(ti));
    let (bb, tb) = (&cfg.builds[bi], &cfg.builds[ti]);
    let srcs = fortran::module_order(&cfg.sources()?);
    let inc = incs(cfg, &srcs);
    let tol = Tol::from_cfg(&cfg.compare);
    let ldir = cfg.work_dir().join("locate").join(slug(&tl));
    let _ = std::fs::remove_dir_all(&ldir);
    let log = |s: String| sink(Ev::Log(s));
    let is_zure = |d: &RunData, base: &RunData| diff(base, d, &tol, None, 1.0).verdict() == Verdict::Zure;

    log(format!("locate: {tl} vs baseline {bl}"));
    let base_exe = build_exe(cfg, bi, &srcs, &ldir.join("base"))?;
    let base = build::run(cfg, &base_exe, &ldir.join("base").join("run"), &bb.env)?;
    let tgt_exe = build_exe(cfg, ti, &srcs, &ldir.join("target"))?;
    let tgt = build::run(cfg, &tgt_exe, &ldir.join("target").join("run"), &tb.env)?;
    let verdict = diff(&base, &tgt, &tol, None, 1.0).verdict();
    let mut rep = LocateReport {
        target: tl.clone(),
        baseline: bl.clone(),
        verdict,
        files: vec![],
        files_note: None,
        trace: None,
        trace_note: None,
        hints: vec![],
    };
    if verdict != Verdict::Zure {
        log(format!("{tl}: {} — tracing anyway for first difference", verdict.text()));
    }

    // ---- stage 1: file bisection (same compiler only)
    let bcmd = cfg.compiler_cmd(&bb.compiler);
    let tcmd = cfg.compiler_cmd(&tb.compiler);
    let same = bcmd == tcmd;
    let mut mix_link_target = false;
    if !same {
        rep.files_note = Some("different compilers: objects cannot be mixed, file bisection skipped".into());
    } else if cfg.locate.skip_files {
        rep.files_note = Some("skipped (locate.skip_files)".into());
    } else if verdict == Verdict::Zure && srcs.len() > 1 {
        log("stage 1: file bisection".into());
        let ua: Vec<Unit> = srcs.iter().map(|s| Unit { src: s, flags: &bb.flags }).collect();
        let ub: Vec<Unit> = srcs.iter().map(|s| Unit { src: s, flags: &tb.flags }).collect();
        let oa = compile_all(&bcmd, &ua, &ldir.join("objA"), &inc)?;
        let ob = compile_all(&bcmd, &ub, &ldir.join("objB"), &inc)?;
        let mut k = 0;
        let mut test = |mask: &[bool], lflags: &[String]| -> Result<bool> {
            k += 1;
            let objs: Vec<PathBuf> =
                mask.iter().enumerate().map(|(i, &t)| if t { ob[i].clone() } else { oa[i].clone() }).collect();
            let d = ldir.join("mix").join(k.to_string());
            let exe = d.join(exe_name());
            link(&bcmd, lflags, &objs, &cfg.project.link_flags, &exe)?;
            let data = build::run(cfg, &exe, &d.join("run"), &tb.env)?;
            Ok(is_zure(&data, &base))
        };
        let n = srcs.len();
        let all = vec![true; n];
        if !test(&all, &bb.flags)? {
            if test(&all, &tb.flags)? {
                mix_link_target = true;
                log("zure needs target link flags (runtime/FP environment)".into());
            } else {
                rep.files_note = Some("zure not reproducible with mixed objects".into());
            }
        }
        if rep.files_note.is_none() {
            let lf = if mix_link_target { &tb.flags } else { &bb.flags };
            let mut culprits = Vec::new();
            for i in 0..n {
                let mut m = vec![false; n];
                m[i] = true;
                let z = test(&m, lf)?;
                log(format!("  {} -> {}", rel(cfg, &srcs[i]), if z { "ZURE" } else { "ok" }));
                if z {
                    culprits.push(i);
                }
            }
            if culprits.is_empty() {
                // greedy reduction: interaction of several files
                let mut m = all.clone();
                for i in 0..n {
                    m[i] = false;
                    if !test(&m, lf)? {
                        m[i] = true;
                    }
                }
                culprits = (0..n).filter(|&i| m[i]).collect();
                if !culprits.is_empty() {
                    rep.files_note = Some("zure requires several files together".into());
                }
            }
            rep.files = culprits.iter().map(|&i| rel(cfg, &srcs[i])).collect();
            if rep.files.is_empty() && mix_link_target {
                rep.files_note = Some("caused by link-time flags only (e.g. FTZ/DAZ runtime)".into());
            }
        }
    }

    // ---- stage 2: subroutine trace
    log("stage 2: subroutine trace".into());
    let chosen: Vec<bool> = srcs
        .iter()
        .map(|s| rep.files.is_empty() || rep.files.contains(&rel(cfg, s)))
        .collect();
    let idir = ldir.join("instr");
    std::fs::create_dir_all(&idir)?;
    let rt = idir.join("zure_rt.f90");
    std::fs::write(&rt, fortran::RUNTIME)?;
    let mut isrcs = vec![rt];
    let mut infos: HashMap<String, UnitInfo> = HashMap::new();
    let filt = |name: &str| cfg.locate.units.is_empty() || cfg.locate.units.iter().any(|p| wild(p, name));
    for (i, s) in srcs.iter().enumerate() {
        if !chosen[i] {
            isrcs.push(s.clone());
            continue;
        }
        let r = fortran::instrument(s, &rel(cfg, s), &inc, &filt)?;
        for u in r.units {
            infos.insert(u.name.clone(), u);
        }
        let d = idir.join(i.to_string());
        std::fs::create_dir_all(&d)?;
        let p = d.join(s.file_name().unwrap());
        std::fs::write(&p, r.text)?;
        isrcs.push(p);
    }
    log(format!("instrumented {} units", infos.len()));
    let mut tinc = inc.clone();
    tinc.push(idir.clone());

    let trace_run = |name: &str, cmd: &str, flags: Vec<&[String]>, lflags: &[String], env: &BTreeMap<String, String>| -> Result<(RunData, PathBuf)> {
        let d = ldir.join(name);
        let units: Vec<Unit> = isrcs.iter().zip(flags).map(|(s, f)| Unit { src: s, flags: f }).collect();
        let objs = compile_all(cmd, &units, &d.join("obj"), &tinc)?;
        let exe = d.join(exe_name());
        link(cmd, lflags, &objs, &cfg.project.link_flags, &exe)?;
        let tr = d.join("zure.trace");
        let mut env = env.clone();
        env.insert("ZURE_TRACE".into(), tr.to_string_lossy().into_owned());
        env.insert("ZURE_TRACE_LIMIT".into(), cfg.locate.trace_limit.to_string());
        let data = build::run(cfg, &exe, &d.join("run"), &env)?;
        Ok((data, tr))
    };
    let n = isrcs.len();
    let bflags: Vec<&[String]> = (0..n).map(|_| bb.flags.as_slice()).collect();
    let (bdata, btr) = trace_run("trace_base", &bcmd, bflags, &bb.flags, &bb.env)?;
    let (tdata, ttr) = if same && !rep.files.is_empty() {
        let tflags: Vec<&[String]> = (0..n)
            .map(|k| if k > 0 && chosen[k - 1] { tb.flags.as_slice() } else { bb.flags.as_slice() })
            .collect();
        let lf = if mix_link_target { &tb.flags } else { &bb.flags };
        trace_run("trace_target", &bcmd, tflags, lf, &tb.env)?
    } else {
        let tflags: Vec<&[String]> = (0..n).map(|_| tb.flags.as_slice()).collect();
        trace_run("trace_target", &tcmd, tflags, &tb.flags, &tb.env)?
    };
    if verdict == Verdict::Zure && !is_zure(&tdata, &bdata) {
        rep.trace_note = Some("instrumentation changed optimization; zure did not reproduce in traced build".into());
    }
    let tr = trace::compare(&btr, &ttr, &infos, cfg.locate.ulp_tol, &tol)?;
    if tr.first_diff.is_none() && tr.divergence.is_none() && rep.trace_note.is_none() {
        rep.trace_note = Some("traces identical: zure originates outside traced units (main program, untraced or pure procedures)".into());
    }
    rep.trace = Some(tr);
    rep.hints = crate::report::hints(cfg, bi, ti, &rep);

    let mut res = load_results(cfg).unwrap_or_default();
    res.locates.insert(tl.clone(), rep.clone());
    save_results(cfg, &res)?;
    Ok(rep)
}
