//! End-to-end tests with a real compiler. Skipped when `ZURE_TEST_FC` (default `gfortran`) is not found.

use std::path::{Path, PathBuf};
use std::process::Command;

fn fc() -> Option<String> {
    let fc = std::env::var("ZURE_TEST_FC").unwrap_or_else(|_| "gfortran".into());
    Command::new(&fc).arg("--version").output().ok().filter(|o| o.status.success()).map(|_| fc)
}

fn zure() -> Command {
    Command::new(env!("CARGO_BIN_EXE_zure"))
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("zure_e2e_{}_{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn sh(c: &mut Command) -> String {
    let o = c.output().unwrap();
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    assert!(o.status.success(), "{c:?} failed:\n{out}{}", String::from_utf8_lossy(&o.stderr));
    out
}

/// Build and run `src` with `flags`; returns stdout.
fn build_run(fc: &str, src: &Path, flags: &[&str], dir: &Path, trace: Option<&Path>) -> String {
    let exe = dir.join(if cfg!(windows) { "a.exe" } else { "a.out" });
    sh(Command::new(fc).args(flags).arg(src).arg("-o").arg(&exe).current_dir(dir));
    let mut c = Command::new(&exe);
    c.current_dir(dir).env("OMP_NUM_THREADS", "4");
    if let Some(t) = trace {
        c.env("ZURE_TRACE", t).env("ZURE_TRACE_LIMIT", "100000");
    }
    sh(&mut c)
}

/// Instrumented corpus sources compile under several flag sets, run, give the
/// same output as the originals and write a trace.
#[test]
fn corpus_instrumented() {
    let Some(fc) = fc() else {
        eprintln!("skipped: no Fortran compiler");
        return;
    };
    let corpus = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/corpus");
    let sets: [&[&str]; 3] = [&["-O0"], &["-O2", "-fno-automatic", "-fopenmp"], &["-O1", "-fdefault-integer-8"]];
    // (file, required: an old compiler may lack the features of optional ones, unit for loop probes)
    for (f, required, probe) in [("legacy.f", true, "TOTAL"), ("modern.f90", true, "SCALE_ALL"), ("submodule.f90", false, "RELAX")] {
        let src = corpus.join(f);
        let text = sh(zure().arg("instrument").arg(&src).arg("--width").arg("72").arg("--probe").arg(probe));
        assert!(text.contains(&format!("ZZRTB('{probe}@")), "{f}: no loop probe");
        for (k, flags) in sets.iter().enumerate() {
            let d = tmp(&format!("{f}_{k}"));
            let ok = Command::new(&fc).args(*flags).arg("-c").arg(&src).current_dir(&d).output().is_ok_and(|o| o.status.success());
            if !ok && !required {
                eprintln!("skipped {f}: not supported by {fc}");
                break;
            }
            let ins = d.join(format!("i_{f}"));
            std::fs::write(&ins, &text).unwrap();
            let plain = build_run(&fc, &src, flags, &d, None);
            let tr = d.join("trace");
            let traced = build_run(&fc, &ins, flags, &d, Some(&tr));
            assert_eq!(plain, traced, "{f} {flags:?}: output changed by instrumentation");
            assert!(std::fs::metadata(&tr).map(|m| m.len() > 100).unwrap_or(false), "{f} {flags:?}: no trace");
        }
    }
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_file() {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// `zure locate` on the bundled examples finds the known culprits.
#[test]
fn examples_locate() {
    if fc().as_deref() != Some("gfortran") {
        eprintln!("skipped: examples need gfortran");
        return;
    }
    let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples");
    for (name, build, want) in [("legacy", "gfortran -O3fm", "CALC_FLUX"), ("lorenz", "gfortran -O3fm", "RHS")] {
        let d = tmp(name);
        copy_dir(&ex.join(name), &d);
        let out = sh(zure().args(["locate", build]).current_dir(&d));
        assert!(out.contains(want), "{name}: expected {want} in\n{out}");
        if name == "legacy" {
            assert!(out.contains("→ loop: flux.f, subroutine CALC_FLUX (call #3, after loop at line 4)"), "{out}");
            assert!(out.contains("✓ fix: add ") && out.contains(" to flux.f → ✓"), "{out}");
        }
    }
}

/// `zure record` twice, then `zure diff` (digest, then full values from the reported record).
#[test]
fn record_diff() {
    if fc().as_deref() != Some("gfortran") {
        eprintln!("skipped: examples need gfortran");
        return;
    }
    let d = tmp("record");
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/legacy"), &d);
    let rec = |build: &str, out: &str, from: Option<&str>| {
        let mut c = zure();
        c.args(["record", build, "-o", out]).current_dir(&d);
        if let Some(k) = from {
            c.args(["--from", k]);
        }
        sh(&mut c);
    };
    let diff = |a: &str, b: &str| {
        let o = zure().args(["diff", a, b]).current_dir(&d).output().unwrap();
        assert_eq!(o.status.code(), Some(1), "drift expected");
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    rec("gfortran -O0", "a", None);
    rec("gfortran -O3fm", "b", None);
    let out = diff("a", "b");
    assert!(out.contains("subroutine CALC_FLUX (call #3, exit)"), "{out}");
    let k = out.split("--from ").nth(1).and_then(|r| r.split_whitespace().next()).expect(&out).to_string();
    rec("gfortran -O0", "a2", Some(&k));
    rec("gfortran -O3fm", "b2", Some(&k));
    let out = diff("a2", "b2");
    assert!(out.contains("→ first zure: flux.f, subroutine CALC_FLUX (call #3, exit)"), "{out}");
}

/// `zure locate` with LFortran (`ZURE_TEST_LFORTRAN`, default `lfortran`). Not on Windows:
/// LFortran writes stream files in text mode there.
#[test]
fn lfortran_locate() {
    let set = std::env::var("ZURE_TEST_LFORTRAN").ok();
    let lf = set.clone().unwrap_or_else(|| "lfortran".into());
    let found = Command::new(&lf).arg("--version").output().is_ok_and(|o| o.status.success());
    assert!(found || set.is_none(), "ZURE_TEST_LFORTRAN={lf} not found");
    if !found || cfg!(windows) {
        eprintln!("skipped: no LFortran (or Windows)");
        return;
    }
    let d = tmp("lfortran");
    copy_dir(&Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/legacy"), &d);
    let toml = format!(
        r#"[project]
name = "legacy-lf"
sources = ["main.f", "flux.f", "update.f"]
outputs = ["stdout"]

[[build]]
label = "lf"
compiler = "{lf}"
flags = ["--fixed-form", "--implicit-interface", "--implicit-typing"]
baseline = true

[[build]]
label = "lf-fast"
compiler = "{lf}"
flags = ["--fixed-form", "--implicit-interface", "--implicit-typing", "--fast"]

[compare]
rel_tol = 1e-10
"#
    );
    std::fs::write(d.join("zure.toml"), toml).unwrap();
    let out = sh(zure().args(["locate", "lf-fast"]).current_dir(&d));
    assert!(out.contains("subroutine CALC_FLUX"), "{out}");
    assert!(out.contains("✓ fix: add --no-fast-math to flux.f"), "{out}");
}
