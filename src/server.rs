//! MySQL の通信方式（クライアント・サーバ プロトコル）。
//!
//! mysql コマンド・PHP（PDO・mysqli）・各種ドライバからそのまま接続できるようにする。
//! - ログイン：caching_sha2_password（MySQL 8 の既定）と mysql_native_password
//! - 普通の問い合わせ（COM_QUERY）とプリペアド文（COM_STMT_*）
//! - 接続ごとに変数・autocommit などを持つ。トランザクション中の接続がある間、ほかの接続は待つ
use crate::error::DbError;
use crate::infoschema::SERVER_VERSION;
use crate::sha::{sha1, sha256};
use crate::{parse, parse_bound, parse_with_params, Database, Output, ReaderHandle, Session, Statement, Value};
use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct ServerConfig {
    pub user: String,
    pub password: String,
    /// 接続・切断などを表示しない
    pub quiet: bool,
    /// ほかの接続のトランザクションを待つ時間
    pub lock_wait: Duration,
    /// TLS（None なら暗号化しない）
    pub tls: Option<Arc<rustls::ServerConfig>>,
    /// 暗号化していない接続を断る
    pub require_tls: bool,
    /// 管理画面（ブラウザ）の待ち受け（アドレス, ポート）。127.0.0.1 以外は HTTPS
    pub http: Option<(String, u16)>,
    /// 遅い問い合わせを書き出すファイル（MySQL の slow query log と同じ形）
    pub slow_log: Option<std::path::PathBuf>,
    /// これ以上かかった問い合わせを遅いとみなす（MySQL の long_query_time。既定 10 秒）
    pub long_query_time: Duration,
}

impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            user: "root".into(),
            password: String::new(),
            quiet: false,
            lock_wait: Duration::from_secs(50),
            tls: None,
            require_tls: false,
            http: None,
            slow_log: None,
            long_query_time: Duration::from_secs(10),
        }
    }
}

/// 証明書と秘密鍵（PEM）から TLS の設定を作る
pub fn tls_config(cert: &std::path::Path, key: &std::path::Path) -> io::Result<Arc<rustls::ServerConfig>> {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};
    let bad = |e: String| io::Error::new(io::ErrorKind::InvalidData, e);
    let certs: Vec<CertificateDer<'static>> = CertificateDer::pem_file_iter(cert)
        .map_err(|e| bad(format!("証明書 {} を読めません: {e}", cert.display())))?
        .collect::<Result<_, _>>()
        .map_err(|e| bad(format!("証明書 {} を読めません: {e}", cert.display())))?;
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| bad(format!("秘密鍵 {} を読めません: {e}", key.display())))?;
    // ring の暗号処理を使う（外部の道具なしでビルドできる）。新しい rustls では、
    // 量子コンピュータ向けの鍵交換が無いことを理由に非推奨とされているが、MySQL のクライアントは使わない
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| bad(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(certs, key)
        .map_err(|e| bad(format!("証明書と秘密鍵が合いません: {e}")))?;
    Ok(Arc::new(cfg))
}

/// 証明書が無ければ、自己署名の証明書を作って保存する（作ったら true）
pub fn ensure_self_signed(cert: &std::path::Path, key: &std::path::Path) -> io::Result<bool> {
    if cert.exists() && key.exists() {
        return Ok(false);
    }
    let names = vec!["localhost".to_string(), "127.0.0.1".to_string(), "::1".to_string()];
    let ck = rcgen::generate_simple_self_signed(names).map_err(|e| io::Error::other(e.to_string()))?;
    std::fs::write(cert, ck.cert.pem())?;
    {
        let mut f = crate::sys::create_private(key)?;
        f.write_all(ck.key_pair.serialize_pem().as_bytes())?;
    }
    Ok(true)
}

/// 平文か TLS の通信路
enum Stream {
    Plain(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ServerConnection, TcpStream>>),
    Closed,
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.read(buf),
            Stream::Tls(s) => s.read(buf),
            Stream::Closed => Ok(0),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Plain(s) => s.write(buf),
            Stream::Tls(s) => s.write(buf),
            Stream::Closed => Err(io::Error::from(io::ErrorKind::NotConnected)),
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Plain(s) => s.flush(),
            Stream::Tls(s) => s.flush(),
            Stream::Closed => Ok(()),
        }
    }
}

// クライアントの機能のしるし
const LONG_PASSWORD: u32 = 1;
const FOUND_ROWS: u32 = 2;
const LONG_FLAG: u32 = 4;
const CONNECT_WITH_DB: u32 = 8;
const IGNORE_SPACE: u32 = 256;
const CLIENT_SSL: u32 = 2048;
/// LOAD DATA LOCAL（クライアントの手元のファイルを送ってもらう）
const LOCAL_FILES: u32 = 128;
const PROTOCOL_41: u32 = 512;
const INTERACTIVE: u32 = 1024;
const TRANSACTIONS: u32 = 8192;
const SECURE_CONNECTION: u32 = 32768;
const MULTI_STATEMENTS: u32 = 1 << 16;
const MULTI_RESULTS: u32 = 1 << 17;
const PS_MULTI_RESULTS: u32 = 1 << 18;
const PLUGIN_AUTH: u32 = 1 << 19;
const CONNECT_ATTRS: u32 = 1 << 20;
const PLUGIN_AUTH_LENENC: u32 = 1 << 21;
const SERVER_CAPS: u32 = LONG_PASSWORD
    | FOUND_ROWS
    | LONG_FLAG
    | CONNECT_WITH_DB
    | IGNORE_SPACE
    | PROTOCOL_41
    | LOCAL_FILES
    | INTERACTIVE
    | TRANSACTIONS
    | SECURE_CONNECTION
    | MULTI_STATEMENTS
    | MULTI_RESULTS
    | PS_MULTI_RESULTS
    | PLUGIN_AUTH
    | CONNECT_ATTRS
    | PLUGIN_AUTH_LENENC;

// サーバの状態のしるし
const STATUS_IN_TRANS: u16 = 1;
const STATUS_AUTOCOMMIT: u16 = 2;
const STATUS_MORE_RESULTS: u16 = 8;

// 列の型
const T_DECIMAL: u8 = 0xf6;
const T_TINY: u8 = 1;
const T_SHORT: u8 = 2;
const T_LONG: u8 = 3;
const T_FLOAT: u8 = 4;
const T_TIMESTAMP: u8 = 7;
const T_INT24: u8 = 9;
const T_YEAR: u8 = 13;
const T_STRING: u8 = 0xfe;
const T_DOUBLE: u8 = 5;
const T_LONGLONG: u8 = 8;
const T_DATE: u8 = 10;
const T_TIME: u8 = 11;
const T_DATETIME: u8 = 12;
const T_JSON: u8 = 0xf5;
const T_BLOB: u8 = 0xfc;
const T_VAR_STRING: u8 = 0xfd;

const CHARSET_UTF8MB4: u16 = 255;
const CHARSET_BINARY: u16 = 63;

const SHA2_PLUGIN: &str = "caching_sha2_password";
const NATIVE_PLUGIN: &str = "mysql_native_password";

/// すべての接続で 1 つのデータベースを共有する
pub(crate) struct Shared {
    pub(crate) db: Mutex<Database>,
    /// 読み取り専用の窓口（トランザクションの外の SELECT は、これで同時に読む）
    pub(crate) reader: ReaderHandle,
    /// 確定の反映と読み取りが重ならないようにする
    pub(crate) io_lock: Arc<RwLock<()>>,
    /// ロック待ち：待っているトランザクション → 待たれているトランザクション（デッドロックを見つける）
    pub(crate) waits: Mutex<HashMap<i64, i64>>,
    /// トランザクションが終わったかもしれない合図
    pub(crate) released: Condvar,
    pub(crate) cfg: ServerConfig,
    pub(crate) next_id: AtomicU32,
    /// 接続の一覧（SHOW PROCESSLIST・KILL）
    pub(crate) procs: Mutex<HashMap<u32, crate::process::ProcInfo>>,
    /// 遅い問い合わせの記録先
    pub(crate) slow: Option<Mutex<std::fs::File>>,
}

