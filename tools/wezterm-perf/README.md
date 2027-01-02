# WezTerm の GUI 性能計測

Windows または macOS で実際の WezTerm の GUI を起動し、操作ごとの処理時間、メモリ使用量、CPU 使用率を計測する。Python 3.10 以上の標準ライブラリだけを使う。以下のコマンドは Windows の例で、リポジトリ直下の PowerShell で実行する。macOS での違いは「macOS で計測する」に示す。

## 最初の実行

```powershell
python tools/wezterm-perf/bench.py --quick
```

既定の対象は `target/release/wezterm-gui.exe` である。ビルド済みの別の実行ファイルを使う場合は `--gui C:\usr\wezterm\wezterm-gui.exe` を指定する。新しくビルドする場合は、通常の Windows 向けビルド環境で `cargo build --locked --release -p wezterm-gui` を実行する。

終了時に表示される HTML をブラウザーで開く。ファイル名の既定値は `target/wezterm-perf-YYYYMMDD-HHMMSS.html` である。HTML に全データが埋め込まれるため、オフラインでも JavaScript が有効なブラウザーで閲覧できる。操作名をクリックすると、試行ごとの数値と起動からのメモリ推移が表示される。同名の CSV に各試行の要約、JSON に時間の標本とメモリ推移を含む全データが保存される。

`--quick` は動作確認用の 27 条件である。通常は 78 条件を各 1 回実行する。試行ごとに別の Windows デスクトップ、新しい GUI プロセス、一時的な Lua 設定、出力用の Python プロセスが使われる。普段のウィンドウ、設定ファイル、履歴は使わない。GUI の描画がログで確認できない場合は失敗として記録される。

## macOS で計測する

```sh
cargo build --locked --release -p wezterm-gui
python3 tools/wezterm-perf/bench.py --quick
python3 tools/wezterm-perf/bench.py --baseline /path/to/old/wezterm-gui --repeat 3 --output target/compare.html
```

| 項目 | Windows | macOS |
|---|---|---|
| 既定の対象 | `target/release/wezterm-gui.exe` | `target/release/wezterm-gui` |
| ウィンドウ | 別のデスクトップに隔離 | 普段の画面に表示 |
| `private` の値 | Private Bytes | `proc_pid_rusage` の `phys_footprint` |
| `rss` の値 | Working Set | 常駐サイズ (RSS) |
| `peak_rss` | あり | 同じ API に該当する値がないため空欄 |
| CPU 時間 | `GetProcessTimes` | `proc_pid_rusage`。Mach の時間単位から秒に換算 |
| 描画方式 | `egl` (既定)、`wgl`、`webgpu` | `cgl` (既定)、`egl`、`webgpu` |
| `fonts` のフォント | Consolas、MS Gothic、Yu Gothic、Segoe UI Emoji | Menlo、Hiragino Sans、Hiragino Mincho ProN、Apple Color Emoji |

- ウィンドウが画面に現れ、キーボードのフォーカスを奪うことがある。計測中は操作しない。画面をロックしない。画面のスリープは `caffeinate` で防ぐ。
- `phys_footprint` は圧縮されたメモリを含む。定義が違うため Private Bytes と値を比べない。
- `--renderer egl` は実行ファイルと同じフォルダーに `libEGL.dylib` がある場合だけ ANGLE を使う。ない場合は CGL になる。実際の描画方式はレポート末尾で確認する。

## 測定例

### ビルドを比較する

```powershell
python tools/wezterm-perf/bench.py --list
python tools/wezterm-perf/bench.py --baseline C:\usr\wezterm\wezterm-gui.exe --gui target/release/wezterm-gui.exe --output target/compare.html
```

`--list` では実行予定の条件と試行数だけが表示される。比較時は同じ条件で基準と対象が連続して実行される。`--repeat 3` なら 2 回目に条件順とビルド順が反転し、3 回目に元の順序に戻る。通常の 78 条件を 2 ビルドで 3 回ずつ測ると 468 試行になる。

ビルド前後を比較する場合は古い実行ファイルを別の場所に保存し、同じ描画用 DLL と ConPTY を使う。各ビルドの実行ファイル名、SHA-256、実行時バージョン、実際の描画方式をレポート末尾で確認する。作業ツリーの HEAD とバイナリのバージョンは一致しないことがある。

### 履歴が満杯のときだけ比較する

```powershell
python tools/wezterm-perf/bench.py --baseline C:\usr\wezterm\wezterm-gui.exe --cases probe --probes C --tabs 8,16 --history 30000 --repeat 3
```

### タブ数と履歴上限を独立に増やす

```powershell
python tools/wezterm-perf/bench.py --cases switch title --tabs 4,8,16,32 --history 3500,30000,100000 --seconds 8
```

`--tabs` と `--history` の全組み合わせが測定される。32 タブで各 100,000 行の場合、保持する履歴は合計 320 万行になる。メモリに余裕がある環境で実行する。

### 履歴の上限を固定して出力を増やす

