<div align="center">
  <img src="assets/icons/icon_256.png" width="128" alt="Spearmint アイコン">
  <h1>Spearmint</h1>
  <p><strong>X68000 時代の 2 画面ファイラに憧れて作った、軽量・高速なネイティブファイルマネージャー。</strong></p>
  <p>
    <a href="https://github.com/mitsuman/spearmint/actions/workflows/ci.yml"><img src="https://github.com/mitsuman/spearmint/actions/workflows/ci.yml/badge.svg?branch=main" alt="CI"></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="License: MIT"></a>
    <a href="https://www.rust-lang.org/"><img src="https://img.shields.io/badge/rust-1.95%2B-orange.svg" alt="Rust 1.95+"></a>
  </p>
</div>

![Spearmint のメイン画面](docs/screenshots/main.png)

Spearmint（スペアミント）は、X68000 の MINT / STF や Windows の AFX に触発された **2 画面・キーボード中心のファイルマネージャー** です。
Electron も WebView も使いません。Rust と egui/eframe で、OS のネイティブウィンドウ上に描画する単一バイナリとして動作します。

## 特徴

- **2 画面ファイラ** — 左右のペインを `Tab` で切り替え、`←` / `→` で隣のペインへ移動。反対側のペインへコピー・移動。端のペインで外側へ押すと親フォルダへ移動します。AFX 風のキー操作を採用しています。
- **AFX 風キー操作** — `H` 履歴ジャンプ、`J` 登録先ジャンプ、`L` 場所ジャンプ、`C` コピー、`M` 移動、`R` 名前変更、`S` ソート、`D` ゴミ箱、`K` 新規フォルダ、`E` 編集、`V` 閲覧、`Q` 終了、`A` マーク反転、`;` 登録先の追加・解除。
- **書庫を仮想フォルダとして閲覧** — ZIP（`.zip` / `.jar` / `.cbz`）、7z、tar、tar.gz / tgz を、読み取り専用のフォルダのように開けます。書庫内のテキスト・画像も内蔵ビューアで表示できます。
- **内蔵テキストビューア / 画像ビューア** — アプリの画面全体を使う非同期ビューア。`Enter` / `V` / `F3` で開き、`Enter` / `Esc` / `V` / `Q` で閉じます。テキストは行番号付きで UTF-8 / Shift_JIS / EUC-JP を自動判定、バイナリは 16 進ダンプ、画像はフィット表示・拡大縮小・スクロールに対応します。
- **軽量・高速** — ディレクトリ読み込みとビューアのデコードは別スレッド、一覧は仮想スクロールで描画。macOS arm64 のリリース実行ファイルは約 8.5 MB です。
- **X68000 へのオマージュ** — 暗い緑黒の画面、ミント / アンバー / サクラの 3 テーマ、ピクセルフォント、CRT スキャンライン、F キーストリップ。
- **ファイル操作** — コピー / 移動（再帰・進捗表示・中止対応）、新規フォルダ、名前変更、OS のゴミ箱へ移動、同名項目の上書き確認・スキップ。ドラッグ＆ドロップでのコピーにも対応。
- **履歴と登録先** — ペインごとのフォルダ履歴（`H`、`Alt+← / →`）と、よく使うフォルダを登録する `J` メニュー。`H` の履歴メニューでは `←` / `→` で左右ペインの履歴を切り替えられます。`;` で現在のフォルダを登録・解除します。登録先は設定に保存されます。
- **選択と検索** — `Space` でマークして次へ、`Shift+Space` で前へ、`A` / `Shift+A` でマーク反転、`Cmd/Ctrl+クリック` で追加、`Shift+クリック` で範囲選択、`F9` で `*.png` のようなパターン選択。コマンドに割り当てられていない英字や日本語 IME の確定文字を入力すると、ファイル名の先頭一致でジャンプします。
- **並べ替え** — `S` のソートメニュー、または列見出しクリックで、名前 / サイズ / 更新日時の昇順・降順に並べ替え。名前は `file2` → `file10` の自然順、ディレクトリは常に先頭です。
- **編集** — UTF-8 テキストを内蔵エディタで編集し、可能な限り原子的に保存します（上限 2 MiB）。
- **便利な表示** — 画面全体に表示する `F1` ヘルプ、隠しファイル切替、空き容量表示、フッターのカーソル位置 / 項目数表示（例: `2/4 項目`。1 始まり、`..` 上では `0/N`）、マーク数、時計、右クリックメニュー、ファイル変更の自動検出（再読み込み）。
- **ネイティブメニューバー（macOS）** — ファイル / 表示 / テーマ / ヘルプに加え、履歴・登録先・場所へのジャンプ。設定（`Cmd+,`）、終了（`Cmd+Q`）、ウインドウを閉じる（`Cmd+W`）にも対応。

