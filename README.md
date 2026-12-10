# KuraSQL

Rust で一から作る、MySQL と同じように使えるリレーショナルデータベース。MySQL の通信方式で話すので、MySQL のクライアント・ドライバ・ORM（Django・Rails・Laravel・WordPress）からそのままつなげる。書き換え前の行を「履歴」として残し、`AS OF` で過去の時点を読める。名前は「蔵（くら）」から。

*A relational database written from scratch in Rust. It speaks the MySQL protocol and SQL, so MySQL clients, drivers and ORMs (Django, Rails, Laravel, WordPress) work as-is. It keeps row history and lets you query the past with `AS OF`. Documentation is in Japanese.*

**紹介とインストールの手順：https://lets2009.github.io/kurasql/** （Mac・Windows・Linux のバイナリは [Releases](https://github.com/lets2009/kurasql/releases)、Docker は `ghcr.io/lets2009/kurasql`）

外部のライブラリは、TLS（rustls・rcgen）、メモリの割り当て（mimalloc）、OS の呼び出し（libc）だけ。

## 使い方

```sh
cargo build --release
./target/release/kurasql data.hdb            # 対話画面（KuraSQL> ）
./target/release/kurasql data.hdb -e "SELECT * FROM t"
./target/release/kurasql data.hdb < schema.sql
```

対話画面で `help` と打つと使える SQL が出る。終了は `exit`。

### MySQL のクライアントからつなぐ

```sh
KURASQL_PASSWORD=himitsu ./target/release/kurasql serve app.hdb --port 3306
mysql -h 127.0.0.1 -P 3306 -uroot -phimitsu app      # MySQL の公式クライアント
```

- PHP（PDO・mysqli）、Laravel、MySQL 8 の `mysql` コマンドからそのまま使える（`tests/compat/` 参照）
- データベース名はファイル名（`app.hdb` → `app`）。`--database 名前` で変えられる
- ログインは `caching_sha2_password`（MySQL 8 の既定）と `mysql_native_password`
- 管理者は起動時の `--user`（既定 root）と `--password`（または `KURASQL_PASSWORD`）。ほかのユーザーは SQL で作る：
  `CREATE USER 'app'@'%' IDENTIFIED BY '...'`・`GRANT SELECT, INSERT ON app.* TO 'app'@'%'`・`REVOKE`・`SHOW GRANTS`・`ALTER USER`（`SET PASSWORD`）・`DROP USER`
  - 権限が足りないと MySQL と同じ `1142`（表の権限）・`1227`（全体の権限）。`SHOW TABLES` と `information_schema` は見える表だけ
- 通信は TLS で暗号化できる（MySQL の `--ssl-mode` がそのまま効く）。証明書を指定しないと `ファイル名.cert.pem`・`.key.pem` を自己署名で作る
  - `--tls-cert`・`--tls-key` で自分の証明書、`--require-tls` で暗号化しない接続を断る（`3159`）、`--no-tls` で TLS を切る
- 既定では `127.0.0.1` だけで待ち受ける。`--bind 0.0.0.0` でほかのマシンからも（そのときは `--require-tls` を推奨）
- 同時に何本でも接続できる
  - トランザクションの外の `SELECT`（`SHOW` なども）は、ほかの接続と**同時に**、確定済みの内容を読む。ほかの接続がトランザクションの途中でも待たない（READ COMMITTED と同じ見え方）
  - 書き込みどうしも同時に進む（行ごとのロック）。ほかのトランザクションが書き換え中の行（と `SELECT ... FOR UPDATE` で押さえた行）に触ったときだけ、その終わりを待つ（50 秒で `1205 Lock wait timeout`）
  - お互いを待ち合ったら（デッドロック）、片方を MySQL と同じ `1213` で取り消す（アプリはやり直す）
  - 表の形を変える文（`CREATE`・`ALTER`・`DROP` など）は、ほかの書き込みが終わるのを待ってから、ひとり占めで動く
  - 分離レベルは MySQL と同じく既定が `REPEATABLE READ`（トランザクションの最初の SELECT の時点の内容を読み続ける。UPDATE・DELETE・`FOR UPDATE` は最新の内容に対して動く）。`SET [SESSION] TRANSACTION ISOLATION LEVEL READ COMMITTED`・`SET transaction_isolation = '...'`・`START TRANSACTION WITH CONSISTENT SNAPSHOT` が使える。`SERIALIZABLE` では SELECT が読んだ行を共有ロックで押さえる
  - 確定の反映（ファイルへの書き込み）の間だけ、読み取りは少し待つ。半端な状態は見えない
- エラー番号は MySQL と同じ（1062 重複・1146 表が無い・1452 外部キー など）なので、アプリのエラー処理がそのまま効く

### 管理画面（ブラウザ）

```sh
KURASQL_PASSWORD=himitsu ./target/release/kurasql serve app.hdb --port 3306 --http 8080
# → http://127.0.0.1:8080/ をブラウザで開き、KuraSQL のユーザーでログイン
```

- 左に表の一覧（押すと中身）、真ん中に SQL を打つ欄と結果、右に変更の通知（ほかの接続の変更がその場で流れる）
- 打った SQL は 8 件までボタンで呼び戻せる
- 表の一覧から表を開くと、セルをダブルクリックで書き換え（Enter で保存・空にすると NULL）、一番下の行で追加、× で削除、100 行ずつページ送り（主キーのある表だけ。SQL はサーバー側で名前と値を囲んで作る）。ほかの接続が変えたら読み直す
- ログインは MySQL の口と同じユーザー・パスワード・権限。30 分使わないと、途中のトランザクションを取り消して閉じる
- 既定は `127.0.0.1` だけ。ほかのマシンから開くとき（`--http-bind 0.0.0.0`）は、MySQL の口と同じ証明書で HTTPS になる
- 外部のライブラリは使わない（HTTP も Rust の標準だけ）。クッキーは `HttpOnly`・`SameSite=Strict`、書き換えの要求は専用のヘッダーが無いと断る

### バックアップ

```sql
BACKUP TO '/var/backups/app-20261208.hdb';   -- 動かしたまま、確定済みの内容を 1 つのファイルに写す
```

- ほかの接続の書き込みを止めずに写す（写している間に確定したものは入らない。確定していないトランザクションの変更も入らない）。履歴もそのまま入る
- 写しはそのまま KuraSQL のファイルとして開ける（戻すときは、サーバーを止めて元のファイルと置き換える）
- 同じ名前のファイルがあれば上書きしない。サーバーの上にファイルを書くので、`SELECT` と `FILE` の権限（`*.*`）が要る
- MySQL の `mysqldump` でも書き出せる（`mysqldump -h ... -u root データベース名`・`--single-transaction`・`--hex-blob`・`--routines`・`--triggers`・`--events`・`--databases 名前`）。書き出したものは KuraSQL にも MySQL 8.0 にも戻せる（逆に MySQL で書き出したものも KuraSQL に戻せる）
  - `--all-databases` は空になる（mysqldump は `mysql` データベースが見つかるまで書き出さない作りで、KuraSQL は 1 ファイル 1 データベースのため）。データベース名を指定して使う
  - Docker の中の `mysql`・`mysqldump` は、文字コードを決められずに日本語の最後のバイトを削ることがある（本物の MySQL でも同じ）。`--default-character-set=utf8mb4` を付ける

