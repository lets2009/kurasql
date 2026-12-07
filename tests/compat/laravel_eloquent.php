<?php
require getenv('LARAVEL_DIR') . '/vendor/autoload.php';
$app = require getenv('LARAVEL_DIR') . '/bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();
use App\Models\User;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;
class Post extends Illuminate\Database\Eloquent\Model { use Illuminate\Database\Eloquent\SoftDeletes; protected $guarded = []; protected $casts = ['meta' => 'array', 'published' => 'boolean']; }
$u = User::create(['name' => '山田太郎', 'email' => 'yamada@example.com', 'password' => bcrypt('pass')]);
echo "User id: {$u->id}\n";
$p = Post::create(['user_id' => $u->id, 'title' => 'はじめての投稿', 'slug' => 'hajimete', 'price' => 1200.5, 'meta' => ['tags' => ['日記', 'rust']], 'published' => true]);
Post::create(['user_id' => $u->id, 'title' => '下書き', 'slug' => 'draft']);
echo "Post: ", json_encode(Post::find($p->id)->only(['id', 'title', 'price', 'meta', 'published', 'status']), JSON_UNESCAPED_UNICODE), "\n";
echo "公開済み: ", Post::where('published', true)->count(), " / 全部: ", Post::count(), "\n";
echo "集計: ", json_encode(DB::table('posts')->selectRaw('user_id, COUNT(*) AS n, SUM(price) AS total')->groupBy('user_id')->first()), "\n";
echo "JSON: ", Post::where('meta->tags', 'like', '%rust%')->value('title'), "\n";
DB::transaction(function () use ($p) { $p->update(['title' => '更新した題']); });
echo "更新: ", Post::find($p->id)->title, " / updated_at が入った: ", Post::find($p->id)->updated_at ? 'はい' : 'いいえ', "\n";
$p->delete();
echo "論理削除後: ", Post::count(), " 件（withTrashed: ", Post::withTrashed()->count(), "）\n";
try { User::create(['name' => 'x', 'email' => 'YAMADA@example.com', 'password' => 'x']); }
catch (Illuminate\Database\UniqueConstraintViolationException $e) { echo "重複は UniqueConstraintViolationException になりました\n"; }
echo "ページ送り: ", User::paginate(10)->total(), " 件\n";
$u->delete();
echo "ユーザーを消すと投稿も消える（CASCADE）: ", Post::withTrashed()->count(), " 件\n";
echo "Schema: ", json_encode(Schema::getColumnListing('posts')), "\n";
echo "hasColumn slug: ", Schema::hasColumn('posts', 'slug') ? 'はい' : 'いいえ', "\n";
echo "外部キー: ", json_encode(array_map(fn($f) => $f['name'], Schema::getForeignKeys('posts'))), "\n";
echo "インデックス: ", json_encode(array_map(fn($i) => $i['name'], Schema::getIndexes('posts'))), "\n";
