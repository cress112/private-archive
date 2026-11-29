# ビルドと配布物の管理

配布先には最新版の CLI `target/bin/private-archive-latest` と macOS アプリ `target/apps/Private Archive.app` を置く。コンパイル・検証には専用の作業ディレクトリを使う。配布前に稼働中のプロセスが使っている実行ファイルを照合し、更新対象から外す。

```sh
df -h .
mkdir -p target
archive_build_dir=$(mktemp -d "$PWD/target/archive-build.XXXXXX")
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
  cargo build --locked --target-dir "$archive_build_dir/cargo" \
    -p private-archive -p private-archive-gui -j 2
python3 scripts/package_macos.py --binary "$archive_build_dir/cargo/debug/private-archive-gui" \
  --output "$archive_build_dir/Private Archive.app"
codesign --verify --deep --strict "$archive_build_dir/Private Archive.app"
```

パッケージ用スクリプトには新しい出力パスを渡す。通常版の引数、署名、アプリの起動を検証してから配布先を更新する。先に検証を行う場合は検証用バイナリを専用の場所に取り分ける。 [macOS の受入手順](TESTING.md#macos-パッケージ)

ビルド前とリンク中に空き容量を確認する。配布物と作業場所を分け、試験と配布が終わったらその作業ディレクトリの中間生成物を片付ける。キャッシュを整理する場合は、対象をビルド専用の `--target-dir` または専用ディレクトリに限定する。

Docker の使用量は `docker system df` で確認する。ビルドや検証が終わったコンテナ・イメージ・キャッシュを選んで整理し、SeaweedFS のデータ領域と稼働中のビルド領域は引き続き利用する。必要な検証結果は Markdown の記録にまとめる。
