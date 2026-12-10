# 互換性の確認（手で動かす）

`cargo test` には入っていない、実際のクライアントでの確認。

```sh
kurasql serve app.hdb --port 3399 --password himitsu
php tests/compat/pdo.php                 # PDO（プリペアドのエミュレートあり・なし）
php tests/compat/pdo_types_mysqli.php    # 型付きの結果・mysqli・複数の結果
docker run --rm -it mysql:8.0 mysql -h host.docker.internal -P 3399 -uroot -phimitsu app
```

Laravel：新しい Laravel の `.env` を `DB_CONNECTION=mysql`・`DB_PORT=3399`・`DB_DATABASE=laravel` にし、
`kurasql serve laravel.hdb --port 3399 --password himitsu` を起動して、
ここの 2 つのマイグレーションを `database/migrations/` に入れてから：

```sh
php artisan migrate:fresh --force
LARAVEL_DIR=/path/to/laravel php tests/compat/laravel_eloquent.php
php artisan db:show && php artisan db:table posts && php artisan migrate:rollback --force
```

2026-12-07 時点で、Laravel 13・PHP 8.5（pdo_mysql・mysqli）・mysql 8.0 の公式クライアントで通ることを確かめた。

WordPress：Docker で WordPress（PHP 8.3）を KuraSQL につなぎ、`wp core install`、投稿・固定ページ・カテゴリー・タグ・コメント・ユーザー・検索・メニュー・リビジョン・ゴミ箱・オプション・一時データ・書き出し・`search-replace`、表側の画面・管理画面・REST API、WooCommerce（REST API で商品・カテゴリー・クーポン・顧客・注文・在庫・売上レポート）を流し、本物の MySQL 8.0 につないだ WordPress と結果を突き合わせた（2026-12-09。違いは同じ値の行どうしの並び順と、表の大きさの数字だけ）。

Laravel の機能一式：ここのマイグレーション 4 つ（`2026_12_07_*`・`2026_12_09_*`）を入れてから、

```sh
php artisan migrate:fresh --force
LARAVEL_DIR=/path/to/laravel php tests/compat/laravel_features.php
php artisan migrate:rollback --step=2 --force && php artisan migrate --force
```

関連（belongsTo・hasMany・belongsToMany と中間テーブル）・先読み・withCount/withSum/withAvg・whereHas・ページ送り 3 種・
JSON の条件と更新・日付の条件・集計・サブクエリ・UNION・chunkById・cursor・upsert・insertOrIgnore・入れ子のトランザクション・
ロック・論理削除・全文検索・いろいろな型・名前つきの値・database のキャッシュとキュー・Schema の情報・CASCADE・エラーの番号の
50 項目。2026-12-09 に Laravel 13.45・PHP 8.3 で、MySQL 8.0 につないだときと出力が同じになることを確かめた（違いはエラーの文言が日本語なことだけ）。
