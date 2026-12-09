mod build;
mod compare;
mod config;
mod engine;
mod fortran;
mod fpm;
mod numparse;
mod report;
mod trace;
mod tui;

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use config::Config;
use engine::{Ev, Sink};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser)]
#[command(name = "zure", version, about = "Forensic numerical drift detector for Fortran")]
struct Cli {
    /// Config file
    #[arg(short, long, global = true, default_value = config::FILE)]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Interactive dashboard (default)
    Tui,
    /// Build and run every combination, print the verdict table
    Run {
        #[arg(short, long)]
        quiet: bool,
        /// Print the results as JSON
        #[arg(long)]
        json: bool,
    },
    /// Find where a build starts to drift from the baseline
    Locate {
        build: String,
        /// Print the report as JSON
        #[arg(long)]
        json: bool,
    },
    /// Build a target instrumented, run it and store outputs and trace (for `zure diff`)
    Record {
        build: String,
        /// Output directory (default: .zure/record/<build>)
        #[arg(short, long)]
        out: Option<PathBuf>,
        /// Full values from this trace record on (from a previous `zure diff`)
        #[arg(long)]
        from: Option<u64>,
    },
    /// Compare two records, e.g. made on different machines
    Diff {
        a: PathBuf,
        b: PathBuf,
        /// Records of different sources (e.g. FORTRAN 77 and its rewrite): compare the
        /// routines both have, variables matched by name
        #[arg(long)]
        loose: bool,
        /// Print the comparison as JSON
        #[arg(long)]
        json: bool,
    },
    /// Write a Markdown report from the last results
    Report {
        #[arg(short, long, default_value = "zure-report.md")]
        output: PathBuf,
    },
    /// Write a starter zure.toml
    Init,
    /// Print the instrumented source of a file (debug)
    Instrument {
        file: PathBuf,
        /// Fixed-form width (default: from zure.toml build flags, else 72)
        #[arg(long)]
        width: Option<usize>,
        /// Also trace after each top-level loop of this unit
        #[arg(long)]
        probe: Option<String>,
    },
}

fn stderr_sink(quiet: bool) -> Sink {
    Arc::new(move |e| match e {
        Ev::Log(s) if !quiet => eprintln!("{s}"),
        Ev::Status(l, s) if !quiet => eprintln!("[{l}] {s}"),
        _ => {}
    })
}

fn main() {
    if let Err(e) = real_main() {
        eprintln!("error: {e:#}");
        if own_console() {
            eprintln!("press Enter to close");
            let _ = std::io::stdin().read_line(&mut String::new());
        }
        std::process::exit(2);
    }
}

/// Started by double-click: the console closes with the process.
#[cfg(windows)]
fn own_console() -> bool {
    extern "system" {
        fn GetConsoleProcessList(list: *mut u32, n: u32) -> u32;
    }
    let mut ids = [0u32; 2];
    // SAFETY: the buffer holds `n` entries
    unsafe { GetConsoleProcessList(ids.as_mut_ptr(), 2) == 1 }
}

#[cfg(not(windows))]
fn own_console() -> bool {
    false
}

fn real_main() -> Result<()> {
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Tui) {
        Cmd::Init => init(&cli.config),
        Cmd::Instrument { file, width, probe } => {
            let width = width.unwrap_or_else(|| {
                Config::load(&cli.config)
                    .map(|c| fortran::fixed_width(&c.builds.iter().flat_map(|b| b.flags.clone()).collect::<Vec<_>>()))
                    .unwrap_or(72)
            });
            let text = String::from_utf8_lossy(&std::fs::read(&file)?).into_owned();
            let g = fortran::scan_globals(&[(file.clone(), text.clone())], &[], width);
            let dir = file.parent().map(|p| p.to_path_buf()).unwrap_or_default();
            let o = fortran::Opts { assumed_size: 1, runtime: true, probe: probe.map(|p| p.to_ascii_uppercase()), newunit: true };
            let r = fortran::instrument(&text, fortran::form_of(&file, width), &file.to_string_lossy(), &dir, &[], &g, &|_| true, &o)?;
            print!("{}", r.text);
            Ok(())
        }
        Cmd::Tui => tui::run(Config::load(&cli.config)?),
        Cmd::Run { quiet, json } => {
            let cfg = Config::load(&cli.config)?;
            let r = engine::run_all(&cfg, &stderr_sink(quiet))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", report::table(&r));
            }
            let bad = r.builds.iter().any(|b| matches!(b.verdict, compare::Verdict::Zure | compare::Verdict::Failed));
            std::process::exit(if bad { 1 } else { 0 });
        }
        Cmd::Locate { build, json } => {
            let cfg = Config::load(&cli.config)?;
            let r = engine::locate(&cfg, &build, &stderr_sink(false))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                print!("{}", report::locate_text(&r));
            }
            Ok(())
        }
        Cmd::Record { build, out, from } => {
            let cfg = Config::load(&cli.config)?;
            let d = engine::record(&cfg, &build, out.as_deref(), from, &stderr_sink(false))?;
            println!("{}", d.display());
            Ok(())
        }
        Cmd::Diff { a, b, loose, json } => {
            let cfg = Config::load(&cli.config)?;
            let (text, bad, j) = engine::diff_records(&cfg, &a, &b, loose)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&j)?);
            } else {
                print!("{text}");
            }
            std::process::exit(if bad { 1 } else { 0 });
        }
        Cmd::Report { output } => {
            let cfg = Config::load(&cli.config)?;
            let Some(r) = engine::load_results(&cfg) else { bail!("no results: run `zure run` first") };
            std::fs::write(&output, report::markdown(&cfg, &r))?;
            println!("{}", output.display());
            Ok(())
        }
    }
}

