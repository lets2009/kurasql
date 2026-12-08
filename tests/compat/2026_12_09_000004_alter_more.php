<?php
use Illuminate\Database\Migrations\Migration;
use Illuminate\Database\Schema\Blueprint;
use Illuminate\Support\Facades\Schema;
return new class extends Migration {
    public function up(): void {
        Schema::table('tags', function (Blueprint $t) {
            $t->string('color', 7)->nullable()->after('name');
            $t->index('hits', 'tags_hits_ix');
        });
        Schema::table('logs', function (Blueprint $t) {
            $t->renameIndex('logs_msg_fulltext', 'logs_msg_ft');
            $t->decimal('score', 10, 3)->nullable()->change();
            $t->dropColumn('ratio');
            $t->string('level')->default('info')->comment('重要度');
        });
        Schema::rename('logs', 'app_logs');
    }
    public function down(): void {
        Schema::rename('app_logs', 'logs');
        Schema::table('logs', function (Blueprint $t) {
            $t->dropColumn('level');
            $t->double('ratio')->nullable();
            $t->renameIndex('logs_msg_ft', 'logs_msg_fulltext');
        });
        Schema::table('tags', function (Blueprint $t) {
            $t->dropIndex('tags_hits_ix');
            $t->dropColumn('color');
        });
    }
};
