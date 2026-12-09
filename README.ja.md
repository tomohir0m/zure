# zure

> **zure** (ズレ) — a forensic numerical drift detector for Fortran.

[English](README.md)

同じFortranプログラムを複数のコンパイラ・最適化オプションでビルド・実行し、数値結果のズレを検出して、どのファイル・どのサブルーチンの何回目の呼び出しの、どのループでズレ始めたかまで特定し、ズレを消すコンパイラフラグを検証するTUIツールです。

![zure TUI](docs/tui.svg)

## 特徴

- 既存のプログラムをそのまま使えます。ソース・実行方法・出力ファイルを `zure.toml` に書くだけです
- Make / CMake / fpm など既存のビルドシステムも利用できます（`project.build`）
- 出力を数値として比較します（書式差、`1.0D+00`、`-0.0`、`0.123-100` などを吸収）。テキストのほか、Fortran unformatted（エンディアン・4/8 バイトのレコードマーカー・サブレコードを自動判別）、生バイナリ、NetCDF（`ncdump`）、HDF5（`h5dump`）、任意の変換コマンドに対応しています
- 絶対誤差・相対誤差・ULP で判定します。0 付近の値は列ごとのスケールで判定し（`auto_abs`）、不要な行は正規表現で除外できます
- 基準ビルドの繰り返し実行と「等価ビルド」からノイズ床を推定し、それを超えるズレだけを ZURE と判定します（`run` と `locate` で同じ判定を使います）
- 原因特定（`locate`）
  1. ファイル探索：基準／対象フラグのオブジェクトを混ぜてリンクし、デルタデバッグ（ddmin）でズレを生むソースの最小集合を求めます
  2. サブルーチン追跡：ソースを自動計装し、引数・COMMON・モジュール変数・ホスト変数を入口・出口で記録し、最初にズレた呼び出しを特定します
  3. ループ探索：そのサブルーチンの最上位のループの直後でも記録し、ズレが現れるループを特定します
  4. 対処フラグの検証：原因ファイルを候補フラグ（`-ffp-contract=off`・`-fno-associative-math`・`-fp-model=precise` など）付きで作り直し、ズレを消す最小のフラグの組を示します
- 別マシン間の比較：各マシンで `zure record`、どこかで `zure diff`（旧システムと新システムの比較や、長時間のバッチジョブ向け）
- 固定形式 FORTRAN 77（COMMON、INCLUDE、暗黙の型、文関数、ENTRY、ラベル付き RETURN/END）から現代の Fortran（モジュール、派生型、`allocatable`/`pointer`/`optional`、`contains`）まで対応しています。`#ifdef` を含む `.F`/`.F90` は、ビルドごとのフラグで先に前処理します（モジュールの依存順や型情報の解析も前処理後のソースで行います）。`;` で区切った複文や、ビルドフラグで指定した広い固定形式（`-ffixed-line-length-N`・`-132`・`-extend-source [N]`・`-Mextend`）も扱えます
- OpenMP（マスタースレッドのみ記録）、MPI（ランクごとに別ファイル）でも動作します
- コンパイル結果は内容ハッシュでキャッシュし、依存のないファイルは並列にコンパイルします

## インストール

```sh
cargo install --path .
```

## 使い方

```sh
zure init           # zure.toml の雛形を作成（fpm パッケージでは fpm.toml から）
zure                # TUI（r: 実行, l: 原因特定, p: レポート, q: 終了）
zure run            # 表を出力（ZURE があれば終了コード 1）
zure locate "gfortran -O3fm"
zure report         # zure-report.md を出力
zure record "ifort -O2" -o rec_old   # 計装して実行し、出力とトレースを rec_old/ に保存
zure diff rec_old rec_new            # 2つの記録を比較（ZURE なら終了コード 1）
```

`run`・`locate`・`diff` に `--json` を付けると、結果を JSON で標準出力に出します（進行状況は標準エラー出力）。スクリプトや CI、コーディングエージェントから使えます。有限でない値は文字列 `"NaN"`・`"Infinity"`・`"-Infinity"` で出します。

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

### 別マシン間の比較

ビルドを同じ場所で動かせない場合（新しいシステム、別の場所にあるコンパイラ、バッチジョブ）は、各マシンで記録して比較します。

