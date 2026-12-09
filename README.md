# zure

> **zure** (ズレ, "drift") — a forensic numerical drift detector for Fortran.

[日本語](README.ja.md)

A TUI tool that builds and runs the same Fortran program with several compilers and optimization flags, detects drift in the numerical results, pinpoints the file, the subroutine, the call number and the loop where the drift begins, and verifies which compiler flags remove it.

![zure TUI](docs/tui.svg)

## Features

- Works on existing programs as they are: describe the sources, the run command and the output files in `zure.toml`
- Existing build systems such as Make / CMake / fpm can be used (`project.build`)
- Outputs are compared as numbers (formatting differences such as `1.0D+00`, `-0.0` and `0.123-100` are absorbed). Besides text, Fortran unformatted (endianness, 4/8-byte record markers and subrecords detected automatically), raw binary, NetCDF (`ncdump`), HDF5 (`h5dump`) and any conversion command are supported
- Judged by absolute error, relative error and ULP. Values near zero are judged against a per-column scale (`auto_abs`), and unwanted lines can be excluded with regular expressions
- A noise floor is estimated from repeated baseline runs and "equivalent builds"; only drift beyond it is judged ZURE (`run` and `locate` use the same judgment)
- Root-cause search (`locate`)
  1. File search: links objects built with baseline / target flags together and finds the minimal set of sources causing the drift by delta debugging (ddmin)
  2. Subroutine trace: instruments the sources automatically, records arguments, COMMON, module variables and host variables at entry and exit, and finds the first call that drifts
  3. Loop search: records again after each top-level loop of that subroutine and finds the loop where the drift appears
  4. Fix verification: rebuilds the culprit files with candidate flags (`-ffp-contract=off`, `-fno-associative-math`, `-fp-model=precise`, ...) and reports the smallest set that removes the drift
- Cross-machine comparison: `zure record` on each machine, `zure diff` anywhere (old system vs. new system, or long batch jobs)
- Supports fixed-form FORTRAN 77 (COMMON, INCLUDE, implicit typing, statement functions, ENTRY, labeled RETURN/END) through modern Fortran (modules, derived types, `allocatable`/`pointer`/`optional`, `contains`). `.F`/`.F90` files containing `#ifdef` are preprocessed first, with each build's flags (module order and type information too). `;`-separated statements and wide fixed form (`-ffixed-line-length-N`, `-132`, `-extend-source [N]`, `-Mextend` in the build flags) are handled
- Works with OpenMP (master thread only is recorded) and MPI (one file per rank)
- Compiled objects are cached by content hash, and independent files are compiled in parallel

## Install

```sh
cargo install --path .
```

## Usage

```sh
zure init           # create a zure.toml template (from fpm.toml in an fpm package)
zure                # TUI (r: run, l: locate, p: report, q: quit)
zure run            # print the table (exit code 1 if any ZURE)
zure locate "gfortran -O3fm"
zure report         # write zure-report.md
zure record "ifort -O2" -o rec_old   # instrumented run, outputs and trace stored in rec_old/
zure diff rec_old rec_new            # compare two records (exit code 1 if ZURE)
```

`run`, `locate` and `diff` take `--json` to print their results as JSON on stdout (progress stays on stderr), for scripts, CI and coding agents. Non-finite values are written as the strings `"NaN"`, `"Infinity"` and `"-Infinity"`.

```
$ zure run
build           max_rel_err    max_ulp  verdict
gfortran -O0              -          -  baseline
gfortran -O2            0.0          0  ✓ identical
gfortran -O3fm       6.2e-1     6.7e15  ✗ ZURE

$ zure locate "gfortran -O3fm"
stage 1: file search (ddmin)
  [main.f, flux.f, update.f] -> ZURE
  [] -> ok
  [main.f, flux.f] -> ZURE
  [main.f] -> ok
  [flux.f] -> ZURE
stage 2: subroutine trace
  digest pass
  first digest mismatch at record 6; full pass
files: flux.f
→ first zure: flux.f, subroutine CALC_FLUX (call #3, exit)
  variable: COMMON /STATE/ F(2)
  baseline = 8.388084005544347e-1
  target   = 8.388084005544346e-1
  rel = 1.3e-16, ulp = 1, 15 value(s) differ
  origin: inside CALC_FLUX (between entry and return)
→ first beyond tolerance: flux.f, subroutine CALC_FLUX (call #42, exit)
  ...
→ loop: flux.f, subroutine CALC_FLUX (call #3, after loop at line 4)
  variable: COMMON /WORK/ G(2)
  ...
✓ fix: add -ffp-contract=off -fno-associative-math to flux.f → ✓ identical
```