| 設定 | 内蔵ビューア（画像） |
| --- | --- |
| ![設定画面](docs/screenshots/settings.png) | ![内蔵ビューア](docs/screenshots/preview.png) |

| 書庫（仮想フォルダ） | 履歴へジャンプ（H） |
| --- | --- |
| ![書庫の仮想フォルダ](docs/screenshots/archive.png) | ![履歴メニュー](docs/screenshots/history.png) |

| 登録先へジャンプ（J） | 内蔵テキストビューア |
| --- | --- |
| ![登録先メニュー](docs/screenshots/favorites.png) | ![テキストビューア](docs/screenshots/text-viewer.png) |

スクリーンショットは動作確認用のデモデータです。

## 使い方

### 移動とジャンプ

| キー | 動作 |
| --- | --- |
| `↑` / `↓` | カーソルを移動 |
| `PgUp` / `PgDn`、`Alt+↑` / `Alt+↓` | ページ単位で移動 |
| `Home` / `End` | 先頭 / 末尾へ |
| `←` / `→` | 左右のペインを移動。端のペインで外側へ押すと親フォルダへ（左ペインで `←`、右ペインで `→`） |
| `Tab` | 左右のペインを切り替え |
| `Backspace` | 親フォルダへ（書庫内はひとつ上の階層へ。書庫のルートでは書庫ファイルがあるフォルダへ） |
| `Enter` | フォルダ・書庫を開く / 通常のファイルを内蔵ビューアで開く / `..` で親へ |
| `Shift+Enter` | フォルダ・書庫を反対側のペインで開く（ファイルなら内蔵ビューア） |
| `Cmd/Ctrl+Enter` | 既定のアプリで開く |
| `Shift+Backspace` | 書庫から出る（書庫ファイルがあるフォルダへ戻る） |
| `H` | 履歴へジャンプ（現在のフォルダを除く、新しい順） |
| `J` | 登録先へジャンプ |
| `L` | 場所（ホーム / ルート / ボリューム / ドライブ）へジャンプ |
| `;` | 現在のフォルダを登録先に追加 / 解除 |
| `Alt+←` / `Alt+→` | 履歴を戻る / 進む |
| `Cmd/Ctrl+L` | パスを入力して移動（`~` と相対パスに対応） |
| `Cmd/Ctrl+Shift+X` | 左右のペインを入れ替え |
| `Cmd/Ctrl+R` | 再読み込み |
| `Cmd/Ctrl+W` | ウインドウを閉じる（未保存の編集や転送中は保護されます） |

各ペインの履歴はセッション内だけ保持します（最大 60 件）。`H` の履歴メニューは、アクティブなペインに履歴があればその履歴から始まります（なければ反対側の履歴を表示）。`←` / `→` で左ペイン / 右ペインの履歴へ切り替えられ、選んだ項目はそのペインをアクティブにして移動します。`J` の登録先は `~/Library/Application Support/Spearmint/config.json` などに保存されます。登録先には最初からホーム / デスクトップ / ダウンロード / ドキュメント（存在するもの）が入っています。

### AFX 操作キー

| キー | 動作 |
| --- | --- |
| `C` | マークした項目（なければカーソル位置）を反対側へコピー |
| `M` | 反対側へ移動 |
| `R` | 名前変更 |
| `S` | ソートメニューを開く |
| `D` | ゴミ箱へ移動（確認あり） |
| `K` | 新しいフォルダ |
| `E` | UTF-8 テキストとして編集 |
| `V` | 内蔵ビューアで開く |
| `Q` | 終了確認 |
| `;` | 現在のフォルダを `J` の登録先に追加 / 解除 |
| `A` / `Shift+A` | ファイル / フォルダも含めたマーク反転 |

書庫内では `C` / `M` / `R` / `D` / `K` / `E` は実行できません（読み取り専用）。`V` / `Enter` での閲覧は可能です。

