<?php
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;
return new class extends Migration {
    public function up(): void {
        Schema::table('posts', function (Blueprint $t) {
            $t->string('slug')->nullable()->after('title');
            $t->unique('slug');
            $t->renameColumn('body', 'content');
            $t->string('title', 200)->change();
        });
    }
    public function down(): void {
        Schema::table('posts', function (Blueprint $t) {
            $t->dropUnique(['slug']);
            $t->dropColumn('slug');
            $t->renameColumn('content', 'body');
        });
    }
};