### Across machines

When the builds cannot run side by side (a new system, another compiler installed elsewhere, batch jobs), record on each machine and compare the records:

```sh
# on machine A and machine B (same sources and zure.toml)
zure record "ifort -O2" -o rec_a
zure record "ifx -O2"   -o rec_b
# copy rec_a/ and rec_b/ to one place
zure diff rec_a rec_b
→ first difference: record 1234: flux.f, subroutine CALC_FLUX (call #3, exit)
  variables: COMMON /STATE/ F
for values, record again on both machines with --from 1234 and diff those records
```

The first `diff` compares digests and names the subroutine call and variables; recording again with `--from` gives the values. A record holds `manifest.json` and `run/` (outputs and trace); `build/` is not needed for `diff`.

### A code and its rewrite

To check a rewrite (FORTRAN 77 to modern Fortran, a refactoring), record the old and the new code, each with its own `zure.toml`, and compare with `--loose`:

```sh
zure record "gfortran -O0" -o rec_old      # in the old code's directory
zure record "gfortran -O0" -o rec_new      # in the new code's directory
zure diff rec_old rec_new --loose
loose: 2 units in both
  only in B (skipped): HALVE
→ first difference: record 3: calc.f, subroutine ACC (call #1, exit)
  variables: result ACC
for values, record A again with --from 3 and B with --from 5, and diff those records with --loose
```

The same works within one `zure.toml`: give the rewrite its own `sources` in a `[[build]]` (above). `zure run` compares its outputs with the baseline, and `zure locate rewrite` traces both codes and reports the first routine that differs; with different sources the file search, loop search and fix flags are skipped.

Only subroutines and functions found in both are compared; new helpers and removed routines are skipped. Variables are matched by name, type, kind and size: a COMMON variable matches a module variable of the same name, and function results match whatever their names. Variables found in only one of them are ignored. Variables whose kind changed (`INTEGER(4)` to `INTEGER(8)`) are not matched.

Renamed routines and variables are paired through `[migration]` in the `zure.toml` used for `zure diff` or `zure locate`:

```toml
[migration]
units = { DGEFA = "lu_factor" }      # original name = new name
vars = { "DGEFA:IPVT" = "piv", N = "n_rows" }   # in one routine, or in all
assumed_size = true                  # V(*) rewritten as v(:): compare the elements both record
```

An assumed-size array records only its first `locate.assumed_size` elements, so with `assumed_size = true` it is compared with the whole array on those elements, in the full-value pass only (digests cover different elements): when the digests agree, `zure locate` compares values from the start, and `zure diff --loose` suggests recording both with `--from 1`. Arrays whose size changed otherwise are not matched. A routine or variable of the rewrite that keeps the old name of a renamed one (a compatibility wrapper) is skipped.

### fpm packages

In a directory with `fpm.toml`, `zure init` reads the package: the library sources (`src/` or `library.source-dir`, recursively), the first program (`[[executable]]` or `app/`), `include-dir` and `build.link`. Without dependencies zure compiles the sources itself, so `zure locate` can search files; with dependencies it writes `build = "fpm install --prefix zure-bin"`, and fpm takes each build's compiler and flags from `FPM_FC` / `FPM_FFLAGS`. For traced builds the copy of `fpm.toml` gets `[fortran] implicit-external = true`, as the trace calls have no explicit interface.

### GitHub Actions

[examples/github-actions/zure.yml](examples/github-actions/zure.yml) runs `zure run --json` on every push and pull request, writes the table to the job summary with the `zure locate` report of each drifting build, keeps `zure.json` as an artifact, and fails the job on ZURE. Copy it to `.github/workflows/` next to `zure.toml`.

## Configuration

