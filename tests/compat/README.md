# 互換性の確認（手で動かす）

`cargo test` には入っていない、実際のクライアントでの確認。

```sh
hakodb serve app.hdb --port 3399 --password himitsu
php tests/compat/pdo.php                 # PDO（プリペアドのエミュレートあり・なし）
php tests/compat/pdo_types_mysqli.php    # 型付きの結果・mysqli・複数の結果
docker run --rm -it mysql:8.0 mysql -h host.docker.internal -P 3399 -uroot -phimitsu app
```

Laravel：新しい Laravel の `.env` を `DB_CONNECTION=mysql`・`DB_PORT=3399`・`DB_DATABASE=laravel` にし、
`hakodb serve laravel.hdb --port 3399 --password himitsu` を起動して、
ここの 2 つのマイグレーションを `database/migrations/` に入れてから：

```sh
php artisan migrate:fresh --force
LARAVEL_DIR=/path/to/laravel php tests/compat/laravel_eloquent.php
php artisan db:show && php artisan db:table posts && php artisan migrate:rollback --force
```

2026-12-07 時点で、Laravel 13・PHP 8.5（pdo_mysql・mysqli）・mysql 8.0 の公式クライアントで通ることを確かめた。

WordPress：Docker で WordPress（PHP 8.3）を hakodb につなぎ、`wp core install`、投稿・固定ページ・カテゴリー・タグ・コメント・ユーザー・検索・メニュー・リビジョン・ゴミ箱・オプション・一時データ・書き出し・`search-replace`、表側の画面・管理画面・REST API、WooCommerce（REST API で商品・カテゴリー・クーポン・顧客・注文・在庫・売上レポート）を流し、本物の MySQL 8.0 につないだ WordPress と結果を突き合わせた（2026-12-09。違いは同じ値の行どうしの並び順と、表の大きさの数字だけ）。
