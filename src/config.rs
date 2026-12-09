use anyhow::{bail, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FILE: &str = "zure.toml";

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub project: Project,
    #[serde(default)]
    pub compilers: BTreeMap<String, Compiler>,
    #[serde(rename = "build")]
    pub builds: Vec<Build>,
    #[serde(default)]
    pub compare: Compare,
    #[serde(default)]
    pub noise: Noise,
    #[serde(default)]
    pub locate: Locate,
    #[serde(default)]
    pub migration: Migration,
    #[serde(skip)]
    pub root: PathBuf,
}

/// Pairing a code with its rewrite (`diff --loose`, builds with their own sources).
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Migration {
    /// renamed subroutines and functions: original name -> new name
    pub units: BTreeMap<String, String>,
    /// renamed variables: `UNIT:NAME` or `NAME` (original) -> new name
    pub vars: BTreeMap<String, String>,
    /// compare an assumed-size array with the whole array on the elements both record
    pub assumed_size: bool,
}

impl Migration {
    /// Loose pairing: renames from the new names to the original ones, upper case like the trace.
    pub fn loose(&self, common: std::collections::HashSet<String>, assumed: usize) -> crate::trace::Loose {
        let up = |s: &str| s.trim().to_ascii_uppercase();
        let units = self.units.iter().map(|(a, b)| (up(b), up(a))).collect();
        // B's key keeps the unit by its original name, as events are renamed first
        let vars = self
            .vars
            .iter()
            .map(|(a, b)| match a.split_once(':') {
                Some((u, v)) => (format!("{}:{}", up(u), up(b)), up(v)),
                None => (up(b), up(a)),
            })
            .collect();
        let prefix = (self.assumed_size && assumed > 0).then_some(assumed);
        crate::trace::Loose { common, units, vars, prefix }
    }

