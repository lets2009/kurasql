# hakodb

Rust で一から作る、自分好みのリレーショナルデータベース。外部ライブラリは使っていない。

## 使い方

```sh
cargo build --release
./target/release/hakodb data.hdb            # 対話画面（hakodb> ）
./target/release/hakodb data.hdb -e "SELECT * FROM t"
./target/release/hakodb data.hdb < schema.sql
```

対話画面で `help` と打つと使える SQL が出る。終了は `exit`。

## いま使えるもの（段階 1・2）

- `CREATE TABLE`（`IF NOT EXISTS`、`PRIMARY KEY`、`NOT NULL`、`VARCHAR(50)` などの書き方も可）・`DROP TABLE`
- `INSERT`（複数行）・`SELECT`・`UPDATE`・`DELETE`・`SHOW TABLES`・`DESCRIBE`
- `WHERE`（`AND OR NOT`、`= <> < <= > >=`、`IS NULL`、`LIKE`、`IN`、`BETWEEN`）
- `ORDER BY`（列・別名・位置、`DESC`）、`LIMIT n OFFSET m`
- 集計 `COUNT SUM AVG MIN MAX`（GROUP BY はまだ）、関数 `UPPER LOWER LENGTH ABS ROUND COALESCE CONCAT`
- 型は `INT` `REAL` `TEXT` `BOOL`。型は厳密（INT の列に文字列は入らない）
- テーブル名・列名に日本語が使える。結果の表は全角の幅を考えてそろえる
- エラーメッセージは日本語
- 1 つの文が途中で失敗したら、その文の変更はすべて取り消す

## 中身の構成

| ファイル | 役割 |
|---|---|
| `src/lexer.rs` | SQL をトークンに分ける |
| `src/parser.rs` / `src/ast.rs` | トークンから構文木を作る（再帰下降） |
| `src/executor.rs` / `src/eval.rs` | 構文木を実行する・式を計算する |
| `src/catalog.rs` | テーブル定義をファイルに保存する |
| `src/heap.rs` | 行をページ（スロット方式）に入れる |
| `src/pager.rs` | ファイルを 4KB のページで読み書きする |
| `src/format.rs` | 結果を表の形で表示する |

データファイル（`.hdb`）は 1 ファイル。ページ 0 がヘッダー、テーブル定義と各テーブルの行はページのつながりで持つ。削除したテーブルのページは空きとして使い回す。

## 今の制限

- 検索はいつも全件を読む（インデックスは段階 3）
- 落ちたときの保護が無い（書き込み途中で電源が切れると壊れうる。段階 4 の WAL で直す）
- 読んだページをすべてメモリに置く（大きなデータには向かない）
- 1 行は約 4KB まで
- 同じファイルを 2 つのプロセスで同時に開くと壊れる（ロックは未実装）
- JOIN・GROUP BY・サブクエリはまだ

## これからの段階

| 段階 | 中身 |
|---|---|
| 3 | B+木インデックス（主キーで速く引く・`CREATE INDEX`） |
| 4 | WAL とトランザクション（`BEGIN` / `COMMIT` / `ROLLBACK`、落ちても壊れない） |
| 5 | MySQL の通信方式（`mysql` コマンドや PHP・Laravel から接続） |
| 6 | JOIN・GROUP BY・サブクエリ、ページキャッシュの上限 |

## 独自機能の候補（未定）

- **履歴を全部残す**：`SELECT ... AS OF '2026-12-01'` で過去の時点の値を見る。誤更新から戻せる
- **日本語に強い**：全文検索を標準で持つ、ひらがな・カタカナ・全角半角を同一視した比較
- **JSON 列**：`data->'$.name'` のように中身で検索
- **日本語 SQL**：`選ぶ 名前 から 商品 条件 価格 > 100` のような書き方
- **変更の通知**：テーブルが変わったらプログラムに知らせる