/// 待ち受けを始める（戻らない）
pub fn serve(listener: TcpListener, mut db: Database, cfg: ServerConfig) -> io::Result<()> {
    db.set_admin_name(&cfg.user);
    // 同時に書く接続の確定の同期をまとめる
    db.enable_group_commit();
    let io_lock = Arc::new(RwLock::new(()));
    let reader = db.reader_handle(io_lock.clone());
    let slow = match &cfg.slow_log {
        Some(p) => Some(Mutex::new(std::fs::OpenOptions::new().create(true).append(true).open(p)?)),
        None => None,
    };
    let shared = Arc::new(Shared {
        db: Mutex::new(db),
        reader,
        io_lock,
        waits: Mutex::new(HashMap::new()),
        released: Condvar::new(),
        cfg,
        next_id: AtomicU32::new(1),
        procs: Mutex::new(HashMap::new()),
        slow,
    });
    // 止める合図を受けたら、確定の途中なら終わるのを待ち、本体に書き出してから終わる
    // （コンテナの中では PID 1 になり、合図の受け方を決めておかないと SIGTERM が無視される）
    {
        let sh = shared.clone();
        std::thread::spawn(move || {
            let sig = wait_stop_signal();
            let mut db = sh.db.lock().unwrap_or_else(|e| e.into_inner());
            if !sh.cfg.quiet {
                eprintln!("止める合図（{sig}）を受けました。本体に書き出して終わります");
            }
            if let Err(e) = db.checkpoint() {
                eprintln!("書き出しに失敗しました（次に開くときに WAL からやり直します）: {e}");
            }
            std::process::exit(0);
        });
    }
    // 管理画面
    if let Some((bind, port)) = shared.cfg.http.clone() {
        let local = matches!(bind.as_str(), "127.0.0.1" | "localhost" | "::1");
        let tls = if local { None } else { shared.cfg.tls.clone() };
        if !local && tls.is_none() {
            return Err(io::Error::other("管理画面をほかのマシンから開くには TLS が要ります（--no-tls を外してください）"));
        }
        let l = TcpListener::bind((bind.as_str(), port))?;
        let sh = shared.clone();
        if !shared.cfg.quiet {
            eprintln!("管理画面：{}://{bind}:{port}/", if tls.is_some() { "https" } else { "http" });
        }
        std::thread::spawn(move || crate::http::run(l, sh, tls));
    }
    for stream in listener.incoming() {
        let stream = match stream {
            Ok(s) => s,
            Err(e) => {
                eprintln!("接続を受けられません: {e}");
                continue;
            }
        };
        let sh = shared.clone();
        std::thread::spawn(move || {
            crate::process::SERVER.with(|s| *s.borrow_mut() = Some(sh.clone()));
            let id = sh.next_id.fetch_add(1, Ordering::SeqCst);
            let peer = stream.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            let quiet = sh.cfg.quiet;
            if !quiet {
                eprintln!("[{id}] 接続：{peer}");
            }
            let mut c = match Conn::new(stream, sh, id) {
                Ok(c) => c,
                Err(_) => return,
            };
            let r = c.run();
            c.cleanup();
            if !quiet {
                match r {
                    Ok(()) => eprintln!("[{id}] 切断"),
                    Err(e) => eprintln!("[{id}] 切断（{e}）"),
                }
            }
        });
    }
    Ok(())
}

#[cfg(unix)]
fn stop_signals() -> libc::sigset_t {
    // SAFETY: sigset_t は 0 で埋めてから sigemptyset で初期化する
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        set
    }
}

/// このスレッド（とこれから作るスレッド）では SIGTERM・SIGINT を受けない（wait_stop_signal で受ける）
#[cfg(unix)]
pub fn block_stop_signals() {
    let set = stop_signals();
    // SAFETY: 初期化した集合を渡すだけ
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Windows：シグナルは無い。Ctrl+C で止めると、確定済みの内容は WAL から開き直すときに戻る
#[cfg(windows)]
pub fn block_stop_signals() {}

/// Windows：止める合図を待たない（ずっと待つ）
#[cfg(windows)]
fn wait_stop_signal() -> &'static str {
    loop {
        std::thread::park();
    }
}

/// SIGTERM・SIGINT が来るまで待つ
#[cfg(unix)]
fn wait_stop_signal() -> &'static str {
    let set = stop_signals();
    let mut sig: libc::c_int = 0;
    loop {
        // SAFETY: 初期化した集合と、書き込み先の整数を渡すだけ
        if unsafe { libc::sigwait(&set, &mut sig) } == 0 {
            return if sig == libc::SIGINT { "SIGINT" } else { "SIGTERM" };
        }
    }
}

/// 推測できない文字列（管理画面のクッキーなど）
pub(crate) fn random_hex(n: usize) -> String {
    random_bytes(n).iter().map(|b| format!("{b:02x}")).collect()
}

fn random_bytes(n: usize) -> Vec<u8> {
    // OS の安全な乱数（Linux・Mac・Windows とも。ログインの照合・管理画面のクッキーに使うので、時刻などから作らない）
    use ring::rand::SecureRandom;
    let mut b = vec![0u8; n];
    ring::rand::SystemRandom::new().fill(&mut b).expect("OS の乱数を取れません");
    // 0 と記号を避けた、印字できる文字にする（MySQL と同じ）
    b.iter().map(|x| 0x21 + x % 0x5e).collect()
}

fn xor(a: &[u8], b: &[u8]) -> Vec<u8> {
    a.iter().zip(b).map(|(x, y)| x ^ y).collect()
}

fn put_lenenc_int(buf: &mut Vec<u8>, n: u64) {
    if n < 251 {
        buf.push(n as u8);
    } else if n < 1 << 16 {
        buf.push(0xfc);
        buf.extend_from_slice(&(n as u16).to_le_bytes());
    } else if n < 1 << 24 {
        buf.push(0xfd);
        buf.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
    } else {
        buf.push(0xfe);
        buf.extend_from_slice(&n.to_le_bytes());
    }
}

fn put_lenenc_str(buf: &mut Vec<u8>, s: &[u8]) {
    put_lenenc_int(buf, s.len() as u64);
    buf.extend_from_slice(s);
}

/// 受け取ったパケットを読み進める
struct Cursor<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Cursor<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let s = self.b.get(self.p..self.p + n).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "パケットが短すぎます"))?;
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> io::Result<u8> {
        Ok(self.bytes(1)?[0])
    }
    fn u16(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.bytes(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.bytes(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.bytes(8)?.try_into().unwrap()))
    }
    fn lenenc_int(&mut self) -> io::Result<u64> {
        Ok(match self.u8()? {
            0xfc => self.u16()? as u64,
            0xfd => {
                let b = self.bytes(3)?;
                u32::from_le_bytes([b[0], b[1], b[2], 0]) as u64
            }
            0xfe => self.u64()?,
            n => n as u64,
        })
    }
    fn lenenc_bytes(&mut self) -> io::Result<&'a [u8]> {
        let n = self.lenenc_int()? as usize;
        self.bytes(n)
    }
    fn cstr(&mut self) -> io::Result<&'a [u8]> {
        let rest = &self.b[self.p.min(self.b.len())..];
        let n = rest.iter().position(|&x| x == 0).unwrap_or(rest.len());
        self.p += n + 1;
        Ok(&rest[..n])
    }
    fn rest(&mut self) -> &'a [u8] {
        let r = &self.b[self.p.min(self.b.len())..];
        self.p = self.b.len();
        r
    }
    fn done(&self) -> bool {
        self.p >= self.b.len()
    }
}

/// KuraSQL のエラーを MySQL のエラー番号と SQLSTATE に
/// SIGNAL の SQLSTATE（5 文字）を 'static にする（種類は少ないので覚えておく）
fn intern_state(s: &str) -> &'static str {
    static SEEN: Mutex<Vec<&'static str>> = Mutex::new(Vec::new());
    let mut v = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(x) = v.iter().find(|x| **x == s) {
        return x;
    }
    if v.len() >= 256 {
        return "HY000";
    }
    let x: &'static str = Box::leak(s.to_string().into_boxed_str());
    v.push(x);
    x
}