### 運用（接続の一覧・止める・遅い問い合わせ）

```sql
SHOW FULL PROCESSLIST;                  -- 接続の一覧（Id・User・Host・db・Command・Time・State・Info）
KILL QUERY 12;                          -- 接続 12 の実行中の文だけ止める（エラー 1317）
KILL 12;                                -- 接続 12 を切る（確定していない変更は捨てる）
SET max_execution_time = 5000;          -- この接続の SELECT を 5 秒で打ち切る（エラー 3024）
SELECT /*+ MAX_EXECUTION_TIME(1000) */ ...;   -- この SELECT だけ 1 秒で打ち切る
```

- `information_schema.PROCESSLIST` も同じ中身。`mysqladmin processlist`・`mysqladmin kill` も使える
- `PROCESS` 権限が無いユーザーには自分の接続だけ見せる。ほかのユーザーの接続を止めるには `CONNECTION_ADMIN`（か `SUPER`）が要る
- 止まるのは、行を読む・表をつなぐ繰り返しの中と、行のロック待ち（State が `Waiting for row lock`）・`WAIT FOR CHANGES`・`SLEEP()` の間（`SLEEP` は MySQL と同じく 1 を返す）。並べ替えなどの途中では、終わってから止まる
- `max_execution_time` は MySQL と同じく `SELECT`（`FOR UPDATE` でないもの）にだけ効く
- 遅い問い合わせの記録：`kurasql serve ... --slow-log slow.log --long-query-time 1`（既定 10 秒。0 なら全部）。MySQL の slow query log と同じ形なので `mysqldumpslow`・`pt-query-digest` で読める。`@@slow_query_log`・`@@long_query_time` で設定を見られる
- `CONNECTION_ID()` は接続の番号（一覧の Id と同じ）を返す

### 日本語で問い合わせる（別のツール）

「商品から値段が100円以下のものを先頭10件出して」のような日本語のお願いを SQL に直すツールは、
DB 本体とは別のプロジェクト [hakodb-kotoba](../hakodb-kotoba) にした。MySQL の通信方式で KuraSQL につなぐ（MySQL にも使える）。

### 変更の通知（KuraSQL 独自）

ほかの接続が表を変えたら知らせてもらう。キャッシュの消し直しや画面の自動更新に使える。

```sql
LISTEN orders, items;            -- LISTEN * は全部の表
WAIT FOR CHANGES TIMEOUT 30;     -- 変更が来るまで待って返す（来なければ 30 秒で空を返す）
SHOW CHANGES;                    -- 待たずに、前回見た後の変更を返す
SHOW CHANGES SINCE 120;          -- 番号 120 の続きから（接続し直し・再起動の後も取りこぼさない）
WAIT FOR CHANGES SINCE 120 TIMEOUT 30;
UNLISTEN;                        -- 全部やめる（UNLISTEN orders で 1 つだけ）
```

| 列 | 中身 |
|---|---|
| `seq`・`committed_at` | 通知の番号・確定した時刻 |
| `table_name`・`kind` | 表と種類（`data`、表の形の変更なら `create`・`alter`・`drop`・`truncate`・`rename`・`optimize`） |
| `inserted`・`updated`・`deleted` | 行の数 |
| `keys` | 主キー（JSON。`{"inserted": [3], "updated": [2], "deleted": [1]}`、種類ごとに 100 件まで） |
| `own` | 自分の接続の変更か |

- 確定した変更だけを、確定ごと・表ごとに知らせる（取り消した変更は知らせない）
- 通知は DB のファイルにも残す（確定と同じ WAL で書くので、確定した変更の通知だけが残る）。サーバーを止めても消えず、番号は続きから数える。新しい 1 万件を残し、1 万 2 千件を超えたら古い分を詰めて捨てる
- `LISTEN` の後は、登録した時より後の変更を知らせる。それより前は `SINCE 番号` で
- 主キーの無い表は、入れた数・消した数だけ（更新は両方に数える）
- MySQL の通信方式にはサーバーから知らせる手段が無いので、`WAIT FOR CHANGES` で待つ（ロングポーリング）。待っている間もほかの接続は止まらない

## SQL の対応状況

方針：**MySQL 8 の SQL をおおむね全部使えるようにする**。この表で、済んだもの・まだのものを管理する。

### 済み

