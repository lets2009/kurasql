//! 管理画面（ブラウザから使う）：KuraSQL serve --http 8080
//!
//! 外部のライブラリを使わずに HTTP/1.1 を話す。画面は 1 枚の HTML（admin.html）で、
//! 中身は JSON の API（/api/...）で取る。
//!   POST /api/login   {user, password} → クッキーで接続を覚える
//!   POST /api/run     {text}           → SQL を実行（; 区切りで複数可）
//!   GET  /api/changes ?wait=秒          → 変更の通知（来るまで待つ）
//!   POST /api/logout
//! 安全のため：既定は 127.0.0.1 だけ。ほかのマシンから開くときは HTTPS。書き換えの要求には
//! X-KuraSQL ヘッダーを必須にし、クッキーは HttpOnly・SameSite=Strict。
use crate::error::DbError;
use crate::server::Shared;
use crate::value::Value;
use crate::{json::Json, Database, Output, Session, Statement};
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const PAGE: &str = include_str!("admin.html");
/// 使われない接続を閉じるまでの時間
const IDLE: Duration = Duration::from_secs(30 * 60);
/// 1 回に返す行の上限
const MAX_ROWS: usize = 1000;

struct WebSession {
    /// SQL を実行する状態（実行中は None）
    session: Option<Session>,
    /// 変更の通知を待つ状態（待っている間は None）
    watch: Option<Session>,
    user: String,
    last: Instant,
}

type Sessions = Arc<Mutex<HashMap<String, WebSession>>>;

/// 管理画面の待ち受け（戻らない）。tls があれば HTTPS
pub(crate) fn run(listener: TcpListener, sh: Arc<Shared>, tls: Option<Arc<rustls::ServerConfig>>) {
    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let sh = sh.clone();
        let ss = sessions.clone();
        let tls = tls.clone();
        std::thread::spawn(move || {
            let peer = stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default();
            let _ = stream.set_read_timeout(Some(Duration::from_secs(120)));
            let r = match tls {
                Some(cfg) => match rustls::ServerConnection::new(cfg) {
                    Ok(conn) => {
                        let mut s = rustls::StreamOwned::new(conn, stream);
                        handle(&mut s, &sh, &ss, &peer)
                    }
                    Err(_) => return,
                },
                None => {
                    let mut s = stream;
                    handle(&mut s, &sh, &ss, &peer)
                }
            };
            let _ = r;
        });
    }
}

struct Req {
    method: String,
    path: String,
    query: String,
    headers: HashMap<String, String>,
    body: Vec<u8>,
}

fn read_req<S: Read>(s: &mut S) -> io::Result<Req> {
    let mut r = BufReader::new(s);
    let mut line = String::new();
    r.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("/").to_string();
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p.to_string(), q.to_string()),
        None => (target, String::new()),
    };
    let mut headers = HashMap::new();
    loop {
        let mut h = String::new();
        if r.read_line(&mut h)? == 0 {
            break;
        }
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
    if len > 4 * 1024 * 1024 {
        return Err(io::Error::other("要求が大きすぎます"));
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body)?;
    Ok(Req { method, path, query, headers, body })
}

fn respond<S: Write>(s: &mut S, status: &str, ctype: &str, body: &[u8], extra: &[String]) -> io::Result<()> {
    let mut h = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\n",
        body.len()
    );
    for e in extra {
        h.push_str(e);
        h.push_str("\r\n");
    }
    h.push_str("\r\n");
    s.write_all(h.as_bytes())?;
    s.write_all(body)?;
    s.flush()
}

fn json_resp<S: Write>(s: &mut S, status: &str, j: Json, extra: &[String]) -> io::Result<()> {
    respond(s, status, "application/json; charset=utf-8", j.text().as_bytes(), extra)
}

fn err_json(msg: &str) -> Json {
    Json::obj(vec![("error".into(), Json::Str(msg.into()))])
}

fn cookie_sid(req: &Req) -> Option<String> {
    req.headers.get("cookie")?.split(';').find_map(|c| c.trim().strip_prefix("kurasql_sid=").map(|v| v.to_string()))
}