/// エラーに当たる MySQL のエラー番号と SQLSTATE
pub fn error_code(e: &DbError) -> (u16, &'static str) {
    let m = e.to_string();
    let has = |a: &str| m.contains(a);
    match e {
        DbError::Syntax(_) => (1064, "42000"),
        DbError::Io(_) | DbError::Corrupt(_) => (1105, "HY000"),
        DbError::LockWait(_) => (1205, "HY000"),
        DbError::Deadlock => (1213, "40001"),
        DbError::Interrupted { timeout: false } => (1317, "70100"),
        DbError::Interrupted { timeout: true } => (3024, "HY000"),
        DbError::Signal { code, state, .. } => (*code, intern_state(state)),
        DbError::Exec(_) if has("Out of resources") => (1041, "HY000"),
        DbError::Exec(_) => {
            let routine = has("PROCEDURE ") || has("FUNCTION ");
            if routine && has(" already exists") {
                (1304, "42000")
            } else if routine && has(" does not exist") {
                (1305, "42000")
            } else if has("Incorrect number of arguments for") {
                (1318, "42000")
            } else if has("as set by the max_sp_recursion_depth variable") {
                (1456, "HY000")
            } else if has("Recursive stored functions and triggers are not allowed") {
                (1424, "HY000")
            } else if has("Not allowed to return a result set from a") {
                (1415, "0A000")
            } else if has("RETURN is only allowed in a FUNCTION") {
                (1313, "42000")
            } else if has("No RETURN found in FUNCTION") {
                (1320, "42000")
            } else if has("ended without RETURN") {
                (1321, "2F005")
            } else if has("OUT or INOUT argument") {
                (1414, "42000")
            } else if has("Undefined CURSOR") {
                (1324, "42000")
            } else if has("Cursor is already open") {
                (1325, "24000")
            } else if has("Cursor is not open") {
                (1326, "24000")
            } else if has("Undeclared variable") {
                (1327, "42000")
            } else if has("Incorrect number of FETCH variables") {
                (1328, "HY000")
            } else if has("Case not found for CASE statement") {
                (1339, "20000")
            } else if has("Explicit or implicit commit is not allowed") {
                (1422, "HY000")
            } else if has("in stored function/trigger because it is already used by statement") {
                (1442, "HY000")
            } else if has("Trigger already exists") {
                (1359, "HY000")
            } else if has("Trigger does not exist") {
                (1360, "HY000")
            } else if has("Updating of NEW row is not allowed") || has("Updating of OLD row is not allowed") {
                (1362, "HY000")
            } else if has("There is no NEW row") || has("There is no OLD row") {
                (1363, "HY000")
            } else if has("Misplaced INTO clause") {
                (3954, "HY000")
            } else if has("Unknown table '") {
                (1051, "42S02")
            } else if has("Result consisted of more than one row") {
                (1172, "42000")
            } else if has("different number of columns") {
                (1222, "21000")
            } else if has("No data - zero rows") {
                (1329, "02000")
            } else if has("doesn't exist in table") {
                (1176, "42000")
            } else if has("Unknown thread id") {
                (1094, "HY000")
            } else if has("You are not owner of thread") {
                (1095, "HY000")
            } else if has("権限がありません") && has("for table") {
                (1142, "42000")
            } else if has("生成列") && has("値を指定できません") {
                (3105, "HY000")
            } else if has("WITH CHECK OPTION") {
                (1369, "HY000")
            } else if has("権限がありません") {
                (1227, "42000")
            } else if has("ロック待ち") || has("Lock wait timeout exceeded") {
                (1205, "HY000")
            } else if has("外部キー") && has("参照しているので") {
                (1451, "23000")
            } else if has("外部キー") && has("参照されている") {
                (3730, "HY000")
            } else if has("外部キー") && has("がありません") && has("：") {
                (1452, "23000")
            } else if (has("主キー") || has("一意インデックス")) && has("既にあります") {
                (1062, "23000")
            } else if has("Operation CREATE ROLE failed") || has("Operation DROP ROLE failed") {
                (1396, "HY000")
            } else if has("Unknown authorization ID") {
                (3523, "HY000")
            } else if has("is not granted to") {
                (3530, "HY000")
            } else if has("値の数") && has("列の数") {
                (1136, "21S01")
            } else if has("の選択肢にありません") {
                (1265, "01000")
            } else if (has("列 ") && has("にありません")) || has("Unknown column") {
                (1054, "42S22")
            } else if has("Operand should contain") {
                (1241, "21000")
            } else if has("Recursive query aborted") {
                (3636, "HY000")
            } else if has("Not unique table/alias") {
                (1066, "42000")
            } else if has("has run out") {
                (4084, "HY000")
            } else if has("has out of range value for options") {
                (4085, "HY000")
            } else if has("Unknown SEQUENCE") {
                (4091, "42S02")
            } else if has("already exists") || (has("テーブル") && has("既にあります")) {
                (1050, "42S01")
            } else if has("テーブル") && has("がありません") {
                (1146, "42S02")
            } else if has("データベース") && has("ありません") {
                (1049, "42000")
            } else if has("列") && has("がありません") {
                (1054, "42S22")
            } else if has("this is incompatible with DISTINCT") {
                (3065, "HY000")
            } else if has("Unknown prepared statement handler") {
                (1243, "HY000")
            } else if has("Incorrect arguments to EXECUTE") {
                (1210, "HY000")
            } else if has("Invalid use of NULL value") {
                (1138, "22004")
            } else if has("NULL にできません") {
                (1048, "23000")
            } else if has("既定値がありません") {
                (1364, "HY000")
            } else if has("CHECK 制約") {
                (3819, "HY000")
            } else if has("0 で割る") {
                (1365, "22012")
            } else if has("の書き方の値が正しくありません") {
                (1525, "HY000")
            } else if has("Incorrect ") && has(" for column") {
                (1366, "HY000")
            } else if (has("Incorrect ") && has(" value:")) || has("Truncated incorrect") {
                (1292, "22007")
            } else if has("Data truncated") {
                (1265, "01000")
            } else if has("文字まで") || has("バイトまで") {
                (1406, "22001")
            } else if has("数の範囲を超えました") || has("BIGINT value is out of range") {
                (1690, "22003")
            } else if has("範囲") {
                (1264, "22003")
            } else if has("入れられません") || has("変換できません") {
                (1366, "HY000")
            } else if has("どの表のものか") {
                (1052, "23000")
            } else if has("GROUP BY") {
                (1055, "42000")
            } else if has("システム変数") {
                (1193, "HY000")
            } else if has("関数") && has("はありません") {
                (1305, "42000")
            } else {
                (1105, "HY000")
            }
        }
    }
}

/// 列の型・長さなど（最初の NULL でない値から決める）
struct ColInfo {
    ty: u8,
    charset: u16,
    len: u32,
    flags: u16,
    decimals: u8,
}

/// 表の列から来た結果の列：表の定義どおりの型・長さ・印（MySQL と同じ）
fn col_info_from(o: &crate::resultmeta::ColumnOrigin) -> ColInfo {
    use crate::value::DataType as D;
    const NOT_NULL: u16 = 1;
    const PRI: u16 = 2;
    const BLOB: u16 = 16;
    const UNSIGNED: u16 = 32;
    const BINARY: u16 = 128;
    const ENUM: u16 = 256;
    const AUTO_INC: u16 = 512;
    const SET: u16 = 2048;
    const NUM: u16 = 32768;
    let t = &o.info;
    let up = t.display.to_ascii_uppercase();
    const UNIQUE: u16 = 4;
    const MULTIPLE: u16 = 8;
    const ZEROFILL: u16 = 64;
    const PART_KEY: u16 = 16384;
    let mut flags = [
        (o.not_null, NOT_NULL),
        (o.primary_key, PRI),
        (o.auto_increment, AUTO_INC),
        (o.unique_key, UNIQUE),
        (o.multiple_key, MULTIPLE),
        (o.part_key, PART_KEY),
    ]
    .iter()
    .filter(|(on, _)| *on)
    .fold(0, |a, (_, f)| a | f);
    let bin = |ty, len, flags| ColInfo { ty, charset: CHARSET_BINARY, len, flags: flags | BINARY, decimals: 0 };
    let chars = |ty, len, flags| ColInfo { ty, charset: CHARSET_UTF8MB4, len, flags, decimals: 0 };
    // TEXT・BLOB の長さ（バイト）
    let lob = if up.starts_with("TINY") { 255 } else if up.starts_with("MEDIUM") { 16_777_215 } else if up.starts_with("LONG") { u32::MAX } else { 65_535 };
    match o.ty {
        D::Int => {
            flags |= NUM | if t.unsigned { UNSIGNED } else { 0 };
            let (ty, len) = if up.starts_with("YEAR") {
                flags |= UNSIGNED | ZEROFILL;
                (T_YEAR, 4)
            } else {
                match t.int_bits {
                    8 => (T_TINY, 4),
                    16 => (T_SHORT, 6),
                    24 => (T_INT24, 9),
                    32 => (T_LONG, 11),
                    _ => (T_LONGLONG, 20),
                }
            };
            // 表の列でない定数・COUNT は、長さが決めた値で BINARY の印つき（MySQL と同じ）
            let len = match t.len {
                Some(l) if o.table.is_empty() => {
                    flags |= BINARY;
                    l
                }
                _ => len - t.unsigned as u32,
            };
            ColInfo { ty, charset: CHARSET_BINARY, len, flags, decimals: 0 }
        }
        D::Bool => ColInfo { ty: T_TINY, charset: CHARSET_BINARY, len: 1, flags: flags | NUM, decimals: 0 },
        D::Real if up.starts_with("FLOAT") => ColInfo { ty: T_FLOAT, charset: CHARSET_BINARY, len: 12, flags: flags | NUM, decimals: 31 },
        D::Real => ColInfo { ty: T_DOUBLE, charset: CHARSET_BINARY, len: 22, flags: flags | NUM, decimals: 31 },
        D::Decimal => ColInfo {
            ty: T_DECIMAL,
            charset: CHARSET_BINARY,
            len: t.prec as u32 + (t.scale > 0) as u32 + !t.unsigned as u32,
            flags: flags | NUM | if t.unsigned { UNSIGNED } else { 0 },
            decimals: t.scale,
        },
        D::Date => bin(T_DATE, 10, flags),
        D::DateTime => {
            let ty = if up.starts_with("TIMESTAMP") { T_TIMESTAMP } else { T_DATETIME };
            ColInfo { ty, charset: CHARSET_BINARY, len: 19 + if t.fsp > 0 { t.fsp as u32 + 1 } else { 0 }, flags: flags | BINARY, decimals: t.fsp }
        }
        D::Time => ColInfo { ty: T_TIME, charset: CHARSET_BINARY, len: 10 + if t.fsp > 0 { t.fsp as u32 + 1 } else { 0 }, flags: flags | BINARY, decimals: t.fsp },
        D::Json => ColInfo { ty: T_JSON, charset: CHARSET_BINARY, len: u32::MAX, flags: flags | BINARY | BLOB, decimals: 0 },
        D::Text if up.starts_with("ENUM") || up.starts_with("SET") => {
            let w = t.enums.iter().map(|e| e.chars().count()).max().unwrap_or(1) as u32;
            let w = if up.starts_with("SET") { t.enums.iter().map(|e| e.chars().count() as u32 + 1).sum::<u32>().max(1) - 1 } else { w };
            chars(T_STRING, w * 4, flags | if up.starts_with("SET") { SET } else { ENUM })
        }
        D::Text if up.starts_with("CHAR") => chars(T_STRING, t.len.unwrap_or(1) * 4, flags),
        D::Text if up.starts_with("VARCHAR") => chars(T_VAR_STRING, t.len.unwrap_or(255) * 4, flags),
        D::Text => chars(T_BLOB, if lob == u32::MAX { lob } else { lob * 4 }, flags | BLOB),
        D::Blob if up.starts_with("BINARY") => bin(T_STRING, t.len.unwrap_or(1), flags),
        D::Blob if up.starts_with("VARBINARY") => bin(T_VAR_STRING, t.len.unwrap_or(255), flags),
        D::Blob => bin(T_BLOB, lob, flags | BLOB),
    }
}

