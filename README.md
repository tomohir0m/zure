# zure

> **zure** (ズレ) — a forensic numerical drift detector for Fortran.

同じFortranプログラムを複数のコンパイラ・最適化オプションでビルド・実行し、数値結果のズレを検出して、どのファイル・どのサブルーチンの何回目の呼び出しでズレ始めたかまで特定するTUIツール。

## 特徴

- 既存プログラムをそのまま使う。ソース・実行方法・出力ファイルを `zure.toml` に書くだけ
- 出力を数値として比較（書式差、`1.0D+00`、`-0.0`、`0.123-100` などを吸収）
- 絶対誤差・相対誤差・ULP で判定。不要な行は正規表現で除外
- 基準ビルドの繰り返し実行と「等価ビルド」からノイズ床を推定し、それを超えるズレだけを ZURE と判定
- 原因特定（`locate`）
  1. ファイル二分：基準／対象フラグのオブジェクトを混ぜてリンクし、ズレを生むソースを絞り込む
  2. サブルーチン追跡：ソースを自動計装し、引数と COMMON 変数を入口・出口で記録、最初にズレた呼び出しを特定
- 固定形式 FORTRAN 77（COMMON、INCLUDE、暗黙の型、文関数、ラベル付き RETURN/END）から現代の Fortran（モジュール、`contains`、`intent`）まで対応

## インストール

```sh
cargo install --path .
```

## 使い方

```sh
zure init           # zure.toml の雛形を作成
zure                # TUI（r: 実行, l: 原因特定, p: レポート, q: 終了）
zure run            # 表を出力（ZURE があれば終了コード 1）
zure locate "gfortran -O3fm"
zure report         # zure-report.md を出力
```

```
$ zure run
build           max_rel_err    max_ulp  verdict
gfortran -O0              -          -  baseline
gfortran -O2            0.0          0  ✓ identical
gfortran -O3fm       6.2e-1     6.7e15  ✗ ZURE

$ zure locate "gfortran -O3fm"
stage 1: file bisection
  main.f -> ok
  flux.f -> ZURE
  update.f -> ok
stage 2: subroutine trace
files: flux.f
→ first zure: flux.f, subroutine CALC_FLUX (call #3, exit)
  variable: COMMON /STATE/ F(2)
  baseline = 8.388084005544347e-1
  target   = 8.388084005544346e-1
  rel = 1.3e-16, ulp = 1, 15 value(s) differ
  origin: inside CALC_FLUX (between entry and return)
→ first beyond tolerance: flux.f, subroutine CALC_FLUX (call #41, exit)
  ...
hint: FMA contraction changes rounding; try -ffp-contract=off for CALC_FLUX
```

## 設定

```toml
[project]
name = "model"
sources = ["src/*.f", "src/*.f90"]   # モジュール依存順は自動解決
include = ["include"]
run = "{exe} input.nml"              # {exe} はビルドした実行ファイル
inputs = ["input.nml"]               # 実行ディレクトリにコピー
outputs = ["stdout", "result.dat"]   # 比較対象
timeout = 600

[compilers.flang]
command = "flang-new"                # 省略時は名前をそのままコマンドとして使う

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
precision = "f64"                    # ULP を数える精度 (f64 / f32)
ignore = ["elapsed", "^ *date"]

[noise]
runs = 3                             # 基準ビルドの実行回数
builds = []                          # 基準と等価とみなすビルド
factor = 10.0                        # ノイズ床の何倍まで許容するか

[locate]
ulp_tol = 0                          # 追跡で「ズレ」とみなす ULP
trace_limit = 2000000                # 記録する呼び出し数の上限
units = []                           # 計装するサブルーチン名（glob）
skip_files = false
```

## 判定

| verdict | 意味 |
|---|---|
| ✓ identical | 全値がビット一致 |
| ✓ within tolerance | 差はあるが許容誤差内 |
| ~ within noise | 許容誤差は超えるが、基準自体の揺らぎの範囲内 |
| ✗ ZURE | ノイズを超えるズレ、または出力構造の違い |
| ! failed | ビルド・実行失敗 |

## 原因特定の仕組み

- 基準と対象が同じコンパイラなら、ファイルごとにフラグを入れ替えてズレを再現するファイルを探す（単独で再現しなければ複数ファイルの最小集合を探索）
- 該当ファイルの `SUBROUTINE` / `FUNCTION` に `USE ZURE_RT` と入口・出口の記録処理を挿入（`PURE`/`ELEMENTAL` は除外、元のソースは変更しない）
- 記録対象：実数・整数・複素数の引数（`intent(out)` は出口のみ）、COMMON 変数、関数の戻り値。大きさ引継ぎ配列（`*`）・`allocatable`/`pointer`/`optional`・手続き引数は除外
- 両者のトレースを先頭から比べ、最初に値がずれた記録を報告
  - 出口でずれた → そのサブルーチン内部が原因
  - 入口でずれた → 呼び出し元がその前に計算した値が原因
- 最初のビット差と、許容誤差を初めて超えた地点を両方表示

計装後のソースは `zure instrument <file>` で確認できる。作業ファイルは `.zure/` に置かれる。

## デモ

| ディレクトリ | 内容 | 期待結果 |
|---|---|---|
| `examples/lorenz` | ローレンツ方程式（カオス、モジュール） | `-O3 -ffast-math` で ZURE、`RK4` → `RHS` に到達 |
| `examples/heat` | 1次元熱伝導（安定、固定形式） | 許容誤差内（誤検知しない） |
| `examples/legacy` | 結合写像格子（COMMON/INCLUDE 多用の F77） | `flux.f` の `CALC_FLUX` に到達 |

```sh
cd examples/legacy && zure
```

## ライセンス

MIT