### ソート

`S` でアクティブなペインのソートメニューを開きます。現在の基準と方向が選択された状態で始まります。

| キー | 動作 |
| --- | --- |
| `↑` / `↓` | 基準を選択（名前 / サイズ / 更新日時） |
| `←` / `→` | 昇順 / 降順 |
| `Enter` | 選択中の内容で適用 |
| `F` / `S` / `T` | 開いているメニューで、名前 / サイズ / 更新日時を即適用 |
| `Esc` | キャンセル |

`S` に続けて `F` / `S` / `T` を押すと、それぞれ名前 / サイズ / 更新日時で即座にソートします（例：`S` → `S` でサイズ順）。方向はメニュー内で選んでいる昇順 / 降順を使います。`S` → `→` → `S` のように、先に方向を変えてから即適用することもできます。

マウスでは行をクリックして基準を選び、`昇順` / `降順` を選んで `適用` を押します。ソートはペインごとに記憶され、設定に保存されます。ディレクトリは常に先頭です。

<img src="docs/screenshots/sort.png" alt="ソートメニュー" width="760">

### マーク

| キー | 動作 |
| --- | --- |
| `Space` / `Shift+Space` | 現在の項目をマークして次へ / 前へ |
| `A` / `Shift+A` | ファイル / フォルダも含めたマーク反転 |
| `Cmd/Ctrl+A` | 表示中の項目をすべてマーク |
| `Cmd/Ctrl+クリック` | マークを追加・解除 |
| `Shift+クリック` | カーソルからクリック位置までをマーク |
| `Esc` | マークを解除 |
| `F9` | パターンでマーク（例: `*.png, *.jpg`） |

### 内蔵ビューア

`V`、`Enter`、`F3` で開きます。アプリの画面全体を使うビューアで、`Enter` / `Esc` / `V` / `Q` で閉じます。書庫内のファイルも閲覧できます。画像ファイルは画像ビューア、それ以外はテキスト / バイナリビューアになります。読み込みは別スレッドで行われ、開いた直後は「読み込み中…」と表示されます。

| キー | 動作 |
| --- | --- |
| `Enter` / `Esc` / `V` / `Q` | ビューアを閉じる |
| `H` `J` `K` `L` / 矢印 | テキスト: スクロール、画像: 移動 |
| `PgUp` / `PgDn` | ページ単位でスクロール |
| `Home` / `End`、`G` / `Shift+G` | 先頭 / 末尾へ |
| `+` / `-` | 画像を拡大 / 縮小 |
| `[` / `]` | 画像をフィット表示 / 100% 表示 |

画像ビューアでは画面右下の `-` `+` `Fit` `100%` ボタンも使えます。画像の移動（`H` `J` `K` `L` / 矢印）は、Fit を解除して拡大表示しているときに有効です。テキストビューアは行番号付きで先頭 512 KiB を表示し、バイナリは先頭 512 バイトを 16 進ダンプします。UTF-8 / Shift_JIS / EUC-JP を自動判定します。

対応する画像形式は PNG / JPEG / GIF（先頭フレーム）/ WebP / BMP / ICO / TIFF / TGA / PNM です。EXIF の回転情報を反映します。SVG はテキストとして表示され、HEIC / AVIF には対応していません。

### F キー（従来からの別名）

| キー | 動作 |
| --- | --- |
| `F1` | ヘルプ |
| `F2` | 名前変更 |
| `F3` | 内蔵ビューア |
| `F4` | 編集 |
| `F5` | 反対側へコピー |
| `F6` | 反対側へ移動 |
| `F7` | 新しいフォルダ |
| `F8` | ゴミ箱へ移動 |
| `F9` | パターンでマーク |
| `F10` | 終了確認 |

Mac では F キーを押すときに `Fn` キーも一緒に押してください。画面上の F キーストリップやボタンはマウスでも操作できます。`Cmd/Ctrl+Shift+N` でも新しいフォルダを作成できます。内蔵エディタでは `Cmd/Ctrl+S` で保存します。未保存のまま閉じようとすると確認があります。

`F1` のヘルプはアプリの画面全体に表示され、`↑` / `↓`、`PgUp` / `PgDn`、`Home` / `End`、`G` / `Shift+G` でスクロールできます。`Enter` / `Esc` / 画面右上の「閉じる」で閉じます。