fn body_json(req: &Req) -> Option<Json> {
    crate::json::parse(std::str::from_utf8(&req.body).ok()?).ok()
}

fn field(j: &Json, k: &str) -> Option<String> {
    match j {
        Json::Obj(kv) => kv.iter().find(|(n, _)| n == k).and_then(|(_, v)| match v {
            Json::Str(s) => Some(s.clone()),
            _ => None,
        }),
        _ => None,
    }
}

fn value_json(v: &Value) -> Json {
    match v {
        Value::Null => Json::Null,
        Value::Int(i) => Json::Int(*i),
        Value::Real(r) if r.is_finite() => Json::Float(*r),
        Value::Bool(b) => Json::Bool(*b),
        v => Json::Str(v.to_string()),
    }
}

fn output_json(out: Output, sql: Option<String>) -> Json {
    let mut kv: Vec<(String, Json)> = Vec::new();
    if let Some(s) = sql {
        kv.push(("sql".into(), Json::Str(s)));
    }
    match out {
        Output::Rows { columns, rows } => {
            let total = rows.len();
            kv.push(("columns".into(), Json::Arr(columns.into_iter().map(Json::Str).collect())));
            kv.push(("rows".into(), Json::Arr(rows.iter().take(MAX_ROWS).map(|r| Json::Arr(r.iter().map(value_json).collect())).collect())));
            kv.push(("total".into(), Json::Int(total as i64)));
        }
        Output::Affected(n) => kv.push(("affected".into(), Json::Int(n as i64))),
        Output::Message(m) => kv.push(("message".into(), Json::Str(m))),
        // CALL のいくつもの結果：最後の表を見せる（無ければ OK）
        Output::Results(v) => {
            let last = v.into_iter().rev().find(|o| matches!(o, Output::Rows { .. })).unwrap_or(Output::Affected(0));
            return output_json(last, kv.into_iter().find(|(k, _)| k == "sql").and_then(|(_, j)| if let Json::Str(s) = j { Some(s) } else { None }));
        }
    }
    // キーの並びは決まっていない Json::obj ではなく、そのままの順で返す
    Json::Obj(kv)
}

/// 接続の状態を入れ替えて、データベースで実行する
fn with_db<R>(sh: &Shared, s: &mut Session, f: impl FnOnce(&mut Database) -> R) -> R {
    let mut db = sh.db.lock().unwrap_or_else(|e| e.into_inner());
    std::mem::swap(&mut db.session, s);
    let r = f(&mut db);
    std::mem::swap(&mut db.session, s);
    let in_txn = s.txn.in_txn || s.txn.id != 0;
    let ticket = if in_txn { None } else { db.durable_ticket() };
    drop(db);
    sh.released.notify_all();
    // 確定がディスクに届くのを待つ（まとめて確定）
    if let Some((g, n)) = ticket {
        let _ = g.wait(n);
    }
    r
}

/// 1 つの文を実行する（トランザクションの外の読み取りは、読み取り用の窓口で同時に）。
/// ほかのトランザクションが行を使っていたら、終わるまで待ってやり直す
fn exec(sh: &Shared, s: &mut Session, st: Statement) -> Result<Output, DbError> {
    let in_txn = s.txn.in_txn || s.txn.id != 0;
    if st.is_read_only() && !in_txn {
        let _g = sh.io_lock.read().unwrap_or_else(|e| e.into_inner());
        let mut rdb = Database::open_reader(&sh.reader)?;
        // ストアド関数を呼ぶ文は、中で書き込むかもしれないので書き込み側で動かす
        if !rdb.uses_stored_functions(&st) {
            std::mem::swap(&mut rdb.session, s);
            let r = rdb.execute_statement(st);
            std::mem::swap(&mut rdb.session, s);
            return r;
        }
    }
    let deadline = Instant::now() + sh.cfg.lock_wait;
    loop {
        match with_db(sh, s, |db| db.execute_statement(st.clone())) {
            Err(DbError::LockWait(_)) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Err(DbError::LockWait(_)) => return Err(DbError::Exec("ロック待ちの時間を超えました（ほかの接続のトランザクションが終わっていません）".into())),
            r => return r,
        }
    }
}

