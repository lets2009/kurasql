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

## いま使えるもの（段階 1〜4 と履歴）

**基本**
- `CREATE TABLE`（`IF NOT EXISTS`、`PRIMARY KEY`、`NOT NULL`、`VARCHAR(50)` などの書き方も可）・`DROP TABLE`
- `INSERT`（複数行・`INSERT ... SELECT`）・`SELECT`・`UPDATE`・`DELETE`・`SHOW TABLES`・`DESCRIBE`
- `WHERE`（`AND OR NOT`、`= <> < <= > >=`、`IS NULL`、`LIKE`、`IN`、`BETWEEN`）
- `ORDER BY`（列・別名・位置、`DESC`）、`LIMIT n OFFSET m`
- 集計 `COUNT SUM AVG MIN MAX`（GROUP BY はまだ）、関数 `UPPER LOWER LENGTH ABS ROUND COALESCE CONCAT NOW`
- 型は `INT` `REAL` `TEXT` `BOOL`。型は厳密（INT の列に文字列は入らない）
- テーブル名・列名に日本語が使える。結果の表は全角の幅を考えてそろえる。エラーは日本語

**インデックス（B+木）**
- 主キーには自動で付く（名前は `PRIMARY`）
- `CREATE [UNIQUE] INDEX 名前 ON t (列)`・`DROP INDEX 名前`
- `WHERE 列 = 値`、`列 > 値`、`BETWEEN` などで自動的に使う。`EXPLAIN SELECT ...` で確かめられる

**履歴（hakodb の独自機能）**
- 書き換え・削除した行は消えずに「版」として残る
- `SELECT * FROM t AS OF '2026-12-01 10:00'` … その時点の内容（`FOR SYSTEM_TIME AS OF` も可）
- `SELECT * FROM t ALL VERSIONS WHERE id = 1` … すべての版。`_since`（有効になった時刻）・`_until`（終わった時刻、今の版は NULL）が付く
- `INSERT INTO t SELECT * FROM t AS OF '...' WHERE id = 1` … 消した行を戻す
- `PURGE HISTORY t [BEFORE '2026-11-01']` … 古い履歴を消す
- 同じトランザクションの中での途中の値は残さない。値が変わらない UPDATE は版を作らない
- 時刻はこのマシンの現地時間で読み書きする（`Z` や `+09:00` も書ける）

**トランザクション**
- `BEGIN`（`START TRANSACTION`）・`COMMIT`・`ROLLBACK`。対話画面ではプロンプトが `hakodb*>` になる
- `BEGIN` の外では 1 文ごとに確定する
- トランザクションの途中で 1 文が失敗したら、その文だけ取り消す（MySQL と同じ）
- 確定は WAL（`<データファイル>-wal`）を通す。確定の途中で落ちても、次に開いたときに直る
- 開いている間はファイルをロックする（ほかのプログラムからは開けない）

## 中身の構成

| ファイル | 役割 |
|---|---|
| `src/lexer.rs` | SQL をトークンに分ける |
| `src/parser.rs` / `src/ast.rs` | トークンから構文木を作る（再帰下降） |
| `src/executor.rs` / `src/eval.rs` | 構文木を実行する・検索の計画を立てる・式を計算する |
| `src/btree.rs` | B+木インデックス |
| `src/catalog.rs` | テーブル・インデックスの定義をファイルに保存する |
| `src/heap.rs` | 行をページ（スロット方式）に入れる |
| `src/pager.rs` | ページの読み書き・WAL・文とトランザクションの取り消し |
| `src/time.rs` | 履歴の時刻（現地時間との変換） |
| `src/format.rs` | 結果を表の形で表示する |

行は `[有効になった時刻][終わった時刻][値...]` の形で保存する。インデックスには今の版だけを入れる。

## 今の制限

- 履歴を見る検索（`AS OF`・`ALL VERSIONS`）はいつも全件を読む
- 履歴の分だけファイルが大きくなる（`PURGE HISTORY` で減らす）。空いたページの一部はすぐには使い回さない
- 1 行は約 4KB まで。インデックスに入れる値は約 1000 バイトまで
- トランザクション中の変更はすべてメモリに置く（とても大きな変更には向かない）
- 接続は 1 つだけ（同時に複数から使う仕組みは段階 5）
- JOIN・GROUP BY・サブクエリはまだ

## これからの段階

| 段階 | 中身 |
|---|---|
| 5 | MySQL の通信方式（`mysql` コマンドや PHP・Laravel から接続）と同時接続 |
| 6 | JOIN・GROUP BY・サブクエリ |
| 7 | 空きページの整理（VACUUM）、履歴の検索にもインデックス |

## 独自機能の候補（履歴の次）

- **日本語に強い**：全文検索を標準で持つ、ひらがな・カタカナ・全角半角を同一視した比較
- **JSON 列**：`data->'$.name'` のように中身で検索
- **日本語 SQL**：`選ぶ 名前 から 商品 条件 価格 > 100` のような書き方
- **変更の通知**：テーブルが変わったらプログラムに知らせる