    /// New name of original unit `u`.
    pub fn new_unit(&self, u: &str) -> Option<String> {
        self.units.iter().find(|(a, _)| a.eq_ignore_ascii_case(u)).map(|(_, b)| b.trim().to_ascii_uppercase())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Project {
    #[serde(default)]
    pub name: Option<String>,
    /// Source globs, relative to the config file.
    pub sources: Vec<String>,
    /// Extra include / module search dirs.
    #[serde(default)]
    pub include: Vec<String>,
    /// External build command (make, cmake, fpm...). `{fc}` and `{flags}` are substituted;
    /// FC / FFLAGS / FCFLAGS (and FPM_FC / FPM_FFLAGS) are also set. Runs in a copy of the project tree.
    #[serde(default)]
    pub build: Option<String>,
    /// Executable produced by `build`, relative to the project root.
    #[serde(default)]
    pub exe: Option<String>,
    /// Paths (relative, glob) not copied into the build tree.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Run command. `{exe}` is replaced by the executable; `< file` redirects stdin.
    #[serde(default = "d_run")]
    pub run: String,
    /// File fed to standard input.
    #[serde(default)]
    pub stdin: Option<String>,
    /// Files copied into the run directory before each run.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Outputs to compare: "stdout", a path, or { path, format, dtype, filter }.
    #[serde(default = "d_outputs")]
    pub outputs: Vec<OutputSpec>,
    #[serde(default)]
    pub link_flags: Vec<String>,
    /// Seconds per run.
    #[serde(default = "d_timeout")]
    pub timeout: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Parallel jobs.
    #[serde(default)]
    pub jobs: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum OutputSpec {
    Name(String),
    Spec(OutSpec),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutSpec {
    pub path: String,
    /// text (default) | raw | unformatted | ncdump | h5dump
    #[serde(default)]
    pub format: Option<String>,
    /// f64 (default) | f32 | i32 | i64, for raw / unformatted
    #[serde(default)]
    pub dtype: Option<String>,
    /// little | big (default: native; unformatted also auto-detects)
    #[serde(default)]
    pub endian: Option<String>,
    /// Command converting the file to text; `{file}` is substituted.
    #[serde(default)]
    pub filter: Option<String>,
}

impl OutputSpec {
    pub fn spec(&self) -> OutSpec {
        match self {
            OutputSpec::Name(n) => OutSpec { path: n.clone(), format: None, dtype: None, endian: None, filter: None },
            OutputSpec::Spec(s) => s.clone(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compiler {
    pub command: String,
    /// Flag that sets the .mod output dir, e.g. "-J" (gfortran) or "-module" (ifx).
    /// Default: compile in the object dir and rely on the cwd.
    #[serde(default)]
    pub mod_flag: Option<String>,
    /// Arguments that print preprocessed source to stdout, e.g. ["-E", "-cpp"].
    #[serde(default)]
    pub preprocess: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Build {
    #[serde(default)]
    pub label: Option<String>,
    pub compiler: String,
    #[serde(default)]
    pub flags: Vec<String>,
    #[serde(default)]
    pub baseline: bool,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Own sources and include directories (default: the project's), e.g. a rewrite
    #[serde(default)]
    pub sources: Option<Vec<String>>,
    #[serde(default)]
    pub include: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Compare {
    pub abs_tol: f64,
    pub rel_tol: f64,
    pub ulp_tol: u64,
    /// Scale abs_tol per output column: abs >= rel_tol * max|column|.
    /// Avoids flagging 0 vs 1e-18 where the column is O(1).
    pub auto_abs: bool,
    /// "f64" or "f32": precision used for ULP distance.
    pub precision: String,
    /// Regexes; matching lines are excluded.
    pub ignore: Vec<String>,
}

impl Default for Compare {
    fn default() -> Self {
        Self {
            abs_tol: 0.0,
            rel_tol: 1e-10,
            ulp_tol: 0,
            auto_abs: true,
            precision: "f64".into(),
            ignore: vec![],
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Noise {
    /// Total baseline runs (>=1). Extra runs measure run-to-run jitter.
    pub runs: usize,
    /// Builds treated as equivalent to the baseline (define the noise floor).
    pub builds: Vec<String>,
    /// A difference is noise if it is within factor * noise floor.
    pub factor: f64,
}

impl Default for Noise {
    fn default() -> Self {
        Self { runs: 2, builds: vec![], factor: 10.0 }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Locate {
    /// ULP distance treated as "first difference" in traces.
    pub ulp_tol: u64,
    /// Max digest records per run.
    pub trace_limit: u64,
    /// Full-value records written after the first digest mismatch.
    pub window: u64,
    /// Digest pass first (small trace), then full values from the first mismatch.
    pub digest: bool,
    /// Elements traced from assumed-size (*) arrays; 0 skips them.
    pub assumed_size: usize,
    /// MPI rank whose trace is compared.
    pub rank: usize,
    /// Only instrument units matching these globs (case-insensitive).
    pub units: Vec<String>,
    /// Skip file search.
    pub skip_files: bool,
    /// Try fix flags on the culprit files.
    pub fix: bool,
    /// Fix flags to try (default: per compiler).
    pub fix_flags: Vec<String>,
    /// Probe loops inside the culprit routine.
    pub loops: bool,
}

impl Default for Locate {
    fn default() -> Self {
        Self {
            ulp_tol: 0,
            trace_limit: 20_000_000,
            window: 200_000,
            digest: true,
            assumed_size: 1,
            rank: 0,
            units: vec![],
            skip_files: false,
            fix: true,
            fix_flags: vec![],
            loops: true,
        }
    }
}

fn d_run() -> String {
    "{exe}".into()
}
fn d_outputs() -> Vec<OutputSpec> {
    vec![OutputSpec::Name("stdout".into())]
}
fn d_timeout() -> u64 {
    600
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {} (run `zure init`)", path.display()))?;
        let mut cfg: Config =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        let root = path.parent().map(Path::to_path_buf).unwrap_or_default();
        cfg.root = if root.as_os_str().is_empty() { PathBuf::from(".") } else { root };
        cfg.root = std::fs::canonicalize(&cfg.root).map(plain).unwrap_or(cfg.root.clone());
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        if self.builds.len() < 2 {
            bail!("at least two [[build]] entries are required");
        }
        if self.builds.iter().filter(|b| b.baseline).count() > 1 {
            bail!("only one build may be baseline = true");
        }
        let mut seen = std::collections::HashSet::new();
        for i in 0..self.builds.len() {
            let l = self.label(i);
            if !seen.insert(l.clone()) {
                bail!("duplicate build label: {l}");
            }
        }
        // names are case-insensitive: two keys or two new names may differ only in case
        let up = |s: &str| s.trim().to_ascii_uppercase();
        let (mut old, mut new) = (std::collections::HashSet::new(), std::collections::HashSet::new());
        for (a, b) in &self.migration.units {
            if a.trim().is_empty() || b.trim().is_empty() || !old.insert(up(a)) || !new.insert(up(b)) {
                bail!("migration.units: {a} = {b}: names must be non-empty, the original and the new names distinct");
            }
        }
        let (mut old, mut new) = (std::collections::HashSet::new(), std::collections::HashSet::new());
        for (a, b) in &self.migration.vars {
            if a.split(':').any(|x| x.trim().is_empty()) || a.matches(':').count() > 1 || b.trim().is_empty() {
                bail!("migration.vars: {a} = {b}: expected \"UNIT:NAME\" or \"NAME\" = \"new name\"");
            }
            // new names are distinct within a routine (or among the global ones)
            let unit = a.split_once(':').map_or(String::new(), |(u, _)| up(u));
            if !old.insert(up(a)) || !new.insert((unit, up(b))) {
                bail!("migration.vars: {a} = {b}: the original and the new names must be distinct");
            }
        }
        for n in &self.noise.builds {
            if self.index_of(n).is_none() {
                bail!("noise.builds: unknown build {n}");
            }
        }
        if self.project.build.is_some() && self.project.exe.is_none() {
            bail!("project.exe is required with project.build");
        }
        if self.project.build.is_some() && self.builds.iter().any(|b| b.sources.is_some() || b.include.is_some()) {
            bail!("build.sources / build.include cannot be used with project.build");
        }
        for o in &self.project.outputs {
            let f = o.spec().format.unwrap_or_default();
            if !["", "text", "raw", "unformatted", "ncdump", "h5dump"].contains(&f.as_str()) {
                bail!("unknown output format: {f}");
            }
        }
        for r in &self.compare.ignore {
            regex::Regex::new(r).with_context(|| format!("bad ignore regex: {r}"))?;
        }
        Ok(())
    }

    pub fn name(&self) -> String {
        self.project.name.clone().unwrap_or_else(|| {
            self.root.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
        })
    }

    pub fn label(&self, i: usize) -> String {
        let b = &self.builds[i];
        b.label.clone().unwrap_or_else(|| {
            let mut s = b.compiler.clone();
            for f in &b.flags {
                s.push(' ');
                s.push_str(f);
            }
            s
        })
    }

    pub fn baseline(&self) -> usize {
        self.builds.iter().position(|b| b.baseline).unwrap_or(0)
    }

    pub fn index_of(&self, label: &str) -> Option<usize> {
        (0..self.builds.len()).find(|&i| self.label(i) == label).or_else(|| {
            // allow unambiguous prefix
            let m: Vec<usize> =
                (0..self.builds.len()).filter(|&i| self.label(i).starts_with(label)).collect();
            if m.len() == 1 { Some(m[0]) } else { None }
        })
    }

    pub fn compiler_cmd(&self, name: &str) -> String {
        self.compilers.get(name).map(|c| c.command.clone()).unwrap_or_else(|| name.to_string())
    }

    pub fn mod_flag(&self, name: &str) -> Option<String> {
        self.compilers.get(name).and_then(|c| c.mod_flag.clone())
    }

    pub fn preprocess_args(&self, name: &str) -> Vec<String> {
        if let Some(p) = self.compilers.get(name).and_then(|c| c.preprocess.clone()) {
            return p;
        }
        let cmd = self.compiler_cmd(name).to_ascii_lowercase();
        let v: &[&str] = if cmd.contains("lfortran") {
            &["-E", "--cpp"]
        } else if cmd.contains("gfortran") {
            &["-E", "-cpp"]
        } else if cmd.contains("ifx") || cmd.contains("ifort") {
            &["-E", "-fpp"]
        } else if cmd.contains("nvfortran") || cmd.contains("pgf") {
            &["-E", "-Mpreprocess"]
        } else {
            &["-E", "-cpp"]
        };
        v.iter().map(|s| s.to_string()).collect()
    }

    pub fn work_dir(&self) -> PathBuf {
        self.root.join(".zure")
    }

    pub fn sources(&self) -> Result<Vec<PathBuf>> {
        self.glob_sources(&self.project.sources)
    }

    /// Sources of build `i`: its own, else the project's.
    pub fn sources_of(&self, i: usize) -> Result<Vec<PathBuf>> {
        match &self.builds[i].sources {
            Some(s) => self.glob_sources(s),
            None => self.sources(),
        }
    }

    pub fn include_dirs_of(&self, i: usize) -> Vec<PathBuf> {
        match &self.builds[i].include {
            Some(v) => v.iter().map(|d| self.root.join(d)).collect(),
            None => self.include_dirs(),
        }
    }

    /// Builds `i` and `j` compile the same sources.
    pub fn same_sources(&self, i: usize, j: usize) -> bool {
        let (a, b) = (&self.builds[i], &self.builds[j]);
        let eq = |x: &Option<Vec<String>>, y: &Option<Vec<String>>, d: &Vec<String>| x.as_ref().unwrap_or(d) == y.as_ref().unwrap_or(d);
        eq(&a.sources, &b.sources, &self.project.sources) && eq(&a.include, &b.include, &self.project.include)
    }

    fn glob_sources(&self, pats: &[String]) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for pat in pats {
            let full = self.root.join(pat);
            let s = full.to_string_lossy().replace('\\', "/");
            let mut hit = false;
            for e in glob::glob(&s).with_context(|| format!("bad glob {pat}"))? {
                let p = e?;
                if p.is_file() && !out.contains(&p) {
                    out.push(p);
                    hit = true;
                }
            }
            if !hit {
                bail!("no source matches {pat}");
            }
        }
        Ok(out)
    }

    pub fn include_dirs(&self) -> Vec<PathBuf> {
        self.project.include.iter().map(|d| self.root.join(d)).collect()
    }

    pub fn ignore_res(&self) -> Vec<regex::Regex> {
        self.compare.ignore.iter().filter_map(|r| regex::Regex::new(r).ok()).collect()
    }
}

/// Drop the Windows verbatim prefix that compilers do not understand.
fn plain(p: PathBuf) -> PathBuf {
    let s = p.to_string_lossy();
    match s.strip_prefix(r"\\?\") {
        Some(r) if !r.starts_with("UNC") => PathBuf::from(r),
        _ => p,
    }
}

pub fn slug(s: &str) -> String {
    let mut o = String::new();
    for c in s.chars() {
        if c.is_ascii_alphanumeric() {
            o.push(c);
        } else if !o.ends_with('_') {
            o.push('_');
        }
    }
    o.trim_matches('_').to_string()
}

pub const TEMPLATE: &str = r#"[project]
name = "NAME"
sources = [SOURCES]
run = "{exe}"
outputs = ["stdout"]
# inputs = ["input.dat"]
# stdin = "input.dat"
# external build system instead of direct compilation:
# build = "make -B FC={fc} FFLAGS='{flags}'"
# exe = "model"

BUILDS
[compare]
rel_tol = 1e-10
# abs_tol = 0.0
# ulp_tol = 0
# ignore = ["elapsed", "^ *time"]

[noise]
runs = 2
# builds = []

[locate]
ulp_tol = 0
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn migration_names() {
        let cfg = |m: &str| -> Result<()> {
            let t = format!("[project]\nsources = []\n[[build]]\ncompiler = \"gfortran\"\n[[build]]\ncompiler = \"flang\"\n[migration]\n{m}");
            toml::from_str::<Config>(&t)?.validate()
        };
        assert!(cfg("units = { A = \"a2\", B = \"b2\" }\nvars = { \"A:X\" = \"x2\", \"B:Y\" = \"x2\", Z = \"z2\" }").is_ok());
        assert!(cfg("units = { A = \"n\", b = \"N\" }").is_err());
        assert!(cfg("units = { A = \"n\", a = \"m\" }").is_err());
        assert!(cfg("vars = { \"A:X\" = \"y\", \"A:Z\" = \"Y\" }").is_err());
        assert!(cfg("vars = { \"A:B:C\" = \"y\" }").is_err());
    }
}