fn handle<S: Read + Write>(s: &mut S, sh: &Shared, ss: &Sessions, peer: &str) -> io::Result<()> {
    let req = read_req(s)?;
    // 使われていない接続を片付ける（途中のトランザクションは取り消す）
    {
        let mut map = ss.lock().unwrap_or_else(|e| e.into_inner());
        let old: Vec<String> = map.iter().filter(|(_, w)| w.last.elapsed() > IDLE).map(|(k, _)| k.clone()).collect();
        for k in old {
            if let Some(w) = map.remove(&k)
                && let Some(mut se) = w.session
            {
                let _ = with_db(sh, &mut se, |db| db.abandon_transaction());
            }
        }
    }
    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/") | ("GET", "/index.html") => {
            let csp = "Content-Security-Policy: default-src 'self'; style-src 'self' 'unsafe-inline'; script-src 'self' 'unsafe-inline'; img-src 'self' data:".to_string();
            respond(s, "200 OK", "text/html; charset=utf-8", PAGE.as_bytes(), &[csp])
        }
        ("GET", "/favicon.ico") => respond(s, "204 No Content", "text/plain", b"", &[]),
        (m, p) if p.starts_with("/api/") => {
            // 書き換えの要求は、画面から送った印（X-KuraSQL）が無ければ断る（ほかのサイトからの成りすまし対策）
            if m == "POST" && req.headers.get("x-kurasql").map(|v| v.as_str()) != Some("1") {
                return json_resp(s, "403 Forbidden", err_json("画面からの要求ではありません"), &[]);
            }
            api(s, sh, ss, &req, peer)
        }
        _ => respond(s, "404 Not Found", "text/plain; charset=utf-8", "見つかりません".as_bytes(), &[]),
    }
}