fn which(cmd: &str) -> bool {
    std::process::Command::new(cmd)
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok()
}

fn init(path: &Path) -> Result<()> {
    if path.exists() {
        bail!("{} already exists", path.display());
    }
    let root = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let fpm = fpm::read(root)?;
    let mut srcs = Vec::new();
    match &fpm {
        Some(f) => srcs.extend(f.sources.iter().map(|p| format!("\"{p}\""))),
        None => {
            for pat in ["*.f", "*.for", "*.f90", "src/*.f", "src/*.for", "src/*.f90"] {
                if glob::glob(pat)?.flatten().next().is_some() {
                    srcs.push(format!("\"{pat}\""));
                }
            }
        }
    }
    if srcs.is_empty() {
        srcs.push("\"src/*.f90\"".into());
    }
    let mut comps: Vec<&str> = ["gfortran", "flang-new", "flang", "ifx", "nvfortran", "lfortran"]
        .into_iter()
        .filter(|c| which(c))
        .collect();
    if comps.is_empty() {
        comps.push("gfortran");
    }
    let mut builds = String::new();
    let c0 = comps[0];
    // LFortran ignores -O: its default build and --fast
    let sets: &[&str] = if c0 == "lfortran" { &["", "\"--fast\""] } else { &["\"-O0\"", "\"-O2\"", "\"-O3\", \"-ffast-math\""] };
    for (k, f) in sets.iter().enumerate() {
        let base = if k == 0 { "baseline = true\n" } else { "" };
        builds += &format!("[[build]]\ncompiler = \"{c0}\"\nflags = [{f}]\n{base}\n");
    }
    for c in &comps[1..] {
        let f = if *c == "lfortran" { "" } else { "\"-O2\"" };
        builds += &format!("[[build]]\ncompiler = \"{c}\"\nflags = [{f}]\n\n");
    }
    let name = std::env::current_dir()?
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".into());
    let name = fpm.as_ref().map_or(name, |f| f.name.clone());
    let mut text = config::TEMPLATE
        .replace("NAME", &name)
        .replace("SOURCES", &srcs.join(", "))
        .replace("BUILDS\n", &builds);
    if let Some(f) = &fpm {
        text = text.replacen("run = \"{exe}\"\n", &fpm_project(f), 1);
        match f.exe.as_str() {
            "" => println!("read fpm.toml: no program found; add the program's main source to sources in zure.toml"),
            e => println!("read fpm.toml: program {e}"),
        }
    }
    std::fs::write(path, text)?;
    println!("wrote {}", path.display());
    Ok(())
}

/// `[project]` lines for an fpm package.
fn fpm_project(f: &fpm::Fpm) -> String {
    let q = |v: &[String]| v.iter().map(|x| format!("\"{x}\"")).collect::<Vec<_>>().join(", ");
    let mut s = String::new();
    if !f.include.is_empty() {
        s += &format!("include = [{}]\n", q(&f.include));
    }
    // with dependencies fpm links the program
    if !f.link.is_empty() && f.deps.is_empty() {
        s += &format!("link_flags = [{}]\n", q(&f.link.iter().map(|l| format!("-l{l}")).collect::<Vec<_>>()));
    }
    if f.exe.is_empty() {
        s += "# no program in fpm.toml (library only): add the main source of a program that uses it\n";
    }
    if !f.others.is_empty() {
        s += &format!("# other programs of the package: {} (replace the last source to compare one)\n", f.others.join(", "));
    }
    if !f.deps.is_empty() {
        // dependencies are fetched and built by fpm: build through it
        let name = if f.exe.is_empty() { "PROGRAM" } else { &f.exe };
        let exe = if cfg!(windows) { format!("{name}.exe") } else { name.to_string() };
        s += &format!(
            "# dependencies ({}): fpm builds the program\nbuild = \"fpm install --prefix zure-bin\"   # compiler and flags from FPM_FC / FPM_FFLAGS\nexe = \"zure-bin/bin/{exe}\"\nexclude = [\"build\", \"zure-bin\"]\n",
            f.deps.join(", ")
        );
    }
    s + "run = \"{exe}\"\n"
}
