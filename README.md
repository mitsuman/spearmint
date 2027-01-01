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

## 概要

Spearmint（スペアミント）は、X68000 の MINT / STF や Windows の AFX に触発された **2 画面・キーボード中心のファイルマネージャー** です。
Electron も WebView も使いません。Rust と egui/eframe で、OS のネイティブウィンドウ上に描画する単一バイナリとして動作します。

## ダウンロード

`main` への push で CI が成功したビルドを [GitHub Releases](https://github.com/mitsuman/spearmint/releases/latest) の Latest として公開しています。

- macOS (Intel / x86_64): `Spearmint-macOS.zip` または DMG
- Windows (x86_64): `Spearmint-Windows.zip`
- Linux (x86_64): `Spearmint-Linux-x86_64.tar.gz`

macOS の CI ビルドは Intel 向けです。Apple Silicon 向けはローカルで `./scripts/bundle-macos.sh` を実行して作成してください。

## 特徴

Spearmint の特徴は、次の 4 点です。

- **仮想アーカイブ** — ZIP / 7z / RAR / LZH / tar / tar.gz を、展開せずにフォルダのように移動・閲覧できます。書庫内のテキストや画像はそのまま内蔵ビューアで開け、SSH / SCP 先の書庫にも対応。ZIP / 7z の作成も行えます。
- **音楽・動画ファイル対応** — 音楽はアプリを操作しながらバックグラウンド再生でき、再生バー・一時停止・自動次曲・1曲ループ・タグ表示を利用できます。動画は音声付きで内蔵再生し、シークや一時停止も行えます。
- **ネットワーク対応** — `N` から SMB / AFP / NFS / WebDAV、UNC、GVFS の共有を開けます。SSH / SCP はアクティブなペインだけをリモートに切り替え、ローカルと同じ 2 ペイン構成のまま閲覧・アップロード・ダウンロードができます。
- **動作とサイズの軽量さ** — Rust + egui の単一バイナリで、Electron も WebView も使いません。macOS arm64 の実行ファイルは約 10 MB（配布 ZIP は約 4.7 MB）。一覧は仮想スクロール、読み込み・デコード・再生はバックグラウンド処理で、軽快に動作します。

## スクリーンショット

| 仮想アーカイブ | 画像ビューア |
| --- | --- |
| ![書庫の仮想フォルダ](docs/screenshots/archive.png) | ![内蔵ビューア](docs/screenshots/preview.png) |

| 音楽再生 | 設定 |
| --- | --- |
| ![再生中のステータス行](docs/screenshots/audio-bar.png) | ![設定画面](docs/screenshots/settings.png) |

ほかの画面は [スクリーンショット一覧](docs/screenshots.md) にあります。スクリーンショットは動作確認用のデモデータです。

## 基本的な使い方

起動すると左右 2 ペインのファイル一覧が表示されます。`↑` / `↓` で項目を選び、`Enter` でフォルダを開くかファイルを内蔵ビューアで開きます。`Backspace` で親フォルダへ戻り、`Tab` で左右のペインを切り替えます。

| やりたいこと | キー |
| --- | --- |
| 項目をマーク | `Space` |
| 反対側へコピー / 移動 | `C` / `M` |
| 名前変更 / ゴミ箱へ移動 | `R` / `D` |
| 閲覧 / 編集 | `V`（または `Enter`） / `E` |
| ネットワークへ接続 | `N` |
| 設定 / ヘルプ | `Z` / `?` |
| 終了 | `Q` |

## ドキュメント

- [詳しい使い方](docs/usage.md) — すべてのキー操作、ネットワーク、SSH / SCP、書庫、内蔵ビューア、プラグイン、オーディオなど
- [設定と現時点の制限](docs/configuration.md) — 設定ファイルの場所と保存項目、制限
- [ビルド・テスト・構成](docs/development.md) — 必要な環境、各 OS のビルド方法、CI、ソース構成、テスト
- [スクリーンショット一覧](docs/screenshots.md) — ほかの画面のスクリーンショット

## ライセンス

- アプリ本体: [MIT License](LICENSE)
- フォント: [DotGothic16](assets/fonts/DotGothic16-OFL.txt)、[Silkscreen](assets/fonts/Silkscreen-OFL.txt)（どちらも SIL Open Font License 1.1）
- EXIF 解析: [kamadak-exif](https://github.com/kamadak/exif-rs)（BSD-2-Clause）