fn api<S: Read + Write>(s: &mut S, sh: &Shared, ss: &Sessions, req: &Req, peer: &str) -> io::Result<()> {
    if req.path == "/api/login" && req.method == "POST" {
        let Some(j) = body_json(req) else { return json_resp(s, "400 Bad Request", err_json("JSON ではありません"), &[]) };
        let (user, pw) = (field(&j, "user").unwrap_or_default(), field(&j, "password").unwrap_or_default());
        let mut session = Session { conn_id: sh.next_id.fetch_add(1, std::sync::atomic::Ordering::SeqCst), ..Session::default() };
        let admin = user == sh.cfg.user && sh.cfg.password == pw;
        if admin {
            session.user = None;
            session.login = format!("{user}@%");
            session.client = format!("{user}@{peer}");
        } else {
            let acct = sh.db.lock().unwrap_or_else(|e| e.into_inner()).find_account(&user, peer);
            match acct.filter(|a| Database::check_password(a, &pw)) {
                Some(a) => {
                    session.login = format!("{}@{}", a.name, a.host);
                    session.client = format!("{}@{peer}", a.name);
                    session.user = Some((a.name, a.host));
                }
                None => {
                    // 総当たりを遅らせる
                    std::thread::sleep(Duration::from_millis(500));
                    return json_resp(s, "401 Unauthorized", err_json("ユーザー名かパスワードが違います"), &[]);
                }
            }
        }
        // 変更の通知は、全部の表を見る（通知用の状態を別に持つ）
        let mut watch = Session { conn_id: session.conn_id, user: session.user.clone(), login: session.login.clone(), client: session.client.clone(), ..Session::default() };
        watch.listen = vec!["*".into()];
        with_db(sh, &mut watch, |db| db.session.seen = db.changes_seq());
        let sid: String = crate::server::random_hex(24);
        let db_name = sh.db.lock().unwrap_or_else(|e| e.into_inner()).database_name().to_string();
        ss.lock().unwrap_or_else(|e| e.into_inner()).insert(sid.clone(), WebSession { session: Some(session), watch: Some(watch), user: user.clone(), last: Instant::now() });
        let cookie = format!("Set-Cookie: kurasql_sid={sid}; HttpOnly; SameSite=Strict; Path=/");
        return json_resp(s, "200 OK", Json::Obj(vec![("user".into(), Json::Str(user)), ("database".into(), Json::Str(db_name))]), &[cookie]);
    }
    // ログインしているかの確かめ（画面を開いたとき）は、していなくても 200 で返す
    let logged_in = cookie_sid(req).is_some_and(|sid| ss.lock().unwrap_or_else(|e| e.into_inner()).contains_key(&sid));
    if req.path == "/api/me" && !logged_in {
        return json_resp(s, "200 OK", Json::Obj(vec![("login".into(), Json::Bool(false))]), &[]);
    }
    let Some(sid) = cookie_sid(req) else { return json_resp(s, "401 Unauthorized", err_json("ログインしてください"), &[]) };
    let is_watch = req.method == "GET" && req.path == "/api/changes";
    // この要求で使う状態を取り出す（同じ種類の要求が実行中なら断る）
    let (taken, user) = {
        let mut map = ss.lock().unwrap_or_else(|e| e.into_inner());
        let Some(ws) = map.get_mut(&sid) else {
            return json_resp(s, "401 Unauthorized", err_json("ログインしてください"), &[]);
        };
        ws.last = Instant::now();
        let t = if is_watch { ws.watch.take() } else { ws.session.take() };
        (t, ws.user.clone())
    };
    let Some(mut se) = taken else {
        return json_resp(s, "409 Conflict", err_json("前の実行が終わっていません"), &[]);
    };
    let put_back = |se: Session| {
        let mut map = ss.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ws) = map.get_mut(&sid) {
            if is_watch {
                ws.watch = Some(se);
            } else {
                ws.session = Some(se);
            }
        }
    };
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/logout") => {
            let _ = with_db(sh, &mut se, |db| db.abandon_transaction());
            ss.lock().unwrap_or_else(|e| e.into_inner()).remove(&sid);
            json_resp(s, "200 OK", Json::obj(vec![("ok".into(), Json::Bool(true))]), &["Set-Cookie: kurasql_sid=; Max-Age=0; Path=/".into()])
        }
        ("GET", "/api/me") => {
            let db_name = sh.db.lock().unwrap_or_else(|e| e.into_inner()).database_name().to_string();
            let j = Json::Obj(vec![("login".into(), Json::Bool(true)), ("user".into(), Json::Str(user)), ("database".into(), Json::Str(db_name)), ("in_transaction".into(), Json::Bool(se.txn.in_txn))]);
            put_back(se);
            json_resp(s, "200 OK", j, &[])
        }
        ("GET", "/api/table") => {
            let name = url_decode(req.query.split('&').find_map(|p| p.strip_prefix("name=")).unwrap_or(""));
            let num = |k: &str, d: i64| req.query.split('&').find_map(|p| p.strip_prefix(k)).and_then(|v| v.parse::<i64>().ok()).unwrap_or(d);
            let (offset, limit) = (num("offset=", 0).max(0), num("limit=", 100).clamp(1, 1000));
            let j = table_view(sh, &mut se, &name, offset, limit);
            put_back(se);
            json_resp(s, "200 OK", j, &[])
        }
        ("POST", "/api/edit") | ("POST", "/api/insert") | ("POST", "/api/delete") => {
            let j = match body_json(req) {
                Some(b) => edit_row(sh, &mut se, &req.path[5..], &b),
                None => err_json("JSON ではありません"),
            };
            put_back(se);
            json_resp(s, "200 OK", j, &[])
        }
        ("POST", "/api/run") => {
            let text = body_json(req).and_then(|j| field(&j, "text")).unwrap_or_default();
            let j = run_text(sh, &mut se, &text);
            put_back(se);
            json_resp(s, "200 OK", j, &[])
        }
        ("GET", "/api/changes") => {
            let wait: f64 = req.query.split('&').find_map(|p| p.strip_prefix("wait=")).and_then(|v| v.parse().ok()).unwrap_or(25.0);
            let deadline = Instant::now() + Duration::from_secs_f64(wait.clamp(0.0, 60.0));
            loop {
                if with_db(sh, &mut se, |db| db.has_changes()) || Instant::now() >= deadline {
                    break;
                }
                let g = sh.waits.lock().unwrap_or_else(|e| e.into_inner());
                let _ = sh.released.wait_timeout(g, Duration::from_millis(300));
            }
            let out = with_db(sh, &mut se, |db| db.execute_statement(Statement::ShowChanges(None)));
            put_back(se);
            match out {
                Ok(o) => json_resp(s, "200 OK", output_json(o, None), &[]),
                Err(e) => json_resp(s, "200 OK", err_json(&e.to_string()), &[]),
            }
        }
        _ => {
            put_back(se);
            json_resp(s, "404 Not Found", err_json("そのような API はありません"), &[])
        }
    }
}