```sh
# マシン A と B で（ソースと zure.toml は同じもの）
zure record "ifort -O2" -o rec_a
zure record "ifx -O2"   -o rec_b
# rec_a/ と rec_b/ を1か所に集めて
zure diff rec_a rec_b
→ first difference: record 1234: flux.f, subroutine CALC_FLUX (call #3, exit)
  variables: COMMON /STATE/ F
for values, record again on both machines with --from 1234 and diff those records
```

最初の `diff` はダイジェストを比べ、ズレた呼び出しと変数を示します。`--from` を付けて記録し直すと値まで分かります。記録には `manifest.json` と `run/`（出力とトレース）があれば足ります。`build/` は `diff` には不要です。

### 元のコードと書き換えたコードの比較

書き換え（FORTRAN 77 からモダン Fortran への移行、リファクタリング）を確かめるには、旧コードと新コードをそれぞれの `zure.toml` で記録し、`--loose` で比較します。

```sh
zure record "gfortran -O0" -o rec_old      # 旧コードのディレクトリで
zure record "gfortran -O0" -o rec_new      # 新コードのディレクトリで
zure diff rec_old rec_new --loose
loose: 2 units in both
  only in B (skipped): HALVE
→ first difference: record 3: calc.f, subroutine ACC (call #1, exit)
  variables: result ACC
for values, record A again with --from 3 and B with --from 5, and diff those records with --loose
```

1つの `zure.toml` でも同じことができます。`[[build]]` に書き換え版の `sources` を指定すると（上の例）、`zure run` がその出力をベースラインと比べ、`zure locate rewrite` が両方のコードをトレースして、最初にズレたルーチンを報告します。ソースが異なる場合、ファイル探索・ループ探索・対処フラグの検証は行いません。

両方にあるサブルーチンと関数だけを比較し、新しく足した補助ルーチンや削除したルーチンは飛ばします。変数は名前・型・種別（kind）・要素数で対応付けます。COMMON 変数は同じ名前のモジュール変数と対応し、関数の戻り値は名前が違っても対応します。片方にしかない変数は無視します。種別を変えた変数（`INTEGER(4)` から `INTEGER(8)` など）は対応付けられません。

名前を変えたルーチンや変数は、`zure diff` や `zure locate` で使う `zure.toml` の `[migration]` で対応付けます。

```toml
[migration]
units = { DGEFA = "lu_factor" }      # 元の名前 = 新しい名前
vars = { "DGEFA:IPVT" = "piv", N = "n_rows" }   # 1つのルーチン内、またはすべてのルーチン
assumed_size = true                  # V(*) を v(:) に書き換えた配列: 両方が記録する要素を比較
```

大きさ引継ぎ配列は先頭の `locate.assumed_size` 要素だけを記録します。`assumed_size = true` にすると、その要素について配列全体と比べます。比較するのは値を記録するパスだけです（ダイジェストは対象の要素が違うため）。ダイジェストが一致した場合、`zure locate` は先頭から値を比べ、`zure diff --loose` は両方を `--from 1` で記録するよう案内します。それ以外で大きさが変わった配列は対応付けられません。書き換え版で、名前を変えたルーチンや変数の旧名をそのまま使うもの（互換ラッパーなど）は飛ばします。

### fpm パッケージ

`fpm.toml` があるディレクトリで `zure init` を実行すると、パッケージの構成を読み取ります。対象は、ライブラリのソース（`src/` または `library.source-dir` 以下を再帰的に）、最初のプログラム（`[[executable]]` または `app/`）、`include-dir`、`build.link` です。依存パッケージがなければ zure がソースを直接コンパイルするので、`zure locate` のファイル探索も使えます。依存パッケージがあれば `build = "fpm install --prefix zure-bin"` を書き出し、各ビルドのコンパイラとフラグは `FPM_FC` / `FPM_FFLAGS` で fpm に渡します。トレース用のビルドでは、記録用の呼び出しに明示的なインターフェースがないため、コピーした `fpm.toml` に `[fortran] implicit-external = true` を設定します。

### GitHub Actions

[examples/github-actions/zure.yml](examples/github-actions/zure.yml) は、push と pull request のたびに `zure run --json` を実行します。結果の表と、ZURE になったビルドの `zure locate` の結果をジョブのサマリーに書き、`zure.json` を成果物として残し、ZURE があればジョブを失敗させます。`zure.toml` のあるリポジトリの `.github/workflows/` にコピーして使います。

## 設定