<img src="docs/screenshots/help.png" alt="ヘルプ画面" width="760">

### 書庫（仮想フォルダ）

- `Enter` で書庫を開くと、パス表示が `.../sample.zip [書庫]` のようになり、書庫内のフォルダを通常のフォルダと同じように移動できます。
- 書庫内の親へは `Backspace`（左ペインでは `←`、右ペインでは `→` でも親へ）。`Shift+Backspace` で書庫から出ます。左右のペイン移動は通常のフォルダと同じです。
- 書庫内のファイルは `Enter` / `V` / `F3` で内蔵ビューアに表示できます。画像も同様です。
- フッターに「書庫内 ・ 読み取り専用」と表示されます。コピー・移動・名前変更・削除・新規フォルダ・編集・ドロップはできません。書庫からの展開（コピーアウト）には未対応です。
- 対応形式は ZIP（`.zip` / `.jar` / `.cbz`）、7z（`.7z`）、tar（`.tar`）、tar.gz（`.tar.gz` / `.tgz`）です。
- ZIP は Deflate / Deflate64 / LZMA / XZ / PPMd、7z は LZMA / LZMA2 / PPMd / Deflate / LZ4 などの一般的な圧縮方式に対応しています。ZIP の BZip2 / Zstd、7z の BZip2 / Zstd / Brotli、RAR / LZH / CAB、tar.bz2 / tar.xz、暗号化された書庫は未対応です。
- 入れ子の書庫を自動で展開することはありません。書庫内の ZIP などは通常のファイルとして扱われます。
- ZIP / tar の日本語ファイル名は UTF-8 / Shift_JIS を自動判定します。
- 終了時に書庫内を開いていた場合、次回はその書庫ファイルがある親フォルダから始まります（書庫内の位置は保存されません）。書庫内のフォルダは `J` に登録できません。
- 書庫内での変更はできないため、書庫の仮想フォルダは読み取り専用です。元の書庫ファイルを変更するには、親フォルダで通常のファイルとして操作してください。

### ダイアログとメニュー

| キー | 動作 |
| --- | --- |
| `Esc` | 閉じる / キャンセル |
| `Enter` | パス・名前・パターンの確定、警告 / ヘルプの終了 |
| `↑` / `↓`、`Home` / `End` | 履歴・登録先・場所メニューの選択 |
| `Enter` / `0`〜`9` | 選択中の項目へ移動 / 行に表示された番号の項目へ移動 |
| `Space` | 登録先メニューで、現在のフォルダを登録・解除 |
| `O` / `S` | 同名項目があるとき、上書き / スキップ |
| `Y` | ゴミ箱への移動、終了の確認 |
| `1` / `2` / `3` | 設定でテーマ切替 |
| `H` / `C` | 設定で隠しファイル / スキャンラインを切替 |
| `↑` / `↓`、`PgUp` / `PgDn` | ヘルプをスクロール |
| `G` / `Shift+G`、`Home` / `End` | ヘルプの先頭 / 末尾へ |

`H` / `J` / `L` / `;` は一覧を表示しているときだけ有効です。名前入力や設定画面では文字入力が優先されます。

### マウス

- 行をダブルクリックで、`Enter` と同じ動作（フォルダ / 書庫を開く、ファイルを閲覧）。
- 行を右クリックで、開く / 閲覧 / 編集 / 既定のアプリで開く / 名前変更 / コピー / 移動 / ゴミ箱 / パスのコピー / Finder（エクスプローラー）で表示。
- ファイルマネージャーなどからペインへファイルをドロップすると、そのフォルダへコピーします（書庫内のペインへはドロップできません）。
- 列見出しのクリックで並べ替え。
- ツールバーの「場所」も `L` と同じメニューを開きます。

### 安全のための挙動

- 削除は **OS のゴミ箱へ移動** で、完全削除ではありません（`D` / `F8` のあと確認あり）。
- ホームディレクトリ、その上位フォルダ、ファイルシステムのルートは、移動・上書き・名前変更・ゴミ箱行きの対象にならないよう保護しています。
- フォルダを自分自身の中へコピー / 移動することはできません。
- 編集の保存は同じフォルダ内の一時ファイルに書いてから置き換えます（シンボリックリンクは参照先へ書き込みます）。
- 転送は中止できます。中止した場合、すでにコピー済みの項目や途中のファイルが残ることがあります。
- 編集に未保存の変更がある状態や転送中は、ウィンドウを閉じても終了しません。
- 書庫の仮想フォルダ内では、コピー・移動・名前変更・削除・新規フォルダ・編集を受け付けません。

