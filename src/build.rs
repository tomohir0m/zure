//! Compile (cached, parallel), link, external builds and runs.

use crate::compare::{Output, RunData};
use crate::config::{Build, Config, OutSpec};
use crate::numparse::{parse_text, Line};
use anyhow::{anyhow, bail, Context, Result};
use std::collections::hash_map::DefaultHasher;
use std::collections::BTreeMap;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub fn exe_name() -> &'static str {
    if cfg!(windows) { "prog.exe" } else { "prog" }
}

fn tail(s: &str, n: usize) -> String {
    let v: Vec<&str> = s.lines().collect();
    v[v.len().saturating_sub(n)..].join("\n")
}

fn exec(cmd: &mut Command, what: &str) -> Result<String> {
    let out = cmd
        .output()
        .with_context(|| format!("cannot start `{:?}`", cmd.get_program()))?;
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let mut e = String::from_utf8_lossy(&out.stderr).into_owned();
        e.push_str(&stdout);
        bail!("{what} failed:\n{}", tail(&e, 15));
    }
    Ok(stdout)
}

/// Flags that only enforce the language standard; dropped for traced builds.
pub fn strip_std(flags: &[String]) -> Vec<String> {
    flags
        .iter()
        .filter(|f| {
            !(f.starts_with("-std") || f.starts_with("-pedantic") || f.starts_with("-Werror")
                || f.starts_with("-stand") || f.starts_with("-Mstandard"))
        })
        .cloned()
        .collect()
}

#[derive(Clone)]
pub struct Src {
    pub path: PathBuf,
    /// Replacement contents (instrumented / preprocessed).
    pub text: Option<Arc<String>>,
    pub flags: Vec<String>,
}

pub struct Toolchain {
    pub cmd: String,
    pub mod_flag: Option<String>,
}

static TMP: AtomicU64 = AtomicU64::new(0);

/// Compile in dependency levels, in parallel, with a content-addressed object cache.
pub fn compile_all(
    tc: &Toolchain,
    srcs: &[Src],
    deps: &[Vec<usize>],
    cache: &Path,
    incs: &[PathBuf],
    jobs: usize,
) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(cache)?;
    let n = srcs.len();
    // levels
    let mut level = vec![0usize; n];
    for i in 0..n {
        for &d in &deps[i] {
            if d < i {
                level[i] = level[i].max(level[d] + 1);
            }
        }
    }
    let mut keys = vec![0u64; n];
    for i in 0..n {
        let mut h = DefaultHasher::new();
        tc.cmd.hash(&mut h);
        srcs[i].flags.hash(&mut h);
        srcs[i].path.hash(&mut h);
        incs.hash(&mut h);
        let text = match &srcs[i].text {
            Some(t) => t.as_bytes().to_vec(),
            None => fs::read(&srcs[i].path).unwrap_or_default(),
        };
        text.hash(&mut h);
        let dir = srcs[i].path.parent().unwrap_or(Path::new("."));
        hash_includes(&text, dir, incs, 0, &mut h);
        for &d in &deps[i] {
            keys[d].hash(&mut h);
        }
        keys[i] = h.finish();
    }
    let dirs: Vec<PathBuf> = keys.iter().map(|k| cache.join(format!("{k:016x}"))).collect();
    let max = level.iter().copied().max().unwrap_or(0);
    for lv in 0..=max {
        let todo: Vec<usize> = (0..n).filter(|&i| level[i] == lv).collect();
        let next = Mutex::new(0usize);
        let err: Mutex<Option<anyhow::Error>> = Mutex::new(None);
        std::thread::scope(|s| {
            for _ in 0..jobs.max(1).min(todo.len()) {
                s.spawn(|| loop {
                    let k = {
                        let mut g = next.lock().unwrap();
                        let k = *g;
                        *g += 1;
                        k
                    };
                    if k >= todo.len() || err.lock().unwrap().is_some() {
                        break;
                    }
                    let i = todo[k];
                    let depdirs: Vec<&Path> = deps[i].iter().map(|&d| dirs[d].as_path()).collect();
                    if let Err(e) = compile_one(tc, &srcs[i], &dirs[i], &depdirs, incs) {
                        *err.lock().unwrap() = Some(e);
                    }
                });
            }
        });
        if let Some(e) = err.into_inner().unwrap() {
            return Err(e);
        }
    }
    Ok(dirs.iter().map(|d| d.join("o.o")).collect())
}

