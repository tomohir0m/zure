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
        if name == "lorenz" {
            assert!(out.contains("grows steadily over"), "{out}");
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

const F77_MAIN: &str = "      PROGRAM MAIN
      DOUBLE PRECISION T, X(4)
      COMMON /STATE/ T
      INTEGER I
      T = 0.0D0
      DO 10 I = 1, 4
         X(I) = DBLE(I)
   10 CONTINUE
      DO 20 I = 1, 3
         CALL STEP(4, X)
   20 CONTINUE
      WRITE(*,'(4ES24.16)') X
      WRITE(*,'(ES24.16)') T
      END
";

const F77_CALC: &str = "      SUBROUTINE STEP(N, X)
      INTEGER N, I
      DOUBLE PRECISION X(N), T, ACC
      COMMON /STATE/ T
      DO 10 I = 1, N
         X(I) = X(I) * 0.5D0 + 1.0D0
   10 CONTINUE
      T = T + ACC(N, X)
      END

      DOUBLE PRECISION FUNCTION ACC(N, X)
      INTEGER N, I
      DOUBLE PRECISION X(N)
      ACC = 0.0D0
      DO 10 I = 1, N
         ACC = ACC + X(I)
   10 CONTINUE
      END
";

/// The rewrite: COMMON to a module, a new helper, a renamed function result, and a bug in ACC.
const F90_ALL: &str = "module state_m
  implicit none
  integer, parameter :: dp = kind(1d0)
  real(dp) :: t = 0
contains
  subroutine step(n, x)
    integer, intent(in) :: n
    real(dp), intent(inout) :: x(n)
    call halve(n, x)
    t = t + acc(n, x)
  end subroutine
  subroutine halve(n, x)
    integer, intent(in) :: n
    real(dp), intent(inout) :: x(n)
    x = x * 0.5_dp + 1
  end subroutine
  function acc(n, x) result(s)
    integer, intent(in) :: n
    real(dp), intent(in) :: x(n)
    real(dp) :: s
    integer :: i
    s = 0
    do i = 2, n
      s = s + x(i)
    end do
  end function
end module

program main
  use state_m
  implicit none
  real(dp) :: x(4)
  integer :: i
  x = [(real(i, dp), i = 1, 4)]
  do i = 1, 3
    call step(4, x)
  end do
  write (*, '(4ES24.16)') x
  write (*, '(ES24.16)') t
end program
";

/// `zure diff --loose`: a FORTRAN 77 code and its rewrite, recorded separately.
#[test]
fn loose_rewrite() {
    if fc().as_deref() != Some("gfortran") {
        eprintln!("skipped: needs gfortran");
        return;
    }
    let toml = |src: &str| format!("[project]
name = \"p\"
sources = [{src}]
outputs = [\"stdout\"]

[[build]]
compiler = \"gfortran\"
flags = [\"-O0\"]
baseline = true

[[build]]
compiler = \"gfortran\"
flags = [\"-O2\"]
");
    let old = tmp("loose_old");
    std::fs::write(old.join("main.f"), F77_MAIN).unwrap();
    std::fs::write(old.join("calc.f"), F77_CALC).unwrap();
    std::fs::write(old.join("zure.toml"), toml("\"main.f\", \"calc.f\"")).unwrap();
    let new = tmp("loose_new");
    std::fs::write(new.join("prog.f90"), F90_ALL).unwrap();
    std::fs::write(new.join("zure.toml"), toml("\"prog.f90\"")).unwrap();
    let rec = |d: &Path, out: &str, from: Option<&str>| {
        let mut c = zure();
        c.args(["record", "gfortran -O0", "-o", out]).current_dir(d);
        if let Some(k) = from {
            c.args(["--from", k]);
        }
        sh(&mut c);
    };
    let diff = |a: &str, b: &str, loose: bool| {
        let mut c = zure();
        c.arg("diff").arg(old.join(a)).arg(new.join(b)).current_dir(&old);
        if loose {
            c.arg("--loose");
        }
        let o = c.output().unwrap();
        assert_eq!(o.status.code(), Some(1), "drift expected");
        String::from_utf8_lossy(&o.stdout).into_owned()
    };
    rec(&old, "a", None);
    rec(&new, "b", None);
    let strict = diff("a", "b", false);
    assert!(strict.contains("try --loose"), "{strict}");
    let out = diff("a", "b", true);
    assert!(out.contains("only in B (skipped): HALVE"), "{out}");
    assert!(out.contains("subroutine ACC (call #1, exit)") && out.contains("result ACC"), "{out}");
    let from = |k: &str| out.split(k).nth(1).and_then(|r| r.split_whitespace().next()).expect(&out).trim_end_matches(',').to_string();
    let (ka, kb) = (from("record A again with --from "), from("B with --from "));
    assert_ne!(ka, kb, "{out}");
    rec(&old, "a2", Some(&ka));
    rec(&new, "b2", Some(&kb));
    let out = diff("a2", "b2", true);
    assert!(out.contains("subroutine ACC (call #1, exit)"), "{out}");
    let o = zure().arg("diff").arg(old.join("a")).arg(new.join("b")).args(["--loose", "--json"]).current_dir(&old).output().unwrap();
    let j: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(j["first_difference"]["unit"], "ACC");
    assert_eq!((j["first_difference"]["from_a"].to_string(), j["first_difference"]["from_b"].to_string()), (ka, kb));
    assert_eq!(j["only_in_b"][0], "HALVE");
    assert_eq!(j["zure"], true);
}

/// One zure.toml: the FORTRAN 77 code as baseline, its rewrite as builds with own `sources`.
#[test]
fn rewrite_locate() {
    if fc().as_deref() != Some("gfortran") {
        eprintln!("skipped: needs gfortran");
        return;
    }
    let d = tmp("rewrite");
    std::fs::write(d.join("main.f"), F77_MAIN).unwrap();
    std::fs::write(d.join("calc.f"), F77_CALC).unwrap();
    std::fs::create_dir_all(d.join("new")).unwrap();
    std::fs::write(d.join("new/prog.f90"), F90_ALL).unwrap();
    std::fs::write(
        d.join("zure.toml"),
        r#"[project]
name = "rewrite"
sources = ["main.f", "calc.f"]
outputs = ["stdout"]

[[build]]
label = "f77"
compiler = "gfortran"
flags = ["-O0"]
baseline = true

[[build]]
label = "f77-O2"
compiler = "gfortran"
flags = ["-O2"]

[[build]]
label = "new"
compiler = "gfortran"
flags = ["-O0"]
sources = ["new/prog.f90"]
"#,
    )
    .unwrap();
    let o = zure().args(["run", "-q"]).current_dir(&d).output().unwrap();
    let table = String::from_utf8_lossy(&o.stdout).into_owned();
    assert_eq!(o.status.code(), Some(1), "{table}");
    let row = |l: &str| table.lines().find(|x| x.starts_with(l)).unwrap_or("").to_string();
    assert!(row("f77-O2").contains("identical"), "{table}");
    assert!(row("new ").contains("ZURE"), "{table}");
    let out = sh(zure().args(["locate", "new"]).current_dir(&d));
    assert!(out.contains("different sources: file search skipped"), "{out}");
    assert!(out.contains("subroutine ACC (call #1, exit)") && out.contains("result ACC"), "{out}");
    let j: serde_json::Value = serde_json::from_str(&sh(zure().args(["locate", "new", "--json"]).current_dir(&d))).unwrap();
    assert_eq!(j["trace"]["first_significant"]["unit"], "ACC");
    assert!(j["trace"]["growth"]["rel"].as_array().is_some_and(|v| !v.is_empty()), "{j}");
    let o = zure().args(["run", "-q", "--json"]).current_dir(&d).output().unwrap();
    let j: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!(j["builds"][2]["verdict"], "Zure");
    // the same-source build is located as before
    let out = sh(zure().args(["locate", "f77-O2"]).current_dir(&d));
    assert!(!out.contains("different sources"), "{out}");
}

/// `[migration]`: a renamed routine and argument, and `V(*)` rewritten as `v(:)`.
#[test]
fn rewrite_renames() {
    if fc().as_deref() != Some("gfortran") {
        eprintln!("skipped: needs gfortran");
        return;
    }
    let d = tmp("renames");
    std::fs::write(
        d.join("main.f"),
        "      PROGRAM MAIN
      DOUBLE PRECISION X(4), S
      DATA X /1D0,2D0,3D0,4D0/
      CALL SCALE(X, 4, S)
      PRINT '(ES25.17)', S
      END
      SUBROUTINE SCALE(V, N, TOT)
      INTEGER N, I
      DOUBLE PRECISION V(*), TOT
      TOT = 0D0
      DO 10 I = 1, N
        V(I) = V(I) * 2D0
        TOT = TOT + V(I)
   10 CONTINUE
      END
",
    )
    .unwrap();
    std::fs::create_dir_all(d.join("new")).unwrap();
    std::fs::write(
        d.join("new/prog.f90"),
        "module calc_m
contains
  subroutine scale_all(v, total)
    double precision, intent(inout) :: v(:)
    double precision, intent(out) :: total
    integer :: i
    total = 0d0
    do i = 1, size(v)
      v(i) = v(i) * 2d0
      if (i == 1) v(i) = v(i) + 1d-3
      total = total + v(i)
    end do
  end subroutine
end module
program main
  use calc_m
  double precision :: x(4) = [1d0, 2d0, 3d0, 4d0], s
  call scale_all(x, s)
  print '(ES25.17)', s
end program
",
    )
    .unwrap();
    let toml = |m: &str| {
        format!(
            r#"[project]
name = "renames"
sources = ["main.f"]
outputs = ["stdout"]

[[build]]
label = "f77"
compiler = "gfortran"
flags = ["-O0"]
baseline = true

[[build]]
label = "new"
compiler = "gfortran"
flags = ["-O0"]
sources = ["new/prog.f90"]
{m}"#
        )
    };
    let locate = |m: &str| {
        std::fs::write(d.join("zure.toml"), toml(m)).unwrap();
        sh(zure().args(["locate", "new"]).current_dir(&d))
    };
    let out = locate("");
    assert!(out.contains("no subroutine or function with the same name"), "{out}");
    let map = "[migration]\nunits = { SCALE = \"scale_all\" }\nvars = { \"SCALE:TOT\" = \"total\" }\n";
    let out = locate(map);
    assert!(out.contains("subroutine SCALE (call #1, exit)") && out.contains("variable: arg TOT"), "{out}");
    let out = locate(&format!("{map}assumed_size = true\n"));
    assert!(out.contains("variable: arg V") && out.contains("target   = 2.001"), "{out}");
    // only V(*) differs: the digests agree, the full pass finds it
    std::fs::write(
        d.join("main.f"),
        "      PROGRAM MAIN
      DOUBLE PRECISION X(4)
      DATA X /1D0,2D0,3D0,4D0/
      CALL SCALE(X, 4)
      PRINT '(4ES25.17)', X
      END
      SUBROUTINE SCALE(V, N)
      INTEGER N, I
      DOUBLE PRECISION V(*)
      DO 10 I = 1, N
        V(I) = V(I) * 2D0
   10 CONTINUE
      END
",
    )
    .unwrap();
    std::fs::write(
        d.join("new/prog.f90"),
        "module calc_m
contains
  subroutine scale_all(v)
    double precision, intent(inout) :: v(:)
    integer :: i
    do i = 1, size(v)
      v(i) = v(i) * 2d0
      if (i == 1) v(i) = v(i) + 1d-3
    end do
  end subroutine
end module
program main
  use calc_m
  double precision :: x(4) = [1d0, 2d0, 3d0, 4d0]
  call scale_all(x)
  print '(4ES25.17)', x
end program
",
    )
    .unwrap();
    let out = locate("[migration]\nunits = { SCALE = \"scale_all\" }\nassumed_size = true\n");
    assert!(out.contains("subroutine SCALE (call #1, exit)") && out.contains("variable: arg V"), "{out}");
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
    // free form without --implicit-interface: the traced build adds it
    let d = tmp("lfortran_f90");
    // one file: LFortran --fast inlines rk4 into the main program
    let ex = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples/lorenz");
    let src = ["lorenz_m.f90", "main.f90"].map(|f| std::fs::read_to_string(ex.join(f)).unwrap()).join("\n");
    std::fs::write(d.join("lorenz.f90"), src).unwrap();
    let toml = format!(
        r#"[project]
name = "lorenz-lf"
sources = ["lorenz.f90"]
outputs = ["stdout"]

[[build]]
label = "lf"
compiler = "{lf}"
baseline = true

[[build]]
label = "lf-fast"
compiler = "{lf}"
flags = ["--fast"]

[compare]
rel_tol = 1e-10
"#
    );
    std::fs::write(d.join("zure.toml"), toml).unwrap();
    let out = sh(zure().args(["locate", "lf-fast"]).current_dir(&d));
    assert!(out.contains("trace records compared") && !out.contains('\x1b'), "{out}");
}
