# 塩漬けデータアーカイブ

個人データを AWS S3 に長期保存する Rust 製 CLI と GUI。設定とインデックスを共有する。GUI では階層閲覧、コピー、削除、復元要求、名前変更、再照合を行える。

## 起動

CLI の標準の配置先は `target/bin/private-archive`。macOS アプリは `target/apps/Private Archive.app` から開く。

```sh
./scripts/private-archive.sh --help
open 'target/apps/Private Archive.app'
```

既定の設定ファイルは `~/.private-archive/config.toml`。CLI ラッパーと macOS アプリは共通の認証解決スクリプトを使う。 [CLI の導入と認証](docs/CLI_SETUP.md) · [GUI の操作](docs/GUI.md)

## 開発

Rust の必要バージョンは `Cargo.toml` の `rust-version` を参照する。macOS では Xcode Command Line Tools を使う。配布先と分けた作業ディレクトリへビルドし、回帰試験は Docker S3 とループバック HTTP で行う。 [ビルドと配布物](docs/BUILD_CACHE.md) · [検証手順](docs/TESTING.md)

現在の要件、設計、運用手順はドキュメント索引にまとめている。 [ドキュメント索引](docs/README.md) · [過去の検証・設計](docs/archived/README.md)