```toml
[project]
name = "model"
sources = ["src/*.f", "src/*.f90"]   # モジュール依存順は自動解決
include = ["include"]
run = "mpirun -np 4 {exe} \"my input.nml\""  # {exe} は実行ファイル。引用符可、`< file` で標準入力
inputs = ["my input.nml"]            # 実行ディレクトリにコピー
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

# 既存ビルドシステムを使う場合（プロジェクトのコピー上で実行、FC/FFLAGS も設定）
# build = "make -B FC={fc} FFLAGS='{flags}'"
# exe = "bin/model"
# exclude = ["data/*"]               # コピーしないパス

[compilers.flang]
command = "flang-new"                # 省略時は名前をそのままコマンドとして使う
# mod_flag = "-module-dir"           # .mod 出力先フラグ（省略時は作業ディレクトリ）
# preprocess = ["-E", "-cpp"]        # 前処理結果を標準出力に出す引数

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
label = "rewrite"                    # 同じプログラムの書き換え版（後述）
compiler = "gfortran"
flags = ["-O0"]
sources = ["new/*.f90"]              # プロジェクトの代わりに使う独自のソース（と `include`）

[compare]
abs_tol = 0.0
rel_tol = 1e-10
ulp_tol = 0
auto_abs = true                      # 列の最大値 × rel_tol を絶対誤差の下限にする
precision = "f64"                    # ULP を数える精度 (f64 / f32)
ignore = ["elapsed", "^ *date"]

[noise]
runs = 3                             # 基準ビルドの実行回数
builds = []                          # 基準と等価とみなすビルド
factor = 10.0                        # ノイズ床の何倍まで許容するか

[locate]
ulp_tol = 0                          # 追跡で「ズレ」とみなす ULP
digest = true                        # まずダイジェストだけ記録し、最初の不一致以降を全値で記録
trace_limit = 20000000               # ダイジェストを記録する呼び出し数の上限
window = 200000                      # 全値を記録する呼び出し数
assumed_size = 1                     # 大きさ引継ぎ配列 (*) から記録する要素数（0 で除外）
rank = 0                             # 比較する MPI ランク
units = []                           # 計装するサブルーチン名（glob）
skip_files = false
loops = true                         # 原因サブルーチン内のループを探す
fix = true                           # 原因ファイルで対処フラグを検証する
fix_flags = []                       # 試すフラグ（省略時はコンパイラごとの既定）
```

## 判定

| verdict | 意味 |
|---|---|
| ✓ identical | 全値がビット一致 |
| ✓ within tolerance | 差はあるが許容誤差内 |
| ~ within noise | 許容誤差は超えるが、基準自体の揺らぎの範囲内 |
| ✗ ZURE | ノイズを超えるズレ、または出力構造の違い |
| ! failed | ビルド・実行失敗 |

## 浮動小数点値の扱い

出力とトレースの比較では次のように扱います。

- `NaN` 同士は等しいとみなします（符号・ペイロードは問いません）。`NaN` と数値はズレ（誤差無限大）です
- `±Inf` は同じ符号の無限大と等しく、有限値との比較では相対誤差が無限大になります
- `-0.0` と `+0.0` は等しいとみなします（ダイジェストでも符号を畳み込みます）
- ULP 距離はビット列の順序で数え、ゼロをまたぐ場合や非正規数も連続して数えます（`compare.precision` で `f64` / `f32`）
- 非正規数のゼロ化（FTZ/DAZ）：`auto_abs` が有効なら、列（トレースでは変数）の最大値 × `rel_tol` 未満の差は許容し、トレースでは両方が最小正規数未満の組も許容します。リンク時の FTZ/DAZ 設定だけが原因のズレはファイル探索で報告します
- テキスト出力では `NaN`・`Inf`・`Infinity`（大文字小文字不問）、`D` 指数、文字のない指数（`1.0-100`）を読みます。トレース中の `REAL(10)` / `REAL(16)` はビット単位で比較します

## 原因特定の仕組み

- 基準と対象が同じコンパイラで直接ビルドする場合、フラグ違いのオブジェクトを混ぜてリンクし、ddmin でズレを再現するファイルの最小集合を求めます。リンク時フラグだけが原因（FTZ/DAZ など）の場合も判別します。ABI を変えるフラグ（`-fdefault-real-8`・`-r8`・`-i8`・`-flto` など）がビルド間で異なる場合は行いません。リンクや実行に失敗した組み合わせは「再現しない」として扱います
- 該当ファイルの `SUBROUTINE` / `FUNCTION` / `ENTRY` に入口・出口の記録処理を挿入します（`PURE`/`ELEMENTAL` は除外し、元のソースは変更しません）
  - `USE` や追加ファイルは使わず、`COMMON` と外部サブルーチンで接続します。ランタイムは計装したファイルの末尾に追加します（F2008 の組み込み関数 `STORAGE_SIZE`・`TRANSFER`・`NEWUNIT=` などを使用します）
  - 名前は `ZZRT*`、装置番号は `NEWUNIT=` で確保します（LFortran では 987654 以降の空き番号）。計装ビルドでは `-std=` / `-pedantic` / `-Werror` を外します