```powershell
python tools/wezterm-perf/bench.py --cases ascii ansi split --lines 1000,30000,100000 --history 30000
```

### 高速化ごとの効果を確認する

```powershell
# 裏タブの大量出力中に入力応答が悪化しないか
python tools/wezterm-perf/bench.py --baseline C:\usr\wezterm\wezterm-gui.exe --cases echo --tabs 4,8 --repeat 3 --timeout 30
# 描画、設定の再適用、タブの開閉、複数の属性を持つ履歴
python tools/wezterm-perf/bench.py --baseline C:\usr\wezterm\wezterm-gui.exe --cases scroll reload churn styled --repeat 3
```

`echo` は裏タブの出力が 1 行も進まない場合に `Background output stalled` として失敗する。失敗した試行も性能悪化の結果として扱う。どの操作でも GUI の Private Bytes が 4 GiB を超えると、PC のメモリを使い切る前に中断して失敗にする。

### メモリの使い方を比較する

```powershell
python tools/wezterm-perf/bench.py --baseline C:\usr\wezterm\wezterm-gui.exe --cases fill clear sync fonts --repeat 3
```

| 操作 | 見る値 | わかること |
|---|---|---|
| `fill` | Private、増加 | 満杯の履歴が使う量。履歴の領域を倍々に広げるビルドでは、表示行数によって使われない領域の大きさが変わる。1 つの行数だけで比べると見落とすため 25、30、35、40 行で測る。30 行は履歴 30,000 行で無駄が最も小さくなる条件である |
| `clear` | 増加 | 履歴を消した後も返却されない量。最大増加は消す直前の満杯の状態を示す |
| `sync` | 最大増加 | 同期出力 (DEC 2026) の終了を待つ間に溜まる量。増加は適用後に残る量を示す |
| `fonts` | Private | システムフォントを読み込んだ状態の使用量。標準のフォントは WezTerm に内蔵されているため、他の操作では差が出ない |

`fill` と `clear` では、履歴の領域を起動時にまとめて確保するビルドほど増加が小さく見える。準備完了の時点で確保が済んでいるためである。ビルド間の比較には Private も使う。

### 中断した測定を読む

```powershell
python tools/wezterm-perf/bench.py --render target/compare.json --output target/partial.html
```

JSON は試行ごとに更新される。Ctrl+C で中断した場合も完了分の HTML と CSV が出力される。`--render` を使うと既存の JSON から HTML と CSV を再生成できる。計測を伴わない再生成は Windows と macOS 以外でも動作する。出力先には新しい名前を指定する。試行に失敗や未実施がある場合、終了コードは 1 になる。

## 操作と指標

| `--cases` | 操作 | 表の時間 |
|---|---|---|
| `startup` | 1 タブの起動 | 起動指示から Python の準備完了マーカーを検知するまで |
| `ascii` | 連番入り ASCII ログ | 開始指示から最終マーカーの検知まで |
| `ansi` | ANSI 色、太字、日本語のログ | 同上 |
| `split` | 4 分割で同時に色付き日本語ログを出力 | 全ペインの完了まで |
| `tui` | カーソルを移動し 24 行を 1,000 回更新 | 全更新命令の処理時間 |
| `probe` | 先頭タブを止めた状態で A から F の条件を測定 | 50 ms タイマーの超過時間 p95 |
| `switch` | 先頭以外のタブで出力中に 100 ms 間隔でタブを順に選択 | `activate()` から対象タブの `format-window-title` までの p95 |
| `title` | 裏タブの出力を停止した場合と継続した場合に、50 ms 間隔で先頭タブのタイトルを変更 | `set_title()` から指定タイトルの `format-window-title` までの p95 |
| `resize` | 1 タブに 95 桁のログ (単色の ASCII または色付き日本語) を投入し、元の幅と 75% 幅を往復 | `set_inner_size()` から指定幅の `window-resized` までの p95 |
| `echo` | 先頭タブへ 50 ms 間隔で 1 行ずつ入力する。裏タブの出力を停止した場合と、無制限に出力させた場合を測る | `send_text()` から子プロセスの返答による `user-var-changed` までの p95 |
| `scroll` | 色付き日本語の履歴を 50 ms 間隔で 1 ページずつ、10 ページごとに向きを変えて往復 | 計測区間内の描画時間の p95 |
| `styled` | 色付き日本語の履歴を全タブで保持 | 50 ms タイマーの超過時間 p95。主にメモリを比較する |
| `reload` | 設定の上書きを 50 ms 間隔で変更 | `set_config_overrides()` から対応する `window-config-reloaded` までの p95 |
| `churn` | 履歴上限 + 100 行を出力して終了するタブを 10 回開閉 | タブの生成要求から閉じるまでの p95 |
| `fill` | 表示行数を変えて全タブの履歴を同時に満杯にする | 開始指示から全タブの完了まで。主にメモリを比較する |
| `clear` | 全タブの履歴を満杯にしてから消去 (`CSI 3 J`) | 消去の指示から全タブの履歴がなくなるまで |
| `sync` | 1 回の同期出力で 200,000 行を出力 | 開始指示から最終マーカーの検知まで |
| `fonts` | Consolas、MS Gothic、Yu Gothic、Segoe UI Emoji を指定し、標準、太字、斜体で英数字、日本語、絵文字を表示 | 同上 |

