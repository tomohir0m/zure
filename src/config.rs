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
    #[serde(skip)]
    pub root: PathBuf,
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
    /// Run command. `{exe}` is replaced by the built executable.
    #[serde(default = "d_run")]
    pub run: String,
    /// Files copied into the run directory before each run.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Files to compare. `stdout` means captured standard output.
    #[serde(default = "d_outputs")]
    pub outputs: Vec<String>,
    #[serde(default)]
    pub link_flags: Vec<String>,
    /// Seconds per run.
    #[serde(default = "d_timeout")]
    pub timeout: u64,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Parallel builds.
    #[serde(default)]
    pub jobs: Option<usize>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Compiler {
    pub command: String,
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
}

#[derive(Debug, Clone, Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields, default)]
pub struct Compare {
    pub abs_tol: f64,
    pub rel_tol: f64,
    pub ulp_tol: u64,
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
    /// Max trace records per run.
    pub trace_limit: u64,
    /// Only instrument units matching these globs (case-insensitive).
    pub units: Vec<String>,
    /// Skip file bisection.
    pub skip_files: bool,
}

impl Default for Locate {
    fn default() -> Self {
        Self { ulp_tol: 0, trace_limit: 2_000_000, units: vec![], skip_files: false }
    }
}

fn d_run() -> String {
    "{exe}".into()
}
fn d_outputs() -> Vec<String> {
    vec!["stdout".into()]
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
        for n in &self.noise.builds {
            if self.index_of(n).is_none() {
                bail!("noise.builds: unknown build {n}");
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

    pub fn work_dir(&self) -> PathBuf {
        self.root.join(".zure")
    }

    pub fn sources(&self) -> Result<Vec<PathBuf>> {
        let mut out = Vec::new();
        for pat in &self.project.sources {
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