/// 文字で送るときの値（秒の小数は列の桁にそろえる）
fn value_bytes_typed(v: &Value, ci: &ColInfo) -> Option<Vec<u8>> {
    match v {
        Value::DateTime(_) | Value::Time(_) if matches!(ci.ty, T_DATETIME | T_TIMESTAMP | T_TIME) && ci.decimals <= 6 => {
            crate::value::temporal_text(v, ci.decimals).map(String::into_bytes)
        }
        _ => value_bytes(v),
    }
}

fn col_info(rows: &[Vec<Value>], i: usize) -> ColInfo {
    const NUM: u16 = 32768;
    const BINARY: u16 = 128;
    const BLOB: u16 = 16;
    let first = rows.iter().map(|r| &r[i]).find(|v| !v.is_null());
    let text = |ty| ColInfo { ty, charset: CHARSET_UTF8MB4, len: 262140, flags: 0, decimals: 0 };
    match first {
        None | Some(Value::Null) | Some(Value::Text(_)) => text(T_VAR_STRING),
        Some(Value::Int(_)) => ColInfo { ty: T_LONGLONG, charset: CHARSET_BINARY, len: 20, flags: NUM, decimals: 0 },
        Some(Value::Bool(_)) => ColInfo { ty: T_TINY, charset: CHARSET_BINARY, len: 1, flags: NUM, decimals: 0 },
        Some(Value::Real(_)) => ColInfo { ty: T_DOUBLE, charset: CHARSET_BINARY, len: 22, flags: NUM, decimals: 31 },
        Some(Value::Decimal(d)) => ColInfo { ty: T_DECIMAL, charset: CHARSET_BINARY, len: 67, flags: NUM, decimals: d.s },
        Some(Value::Date(_)) => ColInfo { ty: T_DATE, charset: CHARSET_BINARY, len: 10, flags: BINARY, decimals: 0 },
        Some(Value::DateTime(_) | Value::Time(_)) => {
            // 秒の小数がある値が 1 つでもあれば 6 桁
            let frac = rows.iter().any(|r| matches!(r[i], Value::DateTime(n) | Value::Time(n) if n % crate::time::SEC_US != 0));
            let dt = matches!(first, Some(Value::DateTime(_)));
            ColInfo {
                ty: if dt { T_DATETIME } else { T_TIME },
                charset: CHARSET_BINARY,
                len: if dt { 19 } else { 10 } + if frac { 7 } else { 0 },
                flags: BINARY,
                decimals: if frac { 6 } else { 0 },
            }
        }
        Some(Value::Blob(_)) => ColInfo { ty: T_BLOB, charset: CHARSET_BINARY, len: u32::MAX, flags: BINARY | BLOB, decimals: 0 },
        Some(Value::Json(_)) => ColInfo { ty: T_JSON, charset: CHARSET_BINARY, len: u32::MAX, flags: BINARY | BLOB, decimals: 0 },
    }
}

/// 文字で送るときの値
fn value_bytes(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Bool(b) => Some(if *b { b"1".to_vec() } else { b"0".to_vec() }),
        Value::Blob(b) => Some(b.clone()),
        v => Some(v.to_string().into_bytes()),
    }
}

/// プリペアド文の結果の値（列の型に合わせたバイナリの形）
fn binary_value(b: &mut Vec<u8>, v: &Value, ty: u8) {
    use crate::time::{civil_from_days, DAY_US, SEC_US};
    let as_text = |b: &mut Vec<u8>, v: &Value| {
        if let Some(x) = value_bytes(v) {
            put_lenenc_str(b, &x);
        }
    };
    match (ty, v) {
        (_, Value::Null) => {}
        (T_LONGLONG, Value::Int(i)) => b.extend_from_slice(&i.to_le_bytes()),
        (T_TINY | T_SHORT | T_YEAR | T_LONG | T_INT24, v @ (Value::Int(_) | Value::Bool(_))) => {
            let i = match v {
                Value::Int(i) => *i,
                Value::Bool(x) => *x as i64,
                _ => 0,
            };
            match ty {
                T_TINY => b.push(i as u8),
                T_SHORT | T_YEAR => b.extend_from_slice(&(i as u16).to_le_bytes()),
                _ => b.extend_from_slice(&(i as u32).to_le_bytes()),
            }
        }
        (T_FLOAT, Value::Real(r)) => b.extend_from_slice(&(*r as f32).to_le_bytes()),
        (T_DOUBLE, Value::Real(r)) => b.extend_from_slice(&r.to_le_bytes()),
        (T_DATE, Value::Date(d)) => {
            let (y, m, dd) = civil_from_days(*d);
            b.push(4);
            b.extend_from_slice(&(y as u16).to_le_bytes());
            b.extend_from_slice(&[m as u8, dd as u8]);
        }
        (T_DATETIME | T_TIMESTAMP, Value::DateTime(n)) => {
            let (y, m, dd) = civil_from_days(n.div_euclid(DAY_US));
            let rest = n.rem_euclid(DAY_US);
            let s = rest / SEC_US;
            let us = (rest % SEC_US) as u32;
            b.push(if us == 0 { 7 } else { 11 });
            b.extend_from_slice(&(y as u16).to_le_bytes());
            b.extend_from_slice(&[m as u8, dd as u8, (s / 3600) as u8, (s / 60 % 60) as u8, (s % 60) as u8]);
            if us != 0 {
                b.extend_from_slice(&us.to_le_bytes());
            }
        }
        (T_TIME, Value::Time(t)) => {
            let a = t.unsigned_abs() as i64;
            let s = a / SEC_US;
            let us = (a % SEC_US) as u32;
            b.push(if us == 0 { 8 } else { 12 });
            b.push((*t < 0) as u8);
            b.extend_from_slice(&((s / 86400) as u32).to_le_bytes());
            b.extend_from_slice(&[(s / 3600 % 24) as u8, (s / 60 % 60) as u8, (s % 60) as u8]);
            if us != 0 {
                b.extend_from_slice(&us.to_le_bytes());
            }
        }
        // 型が列の最初の値と違うとき（UNION など）も含め、ほかは文字で送る
        (T_LONGLONG, v) => {
            let i = match v.clone().coerce(crate::value::DataType::Int) {
                Some(Value::Int(i)) => i,
                _ => 0,
            };
            b.extend_from_slice(&i.to_le_bytes());
        }
        (T_DOUBLE, v) => {
            let r = match v.clone().coerce(crate::value::DataType::Real) {
                Some(Value::Real(r)) => r,
                _ => 0.0,
            };
            b.extend_from_slice(&r.to_le_bytes());
        }
        (T_TINY | T_SHORT | T_YEAR | T_LONG | T_INT24, v) => {
            let i = match v.clone().coerce(crate::value::DataType::Int) {
                Some(Value::Int(i)) => i,
                _ => 0,
            };
            binary_value(b, &Value::Int(i), ty);
        }
        (T_FLOAT, v) => {
            let r = match v.clone().coerce(crate::value::DataType::Real) {
                Some(Value::Real(r)) => r,
                _ => 0.0,
            };
            b.extend_from_slice(&(r as f32).to_le_bytes());
        }
        (T_DATE | T_DATETIME | T_TIMESTAMP | T_TIME, v) => {
            // 日付の列に違う型の値：0 の日付として送る
            let _ = v;
            b.push(0);
        }
        (_, v) => as_text(b, v),
    }
}

struct Prepared {
    sql: String,
    params: usize,
    /// 前回の実行で受け取った値の型
    types: Vec<(u8, bool)>,
    /// COM_STMT_SEND_LONG_DATA で送られた値
    long_data: HashMap<usize, Vec<u8>>,
}

/// 接続が切れたら、その接続の名前付きロック（GET_LOCK）を外す（MySQL と同じ）
impl Drop for Conn {
    fn drop(&mut self) {
        crate::morefn::release_all_locks(self.id);
    }
}

struct Conn {
    io: Stream,
    /// 接続元の IP
    peer: String,
    /// 送る前にためておく
    wbuf: Vec<u8>,
    tls: bool,
    seq: u8,
    shared: Arc<Shared>,
    id: u32,
    caps: u32,
    session: Session,
    in_txn: bool,
    stmts: HashMap<u32, Prepared>,
    next_stmt: u32,
    /// KILL CONNECTION で閉じるための写し
    sock: Option<TcpStream>,
    /// 接続元（IP:ポート）
    peer_addr: String,
}