```toml
[project]
name = "model"
sources = ["src/*.f", "src/*.f90"]   # module dependency order is resolved automatically
include = ["include"]
run = "mpirun -np 4 {exe} \"my input.nml\""  # {exe} is the executable; quotes allowed, `< file` for stdin
inputs = ["my input.nml"]            # copied into the run directory
outputs = [
  "stdout",
  "result.dat",
  { path = "restart.bin", format = "unformatted", dtype = "f64" },
  { path = "field.raw", format = "raw", dtype = "f32" },
  { path = "out.nc", format = "ncdump" },
  { path = "out.h5", filter = "h5dump -d /u {file}" },
]
timeout = 600
env = { OMP_NUM_THREADS = "4" }

# Using an existing build system (runs on a copy of the project, also sets FC/FFLAGS)
# build = "make -B FC={fc} FFLAGS='{flags}'"
# exe = "bin/model"
# exclude = ["data/*"]               # paths not copied

[compilers.flang]
command = "flang-new"                # defaults to the name itself
# mod_flag = "-module-dir"           # .mod output flag (default: working directory)
# preprocess = ["-E", "-cpp"]        # args that print preprocessed source to stdout

[[build]]
compiler = "gfortran"
flags = ["-O0"]
baseline = true

[[build]]
label = "gfortran -O3fm"
compiler = "gfortran"
flags = ["-O3", "-ffast-math", "-march=native"]

[[build]]
compiler = "flang"
flags = ["-O2"]
env = { OMP_NUM_THREADS = "4" }

[[build]]
label = "rewrite"                    # a rewrite of the same program (see below)
compiler = "gfortran"
flags = ["-O0"]
sources = ["new/*.f90"]              # own sources (and `include`) instead of the project's

[compare]
abs_tol = 0.0
rel_tol = 1e-10
ulp_tol = 0
auto_abs = true                      # column max × rel_tol as a lower bound on abs error
precision = "f64"                    # precision for counting ULP (f64 / f32)
ignore = ["elapsed", "^ *date"]

[noise]
runs = 3                             # baseline runs
builds = []                          # builds regarded as equivalent to the baseline
factor = 10.0                        # tolerated multiple of the noise floor

[locate]
ulp_tol = 0                          # ULP regarded as drift in the trace
digest = true                        # record digests first, full values from the first mismatch
trace_limit = 20000000               # max calls recorded as digests
window = 200000                      # calls recorded in full
assumed_size = 1                     # elements recorded from assumed-size (*) arrays (0 to skip)
rank = 0                             # MPI rank to compare
units = []                           # subroutine names to instrument (glob)
skip_files = false
loops = true                         # search loops inside the culprit subroutine
fix = true                           # verify fix flags on the culprit files
fix_flags = []                       # flags to try (default: per compiler)
```

## Verdicts

| verdict | meaning |
|---|---|
| ✓ identical | all values bitwise equal |
| ✓ within tolerance | differences within tolerance |
| ~ within noise | beyond tolerance, but within the baseline's own fluctuation |
| ✗ ZURE | drift beyond noise, or different output structure |
| ! failed | build or run failed |

## Floating-point values

How values are compared, in outputs and in traces:

- `NaN` equals `NaN` (any sign or payload); `NaN` against a number is a drift with infinite error
- `±Inf` equals the same infinity; infinity against a finite value has infinite relative error
- `-0.0` and `+0.0` are equal (digests fold the sign too)
- ULP distance is counted on the ordered bit patterns, across zero and through subnormals, in `f64` or `f32` (`compare.precision`)
- Subnormals flushed to zero (FTZ/DAZ): with `auto_abs`, a value below the column's (or variable's) scale × `rel_tol` passes, and in traces a pair of values both below the smallest normal number passes. Drift caused only by link-time FTZ/DAZ settings is reported by the file search
- Text outputs: `NaN`, `Inf`, `Infinity` (any case), `D` exponents and exponents without a letter (`1.0-100`) are read. `REAL(10)` / `REAL(16)` in traces are compared bitwise

## How locate works

