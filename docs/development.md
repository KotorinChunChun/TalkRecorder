# TalkRecorder 開発ガイド

Windows 11、PowerShell 7、Rust 1.89 以上の MSVC ツールチェーン、Visual Studio の C++ ビルドツールと、アプリ別音声キャプチャのヘッダーを含む Windows SDK を使用します。以下のコマンドは TalkRecorder のルートで実行します。

## 起動と配布用ビルド

```powershell
pwsh -NoProfile -File .\scripts\Prepare-Speech.ps1
pwsh -NoProfile -File .\scripts\Prepare-Encoder.ps1
cargo run --locked
```

音声ランタイム・モデル・FFmpeg は `runtime/` に取得します。準備スクリプトは固定版と SHA-256 を検証します。音声処理には GPU ドライバーが提供する Vulkan loader が必要です。Haas やノイズ除去の準備は[プラグインと音声処理の説明](denoise-plugins.md)を参照してください。

### Haas-ja-v1.5 の任意導入

`scripts/Prepare-Speech.ps1 -IncludeHaas` は [speech.cpp用Q8_0](https://huggingface.co/sakasegawa/Haas-ja-v1.5-GGUF/tree/49b03ef0ac04da29405bbab3d19248ffc8a51acf) を取得します。[Third Intelligenceの別形式のGGUF](https://huggingface.co/third-intelligence/Haas-ja-v1.5-GGUF) は haas-gguf 用です。両者を混用しないでください。

モデルカードの要件は speech.cpp 0.20.0 以降です。正式な0.19.0の配布DLLには対応がないため、[公式の対応済みソース](https://github.com/nyosegawa/speech.cpp/tree/6fe2137264575bbdb18deff5b98dc69f444493b0) と指定のggmlをSHA-256で固定しています。現時点のビルドは製品文字列が0.19.0のままで、C APIは4.8です。Visual Studio 2022のC++ツールとCMake・NinjaでCPU用DLLをビルドし、`runtime/haas-v1.5/build.json` に両コミットとDLLのハッシュを記録します。標準のVAD・RE-USE用DLLは従来のままです。

モデルだけを別の専用フォルダーに置く場合は `-HaasModelDirectory` を指定し、設定の「Haas モデル」にファイルのフルパスを指定します。設定ファイルを準備スクリプトから変更することはありません。外部配置での任意試験には `TALKRECORDER_TEST_HAAS_MODEL` に同じフルパスを設定し、`cargo test --locked --lib native_haas_optional_model_and_timestamps -- --ignored --nocapture` を実行します。

### 配布用EXE

配布用 EXE は次の手順で `release/v0.1.0/` に置きます。

```powershell
cargo build --locked --release
New-Item -ItemType Directory -Force .\release\v0.1.0 | Out-Null
Copy-Item -LiteralPath .\target\release\TalkRecorder.exe -Destination .\release\v0.1.0\TalkRecorder.exe
```

プロジェクト外へ移す場合は EXE と同じフォルダーに `runtime/` を配置します。ノイズ除去を使う場合は `plugins/` も一緒に配置します。別の環境で既存設定を使う場合は、保存先やモデルの絶対パス、デバイスの選択を実際の環境に合わせて確認します。

## 訂正版のビルドと配布

Rustの `Cargo.toml` と `Cargo.lock` は元の3成分版を使います。配布版の正本は `tool.json` の `version` です。通常版では Cargo と同じ版を指定し、訂正版では同じ系列に正の第4成分を付けます。例えば、Cargo が `0.1.9` の系列で最初の訂正版を作る場合は `tool.json` を `0.1.9.1` にします。EXEの版情報、画面タイトル、CLI、管理IPCはその製品版を使用します。

公開用のWindows x64セットアップを組み立てる場合は、PowerShell 7で次を実行します。共通Inno定義と保守補助は、採用するKotorinToysのコミットに対応するものを指定します。証明書には旧公開版と同じ発行元のコード署名証明書のSHA-256を使います。

```powershell
$zip = & .\scripts\New-PortableRelease.ps1
& .\scripts\New-ManagedRelease.ps1 -PortableArchive $zip `
    -CommonInstaller $commonInstaller -MaintenanceDirectory $maintenanceDirectory `
    -Iscc $iscc -SignTool $signTool -PublisherCertificateSha256 $publisherCertificateSha256
```

セットアップ、KotorinToys用の配布台帳、SHA-256一覧は、製品版の `dev/history/v<製品版>/logs/managed-*/assets` に出力されます。公開前の作り直しでは同じ版を使い、既存のローカルZIPを別の試験記録へ退避してから再生成します。

訂正は元の `vX.Y.Z` 系列のブランチで行い、修正は `main` にも反映します。初回の訂正は `vX.Y.Z.1` とし、次の訂正では公開済みの第4成分に1を足します。一度公開した版は再利用しません。再公開が承認されたら、旧Releaseの本文と配布区分を控えて取り下げ、タグを保持します。KotorinToysの取り下げ台帳と索引への反映を確認してから、同じ配布区分で訂正版を公開します。初の4成分版は、4成分対応のKotorinToysが利用者に届いてから公開します。詳細はKotorinToysの `docs/development/corrected-releases.md` を参照してください。

## 検証

```powershell
cargo fmt --all --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```

録音や既存の設定を使わずに、準備済みランタイムと保存条件を確認できます。

```powershell
$check = Join-Path $PWD 'dev\history\v0.1.0\logs\cli\settings.json'
New-Item -ItemType Directory -Force (Split-Path $check) | Out-Null
cargo run --locked -- --write-default-config --config $check
cargo run --locked -- --self-check --config $check
cargo run --locked -- --check-storage --config $check
```

Windows の通知領域や多重起動の検証には [Test-DesktopControls.ps1](../scripts/Test-DesktopControls.ps1) を使用します。既存の TalkRecorder を終了した隔離環境で実行してください。結果は既定で `dev/history/v0.1.0/logs/desktop-controls/` に保存されます。

## データと文書

- `src/`、`tests/`、`examples/` は本体と検証コード、`native-plugins/` は任意のノイズ除去プラグイン、`scripts/` は準備・検証手順です。
- `local/`、`recordings/`、`runtime/`、`release/` は各環境のデータです。実機の設定、録音、診断ログ、ローカル再配布用のアーカイブをコミットしないでください。
- 以前の設計判断や試験条件は [開発履歴](../dev/history/v0.1.0/v0.1.0-imp.md) を参照してください。