impl Conn {
    fn new(stream: TcpStream, shared: Arc<Shared>, id: u32) -> io::Result<Conn> {
        stream.set_nodelay(true)?;
        // 読み取りに区切りを付け、区切りのたびに KILL されていないか見る（Windows では、ほかから
        // 接続を閉じても、読み取りを待っている処理が起きないことがあるため）
        stream.set_read_timeout(Some(Duration::from_millis(500)))?;
        Ok(Conn {
            sock: stream.try_clone().ok(),
            peer_addr: stream.peer_addr().map(|a| a.to_string()).unwrap_or_default(),
            peer: stream.peer_addr().map(|a| a.ip().to_string()).unwrap_or_default(),
            io: Stream::Plain(stream),
            wbuf: Vec::new(),
            tls: false,
            seq: 0,
            shared,
            id,
            caps: 0,
            session: Session { conn_id: id, ..Session::default() },
            in_txn: false,
            stmts: HashMap::new(),
            next_stmt: 1,
        })
        .map(|mut c| {
            if c.shared.cfg.tls.is_some() {
                c.session.sys_vars.insert("have_ssl".into(), Value::Text("YES".into()));
                c.session.sys_vars.insert("have_openssl".into(), Value::Text("YES".into()));
            }
            c
        })
    }

    // ---------- パケット ----------

    fn flush(&mut self) -> io::Result<()> {
        if !self.wbuf.is_empty() {
            let b = std::mem::take(&mut self.wbuf);
            self.io.write_all(&b)?;
        }
        self.io.flush()
    }