| 分類 | 内容 |
|---|---|
| 表の定義 | `CREATE TABLE`（`IF NOT EXISTS`・`LIKE`・`AS SELECT`・`ENGINE=` などの表オプションは受け付けて無視）、`DROP TABLE [IF EXISTS] a, b`、`TRUNCATE`、`RENAME TABLE`、`SHOW TABLES`・`SHOW CREATE TABLE`・`SHOW COLUMNS`・`SHOW INDEX`、`DESCRIBE`、生成列（`[GENERATED ALWAYS] AS (式) [VIRTUAL\|STORED]`、インデックスも張れる） |
| 列の指定 | `NOT NULL`、`DEFAULT`（値・式・`CURRENT_TIMESTAMP`・`NEXT VALUE FOR シーケンス`）、`AUTO_INCREMENT`（`LAST_INSERT_ID()`・`auto_increment_increment`/`offset`・`NO_AUTO_VALUE_ON_ZERO`・型の上限で重複エラー）、`ON UPDATE CURRENT_TIMESTAMP`、`COMMENT`、`PRIMARY KEY`・`UNIQUE`・`CHECK`・`REFERENCES` |
| 制約 | 複数列の `PRIMARY KEY`・`UNIQUE`・`KEY`/`INDEX`、`FOREIGN KEY ... REFERENCES ... ON DELETE/UPDATE CASCADE・SET NULL・RESTRICT・NO ACTION`（自分の表への参照・連鎖も可）、`CHECK`、`CONSTRAINT 名前` |
| ALTER TABLE | `ADD/DROP/MODIFY/CHANGE [COLUMN]`（`FIRST`・`AFTER`）、`RENAME COLUMN`・`RENAME INDEX`・`RENAME TO`、`ADD (列, 列)`、`ALTER COLUMN ... SET/DROP DEFAULT`、`ADD/DROP INDEX・UNIQUE・PRIMARY KEY・FOREIGN KEY・CHECK・CONSTRAINT`、`AUTO_INCREMENT=`、カンマでまとめて書ける。過去の版（履歴）もそろえて作り直す |
| インデックス | `CREATE [UNIQUE] INDEX`（複数列）、`DROP INDEX`、主キーと外部キーには自動。複数列のインデックスは左から一致＋次の列の範囲で使う。`EXPLAIN`。`FULLTEXT`（`CREATE FULLTEXT INDEX`・`MATCH (...) AGAINST (...)`、自然言語モード・ブールモード `+ - "語句" 語*`、日本語は 2 文字ずつ） |
| 追加・更新・削除 | `INSERT ... VALUES`（複数行・`DEFAULT`）、`INSERT ... SELECT`、`UPDATE`（`SET x = DEFAULT`）、`DELETE`（どれもサブクエリ可）、`INSERT`・`UPDATE`・`DELETE` の `IGNORE`（失敗した行は飛ばして `SHOW WARNINGS` に残す）、`LOAD DATA [LOCAL] INFILE`（`FIELDS`・`LINES`・`IGNORE n LINES`・`(列, @変数)`・`SET`） |
| SELECT | 別名の無い列の見出しは書いたまま（`count(*)`・`1+1`・`'あ'` → `あ`。MySQL と同じ。ビューも）、MySQL の通信では表の列の型・長さ・`NOT NULL`・主キー・`AUTO_INCREMENT`・インデックスの印・元の表名と列名を表の定義どおりに返す（式の列は値から決める）、`DISTINCT`、`*`・`t.*`、別名、`WHERE`、`ORDER BY`（列・別名・位置）、`LIMIT n OFFSET m`・`LIMIT m, n`、`FROM DUAL` |
| 結合 | `INNER`・`LEFT`・`RIGHT`・`FULL [OUTER]`・`CROSS`・`NATURAL JOIN`、`ON`・`USING`、`FROM a, b`、自分自身との結合、`LATERAL (SELECT ...)`、`JSON_TABLE(...)`（`FOR ORDINALITY`・`EXISTS PATH`・`NESTED PATH`・`ON EMPTY`・`ON ERROR`） |
| 集計 | `GROUP BY`（式・別名・位置）、`WITH ROLLUP`・`GROUPING(...)`、`HAVING`、`COUNT SUM AVG MIN MAX GROUP_CONCAT`（`ORDER BY`・`SEPARATOR`）、`COUNT(DISTINCT ...)`、`ANY_VALUE` |
| 行の比較 | `(a, b) = (1, 2)`・`<`・`>`・`<=>`・`(a, b) IN ((1, 2), (3, 4))`（列ごとの比較に直すので、インデックスも使う） |
| 窓関数 | `ROW_NUMBER RANK DENSE_RANK PERCENT_RANK CUME_DIST NTILE LAG LEAD FIRST_VALUE LAST_VALUE NTH_VALUE`、集計関数 `... OVER (...)`、`PARTITION BY`・`ORDER BY`、`ROWS BETWEEN ... AND ...`・`RANGE`（`UNBOUNDED`・`CURRENT ROW`・`n PRECEDING`・`INTERVAL 7 DAY PRECEDING`）、`WINDOW w AS (...)`、`GROUP BY` との組み合わせ（`SUM(SUM(x)) OVER ()`） |
| シーケンス（MariaDB の書き方） | `CREATE [OR REPLACE] SEQUENCE [IF NOT EXISTS] s [START WITH n] [INCREMENT BY n] [MINVALUE n \| NO MINVALUE] [MAXVALUE n \| NO MAXVALUE] [CACHE n \| NOCACHE] [CYCLE \| NOCYCLE]`、`ALTER SEQUENCE ...`（`RESTART [WITH n]`）、`DROP SEQUENCE [IF EXISTS]`、`SHOW CREATE SEQUENCE`、`NEXTVAL(s)`・`NEXT VALUE FOR s`・`LASTVAL(s)`・`PREVIOUS VALUE FOR s`・`SETVAL(s, n [, 使ったか])`。取り消しても番号は戻らない（MariaDB と同じ）。落ちても同じ番号は二度と出さない（下の「シーケンスの番号の守り方」） |
| ビュー | `CREATE [OR REPLACE] VIEW 名前 [(列)] AS SELECT ...`、`DROP VIEW [IF EXISTS]`、`SHOW CREATE VIEW`、`SHOW FULL TABLES`、`information_schema.views`、`RENAME TABLE`、1 つの表から選ぶだけのビューへの `INSERT`・`UPDATE`・`DELETE`（`WITH CHECK OPTION` も） |
| サブクエリ | `(SELECT ...)`、`IN (SELECT ...)`、`EXISTS`、`FROM (SELECT ...) AS x`、外側の列を参照するもの（相関サブクエリ） |
| 集合 | `UNION [ALL]`、`INTERSECT [ALL]`、`EXCEPT [ALL]`（`MINUS`） |
| WITH | `WITH`、`WITH RECURSIVE`（再帰の上限は MySQL と同じ `cte_max_recursion_depth`・既定 1000）、`WITH ... UPDATE`・`WITH ... DELETE`（複数の表も）、サブクエリ・派生表・`INSERT ... SELECT`・ビューの中の `WITH`。同じ名前を 2 つ書くとエラー（MySQL と同じ） |
| 型 | 整数 `TINYINT SMALLINT MEDIUMINT INT BIGINT`（`UNSIGNED`・MySQL と同じ範囲の検査）、`DECIMAL(p,s)`（正確な小数・38 桁まで）、`FLOAT DOUBLE`、`CHAR(n) VARCHAR(n)`（長さの検査）`TEXT`、`ENUM`、`SET`（選択肢の順に並べ直す）、`BOOL`、`DATE DATETIME(fsp) TIMESTAMP TIME`、`BINARY VARBINARY BLOB`、`JSON` |
| 値の書き方 | `1.5`（DECIMAL）、`1e3`（DOUBLE）、`X'CAFE'`・`0xCAFE`、`B'0101'`・`0b0101`、`N'...'`、並べた文字列（`'a' 'b'` は `'ab'`）、`DATE '2026-12-07'`・`TIMESTAMP '...'`、`INTERVAL 1 DAY` |
| 式 | `AND OR XOR NOT !`、比較、`<=>`、`IS [NOT] NULL/TRUE/FALSE/UNKNOWN`、`[NOT] LIKE ... [ESCAPE]`、`[NOT] REGEXP`・`RLIKE`、`[NOT] IN`、`比較 ANY`・`SOME`・`ALL (SELECT ...)`、`[NOT] BETWEEN`、`CASE`、`+ - * / DIV % MOD`、`& \| ^ << >> ~`、`\|\|`（つなぐ）、`->`・`->>`（JSON）、`BINARY x`、数字の文字列と数の比較（`id = '5'`） |
| 関数（文字） | `CONCAT CONCAT_WS SUBSTRING SUBSTRING_INDEX LEFT RIGHT LPAD RPAD TRIM LTRIM RTRIM REPLACE INSERT INSTR LOCATE POSITION REPEAT REVERSE SPACE UPPER LOWER LENGTH CHAR_LENGTH OCTET_LENGTH ASCII ORD CHAR FIELD ELT FIND_IN_SET STRCMP FORMAT HEX UNHEX TO_BASE64 FROM_BASE64 QUOTE MAKE_SET EXPORT_SET SOUNDEX`（`SOUNDS LIKE`）`WEIGHT_STRING CHARSET COLLATION COERCIBILITY REGEXP_LIKE REGEXP_REPLACE REGEXP_SUBSTR REGEXP_INSTR`（開始位置・何番目・`$1` の置き換え、後方参照 `\1`、最短一致 `*?`） |
| 関数（数） | `ABS SIGN ROUND TRUNCATE FLOOR CEIL MOD POW SQRT EXP LN LOG LOG10 LOG2 SIN COS TAN ASIN ACOS ATAN ATAN2 COT DEGREES RADIANS PI RAND GREATEST LEAST INTERVAL` |
| 関数（日付） | `NOW CURDATE CURTIME CURRENT_DATE CURRENT_TIMESTAMP UTC_TIMESTAMP DATE TIME YEAR MONTH DAY HOUR MINUTE SECOND QUARTER WEEK WEEKDAY DAYOFWEEK DAYOFYEAR LAST_DAY DAYNAME MONTHNAME EXTRACT DATE_ADD DATE_SUB ADDDATE SUBDATE ADDTIME SUBTIME DATEDIFF TIMEDIFF TIMESTAMPDIFF TIMESTAMPADD DATE_FORMAT TIME_FORMAT STR_TO_DATE UNIX_TIMESTAMP FROM_UNIXTIME MAKEDATE MAKETIME SEC_TO_TIME TIME_TO_SEC TO_DAYS FROM_DAYS YEARWEEK PERIOD_ADD PERIOD_DIFF GET_FORMAT CONVERT_TZ`（時差は `'+09:00'` の形と `UTC`・`SYSTEM`。地域の名前は NULL：MySQL で時差の表を入れていないときと同じ）、`TIMESTAMP(日付, 時刻)`、週のモード 0〜7 と `%U %u %V %v %X %x`、`INTERVAL` の複合単位（`'1 2' DAY_HOUR`・`'2-6' YEAR_MONTH` など） |
| 関数（JSON） | `JSON_EXTRACT JSON_UNQUOTE JSON_OBJECT JSON_ARRAY JSON_QUOTE JSON_SET JSON_INSERT JSON_REPLACE JSON_REMOVE JSON_ARRAY_APPEND JSON_MERGE_PATCH JSON_CONTAINS JSON_CONTAINS_PATH JSON_KEYS JSON_LENGTH JSON_DEPTH JSON_TYPE JSON_VALID JSON_SEARCH JSON_MERGE_PRESERVE JSON_PRETTY JSON_OVERLAPS`、集計 `JSON_ARRAYAGG JSON_OBJECTAGG` |
| 関数（その他） | `CAST CONVERT IF IFNULL NULLIF COALESCE ISNULL UUID IS_UUID DATABASE VERSION USER MD5 SHA1 SHA2 CRC32 INET_ATON INET_NTOA INET6_ATON INET6_NTOA IS_IPV4 IS_IPV6 BENCHMARK`、名前付きロック `GET_LOCK RELEASE_LOCK IS_FREE_LOCK IS_USED_LOCK RELEASE_ALL_LOCKS`（接続が切れたら外す）、集計 `BIT_AND BIT_OR BIT_XOR STDDEV VARIANCE` など |
| トリガー・ストアド | `CREATE TRIGGER`（`BEFORE`/`AFTER` × `INSERT`/`UPDATE`/`DELETE`、`NEW`・`OLD`、`FOLLOWS`・`PRECEDES`）、`CREATE PROCEDURE`・`CREATE FUNCTION`（`IN`/`OUT`/`INOUT`、`BEGIN ... END`・`DECLARE`・`IF`・`CASE`・`WHILE`・`REPEAT`・`LOOP`・`LEAVE`・`ITERATE`、カーソル、`DECLARE ... HANDLER`、`SIGNAL`、結果を返す `SELECT`、中での `COMMIT`）、`CALL`、`DROP`・`SHOW CREATE`・`SHOW ... STATUS`、`information_schema.TRIGGERS`・`ROUTINES` |
| UPSERT など | `INSERT ... ON DUPLICATE KEY UPDATE`（`VALUES(列)`・`AS new` の両方）、`REPLACE`、`INSERT IGNORE`、`INSERT ... SET`、`INSERT ... DEFAULT VALUES`、`UPDATE`・`DELETE` の `ORDER BY ... LIMIT` |
| 複数表の更新 | `UPDATE a JOIN b ON ... SET a.x = b.y`、`UPDATE a, b SET ...`、`DELETE a FROM a JOIN b ...`、`DELETE FROM a USING a JOIN b ...`、別名付きの `UPDATE t AS x`・`DELETE FROM t AS x` |
| トランザクション | `BEGIN`・`START TRANSACTION`・`COMMIT`・`ROLLBACK`、`SAVEPOINT`・`ROLLBACK TO`・`RELEASE SAVEPOINT`、`SET autocommit = 0` |
| 変数 | `@変数`（`SET @x = 1`・`@x := 式`）、SQL の `PREPARE 名前 FROM '文' \| @変数`・`EXECUTE 名前 [USING @a, ...]`・`DEALLOCATE PREPARE`（プロシージャの中の動的 SQL も）、`@@システム変数`（`@@version`・`@@sql_mode` など）、`SET NAMES`・`SET FOREIGN_KEY_CHECKS`・`SET SESSION ...` |
| データベース | `データベース名.表名`、`USE`、`SHOW DATABASES`・`SHOW VARIABLES`・`SHOW CREATE DATABASE`・`SHOW CHARACTER SET`・`SHOW COLLATION`・`SHOW ENGINES`・`SHOW FULL COLUMNS`、`SHOW ... LIKE`・`WHERE`、`information_schema`（TABLES・COLUMNS・STATISTICS・KEY_COLUMN_USAGE・REFERENTIAL_CONSTRAINTS など）、`performance_schema` の状態 |
| 接続 | MySQL の通信方式（普通の問い合わせ・プリペアド文・複数の文・複数の結果）、同時接続、読み取りの同時実行、書き込みどうしの同時実行（行ごとのロック・デッドロックの検出）、分離レベル（`READ COMMITTED`・`REPEATABLE READ`・`SERIALIZABLE`）、`SELECT ... FOR UPDATE`・`FOR SHARE`・`LOCK IN SHARE MODE`、TLS（自己署名の自動作成・TLS 必須の設定）、複数のユーザーと権限（`CREATE USER`・`GRANT`・`REVOKE`・`SHOW GRANTS`、`'名前'@'ホスト'`）、列ごとの権限（`GRANT SELECT (a, b), UPDATE (c) ON t TO u`。`SELECT *`・WHERE で読む列も確かめる）、ロール（`CREATE ROLE`・`DROP ROLE`・`GRANT ロール TO u [WITH ADMIN OPTION]`・`REVOKE ロール FROM u`・`SET DEFAULT ROLE`・`SET ROLE`・`CURRENT_ROLE()`・`activate_all_roles_on_login`。ロールに与えたロールもたどる。ロールではログインできない） |
| 運用 | `SHOW [FULL] PROCESSLIST`・`information_schema.PROCESSLIST`、`KILL [CONNECTION \| QUERY]`、`max_execution_time`（変数とヒント `/*+ MAX_EXECUTION_TIME(ミリ秒) */`）、`SLEEP()`、遅い問い合わせの記録（`--slow-log`） |
| 保守 | `OPTIMIZE TABLE`（表を詰め直す）・`VACUUM`（全部の表）、`ANALYZE TABLE`・`CHECK TABLE`（OK を返すだけ）、`BACKUP TO 'ファイル'`（動かしたままのバックアップ） |
| mysqldump の形 | 版つきコメント `/*!40101 ... */`（8.0.36 以下の版の中身を実行）、`_binary '...'`・`_utf8mb4 '...'`（SQL の文の中のバイナリのバイトもそのまま受け取る）、`SHOW TABLE STATUS`、ビューへの `SHOW CREATE TABLE`・`SHOW FIELDS`、`SELECT SQL_NO_CACHE` などの修飾語、`LOCK TABLES`・`UNLOCK TABLES`・`ALTER TABLE ... DISABLE KEYS`（受け付けるだけ）、`information_schema.FILES`・`COLUMN_STATISTICS`（空）、`SET 変数 = 名前`（`SET character_set_client = utf8mb4`） |
| KuraSQL 独自 | 変更の通知（`LISTEN 表`・`SHOW CHANGES [SINCE 番号]`・`WAIT FOR CHANGES [SINCE 番号] [TIMEOUT 秒]`、ファイルにも残す）、`==`・`!==`（完全に一致の比較）、履歴（`AS OF`・`ALL VERSIONS`・`PURGE HISTORY`）、日本語の名前・日本語のエラー |