fn url_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(x) => {
                        out.push(x);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' => out.push(b' '),
            x => out.push(x),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn qi(n: &str) -> String {
    format!("`{}`", n.replace('`', "``"))
}

/// JSON の値を SQL の値にする（文字は ' で囲む）
fn sql_value(j: &Json) -> String {
    match j {
        Json::Null => "NULL".into(),
        Json::Bool(b) => if *b { "TRUE" } else { "FALSE" }.into(),
        Json::Int(i) => i.to_string(),
        Json::Float(f) => format!("{f}"),
        Json::Str(s) => format!("'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
        other => format!("'{}'", other.text().replace('\\', "\\\\").replace('\'', "''")),
    }
}

fn get<'a>(j: &'a Json, k: &str) -> Option<&'a Json> {
    match j {
        Json::Obj(kv) => kv.iter().find(|(n, _)| n == k).map(|(_, v)| v),
        _ => None,
    }
}

/// 表を開く：列の情報と、主キーの順に offset から limit 行
fn table_view(sh: &Shared, s: &mut Session, name: &str, offset: i64, limit: i64) -> Json {
    let layout = with_db(sh, s, |db| db.table_layout(name));
    let Some((tname, cols)) = layout else { return err_json(&format!("表 {name} がありません（または見る権限がありません）")) };
    let pk: Vec<&str> = cols.iter().filter(|c| c.3).map(|c| c.0.as_str()).collect();
    let order = if pk.is_empty() { String::new() } else { format!(" ORDER BY {}", pk.iter().map(|c| qi(c)).collect::<Vec<_>>().join(", ")) };
    let run = |s: &mut Session, sql: String| -> Result<Output, DbError> {
        let st = crate::parse(&sql)?.pop().ok_or_else(|| DbError::Exec("SQL を作れません".into()))?;
        exec(sh, s, st)
    };
    let rows = match run(s, format!("SELECT * FROM {}{order} LIMIT {limit} OFFSET {offset}", qi(&tname))) {
        Ok(o) => o,
        Err(e) => return err_json(&e.to_string()),
    };
    let total = match run(s, format!("SELECT COUNT(*) FROM {}", qi(&tname))) {
        Ok(Output::Rows { rows, .. }) => rows.first().and_then(|r| r.first()).map(value_json).unwrap_or(Json::Int(0)),
        _ => Json::Int(0),
    };
    let meta = Json::Arr(
        cols.iter()
            .map(|(n, ty, null, pk, gen_, auto)| {
                Json::Obj(vec![
                    ("name".into(), Json::Str(n.clone())),
                    ("type".into(), Json::Str(ty.clone())),
                    ("nullable".into(), Json::Bool(*null)),
                    ("pk".into(), Json::Bool(*pk)),
                    ("generated".into(), Json::Bool(*gen_)),
                    ("auto".into(), Json::Bool(*auto)),
                ])
            })
            .collect(),
    );
    let mut j = output_json(rows, None);
    if let Json::Obj(kv) = &mut j {
        kv.retain(|(k, _)| k != "total");
        kv.insert(0, ("table".into(), Json::Str(tname)));
        kv.push(("meta".into(), meta));
        kv.push(("total".into(), total));
        kv.push(("offset".into(), Json::Int(offset)));
    }
    j
}