- 記録対象は次のとおりです
  - 実数・整数・複素数・論理型の引数（`intent(out)` と、最初の使用が変数全体への無条件の代入である仮引数は出口のみ）、COMMON 変数、関数の戻り値
  - 使用しているモジュール変数（`USE`/`ONLY`/別名を解決）、内部手続きが参照するホスト変数
  - `PRIVATE` のモジュール変数・成分は、そのモジュールの中でだけ記録します。`BLOCK` / `ASSOCIATE` / `SELECT TYPE` で隠された名前は、その中の `RETURN` では記録しません
  - 派生型は数値成分に展開します（`EXTENDS` を含み、2 段まで）
  - `allocatable` / `pointer` / `optional` は `ALLOCATED` / `ASSOCIATED` / `PRESENT` で確認してから記録します
  - 大きさ引継ぎ配列（`*`）は先頭の `assumed_size` 要素を記録します
- トレースはバイナリ形式です。まず変数ごとのダイジェスト（位置依存の 64 ビットハッシュ）だけを記録して最初の不一致を探し（`-0.0` と `+0.0` は同じ値として扱い、大きな配列は全体をコピーせず分割してハッシュします）、その地点から `window` 件だけ全値を記録して比較します。トレースの整数は 4 バイト固定のため、`-fdefault-integer-8` / `-i8` のビルドでも動作します
- 最初にずれた記録を報告します
  - 出口でずれた場合：そのサブルーチン内部が原因です
  - 入口でずれた場合：呼び出し元がその前に計算した値が原因です
  - 入口の差は、その変数が同じ呼び出しの出口で一致すれば無視します。その値は使われていない（出力専用の引数や未初期化の作業配列）と判断できるためです
- 最初のビット差と、許容誤差を初めて超えた地点の両方を表示します
- 誤差の増え方：許容誤差を初めて超えた後もトレースを読み進め（最大100万記録）、それまでの最大の差をスパークラインで示します。縦軸は 1e-16（`▁`）から 1（`█`）までの固定の対数目盛です。差は各変数の最大値に対する相対値で、出口とループ後の記録から取ります（入口には未初期化の出力が入るため）。多くの桁にわたってじわじわ増える（丸め誤差の増幅：カオスや悪条件）のか、ある地点で段差状に跳ねる（分岐の違いやバグ）のか、片方だけ NaN や Inf になる（`×`）のかを見分けます：

  ```
  growth: ▂▂▂▂▂▂▂▃▃▃▃▄▄▄▄▅▅▅▆▆▆▆▆▇▇███████  rel 4.2e-16 → 2.0e0
    records 7–50000: grows steadily over 16 decades (rounding amplified: chaotic or ill-conditioned)
  ```
- 計装でズレが消えた場合（最適化が変わるハイゼンバグ）は、原因ファイルを計装せず周辺だけを計装して再試行し、その呼び出し境界でズレを示します
- ループ探索：サブルーチンの内部でズレた場合、その最上位の `DO` ループ（ブロック `DO`・ラベル付き `DO`・終端の共有・`!$omp end parallel do` の後）の直後に記録を追加します。記録するのはサブルーチンの変数と、ループ内で代入されるローカル変数で、入口でも記録します。原因の呼び出しだけを全値で記録し、ズレている値が変化した最初のループを報告するので、使われない入力や未初期化の作業配列は報告しません。記録はループの外に置くので、ループのベクトル化は保たれます
- 対処フラグの検証：原因ファイル（または原因サブルーチンのファイル）だけを「対象のフラグ＋候補フラグ」で作り直し、ほかはそのままで実行して判定します。単独で効くフラグがなければ全部をまとめて試し、ddmin で効く最小の組に絞ります。効かない場合（複数のファイルが一緒にズレる、呼び出し元が原因など）や原因ファイルが不明な場合は、ビルド全体で試します。`project.build` を使う場合はビルド全体にフラグを足します。候補は gfortran が `-ffp-contract=off`・`-fno-tree-vectorize`（fast-math 時は `-fno-associative-math`・`-fno-reciprocal-math`・`-fno-fast-math` も）、flang が `-ffp-contract=off`、ifx/ifort が `-fp-model=precise`・`-no-fma`・`-no-vec`、nvfortran が `-Mnofma`・`-Kieee`・`-Mnovect`、LFortran が `--no-fast-math`（`--fast` 時）です