### まだ（この順で入れる予定）

| 分類 | 内容 |
|---|---|
| 表の定義 | `SPATIAL` インデックス、列ごとの `COLLATE`（今は受け付けて無視） |
| 追加・更新 | 複数の表をまたぐ `UPDATE IGNORE`・`DELETE IGNORE` |
| その他 | `LOAD XML`、`EXPLAIN` の MySQL 形式、`SET GLOBAL` で遅い問い合わせの記録を切り替える |
| 対象外 | ストレージエンジンの切り替え（必要になったら考える） |

### MySQL と違うところ（わざと）

- 型の扱いは `sql_mode` に従う（MySQL と同じ）：厳格モード（既定）では INT の列に `'abc'` は入らない。厳格モードを外すと（WordPress など）、数の列は読める先頭の数（無ければ 0）、日付の列はゼロの日付にして警告 1366。ゼロの日付 `'0000-00-00'` は、`NO_ZERO_DATE` と厳格モードの両方があるときだけ断る。文字と数を比べるときは文字を数として読む（`'12abc'` は 12、読めなければ 0）
- 文字列の比較は、大文字・小文字、全角・半角の英数字、ひらがな・カタカナ、半角カナ（`ｶﾞ` ＝ `ガ` ＝ `が`）を区別しない（`=`・`LIKE`・`INSTR`・インデックス・一意・`GROUP BY`・`FULLTEXT` すべて）。MySQL の既定（`utf8mb4_0900_ai_ci`）と違い、濁点・半濁点（`ハハ` と `パパ`）とアクセント（é と e）は区別する。全部区別したいときは `a == b`（KuraSQL 独自。否定は `!==`。文字以外は `=` と同じで、インデックスも使う）か、`BINARY x`・`x COLLATE utf8mb4_bin`・`x COLLATE utf8mb4_ja_0900_as_cs`。接続ごとに `SET kurasql_exact_compare = 1` とすると、その接続の `=`・`<>`・`<`・`>`・`IN`・`LIKE`・`<=>`・`ANY`/`ALL` も完全に一致で比べる（一意の制約・`GROUP BY`・`DISTINCT`・`UNION` の重なり、`INSTR` などの関数は変わらない）
- 前の形式のファイルを開くと、文字のキーの作り方が変わったのでインデックスを作り直す（ひらがな・カタカナだけが違う値が一意の列にあると、開けない）
- 列に書いた `REFERENCES`（列の後ろに書く外部キー）も効く（MySQL は無視する）
- `TRUNCATE`・`DROP TABLE` は履歴も消す
- `TIMESTAMP` は `DATETIME` と同じ扱い（時差の変換はしない）
- `\|\|` は文字列をつなぐ（MySQL の既定は OR）
- `==`・`!==` は KuraSQL 独自の「完全に一致」の比較（MySQL には無い演算子で、構文エラーになる。なので MySQL 向けの SQL とはぶつからない）
- `ENUM`・`SET` の並び順は文字の順（MySQL は選択肢の順）。`SET` に数（ビットの値）は入れられない
- ビューは作るときに一度実行して誤りを確かめる。`WITH LOCAL CHECK OPTION` も `CASCADED` として扱う
- `DECIMAL` は 38 桁まで（MySQL は 65 桁）
- `READ UNCOMMITTED` は `READ COMMITTED` と同じに動く（確定していない変更は見せない）
- 主キーの無い表では、REPEATABLE READ のトランザクションで自分が書き換えた行について、見る時点の古い版も見えてしまう（主キーで行を見分けるため）
- REPEATABLE READ で、見る時点より後にほかの接続が変えた表を読むときは、主キーの条件なら履歴のインデックスも使い、それ以外は全件を読む
- ロックは行（版）ごとだけで、範囲のロック（ギャップロック）は無い。`FOR SHARE`・`LOCK IN SHARE MODE` と、外部キーの子を入れたときの親の行は共有ロック（共有どうしは並び、書き換えは待つ）
- DDL（`CREATE`・`ALTER`・`DROP`）もトランザクションの中で取り消せる（MySQL は DDL で確定してしまう）
- `SHOW TABLES` の見出しは MySQL と同じ `Tables_in_データベース名`、`DESCRIBE` は `SHOW COLUMNS` と同じ（`Field`・`Type`・`Null`・`Key`・`Default`・`Extra`）
- `ORDER BY` で同じ値の行どうしの順は、MySQL（主キーの順に読む）と違うことがある（KuraSQL は行を置いた順。インデックスの列を書き換えた行は後ろへ移る）。SQL では決まっていない順なので、順が要るなら `ORDER BY` に主キーも足す
- ストレージエンジンは、MySQL の道具のために `InnoDB` として見せる（`information_schema.TABLES`・`SHOW ENGINES`・`@@default_storage_engine`。中身は KuraSQL の保存方式）
- `LENGTH` は文字数（MySQL はバイト数。バイト数は `OCTET_LENGTH`）
- インデックスの前の部分の長さ（`KEY (name(10))`）と `DESC` は覚えて `SHOW CREATE TABLE` などに出すが、キーは値の全部で作る（`UNIQUE (name(10))` は値の全部で一意かを確かめる）
- 整数の計算が 64 ビットの符号つきを超えても、0〜18446744073709551615 に入れば符号なしの値として返す（`BIGINT UNSIGNED` の上の半分の計算のため。MySQL は符号つき同士のあふれならエラー 1690）
- 整数どうしの `/` は小数を返す（MySQL と同じ）。0 で割ると NULL と警告 1365、INSERT・UPDATE の値なら厳格モードでエラー（MySQL と同じ）
- `SHOW CREATE TABLE` は MySQL と同じ形（型は小文字、`ENGINE=InnoDB`・`COLLATE=utf8mb4_0900_ai_ci`、CHECK は名前の順）。mysqldump の出力をそのまま MySQL に戻せる
- `GROUP BY` に無い列を集計の外で使うとエラー（MySQL の `ONLY_FULL_GROUP_BY` と同じ。`SET sql_mode = ''` など `ONLY_FULL_GROUP_BY` を外すと、MySQL と同じく確かめない）
- `LOCK TABLES`・`UNLOCK TABLES` は受け付けるだけ（書き込みどうしは行のロックで守る）
- `TIME(3)`・`DATETIME(2)` などの小数：MySQL の通信では列の桁どおりに送る（MySQL と同じ）。内蔵の対話画面・式の結果では、小数があるときだけ 6 桁で表示する
- シーケンスは表ではない（`SELECT * FROM シーケンス` で中を見る使い方は無い。番号は `NEXTVAL`・`LASTVAL` で）。`SETVAL` の後の `CACHE` の確保の区切りは MariaDB と違うことがある（`ALTER SEQUENCE` の後は MariaDB と同じく確保の先から）。`mysqldump` はシーケンスを知らないので、写すときは `BACKUP TO` を使う
- `USING`・`NATURAL` で重なった列は左の表の値を使う（`RIGHT`・`FULL` では右の値にならない）