`probe` は提供された `wezterm_probe.py` の 6 条件を移植した。独自のタイトルコールバックは登録されない。タブ名を非表示にする条件ではタブバーを維持して `show_tabs_in_tab_bar` だけが無効になる。

| `--probes` | タブ数 | 各タブの初期出力 | 裏タブの継続出力 | タブ名 |
|---|---:|---:|---|---|
| A | 1 | 100 行 | なし | 表示 |
| B | 指定数 | 100 行 | なし | 表示 |
| C | 指定数 | 上限 + 100 行 | なし | 表示 |
| D | 指定数 | 上限 + 100 行 | あり | 表示 |
| E | 指定数 | 上限 + 100 行 | あり | 非表示 |
| F | 指定数 | 上限 + 100 行 | なし | 非表示 |

## 計測値の読み方

- 既定は 100 列 × 30 行 (`fill` を除く)、フォントサイズ 12、最大 120 fps、OpenGL + EGL である。`--renderer wgl` または `--renderer webgpu` も選べる。EGL の初期化に失敗したときは WGL が使われる場合がある。
- 通常のタブ数は 4、8、16、履歴上限は 3,500 行と 30,000 行である。`--lines` は `ascii`、`ansi`、`split` の 1 ペインあたりの出力行数で、既定値は 30,000 行である。この 3 操作と `startup`、`tui`、`echo`、`scroll`、`styled`、`reload`、`churn`、`fill`、`clear`、`fonts` では、指定した履歴上限の最大値を使う。`sync` は履歴の影響を抑えるため最小値を使う。`fill` と `clear` のタブ数は指定した最大値である。
- `echo` を除く継続出力時は先頭以外の各タブへ約 50 ms ごとに 50 行を送る。履歴投入後に 1 秒間待ってから測る。出力が進んだことを各ペインの行位置で確認する。計測区間は `--seconds` で指定する。既定は 5 秒である。起動や履歴投入を含む 1 試行の制限時間は `--timeout` で変更できる。既定は 120 秒である。
- 所要時間には PTY とマーカー検知の待ち時間が含まれる。画面データは約 10 ms 間隔で確認する。短い出力では検知間隔の影響が大きい。TUI の更新回数は表示フレーム数と異なる。タブ切り替えとタイトル変更の時間はディスプレイに表示される前のコールバックで確定する。
- p95 は各試行で昇順に並べた標本数の 95% を切り上げた順位の値である。HTML の比較表には各試行で求めた値の中央値が表示される。差は `(対象 / 基準 - 1) × 100` で計算する。基準値が 0 または測定回数が不足しているときは差を表示しない。
- メモリは GUI 単体の Private Bytes と Working Set (WS) を MiB で示す。完了から約 0.5 秒後の値と、起動からその時点までのピークを記録する。メモリ推移は約 50 ms 間隔で採取する。子プロセスや GPU の使用量は別に集計していない。
- 描画時間はすべての操作で記録する。計測区間内の `paint_impl` の処理時間であり、表示されるまでの時間は含まない。デバッグログから取得するため、ログ出力の負荷は両ビルドに等しくかかる。
- `growth` (計測中の Private 増加) は準備完了から処理完了の約 0.5 秒後までの差である。`churn` ではタブを閉じた後に残ったメモリの目安になる。
- `growth_peak` (計測中の Private 最大増加) は準備完了から処理完了までの最大値と準備完了時の差である。約 50 ms 間隔の標本から求めるため、それより短い変化は捉えられないことがある。起動時のピークは含まない。
- タイマー超過は Windows のタイマー精度に左右され、正常時はどのビルドでも約 15 ms になる。`probe` と `styled` では GUI スレッドの停止の検出に使い、小さな速度差の判定には使わない。`echo` の正常値も約 16 ms で、同様に悪化の検出に使う。
- `echo` の無制限出力では処理が速いビルドほど裏タブの出力量も増える。処理量 / 秒 (裏タブ全体の行数) と合わせて比較する。
- CPU は操作区間の GUI のカーネル時間とユーザー時間の合計を経過時間で割った値である。論理 CPU 1 個を使い切ると 100% で、並列処理では 100% を超える。0.1 秒未満の区間は空欄になる。
- レポートを共有する際は GPU 名、ドライバーバージョン、失敗時のログに含まれるパスを確認する。長期保存する結果は `cargo clean` の対象外に保存する。

## テスト

```powershell
python -m unittest discover -s tools/wezterm-perf -v
python tools/wezterm-perf/bench.py --quick
```

1 行目でケース生成、統計、異常系、HTML と CSV の出力をテストする。2 行目で実際の GUI を使って動作を確認する。