## ビルドと実行

### 必要なもの

- Rust **1.95 以上**（stable）
- macOS: Xcode Command Line Tools（ネイティブメニューバーに muda を使用）
- Windows: MSVC Build Tools（Visual Studio の C++ ビルドツール）
- Linux: デスクトップ環境と以下の開発パッケージ

```sh
# Ubuntu / Debian の例
sudo apt-get update
sudo apt-get install -y --no-install-recommends \
  libgl1-mesa-dev libx11-dev libxkbcommon-dev libwayland-dev \
  libxcursor-dev libxrandr-dev libxi-dev libegl1-mesa-dev pkg-config
```

書庫と画像の処理は Rust のクレートで行うため、外部の `unzip` / `7z` コマンドは必要ありません。

```sh
cargo run --release
cargo test --locked
```

### macOS（.app / zip / DMG）

```sh
./scripts/bundle-macos.sh
./scripts/make-dmg.sh

# DMG を作らない場合は zip だけでも配布できます
ditto -c -k --sequesterRsrc --keepParent dist/Spearmint.app dist/Spearmint-macOS.zip
```

- `dist/Spearmint.app` — アイコン入りのアプリバンドル
- `dist/Spearmint-0.2.6-macOS-<arch>.dmg` — アプリケーションへドラッグしてインストールできる DMG（アーキテクチャ名は環境により `arm64` / `x86_64`）
- `dist/Spearmint-macOS.zip` — `.app` をそのまま固めた zip

バンドルはローカル利用向けに ad-hoc 署名します。配布する場合は Apple Developer ID での署名と公証（notarization）を行ってください。
DMG 作成には macOS 標準の `hdiutil` を使います。実行環境によってはディスクイメージ作成が制限されることがあるため、その場合は zip を利用してください。

### Windows

```powershell
cargo build --release
# target\release\spearmint.exe
```

`build.rs` が `assets/icons/icon.ico` を実行ファイルへ埋め込みます。インストーラーは同梱していません。GitHub Actions では `spearmint.exe`・README・LICENSE をまとめた `Spearmint-Windows.zip` を生成します。

### Linux

```sh
cargo build --release
# target/release/spearmint
```

デスクトップエントリを使う場合：

```sh
mkdir -p ~/.local/bin ~/.local/share/applications \
         ~/.local/share/icons/hicolor/128x128/apps
install -m 755 target/release/spearmint ~/.local/bin/spearmint
install -m 644 packaging/spearmint.desktop ~/.local/share/applications/spearmint.desktop
install -m 644 assets/icons/icon_128.png \
  ~/.local/share/icons/hicolor/128x128/apps/spearmint.png
```

### GitHub Actions

`.github/workflows/ci.yml` が `main` への push と pull request で macOS / Ubuntu / Windows のテスト・リリースビルドを行い、次の成果物をアップロードします。同じブランチの古い実行は自動的にキャンセルされます。

- macOS: `Spearmint-macOS.zip`、`Spearmint-0.2.6-macOS-*.dmg`
- Windows: `Spearmint-Windows.zip`
- Linux: `Spearmint-Linux-x86_64.tar.gz`

macOS のジョブは Intel ランナー（`macos-15-intel`）で実行します。Apple Silicon 向けの配布物はローカルで `./scripts/bundle-macos.sh` を実行して作成してください。

## 設定

設定ファイルは次の場所に JSON で保存されます。

| OS | パス |
| --- | --- |
| macOS | `~/Library/Application Support/Spearmint/config.json` |
| Windows | `%APPDATA%\Spearmint\config.json` |
| Linux | `$XDG_CONFIG_HOME/spearmint/config.json`（未設定なら `~/.config/spearmint/config.json`） |

保存する項目：`theme`、`show_hidden`、`scanlines`、`sort_left`、`sort_right`、`left_path`、`right_path`、`jump_dirs`（`J` の登録先）。フォルダ履歴は保存しません。

## 現時点の制限

