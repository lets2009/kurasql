<?php
// Laravel の色々な機能を流し、結果を 1 行ずつ出す（KuraSQL と MySQL で突き合わせる用）
require getenv('LARAVEL_DIR') . '/vendor/autoload.php';
$app = require getenv('LARAVEL_DIR') . '/bootstrap/app.php';
$app->make(Illuminate\Contracts\Console\Kernel::class)->bootstrap();

use App\Models\User;
use Illuminate\Database\Eloquent\Model;
use Illuminate\Database\Eloquent\SoftDeletes;
use Illuminate\Database\Eloquent\Concerns\HasUlids;
use Illuminate\Support\Facades\Cache;
use Illuminate\Support\Facades\DB;
use Illuminate\Support\Facades\Schema;

class Post extends Model {
    use SoftDeletes;
    protected $guarded = [];
    protected $casts = ['meta' => 'array', 'published' => 'boolean', 'price' => 'decimal:2'];
    public function user() { return $this->belongsTo(User::class); }
    public function tags() { return $this->belongsToMany(Tag::class)->withPivot('note')->withTimestamps(); }
    public function comments() { return $this->hasMany(Comment::class); }
}
class Tag extends Model { public $timestamps = false; protected $guarded = []; public function posts() { return $this->belongsToMany(Post::class); } }
class Comment extends Model { use HasUlids; public $timestamps = false; protected $guarded = []; protected $casts = ['posted_at' => 'datetime']; }
class AppLog extends Model { protected $table = 'app_logs'; public $timestamps = false; protected $guarded = []; }

$step = 0;
function out($label, $v) {
    global $step;
    $step++;
    echo sprintf("%02d %s: %s\n", $step, $label, is_string($v) ? $v : json_encode($v, JSON_UNESCAPED_UNICODE | JSON_PRESERVE_ZERO_FRACTION));
}
function attempt($label, callable $f) {
    try { out($label, $f()); } catch (Throwable $e) { out($label, 'ERR ' . get_class($e) . ' ' . preg_replace('/\s+/', ' ', substr($e->getMessage(), 0, 160))); }
}