## 履歴の使い方（KuraSQL 独自）

- 書き換え・削除した行は消えずに「版」として残る
- `SELECT * FROM t AS OF '2026-12-01 10:00'` … その時点の内容（`FOR SYSTEM_TIME AS OF` も可）。結合する表ごとに指定できる
- `SELECT * FROM t ALL VERSIONS WHERE id = 1` … すべての版。`_since`（有効になった時刻）・`_until`（終わった時刻、今の版は NULL）が付く
- `INSERT INTO t SELECT * FROM t AS OF '...' WHERE id = 1` … 消した行を戻す
- `PURGE HISTORY t [BEFORE '2026-11-01']` … 古い履歴を消す
- 同じトランザクションの中での途中の値は残さない。値が変わらない UPDATE は版を作らない
- 履歴は残す期間を過ぎたら消す：既定は 30 日（起動オプション `--history-retention 7d`・`SET GLOBAL kurasql_history_retention = 604800`。0 は無期限。SET GLOBAL は再起動で起動オプションの値に戻る）。表ごとに `CREATE TABLE ... HISTORY_RETENTION = 90 DAY`・`ALTER TABLE t HISTORY_RETENTION = 0 | DEFAULT`（単位は SECOND・MINUTE・HOUR・DAY・WEEK・MONTH・YEAR、省略は秒）。期間を過ぎて終わった版は `ALL VERSIONS`・`AS OF` からすぐに見えなくなり、確定のついでに少しずつ（1 秒に 1 回、64 ページずつ）消す。REPEATABLE READ で見ている時点の版は消さない
- 終わった版は表の本体とは別の「履歴の置き場」に置く（今の行を全件読むときは本体だけを読む。REPEATABLE READ の古い時点・`ALL VERSIONS`・`AS OF` は両方を読む）。前の形式のファイルで本体に残っている古い版は、期間を過ぎた版を消す見回りのついでに少しずつ移す
- 履歴は差分で残す：主キーのある表で、更新で終わった版は「主キーと、次の版と違う列の値」だけを残し、読むときに今の版から戻す（閲覧数 +1 のような更新なら、1 行が数十バイト）。削除した行の最後の版と、主キーの無い表の版は丸ごと残す
- 履歴の要らない表は `CREATE TABLE ... HISTORY = OFF`・`ALTER TABLE t HISTORY = OFF`（`ON` で戻す）。書き換え・削除で終わった版は、ほかのトランザクション（REPEATABLE READ で見る時点を決めているもの）が読まなくなった確定のときに消し、履歴のインデックスも持たない。`AS OF`・`ALL VERSIONS` はエラーになる。1000 行の UPDATE が 9.5 → 5.9 ミリ秒、WAL が半分以下（Linux）。MySQL と同じ使い方をする表（セッション・キャッシュ・キューなど）向け。`SHOW CREATE TABLE` には `/*!999999 HISTORY=OFF */` と出す（MySQL は読み飛ばし、KuraSQL は読む）