- ファイルの拡張属性（macOS の Finder タグ、リソースフォーク、quarantine など）や ACL はコピーしません。
- 書庫は読み取り専用で、展開・書庫への書き込み・入れ子書庫の展開には対応していません。対応形式と未対応の圧縮方式は「書庫（仮想フォルダ）」を参照してください。
- 画像ビューアは PNG / JPEG / GIF（先頭フレーム）/ WebP / BMP / ICO / TIFF / TGA / PNM に対応します。SVG はテキスト表示、HEIC / AVIF は未対応です。画像ファイルは 64 MiB 以下、12000 × 12000 ピクセル以下、6400 万画素以下に制限しています。
- テキスト閲覧は先頭 512 KiB、バイナリ閲覧は先頭 512 バイトの 16 進ダンプ、編集は UTF-8 テキストのみで上限 2 MiB です。
- AFX のすべてのキーを再現するものではありません。対応キーは上記の表のとおりで、F キーは従来からの別名として残しています。AFX のコマンドに割り当てた英字は、ファイル名の直接入力（先頭一致ジャンプ）には使えません。
- 履歴はセッション内のみです。書庫内の最後の位置も保存せず、終了時は書庫ファイルの親フォルダとして記録します。
- タブや複数ウィンドウには対応していません。
- macOS 以外での動作は、クロスコンパイルの型チェック（Windows / Linux ターゲットへの `cargo check`）と CI 設定までです。実機での確認は macOS（Apple Silicon）で行っています。
- ネイティブメニューバーは macOS のみです。Windows / Linux ではアプリ内のメニュー、F キー、右クリックメニュー、ショートカットを使います。

## 構成

```text
src/
  main.rs       起動、ウィンドウ設定
  app.rs        2 画面 UI、キー操作、モーダル、ビューア、転送ジョブ
  fs.rs         一覧、コピー / 移動、ゴミ箱、閲覧 / 編集、画像デコード、場所
  archive.rs    仮想フォルダのエンコード、ZIP / 7z / tar の一覧・読み取り
  config.rs     設定の読み書き、登録先の既定値
  menu.rs       macOS ネイティブメニュー
  theme.rs      テーマとフォント
  sprites.rs    ピクセルアイコンとロゴ
assets/
  fonts/        DotGothic16 / Silkscreen（OFL）
  icons/        .icns / .ico / PNG / 実行時用アイコンデータ
scripts/        macOS バンドル・DMG 作成
packaging/      Linux デスクトップエントリ
docs/           README 用スクリーンショット
```

## テスト

```sh
cargo test --locked
```

ファイルシステム操作（コピー、移動、競合、キャンセル、保護パス、Shift_JIS 閲覧、画像デコード）、書庫の一覧・読み取り（ZIP / 7z / tar.gz）、仮想パスのエンコード、読み取り専用ガード、左右矢印のペイン移動 / 端での親移動ポリシー、フッターのカーソル位置、行番号の整形、ソートメニューの選択・方向、履歴メニューのペイン切替、AFX 風のマーク反転、履歴の重複排除、パターンマッチ・表示フォーマットを **31 件** のユニットテストで確認しています。

macOS（Apple Silicon）上では、実際のアプリで次の操作も確認しました：ペイン切替、フッターのカーソル位置表示、`H` 履歴メニューの左右ペイン切替と他ペイン履歴からの移動、`S` ソートメニュー（2打鍵・方向切替・Enter 適用）、`Alt+← / →` の履歴移動、`Shift+Enter` で反対側のペインに開く、`H` / `J` / `L` メニューと `0`〜`9` ジャンプ、`;` による登録 / 解除、書庫の仮想フォルダ移動、書庫内のテキスト・画像ビューア、ビューアの全画面表示・行番号・Enter での終了・スクロール・ズーム・フィット表示、ヘルプの全画面表示・キーボードスクロール・Enter での終了、マーク、コピー、同名項目の上書き / スキップ、新規フォルダ、パターン選択、パス入力、テーマ切替、隠しファイル切替。

## ライセンス

- アプリ本体: [MIT License](LICENSE)
- フォント: [DotGothic16](assets/fonts/DotGothic16-OFL.txt)、[Silkscreen](assets/fonts/Silkscreen-OFL.txt)（どちらも SIL Open Font License 1.1）
