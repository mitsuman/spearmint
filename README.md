<div align="center">
  <img src="assets/icons/icon_256.png" width="128" alt="Spearmint アイコン">
  <h1>Spearmint</h1>
  <p><strong>X68000 時代の 2 画面ファイラに憧れて作った、軽量・高速なネイティブファイルマネージャー。</strong></p>
</div>

![Spearmint のメイン画面](docs/screenshots/main.png)

Spearmint（スペアミント）は、X68000 の MINT / STF や Windows の AFX のような **2 画面・キーボード中心のファイル操作感** を、現代の Mac / Windows / Linux で使えるようにしたオリジナルのファイラです。
Electron も WebView も使いません。Rust と egui/eframe で、OS のネイティブウィンドウ上に描画する単一バイナリとして動作します。macOS を主なターゲットにしています。

## 特徴

- **2 画面ファイラ** — 左右のペインを `Tab` で切り替え、反対側のペインへコピー / 移動。操作はキーボードだけで完結します。
- **軽量・高速** — ディレクトリ読み込みは別スレッド、一覧は仮想スクロールで描画。大量のファイルがあるフォルダでも画面が固まりません。macOS arm64 のリリースビルドは約 7.6 MB です。
- **X68000 へのオマージュ** — 暗い緑黒の画面、ミント / アンバー / サクラの 3 テーマ、ピクセルフォント、CRT スキャンライン、F キーストリップ。
- **ファイル操作** — コピー / 移動（再帰・進捗表示・中止対応）、新規フォルダ、名前変更、OS のゴミ箱へ移動、同名項目の上書き確認・スキップ。ドラッグ＆ドロップでのコピーにも対応。
- **ナビゲーション** — 親フォルダへ、パス入力（`~` と相対パス対応）、ホーム / ルート / ボリューム / ドライブへのジャンプ、履歴に頼らないシンプルな操作。
- **選択と検索** — `Space` でマークして次へ、`Cmd/Ctrl+クリック` で追加、`Shift+クリック` で範囲選択、`Cmd/Ctrl+A` で全選択、`F9` で `*.png` のようなパターン選択。文字を入力するとファイル名の先頭一致でジャンプします（日本語 IME の確定文字にも対応）。
- **並べ替え** — 名前 / サイズ / 日時の列見出しクリックで並べ替え。名前は `file2` → `file10` の自然順、ディレクトリは常に先頭です。
- **閲覧と編集** — `F3` でテキスト（UTF-8 / Shift_JIS / EUC-JP を自動判定）またはバイナリの 16 進ダンプを表示。`F4` で UTF-8 テキストを編集し、可能な限り原子的に保存します。
- **便利な表示** — 隠しファイル切替、空き容量表示、件数 / マーク数表示、時計、右クリックメニュー、ファイル変更の自動検出（再読み込み）。
- **ネイティブメニューバー（macOS）** — ファイル / 表示 / テーマ / ヘルプをメニューバーから操作。設定（`Cmd+,`）、終了（`Cmd+Q`）、ウインドウを閉じる（`Cmd+W`）にも対応。
- **設定は自動保存** — テーマ、隠しファイル表示、スキャンライン、並べ替え、最後に開いていた左右のフォルダを記憶します。

| 設定 | 閲覧 |
| --- | --- |
| ![設定画面](docs/screenshots/settings.png) | ![閲覧画面](docs/screenshots/preview.png) |

## 使い方

### キーボードショートカット

| キー | 動作 |
| --- | --- |
| `↑` / `↓` | カーソルを移動 |
| `PgUp` / `PgDn` | ページ単位で移動 |
| `Home` / `End` | 先頭 / 末尾へ |
| `Tab` | 左右のペインを切り替え |
| `Enter` | フォルダを開く / ファイルを既定のアプリで開く |
| `Backspace` | 親フォルダへ |
| `Cmd/Ctrl+L` | パスを入力して移動 |
| `Space` | 現在の項目をマークして次へ |
| `Cmd/Ctrl+クリック` | マークを追加・解除 |
| `Shift+クリック` | カーソルからクリック位置までをマーク |
| `Cmd/Ctrl+A` | 表示中の項目をすべてマーク |
| `Esc` | マークを解除 |
| `F1` | ヘルプ |
| `F2` | 名前変更 |
| `F3` | 閲覧 |
| `F4` | 編集（UTF-8） |
| `F5` | 反対側のペインへコピー |
| `F6` | 反対側のペインへ移動 |
| `F7` | 新しいフォルダ |
| `F8` | ゴミ箱へ移動 |
| `F9` | パターンでマーク（`*.png, *.jpg` など） |
| `F10` | 終了確認 |
| `Cmd/Ctrl+Shift+X` | 左右のペインを入れ替え |
| `Cmd/Ctrl+Shift+H` | 隠しファイルの表示切替 |
| `Cmd/Ctrl+Shift+N` | 新しいフォルダ |
| `Cmd/Ctrl+R` | 再読み込み |
| `Cmd/Ctrl+,` | 設定 |
| `Cmd/Ctrl+Q` | 終了（`Cmd` は Mac、`Ctrl` は Windows / Linux） |
| `Cmd/Ctrl+W` | ウインドウを閉じる（未保存の編集や転送中は保護されます） |