## 速さの工夫

- 主キー・インデックスのある列の `=`・範囲の条件・`IN (値, ...)` はインデックスで探す（`IN (SELECT ...)` も先にサブクエリを実行して値の並びにしてから引く）
- 確定していない変更が無いときは、条件がインデックスの `=`・範囲だけで、使う列もインデックスで決まる数値の列だけなら（`SELECT COUNT(*) FROM t WHERE cat = 7` など）、本体の行を読まずにインデックスだけで答える
- B+木は、探す・足す・外すをページの上で直接行う（ページが分かれるときだけ組み立て直す）
- 結合は等号の条件があればハッシュ結合。1 つの表だけに関わる条件は結合の前に当てる
- 外側の列を参照するサブクエリ（`EXISTS`・`IN`・集計）は、`内側 = 外側` の形なら準結合に直して 1 回で済ませる（10 万行で 36 秒 → 0.03 秒）
- WAL には、ページの変わったバイトだけを書く（新しく作ったページなどは丸ごと）。差分は「その範囲の新しいバイト」なので、本体のページがチェックポイント以降のどの版でも、順に当てれば最新になる。差分を 8 バイトずつ整数で比べて作る
- B+木の葉にキーを差し込むと後ろがずれて差分が大きくなる。同じ WAL ファイルにそのページの丸ごとの記録がもうあれば、「前の中身のここを写す／このバイトを置く」形で書く（ずれても数十バイト。戻すときは丸ごとの記録から組み立てた中身に当てる）。1000 行の UPDATE で WAL が 1 回 1.6MB → 0.2MB
- 本体へまとめて書く前に、同じページを `<データファイル>-dblwr` に書いて同期する（ダブルライト。InnoDB と同じ考え）。落ちたら、まずこの写しを本体に戻して書きかけで壊れたページを直し、それから WAL をやり直す。写しが欠けていれば（写しを書いている途中で落ちた）、本体はまだ書いていないので WAL だけでよい
- 確定では本体のファイルに書かず、「本体にまだ書いていないページ」の置き場に入れる（読み手・書き手はファイルより先にここを見る）。256MB たまったとき・WAL を切り替えるとき・チェックポイント・閉じるときに、番号の順にまとめて書く（続いた番号は 1 回で）。同じページを何度変えても本体に書くのは 1 回。置き場とバッファプールは同じ中身を共有する（確定で写すのは 1 回）。ダブルライトの写しを書き直す前に、前に書いたページを同期する。`BACKUP TO` は写しにこの置き場を重ねる
- B+木のページは、キーの位置の表（2 バイト × キーの数）とキーの中身（ページの後ろから詰める）に分けて持つ。探すのは位置の表の二分探索、差し込みは位置の表をずらしてキーを足すだけなので、WAL の差分が小さい（大きい索引にばらばらにキーを入れると、WAL が 4 分の 1）。前の形式のファイルは開くときにインデックスを作り直す。ページ番号の表には軽いハッシュを使う
- 確定は WAL を通す。確定で待つディスクの同期は WAL の 1 回だけ（本体の同期はチェックポイントでまとめる）。WAL は `-wal` と `-wal2` の 2 つを交互に使い、64MB たまったらもう片方に切り替えて、古い方は裏のスレッドでチェックポイントする（本体への書き出しも裏。確定は待たされない）。動いている間は WAL を切り詰めずに頭から上書きして使い回し、書く先が足りなくなったら 8MB ずつ 0 で確保する（ファイルの大きさが変わらないので同期が速い。Linux で 1 回 1.9 → 0.9 ミリ秒。MySQL の redo ログと同じ考え）。後ろに残る前の周回の記録は、通し番号が続かないので読まない。閉じるときは両方を空にする。落ちたら、両方の記録を通し番号の順にやり直す。`SHOW STATUS` の `Innodb_os_log_written`・`Innodb_buffer_pool_pages_flushed` で WAL に書いた量・本体に書いたページ数が分かる
- 1 文ずつ自動で確定する書き込みは、ディスクの同期の速さで決まる（Mac は同期 1 回が約 7 ミリ秒で、1 つの接続から 1 秒に約 130 回）。大量に入れるときは `BEGIN`〜`COMMIT` で囲むと速い
- サーバーでは確定の同期をまとめる（グループコミット）：確定では WAL に書くだけにして書き込みの順番を手放し、返事を返す前に同期を待つ。待っている接続のうち 1 つが、それまでの分をまとめて 1 回同期する。同時に書く接続が多いほど速い（Mac で 1 接続 121 回/秒 → 16 接続 957 回/秒）。確定の返事を受けた変更は必ずディスクにある。ほかの接続の読み取りには、同期が済む前のごく短い間に変更が見えることがある
- `SET GLOBAL innodb_flush_log_at_trx_commit = 2`（MySQL と同じ名前。起動時は `--flush-log-at-trx-commit 2`）：WAL への同期を 1 秒に 1 回にまとめる。プログラムが落ちても確定は失われず、OS ごと・電源ごと落ちたときだけ最後の約 1 秒が失われることがある。1 行ずつの INSERT が 1 秒に約 1 万 3 千回、主キーの UPDATE が約 9 千回（Mac・10 万行の表）。既定は 1（毎回同期）
- 全件を読むときは、問い合わせに出てくる列だけを読み（ほかの列の文字列は作らない）、見えない版は中身を読まず、読みながら条件で絞る（`SELECT *`・相関サブクエリ・窓関数などでは全部の列を読む）
- `ORDER BY ... LIMIT n` は、全部を並べずに先頭の n 件（OFFSET 込み）だけを選んで並べる。文字の並べ替えは、比べる形を行ごとに 1 回だけ作る。1 つの表で並べ方が表の列だけで決まるときは、並べる列と条件の列だけを読みながら先頭の候補を残し、選んだ行だけを全部読む
- `SELECT COUNT(*) FROM 表`（条件なし）は、行の中身を読まずに見える版を数える
- 行の繰り返しの前に、式の列の位置を決めておく（行ごとに名前で探さない）。GROUP BY・結合のキーは、列そのものなら値をコピーせずに作る。整数の SUM は整数のまま足す
- 接続によらないシステム変数は 1 回だけ作り、文ごとには接続ごとの値を数個控えるだけ（読むときにその場で答える）
- 比較（`=`・`<` など）と `LIKE` は、列と定数の値をコピーせずに比べる。比べる形にしても変わらない文字列（漢字・ひらがな・小文字の英数字など）は変換を通さない。`LIKE` の前方一致・途中一致・完全一致はそのまま探す
- 条件が索引で探す条件そのもの（`id BETWEEN ...` など）なら、読んだ行で確かめ直さない。`SELECT *` などで出力が列そのものだけなら、値をコピーせずに行から移す
- GROUP BY・結合のキーの表は軽いハッシュを使う
- 逐次集計：集計が COUNT・SUM・AVG・MIN・MAX（DISTINCT なし）だけなら、行を受け取るたびに足し込み、グループごとに最初の 1 行と途中の値だけを残す（行を溜めない）。表を結合して集計するときは、最後の結合の結果を溜めずにそのまま集計へ流す。ほかの集計（GROUP_CONCAT・DISTINCT つきなど）や窓関数・サブクエリがあれば、今までどおり行を溜めて計算する
- `LIKE` はパターンを 1 回だけ組み立てて使い回し、前方一致（`'abc%'`）は先頭だけ比べる
- バッファプール：確定した内容のページを全部の接続で共有してメモリに置く（`src/pool.rs`）。既定 128MB（MySQL と同じ）。起動時 `--buffer-pool 512M`、動かしたまま `SET GLOBAL innodb_buffer_pool_size = バイト数` で変えられる。いっぱいになったら CLOCK 方式で最近読まれていないページから 1 枚ずつ入れ替える。同時に読む接続が取り合わないよう 16 区画に分ける。書き手は変更中のページだけを手元に持ち、読み直しはバッファプールから。確定のときに書いたページを入れる（その間は読み取りを止めているので、古いページは見えない）
- `SHOW STATUS LIKE 'Innodb_buffer_pool%'` で、入っているページの数・読もうとした回数・ファイルから読んだ回数が分かる
- 表の定義（カタログ）は、確定の番号が同じあいだ読み手どうしで共有する（文ごとに読み直さない）。書き換えるときだけ写す
- 100 万行（272MB）の表で、表全体からばらばらに主キーで読む：8 接続で 12.9 万 → 15.6 万回/秒（OS のファイルキャッシュが温まった状態どうしの比較）。バッファプールを 1GB にすると、ファイルから読む回数は 1.5% まで減る
- 速さを測る：`cargo run --release --example bench [行数]`（`BENCH_SYNC=2` で上の設定）。10 万行の表（Mac）で、全件の `COUNT(*)` 3.7 ミリ秒・`WHERE` 付き 4.6 ミリ秒・`GROUP BY` 20 ミリ秒・`ORDER BY ... LIMIT 10` 15 ミリ秒・前方一致の `LIKE` 9 ミリ秒・主キーで 1 行 0.009 ミリ秒