/// Hash INCLUDE / #include targets so edits to them invalidate the cache.
fn hash_includes(text: &[u8], dir: &Path, incs: &[PathBuf], depth: usize, h: &mut DefaultHasher) {
    static RE: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
    let re = RE.get_or_init(|| regex::bytes::Regex::new(r#"(?im)^[ \t]*(?:#[ \t]*include|include)[ \t]*['"<]([^'">\r\n]+)"#).unwrap());
    if depth > 8 {
        return;
    }
    for c in re.captures_iter(text) {
        let name = String::from_utf8_lossy(&c[1]).into_owned();
        let found = std::iter::once(dir.join(&name)).chain(incs.iter().map(|d| d.join(&name))).find_map(|p| fs::read(&p).ok().map(|t| (p, t)));
        name.hash(h);
        if let Some((p, t)) = found {
            t.hash(h);
            hash_includes(&t, p.parent().unwrap_or(dir), incs, depth + 1, h);
        }
    }
}

fn compile_one(tc: &Toolchain, src: &Src, dir: &Path, depdirs: &[&Path], incs: &[PathBuf]) -> Result<()> {
    if dir.join("o.o").exists() {
        return Ok(());
    }
    let id = TMP.fetch_add(1, Ordering::SeqCst);
    let tmp = dir.with_extension(format!("tmp{}_{id}", std::process::id()));
    let _ = fs::remove_dir_all(&tmp);
    fs::create_dir_all(&tmp)?;
    let file = match &src.text {
        Some(t) => {
            let p = tmp.join(src.path.file_name().unwrap());
            fs::write(&p, t.as_bytes())?;
            p
        }
        None => src.path.clone(),
    };
    let mut c = Command::new(&tc.cmd);
    c.current_dir(&tmp).arg("-c").args(&src.flags);
    if let Some(m) = &tc.mod_flag {
        c.arg(m).arg(&tmp);
    }
    c.arg("-I").arg(&tmp);
    for d in depdirs {
        c.arg("-I").arg(d);
    }
    if let Some(p) = src.path.parent() {
        c.arg("-I").arg(p);
    }
    for d in incs {
        c.arg("-I").arg(d);
    }
    c.arg(&file).arg("-o").arg(tmp.join("o.o"));
    let r = exec(&mut c, &format!("compile {}", src.path.display()));
    if let Err(e) = r {
        let _ = fs::remove_dir_all(&tmp);
        return Err(e);
    }
    if fs::rename(&tmp, dir).is_err() {
        let _ = fs::remove_dir_all(&tmp);
    }
    Ok(())
}

pub fn link(cmd: &str, flags: &[String], objs: &[PathBuf], link_flags: &[String], exe: &Path) -> Result<()> {
    if let Some(p) = exe.parent() {
        fs::create_dir_all(p)?;
    }
    let mut c = Command::new(cmd);
    c.args(flags).args(objs).args(link_flags).arg("-o").arg(exe);
    exec(&mut c, "link").map(|_| ())
}

pub fn preprocess(cmd: &str, args: &[String], flags: &[String], incs: &[PathBuf], src: &Path) -> Result<String> {
    let mut c = Command::new(cmd);
    c.args(args);
    let mut it = flags.iter();
    while let Some(f) = it.next() {
        if matches!(f.as_str(), "-D" | "-U" | "-I") {
            c.arg(f);
            if let Some(v) = it.next() {
                c.arg(v);
            }
        } else if f.starts_with("-D") || f.starts_with("-U") || f.starts_with("-I") {
            c.arg(f);
        }
    }
    if let Some(p) = src.parent() {
        c.arg("-I").arg(p);
    }
    for d in incs {
        c.arg("-I").arg(d);
    }
    c.arg(src);
    let out = exec(&mut c, &format!("preprocess {}", src.display()))?;
    Ok(out.lines().filter(|l| !l.starts_with('#')).collect::<Vec<_>>().join("\n") + "\n")
}

pub fn has_directives(text: &str) -> bool {
    text.lines().any(|l| l.trim_start().starts_with('#'))
}

fn shell(cmd: &str) -> Command {
    if cfg!(windows) {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(cmd);
        c
    } else {
        let mut c = Command::new("sh");
        c.arg("-c").arg(cmd);
        c
    }
}

fn quote(s: &str) -> String {
    if cfg!(windows) {
        format!("\"{s}\"")
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

fn excluded(rel: &str, pats: &[glob::Pattern]) -> bool {
    let top = rel.split('/').next().unwrap_or("");
    matches!(top, ".zure" | ".git" | "target") || pats.iter().any(|p| p.matches(rel))
}

fn sync_tree(src: &Path, dst: &Path, base: &Path, pats: &[glob::Pattern]) -> Result<()> {
    fs::create_dir_all(dst)?;
    for e in fs::read_dir(src)? {
        let e = e?;
        let p = e.path();
        let rel = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        if excluded(&rel, pats) {
            continue;
        }
        let d = dst.join(e.file_name());
        if e.file_type()?.is_dir() {
            sync_tree(&p, &d, base, pats)?;
        } else {
            let new = fs::read(&p)?;
            if fs::read(&d).ok().as_deref() != Some(&new[..]) {
                fs::write(&d, &new)?;
            }
        }
    }
    Ok(())
}

/// Build with the project's own build system in a synced copy of the tree.
/// `replace` overrides files (relative path -> contents).
pub fn external_build(
    cfg: &Config,
    b: &Build,
    flags: &[String],
    dir: &Path,
    replace: &[(String, String)],
) -> Result<PathBuf> {
    let tree = dir.join("tree");
    let pats: Vec<glob::Pattern> =
        cfg.project.exclude.iter().filter_map(|p| glob::Pattern::new(p).ok()).collect();
    sync_tree(&cfg.root, &tree, &cfg.root, &pats)?;
    for (rel, text) in replace {
        let p = tree.join(rel);
        if fs::read(&p).ok().as_deref() != Some(text.as_bytes()) {
            fs::write(&p, text)?;
        }
    }
    let fc = cfg.compiler_cmd(&b.compiler);
    let fl = flags.join(" ");
    let cmdline = cfg.project.build.as_deref().unwrap_or("").replace("{fc}", &fc).replace("{flags}", &fl);
    let mut c = shell(&cmdline);
    c.current_dir(&tree);
    for k in ["FC", "F77", "F90"] {
        c.env(k, &fc);
    }
    for k in ["FFLAGS", "FCFLAGS", "F90FLAGS"] {
        c.env(k, &fl);
    }
    c.envs(&cfg.project.env).envs(&b.env);
    exec(&mut c, "build")?;
    let exe = tree.join(cfg.project.exe.as_deref().unwrap_or(""));
    if !exe.is_file() {
        bail!("build did not produce {}", exe.display());
    }
    Ok(exe)
}

/// Split a command line, honoring quotes. Backslashes are literal (Windows paths).
pub fn shlex(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut q: Option<char> = None;
    let mut any = false;
    for c in s.chars() {
        match q {
            Some(qq) if c == qq => q = None,
            Some(_) => cur.push(c),
            None if c == '"' || c == '\'' => {
                q = Some(c);
                any = true;
            }
            None if c.is_whitespace() => {
                if any || !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            None => cur.push(c),
        }
    }
    if any || !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Run the program in a fresh `run_dir`, return parsed outputs.
pub fn run(cfg: &Config, exe: &Path, run_dir: &Path, env: &BTreeMap<String, String>) -> Result<RunData> {
    if run_dir.exists() {
        fs::remove_dir_all(run_dir).ok();
    }
    fs::create_dir_all(run_dir)?;
    for pat in &cfg.project.inputs {
        let full = cfg.root.join(pat).to_string_lossy().replace('\\', "/");
        for e in glob::glob(&full)? {
            let p = e?;
            if p.is_file() {
                fs::copy(&p, run_dir.join(p.file_name().unwrap()))?;
            }
        }
    }
    let exe_s = exe.to_string_lossy().into_owned();
    let mut parts: Vec<String> =
        shlex(&cfg.project.run).into_iter().map(|t| t.replace("{exe}", &exe_s)).collect();
    let mut stdin_file = cfg.project.stdin.clone();
    if let Some(p) = parts.iter().position(|t| t == "<") {
        if p + 1 < parts.len() {
            stdin_file = Some(parts[p + 1].clone());
        }
        parts.drain(p..(p + 2).min(parts.len()));
    }
    let (prog, args) = parts.split_first().ok_or_else(|| anyhow!("empty run command"))?;
    let stdout = fs::File::create(run_dir.join("stdout"))?;
    let stderr = fs::File::create(run_dir.join("stderr"))?;
    let stdin = match &stdin_file {
        Some(f) => {
            let p = if run_dir.join(f).exists() { run_dir.join(f) } else { cfg.root.join(f) };
            Stdio::from(fs::File::open(&p).with_context(|| format!("stdin {}", p.display()))?)
        }
        None => Stdio::null(),
    };
    let mut c = Command::new(prog);
    c.args(args)
        .current_dir(run_dir)
        .stdin(stdin)
        .stdout(stdout)
        .stderr(stderr)
        .envs(&cfg.project.env)
        .envs(env);
    let mut child = c.spawn().with_context(|| format!("cannot run {prog}"))?;
    let t0 = Instant::now();
    let limit = Duration::from_secs(cfg.project.timeout);
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break s;
        }
        if t0.elapsed() > limit {
            child.kill().ok();
            bail!("timeout after {}s", cfg.project.timeout);
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        let e = fs::read_to_string(run_dir.join("stderr")).unwrap_or_default();
        bail!("program exited with {status}:\n{}", tail(&e, 10));
    }
    read_outputs(cfg, run_dir)
}

fn decode(b: &[u8], dtype: &str) -> Result<Vec<f64>> {
    let (sz, f): (usize, fn(&[u8]) -> f64) = match dtype {
        "f32" => (4, |c| f32::from_ne_bytes(c.try_into().unwrap()) as f64),
        "i32" => (4, |c| i32::from_ne_bytes(c.try_into().unwrap()) as f64),
        "i64" => (8, |c| i64::from_ne_bytes(c.try_into().unwrap()) as f64),
        "f64" | "" => (8, |c| f64::from_ne_bytes(c.try_into().unwrap())),
        d => bail!("unknown dtype {d}"),
    };
    Ok(b.chunks_exact(sz).map(f).collect())
}

fn read_unformatted(b: &[u8], dtype: &str) -> Result<Vec<Line>> {
    let mut out = Vec::new();
    let mut i = 0;
    let mut rec = 0;
    while i + 4 <= b.len() {
        let n = u32::from_ne_bytes(b[i..i + 4].try_into().unwrap()) as usize;
        let end = i + 4 + n;
        if end + 4 > b.len() || b[end..end + 4] != b[i..i + 4] {
            bail!("not a sequential unformatted file (record {})", rec + 1);
        }
        rec += 1;
        out.push(Line { no: rec, nums: decode(&b[i + 4..end], dtype)?, skel: format!("rec {n}") });
        i = end + 4;
    }
    Ok(out)
}

fn read_one(cfg: &Config, run_dir: &Path, s: &OutSpec) -> Result<Vec<Line>> {
    let p = run_dir.join(&s.path);
    let ign = cfg.ignore_res();
    let fmt = s.format.as_deref().unwrap_or("text");
    let filter = s.filter.clone().or_else(|| match fmt {
        "ncdump" => Some("ncdump {file}".into()),
        "h5dump" => Some("h5dump {file}".into()),
        _ => None,
    });
    if let Some(f) = filter {
        if !p.exists() {
            bail!("missing output {}", s.path);
        }
        let mut c = shell(&f.replace("{file}", &quote(&p.to_string_lossy())));
        c.current_dir(run_dir);
        let text = exec(&mut c, &format!("filter for {}", s.path))?;
        return Ok(parse_text(&text, &ign));
    }
    let raw = fs::read(&p).with_context(|| format!("missing output {}", s.path))?;
    let dtype = s.dtype.as_deref().unwrap_or("f64");
    match fmt {
        "raw" => Ok(decode(&raw, dtype)?
            .into_iter()
            .enumerate()
            .map(|(i, v)| Line { no: i + 1, nums: vec![v], skel: "#".into() })
            .collect()),
        "unformatted" => read_unformatted(&raw, dtype),
        _ => Ok(parse_text(&String::from_utf8_lossy(&raw), &ign)),
    }
}

pub fn read_outputs(cfg: &Config, run_dir: &Path) -> Result<RunData> {
    cfg.project
        .outputs
        .iter()
        .map(|o| {
            let s = o.spec();
            Ok(Output { name: s.path.clone(), lines: read_one(cfg, run_dir, &s)? })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split() {
        assert_eq!(shlex(r#"{exe} "a b" c:\x\y '' < in.dat"#), vec!["{exe}", "a b", r"c:\x\y", "", "<", "in.dat"]);
    }

    #[test]
    fn unformatted() {
        let mut b = Vec::new();
        for rec in [[1.0f64, 2.0], [3.0, 4.0]] {
            b.extend(16u32.to_ne_bytes());
            for v in rec {
                b.extend(v.to_ne_bytes());
            }
            b.extend(16u32.to_ne_bytes());
        }
        let l = read_unformatted(&b, "f64").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!(l[1].nums, vec![3.0, 4.0]);
    }
}