計装後のソースは `zure instrument <file>` で確認できます。作業ファイルとコンパイルキャッシュは `.zure/` に置かれます。

`cargo test` には、`tests/corpus` を計装・ビルド・実行し、サンプルで `locate` を走らせる E2E テストが含まれます（コンパイラは `ZURE_TEST_FC`、LFortran のコマンドは `ZURE_TEST_LFORTRAN` で指定します。見つからない場合はスキップします）。

## 対応する Fortran

zure はプログラムが使う組み込み手続きや IEEE モジュールには依存しません。コンパイラが通すものはそのままビルド・比較できます。関係するのは、計装が解析できる構文と記録できる型です。

- ソース：固定形式（`.f`・`.for`・`.ftn`・`.f77`・`.fpp`。72 桁、`-ffixed-line-length-*`・`-extend-source`・`-Mextend` で拡張）と自由形式。`INCLUDE`・`#include`・`#ifdef`（コンパイラのプリプロセッサ経由）、継続行、`;` 区切りの文
- 計装するユニット：外部 `SUBROUTINE` / `FUNCTION`、`ENTRY`、モジュール手続き、内部手続き、型束縛手続き、サブモジュールで `MODULE SUBROUTINE` / `MODULE FUNCTION` と宣言した分離モジュール手続き。`RECURSIVE` は対象、`PURE` / `ELEMENTAL` は対象外。主プログラムと `BLOCK DATA` は計装しません
- 扱える構文：`COMMON`、`IMPLICIT` による型宣言、モジュール（`USE`・`ONLY`・別名・`PRIVATE`）、サブモジュール、`BLOCK`、`ASSOCIATE`、`SELECT TYPE` / `SELECT RANK` / `SELECT CASE`、複数の `RETURN`、`DO CONCURRENT`、OpenMP 指示文
- 記録する型：任意の種別の `REAL`・`COMPLEX`、`INTEGER`（1・2・4・8 バイト）、`LOGICAL`、それらを成分に持つ派生型。スカラーと配列（明示形状・形状引継ぎ・割付け・ポインタ・大きさ引継ぎ）。`CHARACTER`、手続きポインタ、`CLASS(*)` は記録しません
- 挿入するランタイムは F2003/F2008 の機能を使います：`GET_ENVIRONMENT_VARIABLE`、`STORAGE_SIZE`、`TRANSFER`、ストリーム入出力、`NEWUNIT=`（LFortran では 987654 以降の空き装置番号）
- コンパイラ：gfortran・flang・ifx/ifort・nvfortran・LFortran は既知（プリプロセス・修正フラグ）。その他のコマンドも `[compilers.*]` の設定で使えます。LFortran は固定形式に `--fixed-form`、FORTRAN 77 のコードには通常 `--implicit-interface --implicit-typing` が必要です。LFortran での `locate` / `record` は Linux と macOS で動作します（Windows 版はストリームファイルをテキストモードで書くため）

## 制限

- ファイル探索（stage 1）は、直接ビルドで基準と対象が同じコンパイラの場合のみ行います
- OpenMP の並列領域内の呼び出しはマスタースレッド分だけ記録します
- 文字型・手続きポインタ・`CLASS(*)` は記録しません
- 分離モジュール手続きのうち `MODULE PROCEDURE` 形式の本体は計装しません
- 入口で異なる入力引数がその後読まれる場合は、未初期化メモリであっても入口のズレとして報告します。トレース上でその呼び出しが出口に届かない場合（先に制御フローが分かれる場合）も同じです
- `BLOCK` / `ASSOCIATE` / `SELECT` の中、OpenMP の並列領域（`parallel do` の結合形を除く）のループと、OpenACC を使うユニットはループ探索の対象外です。`#ifdef` を含むファイルの行番号は前処理後のソースの行です
- `zure diff` は、同じソース（または `--loose`）で、バイト順の同じマシン同士の記録が対象です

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

Apache-2.0