## 中身の構成

| ファイル | 役割 |
|---|---|
| `src/lexer.rs` | SQL をトークンに分ける |
| `src/parser.rs` / `src/ast.rs` | トークンから構文木を作る（再帰下降） |
| `src/executor.rs` | 表の定義・追加・更新・削除、インデックスを使う計画 |
| `src/query.rs` | SELECT（結合・集計・サブクエリ・UNION・WITH） |
| `src/eval.rs` | 式と関数の計算、列の見つけ方 |
| `src/btree.rs` | B+木インデックス |
| `src/catalog.rs` | テーブル・インデックスの定義をファイルに保存する |
| `src/heap.rs` | 行をページ（スロット方式）に入れる |
| `src/pager.rs` | ページの読み書き・WAL・文の取り消し・表の形を変えるトランザクションの控え |
| `src/txn.rs` | トランザクション：行ごとのロック・確定・取り消し・落ちた後の掃除 |
| `src/server.rs` | MySQL の通信方式・ロック待ちとデッドロックの検出 |
| `src/ddl.rs` / `src/viewdml.rs` | 表の定義の変更 / ビューへの書き込み |
| `src/fulltext.rs` / `src/jsontable.rs` / `src/loaddata.rs` | FULLTEXT / JSON_TABLE / LOAD DATA |
| `src/privs.rs` | ユーザーと権限 |
| `src/notify.rs` | 変更の通知 |
| `src/resultmeta.rs` | 結果の列がどの表のどの列から来たか（通信で返す列の型） |
| `src/sequence.rs` | シーケンスの番号の置き場（`<データファイル>-seq`） |
| `src/http.rs` / `src/admin.html` | 管理画面（ブラウザ） |
| `src/time.rs` | 履歴の時刻（現地時間との変換） |
| `src/format.rs` | 結果を表の形で表示する |