Mac では `F1`〜`F10` を押すときに `Fn` キーも一緒に押してください。画面上の F キーストリップやボタンはマウスでも操作できます。

### ダイアログのキー

| キー | 動作 |
| --- | --- |
| `Esc` | 閉じる / キャンセル |
| `O` / `S` | 同名項目があるとき、上書き / スキップ |
| `Y` | ゴミ箱への移動、終了の確認 |
| `1` / `2` / `3` | 設定ではテーマ切替、場所ダイアログでは 1〜9 番目の場所へ移動 |
| `H` / `C` | 設定で隠しファイル / スキャンラインを切替 |
| `Enter` | パス・名前・パターンの確定、閲覧 / ヘルプ / 警告を閉じる |

### マウス

- 行をダブルクリックで開く。
- 行を右クリックで、開く / 閲覧 / 編集 / 名前変更 / コピー / 移動 / ゴミ箱 / パスのコピー / Finder（エクスプローラー）で表示。
- ファイルマネージャーなどからペインへファイルをドロップすると、そのフォルダへコピーします。
- 列見出しのクリックで並べ替え。

### 安全のための挙動

- 削除は **OS のゴミ箱へ移動** で、完全削除ではありません（`F8` のあと確認あり）。
- ホームディレクトリ、その上位フォルダ、ファイルシステムのルートは、移動・上書き・名前変更・ゴミ箱行きの対象にならないよう保護しています。
- フォルダを自分自身の中へコピー / 移動することはできません。
- 編集の保存は同じフォルダ内の一時ファイルに書いてから置き換えます（シンボリックリンクは参照先へ書き込みます）。
- 転送は中止できます。中止した場合、すでにコピー済みの項目や途中のファイルが残ることがあります。
- 編集に未保存の変更がある状態や転送中は、ウィンドウを閉じても終了しません。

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

```sh
cargo run --release
cargo test
```

### macOS（.app / zip / DMG）

```sh
./scripts/bundle-macos.sh
./scripts/make-dmg.sh

# DMG を作らない場合は zip だけでも配布できます
ditto -c -k --sequesterRsrc --keepParent dist/Spearmint.app dist/Spearmint-macOS.zip
```

- `dist/Spearmint.app` — アイコン入りのアプリバンドル
- `dist/Spearmint-0.1.0-macOS-arm64.dmg` — アプリケーションへドラッグしてインストールできる DMG（アーキテクチャ名は環境により `arm64` / `x86_64`）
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

`.github/workflows/ci.yml` が macOS / Ubuntu / Windows でテスト・リリースビルドを行い、次の成果物をアップロードします。

- macOS: `Spearmint-macOS.zip`、`Spearmint-0.1.0-macOS-*.dmg`
- Windows: `Spearmint-Windows.zip`
- Linux: `Spearmint-Linux-x86_64.tar.gz`

## 設定

設定ファイルは次の場所に JSON で保存されます。

| OS | パス |
| --- | --- |
| macOS | `~/Library/Application Support/Spearmint/config.json` |
| Windows | `%APPDATA%\Spearmint\config.json` |
| Linux | `$XDG_CONFIG_HOME/spearmint/config.json`（未設定なら `~/.config/spearmint/config.json`） |

主に保存する項目：`theme`、`show_hidden`、`scanlines`、`sort_left`、`sort_right`、`left_path`、`right_path`。

## 現時点の制限

- ファイルの拡張属性（macOS の Finder タグ、リソースフォーク、quarantine など）や ACL はコピーしません。
- 閲覧はテキストの先頭 512 KiB、画像プレビューなし（バイナリは先頭 512 バイトの 16 進ダンプ）。
- 編集できるのは UTF-8 のテキストのみ、上限 2 MiB。
- アーカイブの中身は開けません（ZIP / LZH などは 1 ファイルとしてコピー）。
- タブや複数ウィンドウには対応していません。
- macOS 以外での動作は、このリポジトリ作成時点ではクロスコンパイルの型チェックと CI 設定までです。実機確認は macOS（Apple Silicon）で行っています。
- ネイティブメニューバーは macOS のみです。Windows / Linux ではアプリ内の F キー、右クリックメニュー、ショートカットを使います。

## 構成

```text
src/
  main.rs       起動、ウィンドウ設定
  app.rs        2 画面 UI、キー操作、モーダル、転送ジョブ
  fs.rs         一覧、コピー / 移動、ゴミ箱、閲覧 / 編集、場所
  config.rs     設定の読み書き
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

ファイルシステム操作（コピー、移動、競合、キャンセル、保護パス、Shift_JIS 閲覧など）と、パターンマッチ・表示フォーマットを 17 件のユニットテストで確認しています。
加えて、macOS 上で次の操作を実際のアプリで確認済みです：ペイン切替、マーク、コピー、同名項目の上書き / スキップ、新規フォルダ、パターン選択、パス入力による移動、テーマ切替、隠しファイル切替。

## ライセンス

- アプリ本体: [MIT License](LICENSE)
- フォント: [DotGothic16](assets/fonts/DotGothic16-OFL.txt)、[Silkscreen](assets/fonts/Silkscreen-OFL.txt)（どちらも SIL Open Font License 1.1）
