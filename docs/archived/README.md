# アーカイブ

当時の要件、判断、作業結果を保存する。記載のバイナリ、試験用パス、実 AWS の前提は各記録の時点のもの。現在の使い方と検証は現行の索引から参照できる。 [ドキュメント索引](../README.md)

## 要件・設計・タスク

| 対象 | 文書 |
| --- | --- |
| 初期開発 | [要件](REQUIREMENTS.md) · [設計](DESIGN.md) · [タスク](TASKS.md) · [構想メモ](memo.md) |
| 詳細設計と計画 | [Phase 2・3](PHASE2_3_DESIGN.md) · [Phase 1 転送](TRANSFER_VALIDATION.md) |
| 初期の機能別要件 | [CLI](cli/REQUIREMENTS.md) · [GUI](gui/REQUIREMENTS.md) · [index](index/REQUIREMENTS.md) · [sync](sync/REQUIREMENTS.md) |
| 初期の機能別設計 | [CLI](cli/DESIGN.md) · [GUI](gui/DESIGN.md) · [index](index/DESIGN.md) · [sync](sync/DESIGN.md) |
| GUI 機能拡張 | [要件初稿](gui-expansion/REQUIREMENTS.md) · [設計レビュー](gui-expansion/DESIGN.md) · [完了タスク](gui-expansion/TASKS.md) |

## 検証記録

- [Phase 1](PHASE1_VALIDATION.md) · [Phase 2](PHASE2_VALIDATION.md) · [Phase 3](PHASE3_VALIDATION.md)
- [S3 アダプター](S3_ADAPTER_VALIDATION.md) · [コピーコア](CORE_COPY_VALIDATION.md) · [移植性](PORTABILITY_VALIDATION.md) · [GUI 機能拡張](GUI_PARITY_VALIDATION.md)
- [実 AWS の計画](FINAL_AWS_VALIDATION_PLAN.md) · [当時の受入手順](AWS_ACCEPTANCE_RUNBOOK.md) · [実 AWS の結果と費用](AWS_VALIDATION.md) · [受入対応表](FINAL_ACCEPTANCE.md)
- [過去の S3 試験レシピ](test-recipes/S3.md) · [GUI](test-recipes/GUI.md) · [移植性](test-recipes/PORTABILITY.md) · [実 AWS](test-recipes/AWS.md)

生の台帳やスクリーンショットへのリンクは、当時のローカル成果物 `docs/validation/` を指す。このディレクトリの試験出力は Git の管理対象外。
