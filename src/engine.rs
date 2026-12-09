//! Orchestration: build matrix, noise floor, locate.

use crate::build::{self, compile_all, exe_name, link, strip_std, traced_flags, Src, Toolchain};
use crate::compare::{diff, noise_floor, Diff, RunData, Tol, Verdict};
use crate::config::{slug, Build, Config};
use crate::fortran::{self, Globals, Opts, UnitInfo};
use crate::trace::{self, Hit, TraceResult};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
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
    #[serde(with = "crate::compare::jf64")]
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
    /// stage 3: first difference at a loop inside the culprit routine
    #[serde(default)]
    pub loop_hit: Option<Hit>,
    #[serde(default)]
    pub loop_note: Option<String>,
    /// flags verified to remove the zure
    #[serde(default)]
    pub fixes: Vec<Fix>,
    #[serde(default)]
    pub fix_note: Option<String>,
    pub hints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Fix {
    pub flags: Vec<String>,
    /// files the flags were added to (empty: whole build)
    pub files: Vec<String>,
    pub verdict: Verdict,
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

/// Build context of one source set: the project's, or a build's own `sources`.
struct Cx<'a> {
    cfg: &'a Config,
    files: Vec<PathBuf>,
    deps: Vec<Vec<usize>>,
    incs: Vec<PathBuf>,
    jobs: usize,
    width: usize,
    /// preprocessed text per (compiler, flags, file)
    pp: Mutex<HashMap<(String, Vec<String>, PathBuf), String>>,
}

impl<'a> Cx<'a> {
    /// Context of build `g`'s sources, shared by every build with the same sources.
    fn new(cfg: &'a Config, g: usize) -> Result<Self> {
        let all: Vec<String> =
            cfg.builds.iter().enumerate().filter(|(j, _)| cfg.same_sources(*j, g)).flat_map(|(_, b)| b.flags.iter().cloned()).collect();
        let width = fortran::fixed_width(&all);
        let srcs = cfg.sources_of(g)?;
        let mut incs = cfg.include_dirs_of(g);
        for s in &srcs {
            if let Some(p) = s.parent() {
                if !incs.iter().any(|x| x == p) {
                    incs.push(p.to_path_buf());
                }
            }
        }
        let jobs = cfg
            .project
            .jobs
            .unwrap_or_else(|| std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2))
            .max(1);
        let mut cx = Cx { cfg, files: srcs, deps: vec![], incs, jobs, width, pp: Mutex::new(HashMap::new()) };
        // module dependencies as seen by every build's preprocessor (#ifdef'd USE)
        let texts: Vec<Vec<String>> = cx
            .files
            .iter()
            .map(|p| {
                let mut v: Vec<String> = cfg
                    .builds
                    .iter()
                    .enumerate()
                    .filter(|(j, _)| cfg.same_sources(*j, g))
                    .filter_map(|(_, b)| cx.source(b, &b.flags, p).ok())
                    .collect();
                v.sort();
                v.dedup();
                v
            })
            .collect();
        let (files, deps) = fortran::module_order(&cx.files, &texts, width);
        cx.files = files;
        cx.deps = deps;
        Ok(cx)
    }

    /// Source text as the compiler sees it (preprocessed if it has directives).
    fn source(&self, b: &Build, flags: &[String], p: &Path) -> Result<String> {
        let raw = String::from_utf8_lossy(&std::fs::read(p)?).into_owned();
        if !build::has_directives(&raw) {
            return Ok(raw);
        }
        let cmd = self.cfg.compiler_cmd(&b.compiler);
        let key = (cmd.clone(), flags.to_vec(), p.to_path_buf());
        if let Some(t) = self.pp.lock().unwrap().get(&key) {
            return Ok(t.clone());
        }
        let t = build::preprocess(&cmd, &self.cfg.preprocess_args(&b.compiler), flags, &self.incs, p)?;
        self.pp.lock().unwrap().insert(key, t.clone());
        Ok(t)
    }

    /// Modules and types as seen by build `b` with per-file flags.
    fn globals(&self, b: &Build, file_flags: &[Vec<String>]) -> Result<Globals> {
        let srcs = self
            .files
            .iter()
            .enumerate()
            .map(|(i, p)| Ok((p.clone(), self.source(b, &file_flags[i], p)?)))
            .collect::<Result<Vec<_>>>()?;
        Ok(fortran::scan_globals(&srcs, &self.incs, self.width))
    }

    fn external(&self) -> bool {
        self.cfg.project.build.is_some()
    }

    fn tc(&self, b: &Build) -> Toolchain {
        Toolchain { cmd: self.cfg.compiler_cmd(&b.compiler), mod_flag: self.cfg.mod_flag(&b.compiler) }
    }

    fn cache(&self) -> PathBuf {
        self.cfg.work_dir().join("cache")
    }

    /// Compile every file (optionally replaced text, per-file flags) and link.
    fn link_exe(&self, b: &Build, srcs: Vec<Src>, lflags: &[String], dir: &Path, jobs: usize) -> Result<PathBuf> {
        let tc = self.tc(b);
        let objs = compile_all(&tc, &srcs, &self.deps, &self.cache(), &self.incs, jobs)?;
        let exe = dir.join(exe_name());
        link(&tc.cmd, lflags, &objs, &self.cfg.project.link_flags, &exe)?;
        Ok(exe)
    }

    fn exe(&self, i: usize, dir: &Path, jobs: usize) -> Result<PathBuf> {
        let b = &self.cfg.builds[i];
        if self.external() {
            return build::external_build(self.cfg, b, &b.flags, dir, &[]);
        }
        let srcs = self.files.iter().map(|p| Src { path: p.clone(), text: None, flags: b.flags.clone() }).collect();
        self.link_exe(b, srcs, &b.flags, dir, jobs)
    }
}

struct Reference {
    data: RunData,
    floor: Vec<f64>,
    warn: Vec<String>,
}

fn reference(cfg: &Config, exe: &Path, dir: &Path, first: RunData, others: Vec<RunData>, sink: &Sink) -> Reference {
    let bi = cfg.baseline();
    let mut extra = others;
    for r in 1..cfg.noise.runs.max(1) {
        sink(Ev::Status(cfg.label(bi), format!("noise run {}", r + 1)));
        match build::run(cfg, exe, &dir.join(format!("run{r}")), &cfg.builds[bi].env) {
            Ok(d) => extra.push(d),
            Err(e) => sink(Ev::Log(format!("noise run failed: {e:#}"))),
        }
    }
    let refs: Vec<&RunData> = extra.iter().collect();
    let (floor, warn) = noise_floor(&first, &refs);
    for w in &warn {
        sink(Ev::Log(format!("noise source not comparable: {w}")));
    }
    Reference { data: first, floor, warn }
}

