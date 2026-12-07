//! Compile, link and run.

use crate::compare::{Output, RunData};
use crate::config::Config;
use crate::numparse::parse_text;
use anyhow::{anyhow, bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

pub fn exe_name() -> &'static str {
    if cfg!(windows) { "prog.exe" } else { "prog" }
}

fn tail(s: &str, n: usize) -> String {
    let v: Vec<&str> = s.lines().collect();
    v[v.len().saturating_sub(n)..].join("\n")
}

fn exec(cmd: &mut Command, what: &str) -> Result<()> {
    let out = cmd
        .output()
        .with_context(|| format!("cannot start `{:?}`", cmd.get_program()))?;
    if !out.status.success() {
        let mut e = String::from_utf8_lossy(&out.stderr).into_owned();
        e.push_str(&String::from_utf8_lossy(&out.stdout));
        bail!("{what} failed:\n{}", tail(&e, 15));
    }
    Ok(())
}

pub struct Unit<'a> {
    pub src: &'a Path,
    pub flags: &'a [String],
}

/// Compile sources in order into `dir`, return object paths.
pub fn compile_all(cmd: &str, units: &[Unit], dir: &Path, incs: &[PathBuf]) -> Result<Vec<PathBuf>> {
    fs::create_dir_all(dir)?;
    let mut objs = Vec::new();
    for (i, u) in units.iter().enumerate() {
        let stem = u.src.file_stem().and_then(|s| s.to_str()).unwrap_or("src");
        let obj = dir.join(format!("{i:03}_{stem}.o"));
        let mut c = Command::new(cmd);
        c.current_dir(dir).arg("-c").args(u.flags);
        c.arg("-I").arg(dir);
        if let Some(p) = u.src.parent() {
            c.arg("-I").arg(p);
        }
        for d in incs {
            c.arg("-I").arg(d);
        }
        c.arg(u.src).arg("-o").arg(&obj);
        exec(&mut c, &format!("compile {}", u.src.display()))?;
        objs.push(obj);
    }
    Ok(objs)
}

pub fn link(cmd: &str, flags: &[String], objs: &[PathBuf], link_flags: &[String], exe: &Path) -> Result<()> {
    if let Some(p) = exe.parent() {
        fs::create_dir_all(p)?;
    }
    let mut c = Command::new(cmd);
    c.args(flags).args(objs).args(link_flags).arg("-o").arg(exe);
    exec(&mut c, "link")
}

/// Run the program in a fresh `run_dir`, return parsed outputs.
pub fn run(
    cfg: &Config,
    exe: &Path,
    run_dir: &Path,
    env: &BTreeMap<String, String>,
) -> Result<RunData> {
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
    let parts: Vec<String> =
        cfg.project.run.split_whitespace().map(|t| t.replace("{exe}", &exe_s)).collect();
    let (prog, args) = parts.split_first().ok_or_else(|| anyhow!("empty run command"))?;
    let stdout = fs::File::create(run_dir.join("stdout"))?;
    let stderr = fs::File::create(run_dir.join("stderr"))?;
    let mut c = Command::new(prog);
    c.args(args)
        .current_dir(run_dir)
        .stdin(Stdio::null())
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

pub fn read_outputs(cfg: &Config, run_dir: &Path) -> Result<RunData> {
    let ign = cfg.ignore_res();
    let mut out = Vec::new();
    for name in &cfg.project.outputs {
        let p = run_dir.join(name);
        let raw = fs::read(&p).with_context(|| format!("missing output {name}"))?;
        let text = String::from_utf8_lossy(&raw);
        out.push(Output { name: name.clone(), lines: parse_text(&text, &ign) });
    }
    Ok(out)
}