- When baseline and target are built directly with the same compiler, objects with different flags are linked together and ddmin finds the minimal set of files reproducing the drift. Cases caused only by link-time flags (FTZ/DAZ etc.) are detected as well. Skipped when the builds differ in ABI-changing flags (`-fdefault-real-8`, `-r8`, `-i8`, `-flto`, ...); mixes that fail to link or run count as not reproducing
- Entry/exit recording is inserted into each `SUBROUTINE` / `FUNCTION` / `ENTRY` of those files (`PURE`/`ELEMENTAL` excluded; the original sources are not modified)
  - No `USE` or extra files: the code connects through `COMMON` and external subroutines. The runtime is appended to an instrumented file (it uses F2008 intrinsics such as `STORAGE_SIZE`, `TRANSFER` and `NEWUNIT=`)
  - Names are `ZZRT*` and the unit number comes from `NEWUNIT=` (LFortran: the first free unit from 987654). Traced builds drop `-std=` / `-pedantic` / `-Werror`
- What is recorded
  - Real, integer, complex and logical arguments (`intent(out)` at exit only, as are dummies whose first use is an unconditional assignment of the whole variable), COMMON variables, function results
  - Module variables in use (`USE`/`ONLY`/renames resolved), host variables referenced by internal procedures
  - `PRIVATE` module variables and components only inside their module; names shadowed by `BLOCK` / `ASSOCIATE` / `SELECT TYPE` are skipped at a `RETURN` inside them
  - Derived types expanded into numeric components (including `EXTENDS`, two levels deep)
  - `allocatable` / `pointer` / `optional` recorded after checking `ALLOCATED` / `ASSOCIATED` / `PRESENT`
  - The first `assumed_size` elements of assumed-size arrays (`*`)
- Traces are binary. A first pass records only a per-variable digest (position-dependent 64-bit hash) to find the first mismatch (`-0.0` and `+0.0` hash equal, and large arrays are hashed slab by slab without a full copy); from there, `window` records are written in full and compared. Trace integers are fixed at 4 bytes, so `-fdefault-integer-8` / `-i8` builds work too
- The first drifting record is reported
  - Drift at exit: the cause is inside that subroutine
  - Drift at entry: the cause is a value computed earlier by the caller
  - A difference at entry in a variable is ignored if that variable matches at the same call's exit: the value was not used (output-only argument, uninitialized work array)
- Both the first bit difference and the first point beyond tolerance are shown
- Growth: after the first point beyond tolerance zure keeps reading the trace (up to a million more records) and shows how the difference grows as a sparkline of the largest difference so far, relative to each variable's largest value, on a fixed log scale from 1e-16 (`▁`) to 1 (`█`) (exits and loop records; entries hold uninitialized outputs). It tells a difference that grows steadily over many decades (rounding amplified: chaotic or ill-conditioned) from one that jumps at one point (a branch taken differently, a bug) and one that becomes NaN or Inf on one side (`×`):

  ```
  growth: ▂▂▂▂▂▂▂▃▃▃▃▄▄▄▄▅▅▅▆▆▆▆▆▇▇███████  rel 4.2e-16 → 2.0e0
    records 7–50000: grows steadily over 16 decades (rounding amplified: chaotic or ill-conditioned)
  ```
