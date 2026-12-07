<?php
foreach ([true, false] as $emulate) {
  echo "=== PDO（エミュレート ", $emulate ? "あり" : "なし", "）===\n";
  $pdo = new PDO('mysql:host=127.0.0.1;port=3399;dbname=app;charset=utf8mb4', 'root', 'himitsu', [
    PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
    PDO::ATTR_EMULATE_PREPARES => $emulate,
  ]);
  echo "サーバ: ", $pdo->getAttribute(PDO::ATTR_SERVER_VERSION), "\n";
  $pdo->exec("DROP TABLE IF EXISTS users");
  $pdo->exec("CREATE TABLE users (id INT AUTO_INCREMENT PRIMARY KEY, email VARCHAR(100) UNIQUE, name VARCHAR(50), score DECIMAL(6,2), born DATE, created_at DATETIME DEFAULT CURRENT_TIMESTAMP)");
  $st = $pdo->prepare("INSERT INTO users (email, name, score, born) VALUES (?, ?, ?, ?)");
  $st->execute(['a@example.com', '山田', 12.5, '2000-01-02']);
  echo "lastInsertId: ", $pdo->lastInsertId(), "\n";
  $st->execute(['b@example.com', "O'Neil", null, null]);
  echo "lastInsertId: ", $pdo->lastInsertId(), "\n";
  $st = $pdo->prepare("SELECT id, name, score, born FROM users WHERE id >= :min ORDER BY id");
  $st->execute([':min' => 1]);
  foreach ($st->fetchAll(PDO::FETCH_ASSOC) as $r) { echo json_encode($r, JSON_UNESCAPED_UNICODE), "\n"; }
  try { $pdo->prepare("INSERT INTO users (email) VALUES (?)")->execute(['A@example.com']); }
  catch (PDOException $e) { echo "重複: SQLSTATE ", $e->getCode(), " / ", $e->errorInfo[1], "\n"; }
  $pdo->beginTransaction();
  $pdo->exec("UPDATE users SET score = 99 WHERE id = 1");
  $pdo->rollBack();
  echo "rollback 後: ", $pdo->query("SELECT score FROM users WHERE id = 1")->fetchColumn(), "\n";
  echo "件数: ", $pdo->query("SELECT COUNT(*) FROM users")->fetchColumn(), "\n";
}
