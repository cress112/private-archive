# Private Archive の TLA+ 仕様

`ArchiveDomain.tla` は `archive-domain` の値と型の制約を表す。URI の構成要素、バケットルートとオブジェクトの区別、保存クラスと復元状態、メタデータ、チェックサム、コピー方針、並列度、診断を定義する。ローカルパス、キー、時刻、チェックサム値はモデル側が渡す有限集合の値で表す。識別子の文字列はそのまま保持する。省略可能な値の `present = FALSE` では `value` を参照しない。 [ドメイン型](../crates/domain/src/lib.rs) · [識別子](../crates/domain/src/location.rs) · [メタデータ](../crates/domain/src/metadata.rs)

## 型に加えて規定する振る舞い

`ArchiveRules.tla` は、対象選択と ignore、設定の優先順位、同一判定、復元可否、並列枠、終了コード、GUI の表示判定を定義する。実際の操作の状態遷移は下記に置く。 [現行要件](../docs/REQUIREMENTS.md) · [設計](../docs/DESIGN.md) · [CLI の操作契約](../docs/CLI_SETUP.md) · [GUI の操作契約](../docs/GUI.md)

| モデル | TLC で調べる条件 |
| --- | --- |
| [RuleChecks](RuleChecks.tla) | ルートとオブジェクト、同一ストア判定、深さと ignore、チェックサムと更新日時の比較、既定値と設定の優先順位、復元可否、一覧・ログ表示の代表例 |
| [CopyWorkflow](CopyWorkflow.tla) | 全件の事前照会と必要な一括判断が転送開始に先立つ。スキップ対象は転送されず、全件スキップも成功できる。事前照会・転送・書き込みの各枠、条件付き書き込み、失敗・取消後の確定結果を検査する |
| [CopyRetry](CopyRetry.tla) | 事前照会と本文転送でファイル単位の再試行枠を共有する。応答不明は後続の失敗でも保持する。停止後に再送を開始しない |
| [MoveWorkflow](MoveWorkflow.tla) | 衝突等の事前検査で拒否した場合はコピーも削除も実行しない。全件のコピー検証が終わってから元を削除する。転送前・削除前に元が変更された場合の条件と、成否不明の結果を区別する |
| [ObjectWorkflow](ObjectWorkflow.tla) | 削除の一括承認と CLI の自動承認、GUI の承認必須、復元要求の全件事前検査、直列発行、応答不明や既復元を受付実績に加えないことを検査する |
| [ReconcileWorkflow](ReconcileWorkflow.tla) | 完了した走査だけが未観測行を削除し、範囲外・ignore・走査中に更新された行を保持する。空範囲の正常終了と全件 ignore を区別する。GUI の再読込はローカルの行を表示する |
| [IndexPublish](IndexPublish.tla) | 2 操作の保存順序を入れ替え、古い ETag に基づく書き込みを拒否する。基準なし・変更なし・保存競合・応答不明を区別し、同じ操作からの保存は最大1回とする |
| [LocalReplaceRace](LocalReplaceRace.tla) | 既存ローカル宛先の再確認で競合を検出した場合は置換を止める。再確認と置換の間に別の書き込みが入る場合も状態遷移に含める |

## モデルの境界

- コピーはファイル2件、移動と削除・復元もファイル2件、再照合はキー4件、S3 インデックス保存は操作2件の例を使う。コピーは比較用メタデータを事前照会の観測値として与える。サイズ・ハッシュの計算、URI パーサー、gitignore のマッチング結果自体には Rust のテストを使う。
- S3 の条件付き書き込みとローカルの新規作成では、条件の評価と書き込みを1遷移とする。既存ローカル宛先は再確認と置換を別遷移にする。移動モデルの他者操作は、移動先の作成と移動元の更新を扱う。移動先の検証後に外部からそのファイルが消されるケースは別途検討する。 [コピーの実行](../crates/sync/src/copy.rs) · [ローカル保存](../crates/infra/src/local/saver.rs) · [移動](../crates/sync/src/move_objects.rs)
- 再照合の行リビジョンは走査開始時以前か、それより新しいかで表す。S3 インデックスの ETag は書き込みで変わる番号とし、`304` は同じ ETag の不変スナップショットを取得できた場合を表す。 [再照合](../crates/sync/src/reconcile.rs) · [SQLite の走査](../crates/infra/src/sqlite.rs) · [S3 インデックス](../crates/infra/src/s3/index_file.rs)
- 今回は安全性を調べる。操作が必ず終了すること、50秒の停止予算、マルチパートの各パート、ファイルシステムの実際の原子性、GUI のフォーカスやダイアログはこのモデルの範囲外とする。モデルと Rust 実装の対応はコードレビューと回帰試験で確認する。

## jar 入手後の実行

通常の検査設定は、モジュールと同名の `.cfg` に置いた。終了状態を許容するため `CHECK_DEADLOCK FALSE` を設定している。以下はリポジトリのルートから実行する例。`TLA2TOOLS_JAR` には jar の絶対パスを使う。 [TLA+ ツール](https://lamport.azurewebsites.net/tla/tools.html) · [TLC の設定形式](https://github.com/tlaplus/vscode-tlaplus/blob/master/resources/knowledgebase/tlc-config-files.md)

```sh
cd specs
tla_run_dir=$(mktemp -d)
java -cp "$TLA2TOOLS_JAR" tlc2.TLC -workers 1 \
  -metadir "$tla_run_dir/copy" -config CopyWorkflow.cfg CopyWorkflow.tla
```

`LocalReplaceRaceCounterexample.cfg` は、既存ファイルの再確認と置換の間でも上書きが起こらないという強い条件を別途調べる設定。現行の手順では `Check → OtherWrite → Replace` が反例になると予想する。通常の検査とは個別に実行する。

```sh
java -cp "$TLA2TOOLS_JAR" tlc2.TLC -workers 1 \
  -metadir "$tla_run_dir/local-race" \
  -config LocalReplaceRaceCounterexample.cfg LocalReplaceRace.tla
```

現時点で TLC は未実行。