/// 1 行の書き換え・追加・削除。SQL はここで組み立てる（名前は ` で、値は ' で囲む）
fn edit_row(sh: &Shared, s: &mut Session, op: &str, b: &Json) -> Json {
    let name = match get(b, "table") {
        Some(Json::Str(t)) => t.clone(),
        _ => return err_json("表の名前がありません"),
    };
    let layout = with_db(sh, s, |db| db.table_layout(&name));
    let Some((tname, cols)) = layout else { return err_json(&format!("表 {name} がありません")) };
    let pk: Vec<&str> = cols.iter().filter(|c| c.3).map(|c| c.0.as_str()).collect();
    let where_key = || -> Result<String, String> {
        if pk.is_empty() {
            return Err("主キーの無い表は、画面からは書き換えられません（SQL で書いてください）".into());
        }
        let Some(Json::Arr(key)) = get(b, "key") else { return Err("どの行かがありません".into()) };
        if key.len() != pk.len() {
            return Err("主キーの値の数が合いません".into());
        }
        Ok(pk.iter().zip(key).map(|(c, v)| format!("{} = {}", qi(c), sql_value(v))).collect::<Vec<_>>().join(" AND "))
    };
    let sql = match op {
        "edit" => {
            let Some(Json::Str(col)) = get(b, "column") else { return err_json("列の名前がありません") };
            let Some(c) = cols.iter().find(|c| c.0 == *col) else { return err_json(&format!("列 {col} はありません")) };
            if c.4 {
                return err_json("生成列は書き換えられません");
            }
            let v = get(b, "value").cloned().unwrap_or(Json::Null);
            match where_key() {
                Ok(w) => format!("UPDATE {} SET {} = {} WHERE {w}", qi(&tname), qi(col), sql_value(&v)),
                Err(e) => return err_json(&e),
            }
        }
        "insert" => {
            let Some(Json::Obj(vals)) = get(b, "values") else { return err_json("値がありません") };
            let vals: Vec<&(String, Json)> = vals.iter().filter(|(k, v)| cols.iter().any(|c| c.0 == *k && !c.4) && !matches!(v, Json::Str(x) if x.is_empty())).collect();
            if vals.is_empty() {
                format!("INSERT INTO {} () VALUES ()", qi(&tname))
            } else {
                format!(
                    "INSERT INTO {} ({}) VALUES ({})",
                    qi(&tname),
                    vals.iter().map(|(k, _)| qi(k)).collect::<Vec<_>>().join(", "),
                    vals.iter().map(|(_, v)| sql_value(v)).collect::<Vec<_>>().join(", ")
                )
            }
        }
        _ => match where_key() {
            Ok(w) => format!("DELETE FROM {} WHERE {w}", qi(&tname)),
            Err(e) => return err_json(&e),
        },
    };
    let st = match crate::parse(&sql).map(|mut v| v.pop()) {
        Ok(Some(st)) => st,
        Ok(None) => return err_json("SQL を作れません"),
        Err(e) => return err_json(&e.to_string()),
    };
    match exec(sh, s, st) {
        Ok(o) => output_json(o, Some(sql)),
        Err(e) => Json::Obj(vec![("sql".into(), Json::Str(sql)), ("error".into(), Json::Str(e.to_string()))]),
    }
}

/// SQL（; 区切りで複数）を実行して、結果の並びを JSON で返す
fn run_text(sh: &Shared, s: &mut Session, text: &str) -> Json {
    let mut results = Vec::new();
    {
        match crate::parse(text) {
            Ok(stmts) => {
                for st in stmts {
                    match exec(sh, s, st) {
                        Ok(out) => results.push(output_json(out, None)),
                        Err(e) => {
                            results.push(err_json(&e.to_string()));
                            break;
                        }
                    }
                }
            }
            Err(e) => results.push(err_json(&e.to_string())),
        }
    }
    let warnings = Json::Arr(s.warnings.iter().map(|w| Json::Str(w.clone())).collect());
    Json::Obj(vec![
        ("results".into(), Json::Arr(results)),
        ("warnings".into(), warnings),
        ("in_transaction".into(), Json::Bool(s.txn.in_txn)),
    ])
}