索引（FULLTEXT も）の値が 1 つも変わらない UPDATE は、新しい版の索引の項目を足さず、確定のときに古い版と新しい版の中身を入れ替える（今の版が元の位置に残るので、索引は直さなくてよい。行の位置が変わらないので、ロックもそのまま）。確定までは、自分のトランザクションが索引から古い版に来たら、新しい版へ案内する（転送表。SAVEPOINT ごとに控える）。ページに入らないときや表の形を変えるときは、新しい版の索引の項目を足して今までの方式にする。

行は `[有効になった時刻][終わった時刻][値...]` の形で保存する。確定していないトランザクションの版は、時刻の代わりに `-トランザクション番号` を書き、これが行のロックを兼ねる（確定のときに時刻へ書き換える）。インデックスには今の版だけを入れる（確定していないトランザクションが終わらせた版は、確定まで残す）。主キーのある表は、終わった版を「履歴のインデックス」（主キー → 版）に移す。

### シーケンスの番号の守り方

- 定義はカタログ（確定・取り消しに従う。`CREATE SEQUENCE` も取り消せる）。今の番号はデータファイルの横の `<データファイル>-seq` に置く（確定・取り消しと関係なく進む）
- 番号は `CACHE` の数（既定 1000）ずつまとめて確保し、確保した先を `-seq` に書いて fsync してから出す。落ちたら確保した先から続ける（出さなかった分は飛ぶが、同じ番号は出さない）。`NOCACHE` は 1 つずつ書くので飛ばない
- きちんと閉じたときは次の番号そのものを書く（飛ばない）。`BACKUP TO` は `<写し>-seq` も作る（写しから開いても元で出した番号と重ならない）
- 同時に取る接続どうしは 1 つの置き場を共有する（8 接続 × 150 回で 1〜1200 が重複・欠番なし）

## 今の制限

- 履歴を見る検索（`AS OF`・`ALL VERSIONS`）は、主キーの条件があれば履歴のインデックスで引く（22 万版の表で 0.05 秒 → 0.000 秒）。それ以外の条件は全件を読む。前の形式のファイルの表は、`OPTIMIZE TABLE` か `ALTER TABLE` の後から履歴のインデックスを使う
- 履歴の分だけファイルが大きくなる（`PURGE HISTORY` で減らす）。消した行の空きは `OPTIMIZE TABLE`・`VACUUM` で詰めるまで使い回さない（詰めるとファイルの終わりも切り詰める）
- 1 行は 64MB まで（MySQL の `max_allowed_packet` の既定と同じ。2000 バイトを超える行は「あふれページ」に置く。`REPEAT` などの結果が 64MB を超えると、MySQL と同じく NULL）。インデックスに入れる値は約 1000 バイトまで
- トランザクション中の変更はすべてメモリに置く（とても大きな変更には向かない）
- `LOAD DATA` は UTF-8 のファイルだけ。空の欄は、文字以外の列では NULL にする（MySQL は 0 にして警告）。`LOCAL` でないときはサーバーの上のファイルを読むので `FILE` 権限が要る
- `FULLTEXT`：英数字は単語ごと、かな・漢字は 2 文字ずつに切る（MySQL の ngram は英数字も 2 文字ずつ）。関連度は tf × idf²（idf = ln(1 + 行数 / 語を含む行数)）で、数値は MySQL と違う。語が全部の行にあっても当たる。ストップワード・最短の語の長さは無い。`WITH QUERY EXPANSION` は受け付けて普通の検索をする
- 生成列は `VIRTUAL` でも値をファイルに保存する（読むときに計算しない）
- `UPDATE IGNORE` で `NOT NULL` の列に NULL を入れようとした行は飛ばす（MySQL は 0 や空文字にして入れる）
- 管理者（起動時の `--user`）は表の中には持たず、いつでも全部の権限を持つ。権限の変更はすぐに効く（`FLUSH PRIVILEGES` は受け付けるだけ）
- 権限はデータベース全体（`db.*`）・表（`db.表`）・全体（`*.*`）・列の 4 段。ロールの作成・付け外しには `CREATE USER` の権限が要る（MySQL の `ROLE_ADMIN` の代わり）。`mandatory_roles` は受け付けるだけ

## これからの段階

| 段階 | 中身 |
|---|---|
| 次 | 未定 |

## 独自機能の候補（履歴の次）

- **JSON 列**：`data->'$.name'` のように中身で検索

## ライセンス

MIT License（[LICENSE-MIT](LICENSE-MIT)）と Apache License 2.0（[LICENSE-APACHE](LICENSE-APACHE)）の、どちらか好きなほうを選んで使える（Rust でよく使われる形）。Copyright 2026 株式会社マイレージテクノ

送ってもらった変更（プルリクエストなど）は、特に断りが無ければ、この 2 つのライセンスの両方で受け取る。

*Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this work shall be dual licensed as above, without any additional terms or conditions.*
