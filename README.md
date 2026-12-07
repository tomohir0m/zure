# zure

> **zure** (ズレ, "drift") — a forensic numerical drift detector for Fortran.

[日本語](README.ja.md)

A TUI tool that builds and runs the same Fortran program with several compilers and optimization flags, detects drift in the numerical results, and pinpoints the file, the subroutine and the call number where the drift begins.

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
- Supports fixed-form FORTRAN 77 (COMMON, INCLUDE, implicit typing, statement functions, ENTRY, labeled RETURN/END) through modern Fortran (modules, derived types, `allocatable`/`pointer`/`optional`, `contains`). `.F`/`.F90` files containing `#ifdef` are preprocessed first, with each build's flags (module order and type information too). `;`-separated statements and wide fixed form (`-ffixed-line-length-N`, `-132`, `-extend-source [N]`, `-Mextend` in the build flags) are handled
- Works with OpenMP (master thread only is recorded) and MPI (one file per rank)
- Compiled objects are cached by content hash, and independent files are compiled in parallel

## Install

```sh
cargo install --path .
```

## Usage

```sh
zure init           # create a zure.toml template
zure                # TUI (r: run, l: locate, p: report, q: quit)
zure run            # print the table (exit code 1 if any ZURE)
zure locate "gfortran -O3fm"
zure report         # write zure-report.md
```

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
hint: FMA contraction changes rounding; try -ffp-contract=off for CALC_FLUX
```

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
```

## Verdicts

| verdict | meaning |
|---|---|
| ✓ identical | all values bitwise equal |
| ✓ within tolerance | differences within tolerance |
| ~ within noise | beyond tolerance, but within the baseline's own fluctuation |
| ✗ ZURE | drift beyond noise, or different output structure |
| ! failed | build or run failed |

## How locate works

- When baseline and target are built directly with the same compiler, objects with different flags are linked together and ddmin finds the minimal set of files reproducing the drift. Cases caused only by link-time flags (FTZ/DAZ etc.) are detected as well. Skipped when the builds differ in ABI-changing flags (`-fdefault-real-8`, `-r8`, `-i8`, `-flto`, ...); mixes that fail to link or run count as not reproducing
- Entry/exit recording is inserted into each `SUBROUTINE` / `FUNCTION` / `ENTRY` of those files (`PURE`/`ELEMENTAL` excluded; the original sources are not modified)
  - No `USE` or extra files: the code connects through `COMMON` and external subroutines. The runtime is appended to an instrumented file (it uses F2008 intrinsics such as `STORAGE_SIZE`, `TRANSFER` and `NEWUNIT=`)
  - Names are `ZZRT*` and the unit number comes from `NEWUNIT=`. Traced builds drop `-std=` / `-pedantic` / `-Werror`
- What is recorded
  - Real, integer, complex and logical arguments (`intent(out)` at exit only), COMMON variables, function results
  - Module variables in use (`USE`/`ONLY`/renames resolved), host variables referenced by internal procedures
  - `PRIVATE` module variables and components only inside their module; names shadowed by `BLOCK` / `ASSOCIATE` / `SELECT TYPE` are skipped at a `RETURN` inside them
  - Derived types expanded into numeric components (including `EXTENDS`, two levels deep)
  - `allocatable` / `pointer` / `optional` recorded after checking `ALLOCATED` / `ASSOCIATED` / `PRESENT`
  - The first `assumed_size` elements of assumed-size arrays (`*`)
- Traces are binary. A first pass records only a per-variable digest (position-dependent 64-bit hash) to find the first mismatch (`-0.0` and `+0.0` hash equal, and large arrays are hashed slab by slab without a full copy); from there, `window` records are written in full and compared. Trace integers are fixed at 4 bytes, so `-fdefault-integer-8` / `-i8` builds work too
- The first drifting record is reported
  - Drift at exit: the cause is inside that subroutine
  - Drift at entry: the cause is a value computed earlier by the caller
  - A difference at entry is ignored if the same call's exit (and every record in between) matches: the value was not used (output-only argument, uninitialized work array)
- Both the first bit difference and the first point beyond tolerance are shown
- If instrumentation makes the drift vanish (a heisenbug from changed optimization), zure retries with the culprit files left uninstrumented and shows the drift at the calls into them

The instrumented source can be inspected with `zure instrument <file>`. Work files and the compile cache live in `.zure/`.

`cargo test` includes end-to-end tests that instrument, build and run `tests/corpus` and run `locate` on the examples (`ZURE_TEST_FC` selects the compiler; skipped if none is found).

## Limitations

- File search (stage 1) runs only for direct builds where baseline and target use the same compiler
- Inside OpenMP parallel regions, only the master thread's calls are recorded
- Character, procedure pointers and `CLASS(*)` are not recorded
- `MODULE PROCEDURE` bodies of separate module procedures are not instrumented
- An input argument that differs at entry and is then read is reported at entry, even when it is uninitialized memory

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
