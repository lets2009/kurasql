<?php
$pdo = new PDO('mysql:host=127.0.0.1;port=3399;dbname=app', 'root', 'himitsu', [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION, PDO::ATTR_EMULATE_PREPARES => false]);
$st = $pdo->prepare("SELECT id, name, score, born, created_at, id * 1.5 AS f, CAST(1.5e0 AS DOUBLE) AS d, TIME('10:20:30') AS t, TRUE AS b FROM users WHERE id = ?");
$st->execute([1]);
var_dump($st->fetch(PDO::FETCH_ASSOC));
echo "--- mysqli\n";
$m = new mysqli('127.0.0.1', 'root', 'himitsu', 'app', 3399);
$s = $m->prepare("SELECT id, name, score FROM users WHERE name = ?");
$n = "山田"; $s->bind_param("s", $n); $s->execute();
$r = $s->get_result(); var_dump($r->fetch_assoc());
$r = $m->query("SELECT COUNT(*) AS c, MAX(born) AS m FROM users"); var_dump($r->fetch_assoc());
$m->multi_query("SELECT 1 AS a; SELECT 2 AS b");
do { if ($res = $m->store_result()) { var_dump($res->fetch_row()); $res->free(); } } while ($m->more_results() && $m->next_result());
echo "affected: "; $m->query("UPDATE users SET name = name WHERE id > 0"); echo $m->affected_rows, "\n";