- If instrumentation makes the drift vanish (a heisenbug from changed optimization), zure retries with the culprit files left uninstrumented and shows the drift at the calls into them
- Loop search: when the drift arises inside a subroutine, a record is added after each top-level `DO` loop of it (block and labeled `DO`, shared terminators, after `!$omp end parallel do`), with the subroutine's variables and the locals assigned in its loops, plus one at entry. Only the culprit call is recorded in full; the loop reported is the first after which a differing value has changed, so unused inputs and uninitialized work arrays are not reported. Records sit outside loops, so loop vectorization is kept
- Fix verification: the culprit files (or the culprit subroutine's file) are rebuilt with the target flags plus each candidate flag, the rest unchanged, and the program is run and judged. If no single flag works, all together are tried and reduced to the smallest working set by ddmin. If they do not help (several files drift together, or the caller is the cause) or the culprit file is unknown, the flags are tried on the whole build. With `project.build`, flags are added to the whole build. Candidates: gfortran `-ffp-contract=off`, `-fno-tree-vectorize` (and `-fno-associative-math`, `-fno-reciprocal-math`, `-fno-fast-math` with fast-math); flang `-ffp-contract=off`; ifx/ifort `-fp-model=precise`, `-no-fma`, `-no-vec`; nvfortran `-Mnofma`, `-Kieee`, `-Mnovect`; LFortran `--no-fast-math` (with `--fast`)

The instrumented source can be inspected with `zure instrument <file>`. Work files and the compile cache live in `.zure/`.

`cargo test` includes end-to-end tests that instrument, build and run `tests/corpus` and run `locate` on the examples (`ZURE_TEST_FC` selects the compiler, `ZURE_TEST_LFORTRAN` the LFortran command; skipped if none is found).

## Supported Fortran

zure does not depend on which intrinsic procedures or IEEE modules a program uses: anything the compiler accepts can be built and compared. What matters is what the instrumenter parses and what it records.

- Source: fixed form (`.f`, `.for`, `.ftn`, `.f77`, `.fpp`; 72 columns, wider with `-ffixed-line-length-*`, `-extend-source`, `-Mextend`) and free form; `INCLUDE`, `#include` and `#ifdef` (through the compiler's preprocessor); continuation lines, `;`-separated statements
- Units instrumented: external `SUBROUTINE` / `FUNCTION`, `ENTRY`, module procedures, internal procedures, type-bound procedures, separate module procedures declared `MODULE SUBROUTINE` / `MODULE FUNCTION` in submodules; `RECURSIVE` included, `PURE` / `ELEMENTAL` excluded. Main programs and `BLOCK DATA` are not instrumented
- Constructs handled: `COMMON`, `IMPLICIT` typing, modules (`USE`, `ONLY`, renames, `PRIVATE`), submodules, `BLOCK`, `ASSOCIATE`, `SELECT TYPE` / `SELECT RANK` / `SELECT CASE`, multiple `RETURN`s, `DO CONCURRENT`, OpenMP directives
- Types recorded: `REAL` and `COMPLEX` of any kind, `INTEGER` (1, 2, 4, 8 bytes), `LOGICAL`, derived types expanded into these components; scalars and arrays (explicit-shape, assumed-shape, allocatable, pointer, assumed-size). `CHARACTER`, procedure pointers and `CLASS(*)` are not recorded
- The inserted runtime uses F2003/F2008 features: `GET_ENVIRONMENT_VARIABLE`, `STORAGE_SIZE`, `TRANSFER`, stream I/O and `NEWUNIT=` (a free unit number from 987654 with LFortran)
- Compilers: gfortran, flang, ifx/ifort, nvfortran and LFortran are known (preprocessing and fix flags); any other command works with `[compilers.*]` settings. LFortran needs `--fixed-form` for fixed form and usually `--implicit-interface --implicit-typing` for FORTRAN 77 code; `locate` / `record` with LFortran work on Linux and macOS (on Windows it writes stream files in text mode)

## Limitations

- File search (stage 1) runs only for direct builds where baseline and target use the same compiler
- Inside OpenMP parallel regions, only the master thread's calls are recorded
- Character, procedure pointers and `CLASS(*)` are not recorded
- `MODULE PROCEDURE` bodies of separate module procedures are not instrumented
- An input argument that differs at entry and is then read is reported at entry, even when it is uninitialized memory; so is one whose call never reaches its exit in the trace (control flow diverges first)
- Loops inside `BLOCK` / `ASSOCIATE` / `SELECT`, OpenMP parallel regions (other than combined `parallel do`) and units using OpenACC are not searched; line numbers refer to the preprocessed source for files with `#ifdef`
- `zure diff` needs records of the same sources (or `--loose`) on machines with the same byte order

## Demos

| directory | contents | expected |
|---|---|---|
| `examples/lorenz` | Lorenz equations (chaotic, modules) | ZURE with `-O3 -ffast-math`, reaches `RK4` → `RHS` |
| `examples/heat` | 1D heat conduction (stable, fixed form) | within tolerance (no false positive) |
| `examples/legacy` | coupled map lattice (F77 with heavy COMMON/INCLUDE) | reaches `CALC_FLUX` in `flux.f` |

```sh
cd examples/legacy && zure
```

## License

Apache-2.0
