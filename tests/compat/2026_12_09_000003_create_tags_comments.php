<?php
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;
return new class extends Migration {
    public function up(): void {
        Schema::create('tags', function (Blueprint $t) {
            $t->id();
            $t->string('name')->unique();
            $t->unsignedInteger('hits')->default(0);
        });
        Schema::create('post_tag', function (Blueprint $t) {
            $t->foreignId('post_id')->constrained()->cascadeOnDelete();
            $t->foreignId('tag_id')->constrained()->cascadeOnDelete();
            $t->string('note')->nullable();
            $t->timestamps();
            $t->primary(['post_id', 'tag_id']);
        });
        Schema::create('comments', function (Blueprint $t) {
            $t->ulid('id')->primary();
            $t->foreignId('post_id')->constrained()->cascadeOnDelete();
            $t->uuid('ref')->nullable()->index();
            $t->string('body', 500);
            $t->unsignedTinyInteger('stars')->nullable();
            $t->dateTime('posted_at', 3)->useCurrent();
            $t->ipAddress('ip')->nullable();
            $t->morphs('commentable');
        });
        Schema::create('logs', function (Blueprint $t) {
            $t->bigIncrements('id');
            $t->mediumText('msg');
            $t->float('score', 53)->nullable();
            $t->double('ratio')->nullable();
            $t->year('y')->nullable();
            $t->time('at')->nullable();
            $t->date('day')->nullable();
            $t->binary('raw')->nullable();
            $t->char('code', 3)->default('ABC');
            $t->set('flags', ['a', 'b', 'c'])->nullable();
            $t->fullText('msg');
        });
    }
    public function down(): void {
        Schema::dropIfExists('logs');
        Schema::dropIfExists('comments');
        Schema::dropIfExists('post_tag');
        Schema::dropIfExists('tags');
    }
};
