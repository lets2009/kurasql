<?php
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;
return new class extends Migration {
    public function up(): void {
        Schema::create('posts', function (Blueprint $t) {
            $t->id();
            $t->foreignId('user_id')->constrained()->cascadeOnDelete();
            $t->string('title', 100);
            $t->text('body')->nullable();
            $t->decimal('price', 8, 2)->default(0);
            $t->boolean('published')->default(false);
            $t->json('meta')->nullable();
            $t->enum('status', ['draft', 'public'])->default('draft');
            $t->timestamps();
            $t->softDeletes();
            $t->index(['user_id', 'published']);
        });
    }
    public function down(): void { Schema::dropIfExists('posts'); }
};
