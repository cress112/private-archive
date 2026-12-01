# 検証手順

通常の回帰検証は Docker S3 と制御可能なループバック HTTP で行う。操作ごとに一時設定・インデックス・S3 プレフィックスを用意する。Docker S3 の試験と、復元応答などを模擬する HTTP 試験は結果を区別して記録する。

## ビルドと Docker S3 の起動

以下はリポジトリのルートで実行する。GUI の実ウィンドウ試験には画面を使えるセッションが必要となる。配布済みバイナリを使った操作とは別に、検証用の出力先で作業する。

```sh
docker compose -f tests/s3/compose.yaml up -d
mkdir -p target
archive_qa_dir=$(mktemp -d "$PWD/target/archive-qa.XXXXXX")
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo build --locked --target-dir "$archive_qa_dir/cargo" \
    -p private-archive -p private-archive-gui --features test-fixtures -j 2
archive_fixture_cli="$archive_qa_dir/cargo/debug/private-archive"
archive_fixture_gui="$archive_qa_dir/cargo/debug/private-archive-gui"
```

Docker S3 の接続先は `http://127.0.0.1:18333`、試験バケットは `private-archive-test`。イメージと起動パラメーターは Compose 定義で固定する。試験用ビルドだけがループバックの `--test-endpoint` を受け付け、専用の設定とインデックスを指定して使う。 [Compose 定義](../tests/s3/compose.yaml)

```sh
docker compose -f tests/s3/compose.yaml logs --tail=100 s3
uv run --script tests/s3/probe.py
```

## CLI・コアの回帰

```sh
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 \
  cargo test --locked --workspace --all-features --target-dir "$archive_qa_dir/cargo" -j 2
python3 tests/s3/progress_terminal.py --binary "$archive_fixture_cli"
python3 tests/s3/parallel_limits.py --binary "$archive_fixture_cli"
python3 tests/s3/copy_policy.py --binary "$archive_fixture_cli"
python3 tests/s3/cli_contract.py --binary "$archive_fixture_cli" \
  --report "$archive_qa_dir/cli-contract.json"
python3 tests/s3/index_files.py --binary "$archive_fixture_cli" \
  --report "$archive_qa_dir/index-files.json"
python3 tests/s3/move_faults.py --binary "$archive_fixture_cli"
uv run --script tests/s3/acceptance.py --binary "$archive_fixture_cli" \
  --functional --sizes-mib 1 17 --report "$archive_qa_dir/s3.json"
```

端末試験では、コピーを5件・2並列で走らせ、開始順の行、完了結果への切り替え、全体バー、最下行の SDK 表示を確認する。Docker S3 では実際にアップロード・サーバー側コピー・ダウンロードを行い、内容を照合する。容量を増やす試験の前に、ビルド領域と Docker の空き容量を確認する。 [ビルド領域の管理](BUILD_CACHE.md)

並列度の試験では、ループバック応答を保留して事前照会・ファイル転送・S3 書き込みの枠を測る。重なるコピー範囲の直列化、移動のマルチパート枠、範囲外の引数と TOML 指定の拒否も確認する。

コピー判定をループバックで検証する。サイズが同じでも内容が変わったファイル、既存チェックサムとの一致、未復元でもスキップできる対象、設定の実行時上書き、判定不能時の対話と無人実行、書き込み時の競合を確認する。Docker S3 では更新日時による差分コピーを実行し、追加と同サイズの更新だけが転送されることを確認する。

## GUI の実ウィンドウ

```sh
python3 tests/gui/selection_workflow.py --binary "$archive_fixture_gui" --cli "$archive_fixture_cli" \
  --report "$archive_qa_dir/selection.json" --screenshots "$archive_qa_dir/selection"
python3 tests/gui/operations_workflow.py --binary "$archive_fixture_gui" --cli "$archive_fixture_cli" \
  --report "$archive_qa_dir/operations.json" --screenshots "$archive_qa_dir/operations"
python3 tests/gui/columns.py --binary "$archive_fixture_gui" \
  --report "$archive_qa_dir/columns.json" --screenshots "$archive_qa_dir/columns"
```

選択操作、アップロード先の階層指定、名前変更、削除確認、手動再読込を Docker S3 で確認する。復元受付・条件付き保存の競合は制御可能な応答も使う。並列ジョブは起動時に枠を3に指定し、3件の実行中に次の操作が枠不足になることを確認する。カラム試験では左右と上下の移動・選択・スクロールを確認する。

## macOS パッケージ

```sh
python3 tests/gui/wrapper.py
cp "$archive_fixture_gui" "$archive_qa_dir/gui-fixture"
CARGO_INCREMENTAL=0 CARGO_PROFILE_DEV_DEBUG=0 \
  cargo build --locked --target-dir "$archive_qa_dir/cargo" -p private-archive-gui -j 2
python3 scripts/package_macos.py --binary "$archive_qa_dir/cargo/debug/private-archive-gui" \
  --output "$archive_qa_dir/Private Archive.app"
codesign --verify --deep --strict "$archive_qa_dir/Private Archive.app"
python3 tests/gui/macos_app.py --app "$archive_qa_dir/Private Archive.app" \
  --fixture "$archive_qa_dir/gui-fixture" --report "$archive_qa_dir/macos-app.json" \
  --screenshots "$archive_qa_dir/macos-app"
```

別の場所へ移したアプリの起動、同梱アイコン、共通認証スクリプト、ネイティブのパス選択を確認する。検証用バイナリは通常の配布物と区別する。

## 記録と過去の試験

一時レポートやスクリーンショットは検証用ディレクトリに出力する。保守に必要な結果と制約は Markdown にまとめ、検証用の生成物を片付ける。大件数や Linux ARM64 の実績、過去の実 AWS 受入の記録はアーカイブで参照できる。実 AWS 受入の記録は当時の配布物と試験範囲を示す。 [2026-11-29 の GUI・CLI 回帰](archived/GUI_PARITY_VALIDATION.md) · [移植性の記録](archived/PORTABILITY_VALIDATION.md) · [実 AWS 受入](archived/AWS_VALIDATION.md)