attempt('ユーザー', function () {
    $ids = [];
    foreach (['山田', '佐藤', '鈴木'] as $i => $n) {
        $ids[] = User::create(['name' => $n, 'email' => "u$i@example.com", 'password' => 'x'])->id;
    }
    return $ids;
});
attempt('投稿を作る', function () {
    $made = [];
    foreach (range(1, 12) as $i) {
        $made[] = Post::create([
            'user_id' => ($i % 3) + 1, 'title' => "題 $i", 'slug' => "s$i", 'price' => $i * 100.5,
            'meta' => ['tags' => ["t$i", '日本語'], 'n' => $i], 'published' => $i % 2 == 0, 'status' => $i % 4 ? 'draft' : 'public',
            'created_at' => sprintf('2026-%02d-10 09:00:00', ($i % 12) + 1),
        ])->id;
    }
    return count($made);
});
attempt('タグ', function () {
    foreach (['php', 'rust', 'sql', '日本語'] as $n) Tag::create(['name' => $n]);
    Post::find(1)->tags()->attach([1 => ['note' => 'メモ'], 2 => ['note' => null]]);
    Post::find(2)->tags()->sync([2, 3]);
    Post::find(3)->tags()->syncWithoutDetaching([3, 4]);
    Post::find(3)->tags()->updateExistingPivot(4, ['note' => '更新']);
    return Post::find(1)->tags->pluck('pivot.note', 'name');
});
attempt('コメント', function () {
    $c = Comment::create(['post_id' => 1, 'body' => '良い', 'stars' => 5, 'ref' => '9b2c7a36-1c1e-4c5f-9d1e-2a3b4c5d6e7f', 'commentable_type' => 'Post', 'commentable_id' => 1, 'ip' => '192.168.0.1']);
    Comment::create(['post_id' => 1, 'body' => '普通', 'stars' => 3, 'commentable_type' => 'Post', 'commentable_id' => 1]);
    Comment::create(['post_id' => 2, 'body' => 'ふむ', 'commentable_type' => 'Post', 'commentable_id' => 2]);
    return [strlen($c->id), Comment::where('id', $c->id)->value('body')];
});
attempt('先読み', fn() => Post::with(['user', 'tags'])->whereIn('id', [1, 2, 3])->orderBy('id')->get()->map(fn($p) => [$p->user->name, $p->tags->pluck('name')->sort()->values()]));
attempt('件数つき', fn() => Post::withCount(['comments', 'tags'])->orderByDesc('comments_count')->orderBy('id')->limit(3)->get(['id'])->map(fn($p) => [$p->id, $p->comments_count, $p->tags_count]));
attempt('whereHas', fn() => Post::whereHas('tags', fn($q) => $q->where('name', 'rust'))->orderBy('id')->pluck('id'));
attempt('doesntHave', fn() => Post::doesntHave('comments')->count());
attempt('withAvg・withSum', fn() => Post::withAvg('comments', 'stars')->withSum('comments', 'stars')->find(1)->only(['comments_avg_stars', 'comments_sum_stars']));
attempt('ページ送り', function () { $p = Post::orderBy('id')->paginate(5, ['id'], 'page', 2); return [$p->total(), $p->lastPage(), $p->pluck('id')]; });
attempt('simplePaginate', fn() => Post::orderBy('id')->simplePaginate(5, ['id'], 'page', 3)->pluck('id'));
attempt('cursorPaginate', fn() => Post::orderBy('id')->cursorPaginate(4, ['id'])->pluck('id'));
attempt('JSON の条件', fn() => [Post::where('meta->n', '>', 10)->count(), Post::whereJsonContains('meta->tags', 't3')->value('id'), Post::whereJsonLength('meta->tags', 2)->count()]);
attempt('JSON の更新', function () { Post::where('id', 1)->update(['meta->n' => 99]); return Post::find(1)->meta; });
attempt('日付の条件', fn() => [Post::whereYear('created_at', 2026)->count(), Post::whereMonth('created_at', 3)->pluck('id'), Post::whereDate('created_at', '2026-05-10')->count(), Post::whereBetween('created_at', ['2026-02-01', '2026-04-30'])->count()]);
attempt('集計', fn() => [Post::sum('price'), Post::avg('price'), Post::max('price'), Post::min('created_at'), Post::where('published', true)->count()]);
attempt('groupBy・having', fn() => DB::table('posts')->select('user_id', DB::raw('COUNT(*) AS n'), DB::raw('SUM(price) AS s'))->groupBy('user_id')->having('n', '>', 3)->orderBy('user_id')->get());
attempt('サブクエリの列', fn() => User::addSelect(['last_title' => Post::select('title')->whereColumn('user_id', 'users.id')->latest('id')->limit(1)])->orderBy('id')->pluck('last_title'));
attempt('whereIn サブクエリ', fn() => Post::whereIn('user_id', User::select('id')->where('name', '佐藤'))->count());
attempt('UNION', fn() => DB::table('tags')->select('name')->where('id', 1)->union(DB::table('tags')->select('name')->where('id', 2))->orderBy('name')->pluck('name'));
attempt('when・orWhere', fn() => Post::when(true, fn($q) => $q->where(fn($w) => $w->where('status', 'public')->orWhere('price', '<', 200)))->orderBy('id')->pluck('id'));
attempt('LIKE・orderByRaw', fn() => Post::where('title', 'like', '題 1%')->orderByRaw('price DESC')->pluck('id'));
attempt('distinct・pluck', fn() => Post::distinct()->orderBy('user_id')->pluck('user_id'));
attempt('exists', fn() => [Post::where('id', 1)->exists(), Post::where('id', 999)->doesntExist()]);
attempt('chunkById', function () { $n = 0; Post::orderBy('id')->chunkById(5, function ($rows) use (&$n) { $n += count($rows); }); return $n; });
attempt('cursor・lazy', function () { $n = 0; foreach (Post::cursor() as $p) $n++; return [$n, Post::lazy(4)->count()]; });
attempt('increment・decrement', function () { Tag::where('id', 1)->increment('hits', 5); Tag::where('id', 1)->decrement('hits'); return Tag::find(1)->hits; });
attempt('updateOrCreate・firstOrCreate', function () {
    Tag::updateOrCreate(['name' => 'php'], ['hits' => 10]);
    Tag::firstOrCreate(['name' => 'go'], ['hits' => 1]);
    return Tag::orderBy('id')->pluck('hits', 'name');
});
attempt('upsert', function () {
    Tag::upsert([['name' => 'rust', 'hits' => 7], ['name' => 'zig', 'hits' => 2]], ['name'], ['hits']);
    return Tag::orderBy('name')->pluck('hits', 'name');
});
attempt('insertOrIgnore', fn() => [DB::table('tags')->insertOrIgnore([['name' => 'php'], ['name' => 'c']]), Tag::count()]);
attempt('insertGetId', fn() => DB::table('tags')->insertGetId(['name' => 'kotlin']) > 0);
attempt('トランザクション（取り消し）', function () {
    try { DB::transaction(function () { Tag::create(['name' => 'tx']); throw new RuntimeException('x'); }); } catch (RuntimeException $e) {}
    return Tag::where('name', 'tx')->count();
});
attempt('入れ子のトランザクション', function () {
    DB::beginTransaction();
    Tag::create(['name' => 'outer']);
    DB::beginTransaction();
    Tag::create(['name' => 'inner']);
    DB::rollBack();
    DB::commit();
    return [Tag::where('name', 'outer')->count(), Tag::where('name', 'inner')->count()];
});
attempt('ロック', function () { return DB::transaction(fn() => [Post::where('id', 1)->lockForUpdate()->value('id'), Post::where('id', 2)->sharedLock()->value('id')]); });
attempt('論理削除', function () { Post::find(12)->delete(); $a = Post::count(); Post::withTrashed()->find(12)->restore(); return [$a, Post::count(), Post::onlyTrashed()->count()]; });
attempt('一括更新・削除', fn() => [Post::where('status', 'draft')->update(['content' => null]), Comment::where('stars', '<', 4)->delete()]);
attempt('全文検索', function () {
    AppLog::create(['msg' => 'database engine written in rust', 'y' => 2026, 'at' => '10:20:30', 'day' => '2026-12-09', 'raw' => "\x00\x01", 'flags' => 'a,c', 'score' => 1.25]);
    AppLog::create(['msg' => 'php framework', 'level' => 'warn']);
    return [AppLog::whereFullText('msg', 'rust')->count(), AppLog::where('level', 'warn')->value('msg')];
});
attempt('いろいろな型', fn() => AppLog::orderBy('id')->first()->only(['y', 'at', 'day', 'code', 'flags', 'score', 'level']));
attempt('生の SQL', fn() => [DB::select('SELECT 1 + ? AS v', [2])[0]->v, DB::scalar('SELECT COUNT(*) FROM tags'), DB::affectingStatement('UPDATE tags SET hits = hits WHERE id < 0')]);
attempt('名前つきの値', fn() => DB::select('SELECT :a AS a, :b AS b', ['a' => '甲', 'b' => 2]));
attempt('キャッシュ（database）', function () {
    config(['cache.default' => 'database']);
    Cache::put('k', ['x' => 1], 60);
    Cache::increment('cnt');
    Cache::increment('cnt', 4);
    $l = Cache::lock('lk', 10);
    $got = $l->get();
    $l->release();
    return [Cache::get('k'), Cache::get('cnt'), $got, Cache::has('none')];
});
attempt('キュー（database）', function () {
    config(['queue.default' => 'database']);
    dispatch(function () { DB::table('tags')->insert(['name' => 'from-job']); });
    $n = DB::table('jobs')->count();
    Illuminate\Support\Facades\Artisan::call('queue:work', ['--once' => true, '--stop-when-empty' => true]);
    return [$n, DB::table('jobs')->count(), Tag::where('name', 'from-job')->count()];
});
attempt('Schema の情報', fn() => [Schema::hasTable('app_logs'), Schema::hasColumns('tags', ['name', 'color']), Schema::getColumnType('posts', 'price'), count(Schema::getTables()) > 5]);
attempt('Schema の列', fn() => collect(Schema::getColumns('tags'))->map(fn($c) => [$c['name'], $c['type'], $c['nullable'], $c['default'], $c['auto_increment']])->all());
attempt('Schema のインデックス', fn() => collect(Schema::getIndexes('post_tag'))->map(fn($i) => [$i['name'], $i['columns'], $i['unique'], $i['primary']])->sortBy(0)->values()->all());
attempt('Schema の外部キー', fn() => collect(Schema::getForeignKeys('comments'))->map(fn($f) => [$f['columns'], $f['foreign_table'], $f['on_delete']])->all());
attempt('CASCADE', function () { User::find(1)->delete(); return [Post::withTrashed()->count(), DB::table('post_tag')->count(), Comment::count()]; });
attempt('一意の重複', function () { try { Tag::create(['name' => 'php']); return 'no'; } catch (Illuminate\Database\UniqueConstraintViolationException $e) { return 'UniqueConstraintViolationException'; } });
attempt('外部キーの違反', function () { try { Post::create(['user_id' => 999, 'title' => 'x', 'slug' => 'zz']); return 'no'; } catch (Illuminate\Database\QueryException $e) { return $e->errorInfo[1]; } });
attempt('存在しない列', function () { try { DB::table('tags')->where('nope', 1)->get(); return 'no'; } catch (Illuminate\Database\QueryException $e) { return $e->errorInfo[1]; } });