    /// buf を全部読む。読み取りの区切り（0.5 秒）が来たら、KILL CONNECTION されていないかを見て読み直す
    /// （途中まで読んだ分は捨てない）
    fn read_full(&mut self, buf: &mut [u8]) -> io::Result<()> {
        let mut off = 0;
        while off < buf.len() {
            match self.io.read(&mut buf[off..]) {
                Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "接続が閉じられました")),
                Ok(n) => off += n,
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted) => {
                    if self.session.interrupt.load(Ordering::SeqCst) == 2 {
                        return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "KILL で切られました"));
                    }
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    fn read_packet(&mut self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let mut h = [0u8; 4];
            self.read_full(&mut h)?;
            let len = u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize;
            self.seq = h[3].wrapping_add(1);
            let start = out.len();
            out.resize(start + len, 0);
            self.read_full(&mut out[start..])?;
            if len < 0xFFFFFF {
                return Ok(out);
            }
        }
    }

    fn write_packet(&mut self, payload: &[u8]) -> io::Result<()> {
        let mut rest = payload;
        loop {
            let n = rest.len().min(0xFFFFFF);
            let mut h = (n as u32).to_le_bytes();
            h[3] = self.seq;
            self.seq = self.seq.wrapping_add(1);
            self.wbuf.extend_from_slice(&h);
            self.wbuf.extend_from_slice(&rest[..n]);
            rest = &rest[n..];
            if n < 0xFFFFFF {
                return Ok(());
            }
        }
    }

    fn status(&self) -> u16 {
        let mut s = 0;
        if self.session.autocommit {
            s |= STATUS_AUTOCOMMIT;
        }
        if self.in_txn {
            s |= STATUS_IN_TRANS;
        }
        s
    }

    fn send_ok(&mut self, affected: u64, insert_id: u64, more: bool) -> io::Result<()> {
        let mut b = vec![0x00];
        put_lenenc_int(&mut b, affected);
        put_lenenc_int(&mut b, insert_id);
        let st = self.status() | if more { STATUS_MORE_RESULTS } else { 0 };
        b.extend_from_slice(&st.to_le_bytes());
        b.extend_from_slice(&(self.session.warnings.len().min(65535) as u16).to_le_bytes());
        // 文の情報（Records: 2  Duplicates: 0  Warnings: 0 など。MySQL と同じく最後に付ける）
        // 長さを付けて送る（mysql コマンド・PHP の mysqlnd はこの形で読む）
        if let Some(info) = self.session.info.take() {
            put_lenenc_str(&mut b, info.as_bytes());
        }
        self.write_packet(&b)
    }

    fn send_eof(&mut self, more: bool) -> io::Result<()> {
        let st = self.status() | if more { STATUS_MORE_RESULTS } else { 0 };
        let mut b = vec![0xfe];
        b.extend_from_slice(&0u16.to_le_bytes());
        b.extend_from_slice(&st.to_le_bytes());
        self.write_packet(&b)
    }

    fn send_err_code(&mut self, code: u16, state: &str, msg: &str) -> io::Result<()> {
        let mut b = vec![0xff];
        b.extend_from_slice(&code.to_le_bytes());
        b.push(b'#');
        b.extend_from_slice(state.as_bytes());
        b.extend_from_slice(msg.as_bytes());
        self.write_packet(&b)
    }

    fn send_err(&mut self, e: &DbError) -> io::Result<()> {
        let (code, state) = error_code(e);
        self.send_err_code(code, state, &e.to_string())
    }

    fn column_def(&mut self, table: &str, name: &str, c: &ColInfo) -> io::Result<()> {
        self.column_def_full(table, name, name, c)
    }

    /// 列の定義（org_name は元の列名。別名のときに違う）
    fn column_def_full(&mut self, table: &str, name: &str, org_name: &str, c: &ColInfo) -> io::Result<()> {
        // 式の列（表の無い列）はデータベース名も空（MySQL と同じ）。
        // 書き手のロックは取らない（確定が遅いと、読むだけの接続まで待たされる）
        let db = if table.is_empty() { String::new() } else { self.shared.reader.db_name.clone() };
        let mut b = Vec::new();
        put_lenenc_str(&mut b, b"def");
        put_lenenc_str(&mut b, db.as_bytes());
        put_lenenc_str(&mut b, table.as_bytes());
        put_lenenc_str(&mut b, table.as_bytes());
        put_lenenc_str(&mut b, name.as_bytes());
        put_lenenc_str(&mut b, org_name.as_bytes());
        b.push(0x0c);
        b.extend_from_slice(&c.charset.to_le_bytes());
        b.extend_from_slice(&c.len.to_le_bytes());
        b.push(c.ty);
        b.extend_from_slice(&c.flags.to_le_bytes());
        b.push(c.decimals);
        b.extend_from_slice(&[0, 0]);
        self.write_packet(&b)
    }

    // ---------- ログイン ----------

    fn handshake(&mut self) -> io::Result<bool> {
        let scramble = random_bytes(20);
        let mut b = vec![10u8];
        b.extend_from_slice(SERVER_VERSION.as_bytes());
        b.push(0);
        b.extend_from_slice(&self.id.to_le_bytes());
        b.extend_from_slice(&scramble[..8]);
        b.push(0);
        let caps_out = SERVER_CAPS | if self.shared.cfg.tls.is_some() { CLIENT_SSL } else { 0 };
        b.extend_from_slice(&(caps_out as u16).to_le_bytes());
        b.push(CHARSET_UTF8MB4 as u8);
        b.extend_from_slice(&STATUS_AUTOCOMMIT.to_le_bytes());
        b.extend_from_slice(&((caps_out >> 16) as u16).to_le_bytes());
        b.push(21);
        b.extend_from_slice(&[0; 10]);
        b.extend_from_slice(&scramble[8..]);
        b.push(0);
        b.extend_from_slice(SHA2_PLUGIN.as_bytes());
        b.push(0);
        self.seq = 0;
        self.write_packet(&b)?;
        self.flush()?;

        let mut pkt = self.read_packet()?;
        // SSL で話したいという合図（32 バイト）なら、ここで TLS に切り替える
        if pkt.len() == 32 && u32::from_le_bytes(pkt[0..4].try_into().unwrap()) & CLIENT_SSL != 0 {
            let Some(cfg) = self.shared.cfg.tls.clone() else {
                return Ok(false);
            };
            let Stream::Plain(tcp) = std::mem::replace(&mut self.io, Stream::Closed) else {
                return Ok(false);
            };
            let conn = rustls::ServerConnection::new(cfg).map_err(io::Error::other)?;
            self.io = Stream::Tls(Box::new(rustls::StreamOwned::new(conn, tcp)));
            self.tls = true;
            pkt = self.read_packet()?;
        }
        if self.shared.cfg.require_tls && !self.tls {
            self.send_err_code(3159, "HY000", "暗号化していない接続は使えません（SSL・TLS で接続してください）")?;
            return Ok(false);
        }
        let mut c = Cursor { b: &pkt, p: 0 };
        let caps = c.u32()?;
        if caps & PROTOCOL_41 == 0 {
            self.send_err_code(1251, "08004", "古い MySQL クライアントには対応していません")?;
            return Ok(false);
        }
        self.caps = caps;
        c.bytes(4 + 1 + 23)?;
        let user = String::from_utf8_lossy(c.cstr()?).to_string();
        let mut auth = if caps & PLUGIN_AUTH_LENENC != 0 {
            c.lenenc_bytes()?.to_vec()
        } else if caps & SECURE_CONNECTION != 0 {
            let n = c.u8()? as usize;
            c.bytes(n)?.to_vec()
        } else {
            c.cstr()?.to_vec()
        };
        let db_name = if caps & CONNECT_WITH_DB != 0 && !c.done() {
            Some(String::from_utf8_lossy(c.cstr()?).to_string())
        } else {
            None
        };
        let mut plugin = if caps & PLUGIN_AUTH != 0 && !c.done() {
            String::from_utf8_lossy(c.cstr()?).to_string()
        } else {
            NATIVE_PLUGIN.to_string()
        };
        // 知らない方式なら caching_sha2_password に切り替えてもらう
        if plugin != SHA2_PLUGIN && plugin != NATIVE_PLUGIN {
            let mut sw = vec![0xfe];
            sw.extend_from_slice(SHA2_PLUGIN.as_bytes());
            sw.push(0);
            sw.extend_from_slice(&scramble);
            sw.push(0);
            self.write_packet(&sw)?;
            self.flush()?;
            auth = self.read_packet()?;
            plugin = SHA2_PLUGIN.into();
        }
        // 起動時の管理者か、CREATE USER で作ったユーザーか
        let admin = user == self.shared.cfg.user;
        let acct = if admin { None } else { self.shared.db.lock().unwrap_or_else(|e| e.into_inner()).find_account(&user, &self.peer) };
        let deny = |c: &mut Conn| c.send_err_code(1045, "28000", &format!("Access denied for user '{user}'（ユーザー名かパスワードが違います）"));
        if !admin && acct.is_none() {
            deny(self)?;
            return Ok(false);
        }
        let needs_pw = match &acct {
            None => !self.shared.cfg.password.is_empty(),
            Some(a) => !a.empty,
        };
        // 応答が空なら、同じ方式で答え直してもらう（mysql --default-auth=mysql_native_password など）
        if auth.is_empty() && needs_pw {
            // caching_sha2_password と名乗って空で来るのは、その方式を持たないクライアント（MariaDB のクライアントなど）。
            // MySQL がアカウントの方式に切り替えさせるのと同じく、mysql_native_password で答えてもらう
            if plugin == SHA2_PLUGIN {
                plugin = NATIVE_PLUGIN.into();
            }
            let mut sw = vec![0xfe];
            sw.extend_from_slice(plugin.as_bytes());
            sw.push(0);
            sw.extend_from_slice(&scramble);
            sw.push(0);
            self.write_packet(&sw)?;
            self.flush()?;
            auth = self.read_packet()?;
        }
        if std::env::var("KURASQL_DEBUG").is_ok() {
            eprintln!("[{}] ログイン：user={user} plugin={plugin} auth={} バイト caps={caps:#x}", self.id, auth.len());
        }
        let ok_pw = match &acct {
            Some(a) => Database::verify_login(a, &plugin, &scramble, &auth),
            None => {
                let pw = self.shared.cfg.password.clone().into_bytes();
                if pw.is_empty() {
                    auth.is_empty() || auth == [0]
                } else if plugin == SHA2_PLUGIN {
                    let h1 = sha256(&pw);
                    let h2 = sha256(&h1);
                    let mut m = h2.to_vec();
                    m.extend_from_slice(&scramble);
                    auth == xor(&h1, &sha256(&m))
                } else {
                    let h1 = sha1(&pw);
                    let h2 = sha1(&h1);
                    let mut m = scramble.clone();
                    m.extend_from_slice(&h2);
                    auth == xor(&h1, &sha1(&m))
                }
            }
        };
        if !ok_pw {
            deny(self)?;
            return Ok(false);
        }
        match &acct {
            // CURRENT_USER() は認証に使ったアカウント、USER() は実際の接続元（MySQL と同じ）
            None => {
                self.session.user = None;
                self.session.login = format!("{user}@%");
                self.session.client = format!("{user}@{}", if self.peer == "127.0.0.1" || self.peer == "::1" { "localhost" } else { &self.peer });
            }
            Some(a) => {
                self.session.user = Some((a.name.clone(), a.host.clone()));
                self.session.login = format!("{}@{}", a.name, a.host);
                self.session.client = format!("{}@{}", a.name, if self.peer == "127.0.0.1" || self.peer == "::1" { "localhost" } else { &self.peer });
            }
        }
        if let Some(d) = db_name.filter(|d| !d.is_empty()) {
            let r = self.shared.db.lock().unwrap_or_else(|e| e.into_inner()).use_database(&d);
            if let Err(e) = r {
                self.send_err_code(1049, "42000", &e.to_string())?;
                return Ok(false);
            }
        }
        if plugin == SHA2_PLUGIN && needs_pw {
            // 速い照合で通った
            self.write_packet(&[0x01, 0x03])?;
        }
        // 接続の一覧に載せる
        let info = crate::process::ProcInfo {
            user: user.clone(),
            host: self.peer_addr.clone(),
            db: self.shared.reader.db_name.clone(),
            command: "Sleep",
            since: Instant::now(),
            state: "",
            info: None,
            interrupt: self.session.interrupt.clone(),
            sock: self.sock.as_ref().and_then(|s| s.try_clone().ok()),
        };
        self.shared.procs.lock().unwrap_or_else(|e| e.into_inner()).insert(self.id, info);
        self.send_ok(0, 0, false)?;
        self.flush()?;
        Ok(true)
    }

    // ---------- 実行 ----------

    /// 接続の一覧の、この接続の様子を書き換える
    fn set_proc(&self, command: &'static str, state: &'static str, info: Option<&str>) {
        if let Some(p) = self.shared.procs.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&self.id) {
            if p.command != command {
                p.since = Instant::now();
            }
            p.command = command;
            p.state = state;
            p.info = info.map(|s| s.to_string());
        }
    }

    fn set_state(&self, state: &'static str) {
        if let Some(p) = self.shared.procs.lock().unwrap_or_else(|e| e.into_inner()).get_mut(&self.id) {
            p.state = state;
        }
    }

    /// KILL で止められたか（ロック待ち・通知待ちの間に見る）
    fn killed(&self) -> Result<(), DbError> {
        if self.session.interrupt.load(Ordering::SeqCst) != 0 {
            return Err(DbError::Interrupted { timeout: false });
        }
        Ok(())
    }

    /// 遅い問い合わせを書き出す（MySQL の slow query log と同じ形。mysqldumpslow・pt-query-digest で読める）
    fn log_slow(&self, sql: &str, took: Duration, rows_sent: usize) {
        let Some(f) = &self.shared.slow else { return };
        if took < self.shared.cfg.long_query_time {
            return;
        }
        let now = crate::time::now_micros();
        let ts = crate::time::format_datetime(now);
        let ts = if ts.contains('.') { ts } else { format!("{ts}.000000") };
        let user = self.session.login.split('@').next().unwrap_or("").to_string();
        let mut sql = sql.trim().to_string();
        if !sql.ends_with(';') {
            sql.push(';');
        }
        let entry = format!(
            "# Time: {}Z\n# User@Host: {user}[{user}] @  [{}]  Id: {:>5}\n# Query_time: {:.6}  Lock_time: 0.000000 Rows_sent: {rows_sent}  Rows_examined: 0\nSET timestamp={};\n{sql}\n",
            ts.replace(' ', "T"),
            self.peer,
            self.id,
            took.as_secs_f64(),
            now / 1_000_000,
        );
        let mut f = f.lock().unwrap_or_else(|e| e.into_inner());
        let _ = f.write_all(entry.as_bytes());
    }

    fn with_db<R>(&mut self, f: impl FnOnce(&mut Database) -> R) -> Result<R, DbError> {
        let shared = self.shared.clone();
        let mut db: MutexGuard<Database> = shared.db.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::swap(&mut db.session, &mut self.session);
        let r = f(&mut db);
        self.in_txn = db.in_transaction() || db.transaction_id() != 0;
        std::mem::swap(&mut db.session, &mut self.session);
        // 確定したなら、返事の前にディスクに届くのを待つ（書き込みの順番は手放してから。まとめて確定）
        let ticket = if self.in_txn { None } else { db.durable_ticket() };
        drop(db);
        // 待っている接続に、トランザクションが終わったかもしれないと知らせる
        self.shared.released.notify_all();
        if let Some((g, n)) = ticket {
            g.wait(n)?;
        }
        Ok(r)
    }

    /// 行を使っているトランザクション other が終わるのを待つ。
    /// 待ち合い（デッドロック）なら、このトランザクションを取り消して Deadlock を返す
    fn wait_for(&mut self, me: i64, other: i64, deadline: Instant) -> Result<(), DbError> {
        if me != 0 {
            let mut w = self.shared.waits.lock().unwrap_or_else(|e| e.into_inner());
            let mut cur = other;
            let mut steps = 0;
            while let Some(&n) = w.get(&cur) {
                if n == me {
                    drop(w);
                    self.with_db(|db| db.abandon_transaction())??;
                    return Err(DbError::Deadlock);
                }
                cur = n;
                steps += 1;
                if steps > 10_000 {
                    break;
                }
            }
            w.insert(me, other);
        }
        self.set_state("Waiting for row lock");
        let res = loop {
            if let Err(e) = self.killed() {
                break Err(e);
            }
            if !self.with_db(|db| db.transaction_active(other))? {
                break Ok(());
            }
            let now = Instant::now();
            if now >= deadline {
                break Err(DbError::Exec(format!(
                    "ロック待ちが {} 秒を超えました（ほかの接続のトランザクションが終わっていません）",
                    self.shared.cfg.lock_wait.as_secs()
                )));
            }
            let g = self.shared.waits.lock().unwrap_or_else(|e| e.into_inner());
            let _ = self.shared.released.wait_timeout(g, (deadline - now).min(Duration::from_millis(50)));
        };
        if me != 0 {
            self.shared.waits.lock().unwrap_or_else(|e| e.into_inner()).remove(&me);
        }
        res
    }

    fn exec(&mut self, st: Statement) -> Result<Output, DbError> {
        // メモリが上限に近ければ、空くまで少し待たせる（確定・取り消し・KILL は待たせない。メモリを空ける側なので）
        if !matches!(st, Statement::Commit | Statement::Rollback | Statement::Kill { .. } | Statement::ShowProcesslist(_)) {
            crate::memguard::admit()?;
        }
        // トランザクションの外の読み取りは、順番待ちをせずに確定済みの内容を読む
        if (st.is_read_only() && !self.in_txn) || matches!(st, Statement::Kill { .. } | Statement::ShowProcesslist(_)) {
            let shared = self.shared.clone();
            let _g = shared.io_lock.read().unwrap_or_else(|e| e.into_inner());
            let mut rdb = Database::open_reader(&shared.reader)?;
            // ストアド関数を呼ぶ文は、中で書き込むかもしれないので書き込み側で動かす
            if !rdb.uses_stored_functions(&st) {
                std::mem::swap(&mut rdb.session, &mut self.session);
                let r = rdb.execute_statement(st);
                std::mem::swap(&mut rdb.session, &mut self.session);
                return r;
            }
        }
        // WAIT FOR CHANGES：登録した表に変更が来るまで待つ（既定 60 秒。0 は待たない）
        if let Statement::WaitChanges { since, timeout: t } = &st {
            // SINCE 番号：その続きから（接続し直し・再起動の後も取りこぼさない）
            if let Some(n) = *since {
                self.with_db(|db| db.session.seen = n)?;
            }
            let deadline = Instant::now() + Duration::from_secs_f64(t.unwrap_or(60.0).min(86_400.0));
            loop {
                self.killed()?;
                let (ready, listening) = self.with_db(|db| (db.has_changes(), !db.session.listen.is_empty()))?;
                let now = Instant::now();
                if ready || !listening || now >= deadline {
                    break;
                }
                let g = self.shared.waits.lock().unwrap_or_else(|e| e.into_inner());
                let _ = self.shared.released.wait_timeout(g, (deadline - now).min(Duration::from_millis(200)));
            }
            return self.with_db(|db| db.execute_statement(st))?;
        }
        // ほかのトランザクションが使っている行に当たったら、終わるのを待ってやり直す
        let deadline = Instant::now() + self.shared.cfg.lock_wait;
        loop {
            let (r, me) = self.with_db(|db| (db.execute_statement(st.clone()), db.transaction_id()))?;
            match r {
                Err(DbError::LockWait(other)) => self.wait_for(me, other, deadline)?,
                r => return r,
            }
        }
    }

    /// 結果を送る（binary はプリペアド文の形）
    fn send_output(&mut self, out: Output, more: bool, insert: bool, binary: bool) -> io::Result<()> {
        match out {
            Output::Affected(n) => {
                let id = if insert { self.session.last_insert_id.max(0) as u64 } else { 0 };
                self.send_ok(n as u64, id, more)
            }
            Output::Message(_) => self.send_ok(0, 0, more),
            // CALL：中の SELECT の結果を順に送り、最後に OK（あいだは「後に続く結果がある」の印つき。MySQL と同じ）
            Output::Results(v) => {
                let n = v.len();
                for (i, o) in v.into_iter().enumerate() {
                    self.send_output(o, i + 1 < n || more, insert, binary)?;
                }
                Ok(())
            }
            Output::Rows { columns, rows } => {
                let mut b = Vec::new();
                put_lenenc_int(&mut b, columns.len() as u64);
                self.write_packet(&b)?;
                // 表の列そのものなら表の定義から、ほかは値から型を決める
                let mut origins = crate::resultmeta::take_result_origins();
                if origins.len() != columns.len() {
                    origins = vec![None; columns.len()];
                }
                let infos: Vec<ColInfo> = (0..columns.len())
                    .map(|i| match &origins[i] {
                        // SUM：整数なら DECIMAL（MySQL と同じ）、ほかは値から
                        Some(o) if o.sum => {
                            let mut ci = col_info(&rows, i);
                            if ci.ty == T_LONGLONG {
                                ci = ColInfo { ty: T_DECIMAL, charset: CHARSET_BINARY, len: 33, flags: ci.flags, decimals: 0 };
                            }
                            ci
                        }
                        Some(o) => col_info_from(o),
                        None => col_info(&rows, i),
                    })
                    .collect();
                for ((name, ci), o) in columns.iter().zip(&infos).zip(&origins) {
                    match o {
                        Some(o) if !o.sum => self.column_def_full(&o.table, name, &o.column, ci)?,
                        _ => self.column_def("", name, ci)?,
                    }
                }
                self.send_eof(false)?;
                for r in &rows {
                    let mut b = Vec::new();
                    if binary {
                        // 0x00 + NULL のしるし（2 ビットずらす）+ 値（すべて文字列で送る）
                        b.push(0);
                        let mut bitmap = vec![0u8; (r.len() + 7 + 2) / 8];
                        for (i, v) in r.iter().enumerate() {
                            if v.is_null() {
                                bitmap[(i + 2) / 8] |= 1 << ((i + 2) % 8);
                            }
                        }
                        b.extend_from_slice(&bitmap);
                        for (v, ci) in r.iter().zip(&infos) {
                            binary_value(&mut b, v, ci.ty);
                        }
                    } else {
                        for (v, ci) in r.iter().zip(&infos) {
                            match value_bytes_typed(v, ci) {
                                Some(x) => put_lenenc_str(&mut b, &x),
                                None => b.push(0xfb),
                            }
                        }
                    }
                    self.write_packet(&b)?;
                }
                self.send_eof(more)
            }
        }
    }

    fn handle_query(&mut self, sql: &str) -> io::Result<()> {
        let stmts = match parse(sql) {
            Ok(s) => s,
            Err(e) => return self.send_err(&e),
        };
        if stmts.is_empty() {
            // 注釈だけの文（mariadb-dump の /*M!100100 ... */ など）は何もせずに OK（MySQL と同じ）。本当に空なら 1065
            if !sql.trim().is_empty() {
                self.send_ok(0, 0, false)?;
                return self.flush();
            }
            return self.send_err_code(1065, "42000", "Query was empty（SQL がありません）");
        }
        let n = stmts.len();
        self.set_proc("Query", "executing", Some(sql));
        let t0 = Instant::now();
        let mut rows_sent = 0;
        let r = self.run_statements(stmts, n, &mut rows_sent);
        self.set_proc("Sleep", "", None);
        self.log_slow(sql, t0.elapsed(), rows_sent);
        r
    }

    fn run_statements(&mut self, stmts: Vec<Statement>, n: usize, rows_sent: &mut usize) -> io::Result<()> {
        for (i, mut st) in stmts.into_iter().enumerate() {
            let insert = matches!(st, Statement::Insert(_));
            if let Statement::LoadData(ld) = &mut st
                && ld.local
            {
                if self.caps & LOCAL_FILES == 0 {
                    return self.send_err_code(
                        3948,
                        "42000",
                        "Loading local data is disabled（クライアントで local_infile を有効にしてください）",
                    );
                }
                // クライアントにファイルを頼み、空のパケットまで受け取る
                let mut req = vec![0xfb];
                req.extend_from_slice(ld.file.as_bytes());
                self.write_packet(&req)?;
                self.flush()?;
                let mut data = Vec::new();
                loop {
                    let p = self.read_packet()?;
                    if p.is_empty() {
                        break;
                    }
                    data.extend_from_slice(&p);
                }
                ld.data = Some(data);
            }
            match self.exec(st) {
                Ok(out) => {
                    if let Output::Rows { rows, .. } = &out {
                        *rows_sent += rows.len();
                    }
                    self.send_output(out, i + 1 < n, insert, false)?
                }
                Err(e) => {
                    self.send_err(&e)?;
                    break;
                }
            }
        }
        Ok(())
    }

    fn handle_prepare(&mut self, sql: &str) -> io::Result<()> {
        let (stmts, params) = match parse_with_params(sql) {
            Ok(x) => x,
            Err(e) => return self.send_err(&e),
        };
        if stmts.len() != 1 {
            return self.send_err_code(1064, "42000", "プリペアド文には SQL 文を 1 つだけ書いてください");
        }
        if matches!(stmts[0], Statement::LoadData(_)) {
            return self.send_err_code(1295, "HY000", "LOAD DATA はプリペアド文では使えません（普通の問い合わせで送ってください）");
        }
        let columns = self.shared.db.lock().unwrap_or_else(|e| e.into_inner()).prepare_columns(&stmts[0]);
        let id = self.next_stmt;
        self.next_stmt += 1;
        let mut b = vec![0x00];
        b.extend_from_slice(&id.to_le_bytes());
        b.extend_from_slice(&(columns.len() as u16).to_le_bytes());
        b.extend_from_slice(&(params as u16).to_le_bytes());
        b.push(0);
        b.extend_from_slice(&0u16.to_le_bytes());
        self.write_packet(&b)?;
        let vs = ColInfo { ty: T_VAR_STRING, charset: CHARSET_UTF8MB4, len: 262140, flags: 0, decimals: 0 };
        if params > 0 {
            for _ in 0..params {
                self.column_def("", "?", &vs)?;
            }
            self.send_eof(false)?;
        }
        if !columns.is_empty() {
            for c in &columns {
                self.column_def("", c, &vs)?;
            }
            self.send_eof(false)?;
        }
        self.stmts.insert(id, Prepared { sql: sql.to_string(), params, types: Vec::new(), long_data: HashMap::new() });
        Ok(())
    }

    /// プリペアド文の値（バイナリの形）を読む
    fn read_param(c: &mut Cursor, ty: u8, unsigned: bool) -> io::Result<Value> {
        Ok(match ty {
            0x06 => Value::Null,
            0x01 => {
                let b = c.u8()?;
                Value::Int(if unsigned { b as i64 } else { b as i8 as i64 })
            }
            0x02 | 0x0d => {
                let v = c.u16()?;
                Value::Int(if unsigned { v as i64 } else { v as i16 as i64 })
            }
            0x03 | 0x09 => {
                let v = c.u32()?;
                Value::Int(if unsigned { v as i64 } else { v as i32 as i64 })
            }
            0x08 => {
                let v = c.u64()?;
                if unsigned && v > i64::MAX as u64 {
                    Value::Decimal(crate::decimal::Decimal::new(v as i128, 0))
                } else {
                    Value::Int(v as i64)
                }
            }
            0x04 => Value::Real(f32::from_le_bytes(c.bytes(4)?.try_into().unwrap()) as f64),
            0x05 => Value::Real(f64::from_le_bytes(c.bytes(8)?.try_into().unwrap())),
            0x0a | 0x07 | 0x0c => {
                let n = c.u8()? as usize;
                let b = c.bytes(n)?;
                let g = |i: usize| b.get(i).copied().unwrap_or(0) as i64;
                let (y, mo, d) = if n >= 4 { (u16::from_le_bytes([b[0], b[1]]) as i64, g(2), g(3)) } else { (0, 1, 1) };
                let (h, mi, s) = (g(4), g(5), g(6));
                let us = if n >= 11 { u32::from_le_bytes(b[7..11].try_into().unwrap()) as i64 } else { 0 };
                let days = crate::time::days_from_civil(y, mo.max(1), d.max(1));
                if ty == 0x0a {
                    Value::Date(days)
                } else {
                    Value::DateTime(days * crate::time::DAY_US + (h * 3600 + mi * 60 + s) * crate::time::SEC_US + us)
                }
            }
            0x0b => {
                let n = c.u8()? as usize;
                let b = c.bytes(n)?;
                if n < 8 {
                    Value::Time(0)
                } else {
                    let neg = b[0] == 1;
                    let days = u32::from_le_bytes(b[1..5].try_into().unwrap()) as i64;
                    let us = if n >= 12 { u32::from_le_bytes(b[8..12].try_into().unwrap()) as i64 } else { 0 };
                    let t = ((days * 24 + b[5] as i64) * 3600 + b[6] as i64 * 60 + b[7] as i64) * crate::time::SEC_US + us;
                    Value::Time(if neg { -t } else { t })
                }
            }
            0xf6 | 0x00 => {
                let s = String::from_utf8_lossy(c.lenenc_bytes()?).to_string();
                crate::value::parse_number(&s).unwrap_or(Value::Text(s))
            }
            _ => {
                let b = c.lenenc_bytes()?.to_vec();
                match String::from_utf8(b) {
                    Ok(s) => Value::Text(s),
                    Err(e) => Value::Blob(e.into_bytes()),
                }
            }
        })
    }

    fn handle_execute(&mut self, pkt: &[u8]) -> io::Result<()> {
        let mut c = Cursor { b: pkt, p: 1 };
        let id = c.u32()?;
        c.u8()?;
        c.u32()?;
        let Some(p) = self.stmts.get_mut(&id) else {
            return self.send_err_code(1243, "HY000", "プリペアド文が見つかりません");
        };
        let n = p.params;
        let mut vals = Vec::with_capacity(n);
        if n > 0 {
            let bitmap = c.bytes(n.div_ceil(8))?.to_vec();
            if c.u8()? == 1 {
                p.types = (0..n).map(|_| Ok((c.u8()?, c.u8()? & 0x80 != 0))).collect::<io::Result<_>>()?;
            }
            for i in 0..n {
                if bitmap[i / 8] & (1 << (i % 8)) != 0 {
                    vals.push(Value::Null);
                } else if let Some(d) = p.long_data.remove(&i) {
                    vals.push(match String::from_utf8(d) {
                        Ok(s) => Value::Text(s),
                        Err(e) => Value::Blob(e.into_bytes()),
                    });
                } else {
                    let (ty, uns) = p.types.get(i).copied().unwrap_or((T_VAR_STRING, false));
                    vals.push(Self::read_param(&mut c, ty, uns)?);
                }
            }
        }
        let sql = p.sql.clone();
        let stmts = match parse_bound(&sql, &vals) {
            Ok(s) => s,
            Err(e) => return self.send_err(&e),
        };
        let Some(st) = stmts.into_iter().next() else {
            return self.send_err_code(1065, "42000", "Query was empty");
        };
        let insert = matches!(st, Statement::Insert(_));
        self.set_proc("Execute", "executing", Some(&sql));
        let t0 = Instant::now();
        let r = self.exec(st);
        self.set_proc("Sleep", "", None);
        let rows = match &r {
            Ok(Output::Rows { rows, .. }) => rows.len(),
            _ => 0,
        };
        self.log_slow(&sql, t0.elapsed(), rows);
        match r {
            Ok(out) => self.send_output(out, false, insert, true),
            Err(e) => self.send_err(&e),
        }
    }

    fn handle_field_list(&mut self, pkt: &[u8]) -> io::Result<()> {
        let mut c = Cursor { b: pkt, p: 1 };
        let table = String::from_utf8_lossy(c.cstr()?).to_string();
        let cols = self.shared.db.lock().unwrap_or_else(|e| e.into_inner()).table_columns(&table);
        match cols {
            None => self.send_err_code(1146, "42S02", &format!("テーブル {table} がありません")),
            Some(cols) => {
                let vs = ColInfo { ty: T_VAR_STRING, charset: CHARSET_UTF8MB4, len: 262140, flags: 0, decimals: 0 };
                for col in cols {
                    self.column_def(&table, &col, &vs)?;
                }
                self.send_eof(false)
            }
        }
    }

    fn run(&mut self) -> io::Result<()> {
        if !self.handshake()? {
            self.flush()?;
            return Ok(());
        }
        loop {
            let pkt = match self.read_packet() {
                Ok(p) => p,
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
                Err(e) => return Err(e),
            };
            let Some(&cmd) = pkt.first() else { continue };
            match cmd {
                0x01 => return Ok(()),
                0x02 => {
                    let name = String::from_utf8_lossy(&pkt[1..]).to_string();
                    let r = self.with_db(|db| db.use_database(&name)).and_then(|r| r);
                    match r {
                        Ok(_) => self.send_ok(0, 0, false)?,
                        Err(e) => self.send_err(&e)?,
                    }
                }
                0x03 => {
                    let sql = crate::lexer::decode_sql(&pkt[1..]);
                    self.handle_query(&sql)?;
                }
                0x04 => self.handle_field_list(&pkt)?,
                0x09 => {
                    let msg = format!("kurasql {} 接続中", SERVER_VERSION);
                    self.write_packet(msg.as_bytes())?;
                }
                0x0e => self.send_ok(0, 0, false)?,
                0x16 => {
                    let sql = crate::lexer::decode_sql(&pkt[1..]);
                    self.handle_prepare(&sql)?;
                }
                0x17 => self.handle_execute(&pkt)?,
                0x18 => {
                    // COM_STMT_SEND_LONG_DATA（返事はしない）
                    let mut c = Cursor { b: &pkt, p: 1 };
                    let id = c.u32()?;
                    let pi = c.u16()? as usize;
                    let data = c.rest().to_vec();
                    if let Some(p) = self.stmts.get_mut(&id) {
                        p.long_data.entry(pi).or_default().extend_from_slice(&data);
                    }
                    continue;
                }
                0x19 => {
                    // COM_STMT_CLOSE（返事はしない）
                    if pkt.len() >= 5 {
                        let id = u32::from_le_bytes(pkt[1..5].try_into().unwrap());
                        self.stmts.remove(&id);
                    }
                    continue;
                }
                0x1a => {
                    if pkt.len() >= 5 {
                        let id = u32::from_le_bytes(pkt[1..5].try_into().unwrap());
                        if let Some(p) = self.stmts.get_mut(&id) {
                            p.long_data.clear();
                        }
                    }
                    self.send_ok(0, 0, false)?;
                }
                0x1b => self.send_eof(false)?,
                0x1f => {
                    // COM_RESET_CONNECTION
                    self.cleanup();
                    crate::morefn::release_all_locks(self.id);
                    self.session = Session { conn_id: self.id, interrupt: self.session.interrupt.clone(), ..Session::default() };
                    self.stmts.clear();
                    self.send_ok(0, 0, false)?;
                }
                _ => self.send_err_code(1047, "08S01", &format!("この命令（{cmd:#x}）には対応していません"))?,
            }
            self.flush()?;
        }
    }

    /// 切断時：確定していない変更を捨て、順番を返す
    fn cleanup(&mut self) {
        self.shared.procs.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.id);
        if self.in_txn {
            let _ = self.with_db(|db| db.abandon_transaction());
            self.in_txn = false;
        }
    }
}