fn judge(cfg: &Config, r: &Reference, d: &RunData) -> Diff {
    diff(&r.data, d, &Tol::from_cfg(&cfg.compare), Some(&r.floor), cfg.noise.factor)
}

pub fn run_all(cfg: &Config, sink: &Sink) -> Result<Results> {
    let n = cfg.builds.len();
    let bi = cfg.baseline();
    // one context per source set
    let mut groups: Vec<(usize, Cx)> = Vec::new();
    let mut of = vec![0usize; n];
    for i in 0..n {
        of[i] = match groups.iter().position(|(g, _)| cfg.same_sources(*g, i)) {
            Some(k) => k,
            None => {
                groups.push((i, Cx::new(cfg, i)?));
                groups.len() - 1
            }
        };
    }
    let cx = &groups[of[bi]].1;
    let work = cfg.work_dir();
    sink(Ev::Log(format!("{} sources, {} builds", cx.files.len(), n)));
    for (g, c) in groups.iter().filter(|(g, _)| !cfg.same_sources(*g, bi)) {
        sink(Ev::Log(format!("{}: own sources ({} files)", cfg.label(*g), c.files.len())));
    }

    struct Out {
        exe: PathBuf,
        data: RunData,
        secs: f64,
    }
    let outer = cx.jobs.min(n).max(1);
    let inner = (cx.jobs / outer).max(1);
    let slots: Vec<Mutex<Option<Result<Out>>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    std::thread::scope(|s| {
        for _ in 0..outer {
            s.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                if i >= n {
                    break;
                }
                let label = cfg.label(i);
                let dir = work.join("build").join(slug(&label));
                sink(Ev::Status(label.clone(), "building".into()));
                let r = (|| -> Result<Out> {
                    let exe = groups[of[i]].1.exe(i, &dir, inner)?;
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
        Err(e) => {
            // failed builds still show their error
            for (i, o) in outs.iter().enumerate() {
                if let Err(x) = o {
                    sink(Ev::Result(BuildResult { label: cfg.label(i), verdict: Verdict::Failed, diff: None, error: Some(format!("{x:#}")), seconds: 0.0 }));
                }
            }
            bail!("baseline {} failed: {e:#}", cfg.label(bi))
        }
    };
    let others: Vec<RunData> = cfg
        .noise
        .builds
        .iter()
        .filter_map(|nb| cfg.index_of(nb))
        .filter_map(|j| outs[j].as_ref().ok().map(|o| o.data.clone()))
        .collect();
    let bdir = work.join("build").join(slug(&cfg.label(bi)));
    let r = reference(cfg, &base.exe, &bdir, base.data.clone(), others, sink);
    let noise_max = r.floor.iter().cloned().fold(0.0, f64::max);
    sink(Ev::Noise(noise_max));
    sink(Ev::Status(cfg.label(bi), "done".into()));

    let mut results = Results {
        project: cfg.name(),
        baseline: cfg.label(bi),
        tol: Some(Tol::from_cfg(&cfg.compare)),
        noise_runs: cfg.noise.runs,
        noise_max,
        noise_warn: r.warn.clone(),
        builds: vec![],
        locates: load_results(cfg).map(|r| r.locates).unwrap_or_default(),
    };
    for (i, o) in outs.iter().enumerate() {
        let label = cfg.label(i);
        let br = match o {
            Err(e) => BuildResult { label, verdict: Verdict::Failed, diff: None, error: Some(format!("{e:#}")), seconds: 0.0 },
            Ok(o) if i == bi => BuildResult { label, verdict: Verdict::Baseline, diff: None, error: None, seconds: o.secs },
            Ok(o) => {
                let d = judge(cfg, &r, &o.data);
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

/// First flag that changes the ABI or object format and differs between two flag sets.
fn abi_mismatch(a: &[String], b: &[String]) -> Option<String> {
    const P: &[&str] = &[
        "-fdefault-real-", "-fdefault-double-", "-fdefault-integer-", "-r8", "-r16", "-i8", "-i2",
        "-real-size", "-integer-size", "-double-size", "-flto", "-ipo", "-fwhole-program",
        "-fno-underscoring", "-fsecond-underscore", "-names", "-m32", "-m64", "-mcmodel",
        "-fcoarray", "-coarray", "-fpack-derived", "-Mlarge_arrays", "-fsanitize",
    ];
    let abi = |f: &[String]| -> Vec<String> {
        let mut v: Vec<String> = f.iter().filter(|x| P.iter().any(|p| x.starts_with(p))).cloned().collect();
        v.sort();
        v
    };
    let (x, y) = (abi(a), abi(b));
    x.iter().find(|f| !y.contains(f)).or_else(|| y.iter().find(|f| !x.contains(f))).cloned()
}

/// Delta debugging: minimal subset for which `test` holds (test(all) must hold).
fn ddmin(items: Vec<usize>, test: &mut dyn FnMut(&[usize]) -> Result<bool>) -> Result<Vec<usize>> {
    let mut c = items;
    let mut n = 2usize;
    while c.len() >= 2 {
        let size = c.len().div_ceil(n);
        let parts: Vec<Vec<usize>> = c.chunks(size).map(|p| p.to_vec()).collect();
        let mut reduced = false;
        for p in &parts {
            if test(p)? {
                c = p.clone();
                n = 2;
                reduced = true;
                break;
            }
        }
        if !reduced && parts.len() > 2 {
            for p in &parts {
                let comp: Vec<usize> = c.iter().copied().filter(|x| !p.contains(x)).collect();
                if test(&comp)? {
                    c = comp;
                    n = (n - 1).max(2);
                    reduced = true;
                    break;
                }
            }
        }
        if !reduced {
            if n >= c.len() {
                break;
            }
            n = (n * 2).min(c.len());
        }
    }
    Ok(c)
}

struct Traced {
    exe: PathBuf,
    units: Vec<UnitInfo>,
    /// hash of the instrumented sources
    hash: u64,
    /// loop probes inserted
    probes: usize,
}

/// FNV-1a: stable across platforms and toolchains.
fn fnv(h: u64, b: &[u8]) -> u64 {
    b.iter().fold(h, |h, &c| (h ^ c as u64).wrapping_mul(0x100000001b3))
}

#[allow(clippy::too_many_arguments)]
fn traced_exe(
    cx: &Cx,
    b: &Build,
    instrument: &[bool],
    file_flags: &[Vec<String>],
    lflags: &[String],
    dir: &Path,
    probe: Option<&str>,
) -> Result<Traced> {
    let cfg = cx.cfg;
    let filt = |name: &str| cfg.locate.units.is_empty() || cfg.locate.units.iter().any(|p| wild(p, name));
    let globals = &cx.globals(b, file_flags)?;
    let mut units = Vec::new();
    let mut srcs = Vec::new();
    let mut first = true;
    let mut hash = 0xcbf29ce484222325u64;
    let mut probes = 0;
    // LFortran: NEWUNIT outside the main program's file fails to link
    let lfortran = {
        let c = cfg.compiler_cmd(&b.compiler);
        family(&c, &build::compiler_version(&c)) == "lfortran"
    };
    if lfortran && cfg!(windows) {
        bail!("LFortran on Windows writes stream files in text mode, which corrupts traces: run locate/record on Linux or macOS");
    }
    for (i, p) in cx.files.iter().enumerate() {
        let mut text = None;
        if instrument[i] {
            let src = cx.source(b, &file_flags[i], p)?;
            let opts = Opts { assumed_size: cfg.locate.assumed_size, runtime: first, probe: probe.map(String::from), newunit: !lfortran };
            first = false;
            let dirp = p.parent().unwrap_or(Path::new("."));
            let r = fortran::instrument(&src, fortran::form_of(p, cx.width), &rel(cfg, p), dirp, &cx.incs, globals, &filt, &opts)?;
            units.extend(r.units);
            hash = fnv(fnv(hash, rel(cfg, p).as_bytes()), r.text.as_bytes());
            probes += r.probes;
            text = Some(Arc::new(r.text));
        }
        srcs.push(Src { path: p.clone(), text, flags: traced_flags(&file_flags[i], lfortran) });
    }
    if first {
        bail!("nothing to instrument");
    }
    let exe = if cx.external() {
        let repl: Vec<(String, String)> = srcs
            .iter()
            .filter_map(|s| s.text.as_ref().map(|t| (rel(cfg, &s.path), t.to_string())))
            .collect();
        build::external_build(cfg, b, &traced_flags(&b.flags, lfortran), dir, &repl)?
    } else {
        cx.link_exe(b, srcs, &strip_std(lflags), dir, cx.jobs)?
    };
    Ok(Traced { exe, units, hash, probes })
}

fn trace_run(cfg: &Config, exe: &Path, dir: &Path, env: &BTreeMap<String, String>, from: u64, lim: u64, dlim: i64) -> Result<(RunData, PathBuf)> {
    let run_dir = dir.join("run");
    let tr = run_dir.join("zure.trace");
    let mut env = env.clone();
    env.insert("ZURE_TRACE".into(), tr.to_string_lossy().into_owned());
    env.insert("ZURE_TRACE_FROM".into(), from.to_string());
    env.insert("ZURE_TRACE_LIMIT".into(), lim.to_string());
    env.insert("ZURE_TRACE_DLIMIT".into(), dlim.to_string());
    let data = build::run(cfg, exe, &run_dir, &env)?;
    Ok((data, tr))
}

const NEVER: u64 = 9_000_000_000_000_000_000;

/// Digest pass, then full values from the first mismatch.
fn trace_pair(
    cx: &Cx,
    base: (&Path, &Build),
    tgt: (&Path, &Build),
    dir: &Path,
    units: &HashMap<String, UnitInfo>,
    sink: &Sink,
    m: &trace::Match,
) -> Result<(TraceResult, RunData)> {
    let cfg = cx.cfg;
    let lc = &cfg.locate;
    let tol = Tol::from_cfg(&cfg.compare);
    let (from, lim, dlim, first_digest) = if lc.digest {
        sink(Ev::Log("  digest pass".into()));
        let (_, bt) = trace_run(cfg, base.0, &dir.join("base1"), &base.1.env, NEVER, 0, lc.trace_limit as i64)?;
        let (tdata1, tt) = trace_run(cfg, tgt.0, &dir.join("target1"), &tgt.1.env, NEVER, 0, lc.trace_limit as i64)?;
        let sc = trace::digest_scan_m(&bt, &tt, lc.rank, m)?;
        match sc.first {
            Some(k) => {
                sink(Ev::Log(format!("  first digest mismatch at record {k}; full pass")));
                // headers only before k; loose pairing skips records, so each trace has its own number
                (sc.first_raw.unwrap_or((k, k)), lc.window, -1, Some(k))
            }
            // digests skip assumed-size arrays paired with whole arrays: compare values
            None if matches!(m, trace::Match::Loose(l) if l.prefix.is_some()) && sc.divergence.is_none() => {
                sink(Ev::Log("  digests agree; full pass for assumed-size arrays".into()));
                ((1, 1), lc.window, -1, None)
            }
            None => {
                let res = TraceResult { records: sc.records, divergence: sc.divergence, truncated: sc.truncated, ..Default::default() };
                return Ok((res, tdata1));
            }
        }
    } else {
        ((1, 1), lc.trace_limit, 0, None)
    };
    let (_, bt) = trace_run(cfg, base.0, &dir.join("base2"), &base.1.env, from.0, lim, dlim)?;
    let (tdata, tt) = trace_run(cfg, tgt.0, &dir.join("target2"), &tgt.1.env, from.1, lim, dlim)?;
    let mut r = trace::compare_m(&bt, &tt, lc.rank, units, lc.ulp_tol, &tol, m)?;
    r.first_digest = first_digest;
    Ok((r, tdata))
}

/// Compiler family from the command name, else from its version text (wrappers: mpif90, ftn, h5fc).
pub fn family(cmd: &str, version: &str) -> &'static str {
    let stem = Path::new(cmd).file_stem().and_then(|s| s.to_str()).unwrap_or(cmd).to_ascii_lowercase();
    let v = version.lines().next().unwrap_or("").to_ascii_lowercase();
    let of = |t: &str| -> Option<&'static str> {
        if t.contains("lfortran") {
            Some("lfortran")
        } else if t.contains("gfortran") || t.starts_with("gcc") || t.contains("gnu fortran") {
            Some("gfortran")
        } else if t.contains("flang") {
            Some("flang")
        } else if t.contains("ifx") || t.contains("ifort") || t.contains("intel") {
            Some("ifx")
        } else if t.contains("nvfortran") || t.starts_with("pgf") || t.contains("nvidia") {
            Some("nvfortran")
        } else {
            None
        }
    };
    of(&stem).or_else(|| of(&v)).unwrap_or("")
}

/// Flags that commonly restore reproducibility, per compiler family.
fn fix_candidates(cmd: &str, version: &str, tflags: &[String]) -> Vec<String> {
    let fast = tflags.iter().any(|f| f.contains("fast-math") || f == "-Ofast" || f == "--fast");
    let v: Vec<&str> = match family(cmd, version) {
        "gfortran" => {
            let mut v = vec!["-ffp-contract=off", "-fno-tree-vectorize"];
            if fast {
                v.extend(["-fno-associative-math", "-fno-reciprocal-math", "-fno-fast-math"]);
            }
            v
        }
        "flang" => {
            let mut v = vec!["-ffp-contract=off"];
            if fast {
                v.push("-fno-fast-math");
            }
            v
        }
        "ifx" => vec!["-fp-model=precise", "-no-fma", "-no-vec"],
        "nvfortran" => vec!["-Mnofma", "-Kieee", "-Mnovect"],
        "lfortran" if fast => vec!["--no-fast-math"],
        _ => vec![],
    };
    v.into_iter().filter(|c| !tflags.iter().any(|f| f == c)).map(String::from).collect()
}

/// Stage 3: probe builds of the culprit unit, full traces of the culprit call, first loop
/// checkpoint where a differing value is produced. Inner Err: note for the report.
#[allow(clippy::too_many_arguments)]
fn loop_stage(
    cx: &Cx,
    (bb, tb): (&Build, &Build),
    instr: &[bool],
    (culprit, mixed, link_target): (&[bool], bool, bool),
    d: &Path,
    h: &Hit,
    significant: bool,
    sink: &Sink,
) -> Result<std::result::Result<(Hit, RunData), String>> {
    let cfg = cx.cfg;
    let lc = &cfg.locate;
    let n = cx.files.len();
    let bflags: Vec<Vec<String>> = vec![bb.flags.clone(); n];
    let base = traced_exe(cx, bb, instr, &bflags, &bb.flags, &d.join("bexe"), Some(&h.unit))?;
    if base.probes == 0 {
        return Ok(Err(format!("{} has no top-level loops to probe (outside BLOCK/ASSOCIATE/parallel regions)", h.unit)));
    }
    let (tflags, lf): (Vec<Vec<String>>, &[String]) = if mixed {
        let f = (0..n).map(|i| if culprit[i] { tb.flags.clone() } else { bb.flags.clone() }).collect();
        (f, if link_target { &tb.flags } else { &bb.flags })
    } else {
        (vec![tb.flags.clone(); n], &tb.flags)
    };
    let tgt = traced_exe(cx, tb, instr, &tflags, lf, &d.join("texe"), Some(&h.unit))?;
    let units: HashMap<String, UnitInfo> = base.units.iter().map(|u| (u.name.clone(), u.clone())).collect();
    // event headers only: record number of the call
    let (_, hdr) = trace_run(cfg, &base.exe, &d.join("base1"), &bb.env, NEVER, 0, -1)?;
    let Some(k) = trace::find_call(&hdr, lc.rank, &h.unit, h.call)? else {
        return Ok(Err(format!("call #{} of {} not found in the probe build", h.call, h.unit)));
    };
    sink(Ev::Log(format!("  call #{} of {} at record {k}", h.call, h.unit)));
    let (_, bt) = trace_run(cfg, &base.exe, &d.join("base2"), &bb.env, k, lc.window, -1)?;
    let (tdata, tt) = trace_run(cfg, &tgt.exe, &d.join("target2"), &tb.env, k, lc.window, -1)?;
    let tol = Tol::from_cfg(&cfg.compare);
    Ok(trace::loop_delta(&bt, &tt, lc.rank, &h.unit, h.call, &units, lc.ulp_tol, &tol, significant)?.map(|x| (x, tdata)))
}

/// Locate against a build of other sources (a rewrite): no file search, loop search or fix
/// flags; the trace compares the routines both have, variables matched by name.
fn locate_rewrite(cfg: &Config, cx: &Cx, cxt: &Cx, (bb, tb): (&Build, &Build), ldir: &Path, rep: &mut LocateReport, sink: &Sink) -> Result<()> {
    let log = |s: String| sink(Ev::Log(s));
    rep.files_note = Some("different sources: file search skipped".into());
    log("stage 2: subroutine trace (different sources: routines in both, variables by name)".into());
    let d = ldir.join("trace");
    let (nb, nt) = (cx.files.len(), cxt.files.len());
    let base = traced_exe(cx, bb, &vec![true; nb], &vec![bb.flags.clone(); nb], &bb.flags, &d.join("bexe"), None)?;
    let tgt = traced_exe(cxt, tb, &vec![true; nt], &vec![tb.flags.clone(); nt], &tb.flags, &d.join("texe"), None)?;
    let mut m = cfg.migration.loose(HashSet::new(), cfg.locate.assumed_size);
    let ua: HashSet<String> = base.units.iter().map(|u| u.name.clone()).collect();
    m.common = tgt.units.iter().filter_map(|u| m.unit(&u.name)).filter(|u| ua.contains(*u)).map(String::from).collect();
    let common = &m.common;
    log(format!("instrumented {} and {} units, {} in both", base.units.len(), tgt.units.len(), common.len()));
    if common.is_empty() {
        rep.trace_note = Some("no subroutine or function with the same name in both sources".into());
        return Ok(());
    }
    let units: HashMap<String, UnitInfo> = base.units.iter().map(|u| (u.name.clone(), u.clone())).collect();
    let (tr, _) = trace_pair(cx, (&base.exe, bb), (&tgt.exe, tb), &d, &units, sink, &trace::Match::Loose(m.clone()))?;
    let agree = tr.first_diff.is_none() && tr.first_significant.is_none() && tr.divergence.is_none();
    if agree && rep.verdict != Verdict::Identical && !tr.truncated {
        rep.trace_note = Some("the routines in both agree: the difference comes from routines in only one of them or the main program".into());
    }
    rep.trace = Some(tr);
    Ok(())
}

pub fn locate(cfg: &Config, target: &str, sink: &Sink) -> Result<LocateReport> {
    let bi = cfg.baseline();
    let ti = cfg.index_of(target).ok_or_else(|| anyhow!("unknown build: {target}"))?;
    if ti == bi {
        bail!("{target} is the baseline");
    }
    let cx = Cx::new(cfg, bi)?;
    // the target compiles other sources (a rewrite)
    let cxt = if cfg.same_sources(bi, ti) { None } else { Some(Cx::new(cfg, ti)?) };
    let (bl, tl) = (cfg.label(bi), cfg.label(ti));
    let (bb, tb) = (&cfg.builds[bi], &cfg.builds[ti]);
    let ldir = cfg.work_dir().join("locate").join(slug(&tl));
    let log = |s: String| sink(Ev::Log(s));
    let n = cx.files.len();

    log(format!("locate: {tl} vs baseline {bl}"));
    let bdir = ldir.join("base");
    let base_exe = cx.exe(bi, &bdir, cx.jobs)?;
    let first = build::run(cfg, &base_exe, &bdir.join("run0"), &bb.env)?;
    let mut others = Vec::new();
    for nb in &cfg.noise.builds {
        if let Some(j) = cfg.index_of(nb) {
            let d = ldir.join(format!("noise_{}", slug(nb)));
            let own;
            let c = if cfg.same_sources(j, bi) {
                &cx
            } else {
                own = Cx::new(cfg, j)?;
                &own
            };
            let r = c.exe(j, &d, cx.jobs).and_then(|e| build::run(cfg, &e, &d.join("run0"), &cfg.builds[j].env));
            match r {
                Ok(x) => others.push(x),
                Err(e) => log(format!("noise build {nb} failed: {e:#}")),
            }
        }
    }
    let reference = reference(cfg, &base_exe, &bdir, first, others, sink);
    let is_zure = |d: &RunData| judge(cfg, &reference, d).verdict() == Verdict::Zure;
    let tdir = ldir.join("target");
    let tgt_exe = cxt.as_ref().unwrap_or(&cx).exe(ti, &tdir, cx.jobs)?;
    let tgt = build::run(cfg, &tgt_exe, &tdir.join("run0"), &tb.env)?;
    let verdict = judge(cfg, &reference, &tgt).verdict();
    let mut rep = LocateReport {
        target: tl.clone(),
        baseline: bl.clone(),
        verdict,
        files: vec![],
        files_note: None,
        trace: None,
        trace_note: None,
        loop_hit: None,
        loop_note: None,
        fixes: vec![],
        fix_note: None,
        hints: vec![],
    };
    if verdict != Verdict::Zure {
        log(format!("{tl}: {} — tracing anyway for first difference", verdict.text()));
    }
    if let Some(cxt) = &cxt {
        locate_rewrite(cfg, &cx, cxt, (bb, tb), &ldir, &mut rep, sink)?;
        rep.hints = crate::report::hints(cfg, bi, ti, &rep);
        let mut res = load_results(cfg).unwrap_or_default();
        res.locates.insert(tl.clone(), rep.clone());
        save_results(cfg, &res)?;
        return Ok(rep);
    }

    // ---- stage 1: file search (same compiler, direct build)
    let same = cfg.compiler_cmd(&bb.compiler) == cfg.compiler_cmd(&tb.compiler);
    let mut link_target = false;
    if cx.external() {
        rep.files_note = Some("external build system: file search skipped".into());
    } else if !same {
        rep.files_note = Some("different compilers: objects cannot be mixed, file search skipped".into());
    } else if cfg.locate.skip_files {
        rep.files_note = Some("skipped (locate.skip_files)".into());
    } else if let Some(f) = abi_mismatch(&bb.flags, &tb.flags) {
        rep.files_note = Some(format!("{f} differs between builds: objects cannot be mixed, file search skipped"));
    } else if verdict == Verdict::Zure && n > 1 {
        log("stage 1: file search (ddmin)".into());
        let tc = cx.tc(bb);
        let mk = |flags: &Vec<String>| -> Vec<Src> {
            cx.files.iter().map(|p| Src { path: p.clone(), text: None, flags: flags.clone() }).collect()
        };
        let oa = compile_all(&tc, &mk(&bb.flags), &cx.deps, &cx.cache(), &cx.incs, cx.jobs)?;
        let ob = compile_all(&tc, &mk(&tb.flags), &cx.deps, &cx.cache(), &cx.incs, cx.jobs)?;
        let mut memo: HashMap<(Vec<usize>, bool), bool> = HashMap::new();
        let mut k = 0;
        let mut test = |set: &[usize], lt: bool| -> Result<bool> {
            let mut key = set.to_vec();
            key.sort();
            if let Some(&v) = memo.get(&(key.clone(), lt)) {
                return Ok(v);
            }
            k += 1;
            let objs: Vec<PathBuf> =
                (0..n).map(|i| if set.contains(&i) { ob[i].clone() } else { oa[i].clone() }).collect();
            let d = ldir.join("mix").join(k.to_string());
            let exe = d.join(exe_name());
            // a mix that fails to link or run counts as "not reproduced"
            let r = link(&tc.cmd, if lt { &tb.flags } else { &bb.flags }, &objs, &cfg.project.link_flags, &exe)
                .and_then(|_| build::run(cfg, &exe, &d.join("run"), &tb.env));
            let names: Vec<String> = key.iter().map(|&i| rel(cfg, &cx.files[i])).collect();
            let z = match &r {
                Ok(data) => is_zure(data),
                Err(e) => {
                    sink(Ev::Log(format!("  [{}] -> failed: {}", names.join(", "), e.to_string().lines().next().unwrap_or(""))));
                    false
                }
            };
            if r.is_ok() {
                sink(Ev::Log(format!("  [{}] -> {}", names.join(", "), if z { "ZURE" } else { "ok" })));
            }
            memo.insert((key, lt), z);
            Ok(z)
        };
        let all: Vec<usize> = (0..n).collect();
        if !test(&all, false)? {
            if test(&all, true)? {
                link_target = true;
                log("zure needs target link flags (runtime/FP environment, OpenMP)".into());
            } else {
                rep.files_note = Some("zure not reproducible with mixed objects (or they fail to link/run)".into());
            }
        }
        if rep.files_note.is_none() {
            let lt = link_target;
            let found = if test(&[], lt)? { vec![] } else { ddmin(all, &mut |s| test(s, lt))? };
            rep.files = found.iter().map(|&i| rel(cfg, &cx.files[i])).collect();
            if found.len() > 1 {
                rep.files_note = Some("zure requires these files together".into());
            }
            if found.is_empty() && link_target {
                rep.files_note = Some("caused by link-time flags only (e.g. FTZ/DAZ runtime)".into());
            }
        }
    }

    // ---- stage 2: subroutine trace
    log("stage 2: subroutine trace".into());
    let culprit: Vec<bool> = cx.files.iter().map(|s| rep.files.contains(&rel(cfg, s))).collect();
    let mixed = same && !cx.external() && !rep.files.is_empty();
    // None: nothing could be instrumented (why)
    let run_stage = |instr: &[bool], tag: &str, mixed: bool| -> Result<std::result::Result<(TraceResult, RunData, usize), String>> {
        let d = ldir.join(tag);
        let bflags: Vec<Vec<String>> = vec![bb.flags.clone(); n];
        let base = traced_exe(&cx, bb, instr, &bflags, &bb.flags, &d.join("bexe"), None)?;
        let (tflags, lf) = if mixed {
            let f = (0..n).map(|i| if culprit[i] { tb.flags.clone() } else { bb.flags.clone() }).collect();
            (f, if link_target { &tb.flags } else { &bb.flags })
        } else {
            (vec![tb.flags.clone(); n], &tb.flags)
        };
        let tgt = traced_exe(&cx, tb, instr, &tflags, lf, &d.join("texe"), None)?;
        let units: HashMap<String, UnitInfo> = base.units.iter().map(|u| (u.name.clone(), u.clone())).collect();
        let nu = units.len();
        if nu == 0 {
            let which: Vec<String> = (0..n).filter(|&i| instr[i]).map(|i| rel(cfg, &cx.files[i])).collect();
            return Ok(Err(format!(
                "no subroutine or function instrumented in {}: only non-PURE procedures are traced, not the main program",
                which.join(", ")
            )));
        }
        let (tr, tdata) = trace_pair(&cx, (&base.exe, bb), (&tgt.exe, tb), &d, &units, sink, &trace::Match::Strict)?;
        Ok(Ok((tr, tdata, nu)))
    };
    let instr: Vec<bool> = (0..n).map(|i| rep.files.is_empty() || culprit[i]).collect();
    let mut tr = TraceResult::default();
    let mut boundary = false;
    let mut first_try = run_stage(&instr, "trace", mixed)?;
    let all = first_try.is_err() && instr.iter().any(|x| !x);
    if all {
        // e.g. procedures of another file inlined into the culprit (LFortran keeps module bodies in .mod)
        log("nothing to trace in the culprit files; tracing all files with the target's flags".into());
        first_try = run_stage(&vec![true; n], "trace_all", false)?;
    }
    let traced = match first_try {
        Err(why) => {
            log(why.clone());
            rep.trace_note = Some(why);
            false
        }
        Ok((t, tdata, nu)) => {
            tr = t;
            log(format!("instrumented {nu} units"));
            if verdict == Verdict::Zure && !is_zure(&tdata) {
                let others: Vec<bool> = culprit.iter().map(|c| !c).collect();
                if mixed && !all && others.iter().any(|&x| x) {
                    log("zure vanished under instrumentation; retrying with culprit files untouched".into());
                    match run_stage(&others, "trace_boundary", mixed)? {
                        Ok((tr2, tdata2, _)) if is_zure(&tdata2) => {
                            tr = tr2;
                            boundary = true;
                            rep.trace_note = Some(format!(
                                "instrumentation hid the zure; {} left uninstrumented, difference shown at the calls into it",
                                rep.files.join(", ")
                            ));
                        }
                        _ => rep.trace_note = Some("instrumentation changed optimization; zure did not reproduce in traced builds".into()),
                    }
                } else {
                    rep.trace_note = Some("instrumentation changed optimization; zure did not reproduce in traced build".into());
                }
            }
            if tr.first_diff.is_none() && tr.divergence.is_none() && rep.trace_note.is_none() {
                rep.trace_note =
                    Some("traces identical: zure originates outside traced units (main program, untraced or pure procedures)".into());
            }
            true
        }
    };
    if all && traced {
        let why = format!("no procedure to trace in {}: traced all files (procedures of other files may be inlined there)", rep.files.join(", "));
        rep.trace_note = Some(match rep.trace_note.take() {
            Some(t) => format!("{why}; {t}"),
            None => why,
        });
    }

    // ---- stage 3: loops inside the culprit routine
    let inside = |h: &Option<Hit>| h.as_ref().filter(|h| h.at == "exit" && h.where_.starts_with("inside")).cloned();
    let (pick_first, target_hit) = match (inside(&tr.first_diff), inside(&tr.first_significant)) {
        (Some(h), _) => (true, Some(h)),
        (None, Some(h)) => (false, Some(h)),
        _ => (false, None),
    };
    if let (Some(h), true, false) = (&target_hit, cfg.locate.loops, boundary) {
        log(format!("stage 3: loops in {}", h.unit));
        match loop_stage(&cx, (bb, tb), &instr, (&culprit, mixed, link_target), &ldir.join("loops"), h, !pick_first, sink) {
            Ok(Err(note)) => rep.loop_note = Some(note),
            Ok(Ok((x, d3))) => {
                if verdict == Verdict::Zure && !is_zure(&d3) {
                    rep.loop_note = Some("loop probes changed optimization; zure did not reproduce".into());
                } else if x.at == "exit" {
                    rep.loop_note = Some(format!(
                        "no top-level loop of {} changes a differing value: the difference arises outside them (or in loops inside BLOCK/ASSOCIATE/parallel regions)",
                        h.unit
                    ));
                } else {
                    rep.loop_hit = Some(x);
                }
            }
            Err(e) => rep.loop_note = Some(format!("loop probes failed: {}", e.to_string().lines().next().unwrap_or(""))),
        }
    }
    rep.trace = traced.then_some(tr);

    // ---- fix: flags that remove the zure when added to the culprit files
    if verdict == Verdict::Zure && cfg.locate.fix {
        let files: Vec<String> = if !rep.files.is_empty() {
            rep.files.clone()
        } else {
            target_hit.iter().chain(rep.trace.as_ref().and_then(|t| t.first_diff.clone()).iter()).map(|h| h.file.clone()).filter(|f| !f.is_empty()).take(1).collect()
        };
        let cands = if cfg.locate.fix_flags.is_empty() { {
            let c = cfg.compiler_cmd(&tb.compiler);
            fix_candidates(&c, &build::compiler_version(&c), &tb.flags)
        } } else { cfg.locate.fix_flags.clone() };
        if cands.is_empty() {
            rep.fix_note = Some("no fix flags known for this compiler (set locate.fix_flags)".into());
        } else {
            let mut k = 0;
            let mut memo: HashMap<(Vec<String>, bool), Verdict> = HashMap::new();
            // extra flags on the culprit files, or on every file and the link (`whole`)
            let mut try_fix = |extra: &[String], whole: bool| -> Result<Verdict> {
                let mut key = extra.to_vec();
                key.sort();
                if let Some(v) = memo.get(&(key.clone(), whole)) {
                    return Ok(*v);
                }
                k += 1;
                let d = ldir.join("fix").join(k.to_string());
                let mut fl = tb.flags.clone();
                fl.extend(extra.iter().cloned());
                let exe = if cx.external() {
                    build::external_build(cfg, tb, &fl, &d, &[])?
                } else {
                    let srcs = cx
                        .files
                        .iter()
                        .map(|p| Src { path: p.clone(), text: None, flags: if whole || files.contains(&rel(cfg, p)) { fl.clone() } else { tb.flags.clone() } })
                        .collect();
                    cx.link_exe(tb, srcs, if whole { &fl } else { &tb.flags }, &d, cx.jobs)?
                };
                let data = build::run(cfg, &exe, &d.join("run"), &tb.env)?;
                let v = judge(cfg, &reference, &data).verdict();
                memo.insert((key, whole), v);
                Ok(v)
            };
            let ok = |v: &Verdict| *v != Verdict::Zure && *v != Verdict::Failed;
            // culprit files first; the whole build when they alone do not help (several
            // files drift together, or the caller of the traced routine is the cause)
            let scopes: &[bool] = if cx.external() || files.is_empty() {
                &[true]
            } else if files.len() >= n {
                &[false]
            } else {
                &[false, true]
            };
            for &whole in scopes {
                let on: Vec<String> = if whole { vec![] } else { files.clone() };
                log(format!("fix: trying {} on {}", cands.join(", "), if whole { "the whole build".to_string() } else { files.join(", ") }));
                for c in &cands {
                    let extra = vec![c.clone()];
                    match try_fix(&extra, whole) {
                        Ok(v) => {
                            log(format!("  {c} -> {}", v.text()));
                            if ok(&v) {
                                rep.fixes.push(Fix { flags: extra, files: on.clone(), verdict: v });
                            }
                        }
                        Err(e) => log(format!("  {c} -> failed: {}", e.to_string().lines().next().unwrap_or(""))),
                    }
                }
                if rep.fixes.is_empty() && cands.len() > 1 {
                    match try_fix(&cands, whole) {
                        Err(e) => log(format!("  all together -> failed: {}", e.to_string().lines().next().unwrap_or(""))),
                        Ok(v) => {
                            log(format!("  all together -> {}", v.text()));
                            if ok(&v) {
                                // smallest combination that still works
                                let mut best = (cands.clone(), v);
                                ddmin((0..cands.len()).collect(), &mut |set| {
                                    let fl: Vec<String> = set.iter().map(|&i| cands[i].clone()).collect();
                                    let r = try_fix(&fl, whole).map(|v| {
                                        log(format!("  {} -> {}", fl.join(" "), v.text()));
                                        if ok(&v) && fl.len() < best.0.len() {
                                            best = (fl.clone(), v);
                                        }
                                        ok(&v)
                                    });
                                    Ok(r.unwrap_or(false))
                                })?;
                                rep.fixes.push(Fix { flags: best.0, files: on.clone(), verdict: best.1 });
                            }
                        }
                    }
                }
                if !rep.fixes.is_empty() {
                    break;
                }
            }
            if rep.fixes.is_empty() {
                let to = match scopes {
                    [false, true] => "on the culprit files or the whole build",
                    [true] => "on the whole build",
                    _ => "on the culprit files",
                };
                rep.fix_note = Some(format!("none of {} removed the zure {to}", cands.join(", ")));
            }
        }
    }
    rep.hints = crate::report::hints(cfg, bi, ti, &rep);

    let mut res = load_results(cfg).unwrap_or_default();
    res.locates.insert(tl.clone(), rep.clone());
    save_results(cfg, &res)?;
    Ok(rep)
}

/// What `zure record` stored: enough to compare two records made on different machines.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Manifest {
    pub zure: String,
    pub build: String,
    pub compiler: String,
    pub compiler_version: String,
    pub flags: Vec<String>,
    pub host: String,
    /// FNV-1a of the instrumented sources
    pub source_hash: String,
    /// None: digest trace; Some(k): full values from record k
    pub from: Option<u64>,
    pub units: Vec<UnitInfo>,
}

/// Build `build` instrumented, run it and store outputs + trace in a portable directory.
pub fn record(cfg: &Config, build: &str, out: Option<&Path>, from: Option<u64>, sink: &Sink) -> Result<PathBuf> {
    let i = cfg.index_of(build).ok_or_else(|| anyhow!("unknown build: {build}"))?;
    let cx = Cx::new(cfg, i)?;
    let b = &cfg.builds[i];
    let label = cfg.label(i);
    let dir = out.map(Path::to_path_buf).unwrap_or_else(|| cfg.work_dir().join("record").join(slug(&label)));
    // the program runs inside the record directory
    let dir = if dir.is_absolute() { dir } else { std::env::current_dir()?.join(dir) };
    let n = cx.files.len();
    sink(Ev::Log(format!("record: {label} -> {}", dir.display())));
    let t = traced_exe(&cx, b, &vec![true; n], &vec![b.flags.clone(); n], &b.flags, &dir.join("build"), None)?;
    let lc = &cfg.locate;
    let (f, lim, dlim) = match from {
        Some(k) => (k, lc.window, -1),
        None => (NEVER, 0, lc.trace_limit as i64),
    };
    sink(Ev::Log(match from {
        Some(k) => format!("running: full values from record {k}"),
        None => "running: digest trace".into(),
    }));
    trace_run(cfg, &t.exe, &dir, &b.env, f, lim, dlim)?;
    let host = hostname();
    let m = Manifest {
        zure: env!("CARGO_PKG_VERSION").into(),
        build: label,
        compiler: cfg.compiler_cmd(&b.compiler),
        compiler_version: build::compiler_version(&cfg.compiler_cmd(&b.compiler)),
        flags: b.flags.clone(),
        host,
        source_hash: format!("{:016x}", t.hash),
        from,
        units: t.units,
    };
    std::fs::write(dir.join("manifest.json"), serde_json::to_string_pretty(&m)?)?;
    Ok(dir)
}

fn hostname() -> String {
    let v = std::env::var("HOSTNAME")
        .or_else(|_| std::env::var("COMPUTERNAME"))
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .or_else(|| std::process::Command::new("hostname").output().ok().map(|o| String::from_utf8_lossy(&o.stdout).into_owned()))
        .unwrap_or_default();
    v.trim().to_string()
}

fn manifest(dir: &Path) -> Result<Manifest> {
    let p = dir.join("manifest.json");
    let t = std::fs::read_to_string(&p).map_err(|e| anyhow!("{}: {e} (not a zure record?)", p.display()))?;
    Ok(serde_json::from_str(&t)?)
}

/// Compare two records (outputs and traces). Returns the text and whether they drift.
/// `loose`: the records come from different sources (e.g. a FORTRAN 77 code and its
/// rewrite): only units recorded in both are compared, variables matched by name.
/// Returns the text, whether the outputs drift, and the same as JSON.
pub fn diff_records(cfg: &Config, a: &Path, b: &Path, loose: bool) -> Result<(String, bool, serde_json::Value)> {
    use serde_json::json;
    use std::fmt::Write as _;
    let (ma, mb) = (manifest(a)?, manifest(b)?);
    let mut s = String::new();
    let side = |m: &Manifest| json!({ "build": m.build, "compiler": m.compiler_version.lines().next().unwrap_or(&m.compiler), "host": m.host, "from": m.from });
    let mut j = json!({ "a": side(&ma), "b": side(&mb), "loose": loose });
    for (k, m) in [("A (reference)", &ma), ("B", &mb)] {
        let host = if m.host.is_empty() { String::new() } else { format!(" on {}", m.host) };
        let _ = writeln!(s, "{k}: {} ({}){host}", m.build, m.compiler_version.lines().next().unwrap_or(&m.compiler));
    }
    if ma.zure != mb.zure {
        let _ = writeln!(s, "warning: recorded with zure {} and {}", ma.zure, mb.zure);
    }
    let m = if loose {
        let mut lm = cfg.migration.loose(HashSet::new(), cfg.locate.assumed_size);
        let ua: HashSet<&str> = ma.units.iter().map(|u| u.name.as_str()).collect();
        // B's units by A's names
        let ub: HashSet<&str> = mb.units.iter().filter_map(|u| lm.unit(&u.name)).collect();
        let only = |x: &HashSet<&str>, y: &HashSet<&str>, rn: bool| {
            let mut v: Vec<String> = x.difference(y).map(|u| if rn { cfg.migration.new_unit(u).unwrap_or(u.to_string()) } else { u.to_string() }).collect();
            v.sort();
            v.join(", ")
        };
        let common: HashSet<String> = ua.intersection(&ub).map(|x| x.to_string()).collect();
        let mut kept: Vec<&str> = mb.units.iter().map(|u| u.name.as_str()).filter(|u| lm.unit(u).is_none()).collect();
        kept.sort();
        let _ = writeln!(s, "loose: {} units in both", common.len());
        for (a, b) in &lm.units {
            if common.contains(b) {
                let _ = writeln!(s, "  {b} (A) = {a} (B)");
            }
        }
        if !kept.is_empty() {
            let _ = writeln!(s, "  in B under a renamed routine's old name (skipped): {}", kept.join(", "));
        }
        for (k, o) in [("A", only(&ua, &ub, false)), ("B", only(&ub, &ua, true))] {
            if !o.is_empty() {
                let _ = writeln!(s, "  only in {k} (skipped): {o}");
            }
            j[format!("only_in_{}", k.to_ascii_lowercase())] = json!(o.split(", ").filter(|x| !x.is_empty()).collect::<Vec<_>>());
        }
        lm.common = common;
        trace::Match::Loose(lm)
    } else {
        if ma.source_hash != mb.source_hash {
            let _ = writeln!(s, "warning: instrumented sources differ (sources or preprocessing); traces may not line up (try --loose)");
        }
        trace::Match::Strict
    };
    if (loose && ma.from.is_some() != mb.from.is_some()) || (!loose && ma.from != mb.from) {
        bail!("records differ in mode (digest / --from): record both the same way");
    }
    let tol = Tol::from_cfg(&cfg.compare);
    let da = build::read_outputs(cfg, &a.join("run"))?;
    let db = build::read_outputs(cfg, &b.join("run"))?;
    let d = diff(&da, &db, &tol, None, cfg.noise.factor);
    let v = d.verdict();
    let _ = writeln!(
        s,
        "outputs: {} (max_rel {}, max_ulp {}, {}/{} values differ)",
        v.text(),
        crate::report::sci(d.max_rel),
        crate::report::ulp(d.max_ulp),
        d.n_differ,
        d.n_values
    );
    j["outputs"] = json!({ "verdict": v, "diff": d });
    let (ta, tb) = (a.join("run").join("zure.trace"), b.join("run").join("zure.trace"));
    let rank = cfg.locate.rank;
    let none = matches!(&m, trace::Match::Loose(l) if l.common.is_empty());
    if none {
        let _ = writeln!(s, "traces not compared: no subroutine or function with the same name in both");
        j["trace_note"] = json!("no subroutine or function with the same name in both");
    }
    match ma.from {
        _ if none => {}
        None => {
            let sc = trace::digest_scan_m(&ta, &tb, rank, &m)?;
            match sc.first {
                Some(k) => {
                    let raw = sc.first_raw;
                    j["first_difference"] = json!({ "record": k, "from_a": raw.map_or(k, |r| r.0), "from_b": raw.map_or(k, |r| r.1) });
                    if let Some(at) = trace::describe(&ta, &tb, rank, k, &m)? {
                        let fd = &mut j["first_difference"];
                        fd["unit"] = json!(at.unit);
                        fd["call"] = json!(at.call);
                        fd["at"] = json!(at.at);
                        fd["variables"] = json!(at.vars);
                        let file = ma.units.iter().find(|u| u.name == at.unit).map(|u| format!("{}, ", u.file)).unwrap_or_default();
                        let _ = writeln!(s, "→ first difference: record {k}: {file}subroutine {} (call #{}, {})", at.unit, at.call, at.at);
                        if !at.vars.is_empty() {
                            let _ = writeln!(s, "  variables: {}", at.vars.join(", "));
                        }
                    }
                    match (&m, raw) {
                        (trace::Match::Loose(_), Some((x, y))) => {
                            let _ = writeln!(s, "for values, record A again with --from {x} and B with --from {y}, and diff those records with --loose");
                        }
                        _ => {
                            let _ = writeln!(s, "for values, record again on both machines with --from {k} and diff those records");
                        }
                    }
                }
                None => {
                    let _ = writeln!(s, "traces identical ({} records)", sc.records);
                    if matches!(&m, trace::Match::Loose(l) if l.prefix.is_some()) {
                        let _ = writeln!(s, "  digests skip assumed-size arrays paired with whole arrays: record both with --from 1 to compare their values");
                    }
                }
            }
            if let Some(d) = &sc.divergence {
                let _ = writeln!(s, "control flow: {d}");
            }
            if sc.truncated {
                let _ = writeln!(s, "(trace truncated at locate.trace_limit)");
            }
            j["divergence"] = json!(sc.divergence);
            j["truncated"] = json!(sc.truncated);
        }
        Some(_) => {
            let units: HashMap<String, UnitInfo> = ma.units.iter().map(|u| (u.name.clone(), u.clone())).collect();
            let r = trace::compare_m(&ta, &tb, rank, &units, cfg.locate.ulp_tol, &tol, &m)?;
            s += &crate::report::trace_text(&r, v != Verdict::Identical);
            if r.full == 0 && r.divergence.is_none() {
                let _ = writeln!(s, "warning: no records compared with values: the --from records of A and B do not overlap");
            }
            j["trace"] = json!(r);
        }
    }
    j["zure"] = json!(v == Verdict::Zure);
    Ok((s, v == Verdict::Zure, j))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fix_family_from_version() {
        let f = |c: &str, v: &str| fix_candidates(c, v, &[]);
        assert_eq!(f("mpif90", "GNU Fortran (GCC) 13.2.0")[0], "-ffp-contract=off");
        assert_eq!(f("/opt/bin/ftn", "ifx (IFX) 2024.1.0")[0], "-fp-model=precise");
        assert_eq!(f("gfortran-13", "")[0], "-ffp-contract=off");
        assert!(f("mpif90", "").is_empty());
        assert_eq!(fix_candidates("lfortran", "", &["--fast".into()]), vec!["--no-fast-math"]);
        assert_eq!(family("mpif90", "LFortran version: 0.69.0"), "lfortran");
    }

    #[test]
    fn ddmin_single_and_pair() {
        let mut calls = 0;
        let r = ddmin((0..16).collect(), &mut |s| {
            calls += 1;
            Ok(s.contains(&11))
        })
        .unwrap();
        assert_eq!(r, vec![11]);
        assert!(calls < 16, "{calls}");
        let r = ddmin((0..8).collect(), &mut |s| Ok(s.contains(&2) && s.contains(&6))).unwrap();
        assert_eq!(r, vec![2, 6]);
    }
}
