//! MySQL の関数のうち、まとまりの小さいもの（文字・IP アドレス・名前付きロック・文字コードの情報など）。
use crate::ast::Expr;
use crate::error::{DbError, Result};
use crate::value::{DataType, Value};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex};

fn err<T>(m: impl Into<String>) -> Result<T> {
    Err(DbError::Exec(m.into()))
}

fn need(name: &str, vals: &[Value], lo: usize, hi: usize) -> Result<()> {
    if vals.len() < lo || vals.len() > hi {
        return err(format!("{name} の引数の数が違います"));
    }
    Ok(())
}

/// 整数として読む（NULL は None）
fn int_of(v: &Value) -> Option<i64> {
    match v {
        Value::Null => None,
        Value::Int(i) => Some(*i),
        v => match v.clone().coerce(DataType::Real) {
            Some(Value::Real(r)) => Some(r.round() as i64),
            _ => match v.clone().coerce(DataType::Int) {
                Some(Value::Int(i)) => Some(i),
                _ => Some(crate::value::text_prefix_f64(&v.to_string()).round() as i64),
            },
        },
    }
}

fn bytes_of(v: &Value) -> Vec<u8> {
    match v {
        Value::Blob(b) => b.clone(),
        v => v.to_string().into_bytes(),
    }
}

/// 当てはまる関数なら計算する。当てはまらなければ None
pub fn call(name: &str, vals: &[Value], args: &[Expr]) -> Option<Result<Value>> {
    Some(match name {
        "MAKE_SET" => make_set(vals),
        "EXPORT_SET" => export_set(vals),
        "SOUNDEX" => need(name, vals, 1, 1).map(|_| if vals[0].is_null() { Value::Null } else { Value::Text(soundex(&vals[0].to_string())) }),
        "INTERVAL_FN" => interval(vals),
        "INET_ATON" => need(name, vals, 1, 1).map(|_| inet_aton(&vals[0].to_string()).map(|n| Value::Int(n as i64)).unwrap_or(Value::Null)),
        "INET_NTOA" => need(name, vals, 1, 1).map(|_| match int_of(&vals[0]) {
            Some(n) if (0..=u32::MAX as i64).contains(&n) => Value::Text(std::net::Ipv4Addr::from(n as u32).to_string()),
            _ => Value::Null,
        }),
        "INET6_ATON" => need(name, vals, 1, 1).map(|_| {
            let t = vals[0].to_string();
            if let Ok(a) = t.parse::<std::net::Ipv4Addr>() {
                Value::Blob(a.octets().to_vec())
            } else if let Ok(a) = t.parse::<std::net::Ipv6Addr>() {
                Value::Blob(a.octets().to_vec())
            } else {
                Value::Null
            }
        }),
        "INET6_NTOA" => need(name, vals, 1, 1).map(|_| {
            let b = bytes_of(&vals[0]);
            match b.len() {
                4 => Value::Text(std::net::Ipv4Addr::new(b[0], b[1], b[2], b[3]).to_string()),
                16 => {
                    let mut o = [0u8; 16];
                    o.copy_from_slice(&b);
                    Value::Text(std::net::Ipv6Addr::from(o).to_string())
                }
                _ => Value::Null,
            }
        }),
        "IS_IPV4" => need(name, vals, 1, 1).map(|_| Value::Int(inet_aton_strict(&vals[0].to_string()) as i64)),
        "IS_IPV6" => need(name, vals, 1, 1).map(|_| Value::Int(vals[0].to_string().parse::<std::net::Ipv6Addr>().is_ok() as i64)),
        "IS_IPV4_COMPAT" | "IS_IPV4_MAPPED" => need(name, vals, 1, 1).map(|_| {
            let b = bytes_of(&vals[0]);
            let ok = b.len() == 16
                && b[..10].iter().all(|x| *x == 0)
                && if name == "IS_IPV4_MAPPED" { b[10] == 0xff && b[11] == 0xff } else { b[10] == 0 && b[11] == 0 };
            Value::Int(ok as i64)
        }),
        "IS_UUID" => need(name, vals, 1, 1).map(|_| if vals[0].is_null() { Value::Null } else { Value::Int(is_uuid(&vals[0].to_string()) as i64) }),
        "CHARSET" | "COLLATION" => need(name, vals, 1, 1).map(|_| {
            let binary = matches!(vals[0], Value::Blob(_) | Value::Null | Value::Int(_) | Value::Real(_) | Value::Decimal(_) | Value::Bool(_));
            Value::Text(
                match (name, binary) {
                    ("CHARSET", true) | ("COLLATION", true) => "binary",
                    ("CHARSET", false) => "utf8mb4",
                    _ => "utf8mb4_0900_ai_ci",
                }
                .into(),
            )
        }),
        // 0 明示の COLLATE・1 照合のぶつかり・2 列・3 システムの値・4 文字の値・5 数・6 NULL
        "COERCIBILITY" => need(name, vals, 1, 1).map(|_| {
            Value::Int(match (&vals[0], args.first()) {
                (Value::Null, _) => 6,
                (_, Some(Expr::Column { .. } | Expr::ColumnAt { .. })) => 2,
                (Value::Text(_) | Value::Json(_), _) => 4,
                (Value::Date(_) | Value::DateTime(_) | Value::Time(_), _) => 4,
                _ => 5,
            })
        }),
        // BENCHMARK(回数, 式)：式は一度計算してある。0 を返す
        "BENCHMARK" => need(name, vals, 2, 2).map(|_| Value::Int(0)),
        "WEIGHT_STRING" => need(name, vals, 1, 4).map(|_| match &vals[0] {
            Value::Null => Value::Null,
            Value::Blob(b) => Value::Blob(b.clone()),
            v => Value::Blob(crate::value::fold(&v.to_string()).to_uppercase().into_bytes()),
        }),
        "TIMESTAMP" if vals.len() == 2 => timestamp2(vals),
        "CONVERT_TZ" => convert_tz(vals),
        "GET_FORMAT" => get_format(vals),
        "GET_LOCK" => need(name, vals, 2, 2).and_then(|_| get_lock(vals)),
        "RELEASE_LOCK" => need(name, vals, 1, 1).map(|_| release_lock(&lock_name(&vals[0]))),
        "IS_FREE_LOCK" => need(name, vals, 1, 1).map(|_| {
            let g = LOCKS.0.lock().unwrap_or_else(|e| e.into_inner());
            Value::Int(!g.contains_key(&lock_name(&vals[0])) as i64)
        }),
        "IS_USED_LOCK" => need(name, vals, 1, 1).map(|_| {
            let g = LOCKS.0.lock().unwrap_or_else(|e| e.into_inner());
            g.get(&lock_name(&vals[0])).map(|(o, _)| Value::Int(*o as i64)).unwrap_or(Value::Null)
        }),
        "RELEASE_ALL_LOCKS" => need(name, vals, 0, 0).map(|_| Value::Int(release_all_locks(conn_id()) as i64)),
        "PERIOD_ADD" => need(name, vals, 2, 2).map(|_| match (int_of(&vals[0]), int_of(&vals[1])) {
            (Some(p), Some(n)) if p >= 0 => {
                if p == 0 {
                    Value::Int(0)
                } else {
                    let m = period_to_month(p) + n;
                    Value::Int(m.div_euclid(12) * 100 + m.rem_euclid(12) + 1)
                }
            }
            _ => Value::Null,
        }),
        "PERIOD_DIFF" => need(name, vals, 2, 2).map(|_| match (int_of(&vals[0]), int_of(&vals[1])) {
            (Some(a), Some(b)) => Value::Int(period_to_month(a) - period_to_month(b)),
            _ => Value::Null,
        }),
        "JSON_PRETTY" => need(name, vals, 1, 1).and_then(|_| match &vals[0] {
            Value::Null => Ok(Value::Null),
            v => {
                let j = crate::json::parse(&v.to_string()).map_err(|e| DbError::Exec(format!("JSON_PRETTY: 正しい JSON ではありません（{e}）")))?;
                let mut out = String::new();
                pretty(&j, 0, &mut out);
                Ok(Value::Text(out))
            }
        }),
        // JSON_OVERLAPS：配列なら共通の要素、オブジェクトなら共通のキーと値の組があるか
        "JSON_OVERLAPS" => need(name, vals, 2, 2).and_then(|_| {
            if vals.iter().any(|v| v.is_null()) {
                return Ok(Value::Null);
            }
            let p = |v: &Value| crate::json::parse(&v.to_string()).map_err(|e| DbError::Exec(format!("JSON_OVERLAPS: 正しい JSON ではありません（{e}）")));
            use crate::json::Json;
            let (a, b) = (p(&vals[0])?, p(&vals[1])?);
            let hit = match (&a, &b) {
                (Json::Obj(x), Json::Obj(y)) => x.iter().any(|kv| y.contains(kv)),
                (Json::Arr(x), Json::Arr(y)) => x.iter().any(|e| y.contains(e)),
                (Json::Arr(x), s) | (s, Json::Arr(x)) => x.contains(s),
                (x, y) => x == y,
            };
            Ok(Value::Int(hit as i64))
        }),
        _ => return None,
    })
}

/// YYMM・YYYYMM を 0 年からの月の数にする（2 桁の年は 70 未満を 2000 年代）
fn period_to_month(p: i64) -> i64 {
    if p == 0 {
        return 0;
    }
    let mut y = p / 100;
    if y < 70 {
        y += 2000;
    } else if y < 100 {
        y += 1900;
    }
    y * 12 + p % 100 - 1
}

/// JSON_PRETTY の形（2 つの空白で字下げ。MySQL と同じ）
fn pretty(j: &crate::json::Json, depth: usize, out: &mut String) {
    use crate::json::Json;
    let pad = |n: usize| "  ".repeat(n);
    match j {
        Json::Arr(a) if !a.is_empty() => {
            out.push_str("[\n");
            for (i, x) in a.iter().enumerate() {
                out.push_str(&pad(depth + 1));
                pretty(x, depth + 1, out);
                if i + 1 < a.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&pad(depth));
            out.push(']');
        }
        Json::Obj(o) if !o.is_empty() => {
            out.push_str("{\n");
            for (i, (k, x)) in o.iter().enumerate() {
                out.push_str(&pad(depth + 1));
                out.push_str(&Json::Str(k.clone()).text());
                out.push_str(": ");
                pretty(x, depth + 1, out);
                if i + 1 < o.len() {
                    out.push(',');
                }
                out.push('\n');
            }
            out.push_str(&pad(depth));
            out.push('}');
        }
        x => out.push_str(&x.text()),
    }
}

fn make_set(vals: &[Value]) -> Result<Value> {
    if vals.is_empty() {
        return err("MAKE_SET には引数が必要です");
    }
    let Some(bits) = int_of(&vals[0]) else { return Ok(Value::Null) };
    let parts: Vec<String> = vals[1..]
        .iter()
        .enumerate()
        .filter(|(i, v)| *i < 64 && (bits as u64 >> i) & 1 == 1 && !v.is_null())
        .map(|(_, v)| v.to_string())
        .collect();
    Ok(Value::Text(parts.join(",")))
}

fn export_set(vals: &[Value]) -> Result<Value> {
    need("EXPORT_SET", vals, 3, 5)?;
    if vals.iter().any(|v| v.is_null()) {
        return Ok(Value::Null);
    }
    let bits = int_of(&vals[0]).unwrap_or(0) as u64;
    let (on, off) = (vals[1].to_string(), vals[2].to_string());
    let sep = vals.get(3).map(|v| v.to_string()).unwrap_or_else(|| ",".into());
    let n = vals.get(4).and_then(int_of).map(|n| if (0..=64).contains(&n) { n } else { 64 }).unwrap_or(64) as usize;
    let parts: Vec<&str> = (0..n).map(|i| if (bits >> i) & 1 == 1 { on.as_str() } else { off.as_str() }).collect();
    Ok(Value::Text(parts.join(&sep)))
}

/// MySQL と同じ SOUNDEX（4 文字に満たなければ 0 で埋める。長くなることもある）
pub fn soundex(s: &str) -> String {
    const MAP: &[u8; 26] = b"01230120022455012623010202";
    let code = |c: char| MAP[(c as u8 - b'A') as usize];
    let mut it = s.chars().map(|c| c.to_ascii_uppercase()).filter(|c| c.is_ascii_alphabetic());
    let Some(first) = it.next() else { return String::new() };
    let mut out = String::from(first);
    let mut last = code(first);
    for c in it {
        let k = code(c);
        if k != b'0' && k != last {
            out.push(k as char);
            last = k;
        }
    }
    while out.len() < 4 {
        out.push('0');
    }
    out
}

/// INTERVAL(n, a, b, ...)：n より大きい最初の区切りの位置 - 1（n が NULL なら -1）
fn interval(vals: &[Value]) -> Result<Value> {
    if vals.len() < 2 {
        return err("INTERVAL には引数が 2 つ以上必要です");
    }
    let num = |v: &Value| match v.clone().coerce(DataType::Real) {
        Some(Value::Real(r)) => Some(r),
        _ => None,
    };
    let Some(n) = num(&vals[0]) else { return Ok(Value::Int(-1)) };
    let mut k = 0;
    for v in &vals[1..] {
        match num(v) {
            Some(x) if x <= n => k += 1,
            None => k += 1,
            _ => break,
        }
    }
    Ok(Value::Int(k))
}

/// MySQL の INET_ATON：'10.1' のような省略形も読む（最後の数が残りのバイトを埋める）
fn inet_aton(t: &str) -> Option<u64> {
    let parts: Vec<&str> = t.split('.').collect();
    if parts.is_empty() || parts.len() > 4 || parts.iter().any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()) || p.len() > 3) {
        return None;
    }
    let nums: Vec<u64> = parts.iter().map(|p| p.parse().unwrap_or(256)).collect();
    if nums.iter().any(|n| *n > 255) {
        return None;
    }
    let mut v = 0u64;
    for (i, n) in nums.iter().enumerate() {
        if i == nums.len() - 1 {
            v = (v << (8 * (4 - i))) | n;
        } else {
            v = (v << 8) | n;
        }
    }
    Some(v)
}

fn inet_aton_strict(t: &str) -> bool {
    t.parse::<std::net::Ipv4Addr>().is_ok()
}

fn is_uuid(t: &str) -> bool {
    let t = t.strip_prefix('{').and_then(|x| x.strip_suffix('}')).unwrap_or(t);
    let hex = |s: &str| s.bytes().all(|b| b.is_ascii_hexdigit());
    match t.len() {
        32 => hex(t),
        36 => {
            let p: Vec<&str> = t.split('-').collect();
            p.len() == 5 && p.iter().map(|x| x.len()).eq([8, 4, 4, 4, 12]) && p.iter().all(|x| hex(x))
        }
        _ => false,
    }
}

/// TIMESTAMP(日付, 時刻)：日時に時刻を足す
fn timestamp2(vals: &[Value]) -> Result<Value> {
    if vals.iter().any(|v| v.is_null()) {
        return Ok(Value::Null);
    }
    let Some(dt) = crate::datefn::to_dt(&vals[0])? else { return Ok(Value::Null) };
    let t = match &vals[1] {
        Value::Time(t) => *t,
        v => match v.clone().coerce(DataType::Time) {
            Some(Value::Time(t)) => t,
            _ => return Ok(Value::Null),
        },
    };
    Ok(Value::DateTime(dt + t))
}

/// '+09:00'・'-05:30'・'UTC'・'SYSTEM' を秒にする。分からない名前は None（MySQL も時差の表が無ければ NULL）
fn tz_offset(t: &str, dt: i64) -> Option<i64> {
    let t = t.trim();
    if t.eq_ignore_ascii_case("UTC") || t.eq_ignore_ascii_case("GMT") || t.eq_ignore_ascii_case("Etc/UTC") {
        return Some(0);
    }
    if t.eq_ignore_ascii_case("SYSTEM") {
        return Some(crate::time::local_offset(dt.div_euclid(crate::time::SEC_US)));
    }
    let (sign, rest) = match t.as_bytes().first()? {
        b'+' => (1, &t[1..]),
        b'-' => (-1, &t[1..]),
        _ => return None,
    };
    let (h, m) = rest.split_once(':')?;
    let (h, m): (i64, i64) = (h.parse().ok()?, m.parse().ok()?);
    if !(0..60).contains(&m) {
        return None;
    }
    let s = sign * (h * 3600 + m * 60);
    // MySQL が受け付ける範囲は -13:59〜+14:00
    if !(-(13 * 3600 + 59 * 60)..=14 * 3600).contains(&s) {
        return None;
    }
    Some(s)
}

fn convert_tz(vals: &[Value]) -> Result<Value> {
    need("CONVERT_TZ", vals, 3, 3)?;
    if vals.iter().any(|v| v.is_null()) {
        return Ok(Value::Null);
    }
    let Some(dt) = crate::datefn::to_dt(&vals[0])? else { return Ok(Value::Null) };
    let (Some(from), Some(to)) = (tz_offset(&vals[1].to_string(), dt), tz_offset(&vals[2].to_string(), dt)) else { return Ok(Value::Null) };
    Ok(Value::DateTime(dt + (to - from) * crate::time::SEC_US))
}

fn get_format(vals: &[Value]) -> Result<Value> {
    need("GET_FORMAT", vals, 2, 2)?;
    if vals[1].is_null() {
        return Ok(Value::Null);
    }
    let kind = vals[0].to_string().to_ascii_uppercase();
    let std = vals[1].to_string().to_ascii_uppercase();
    let f = match (kind.as_str(), std.as_str()) {
        ("DATE", "USA") => "%m.%d.%Y",
        ("DATE", "JIS" | "ISO") => "%Y-%m-%d",
        ("DATE", "EUR") => "%d.%m.%Y",
        ("DATE", "INTERNAL") => "%Y%m%d",
        ("DATETIME" | "TIMESTAMP", "USA" | "EUR") => "%Y-%m-%d %H.%i.%s",
        ("DATETIME" | "TIMESTAMP", "JIS" | "ISO") => "%Y-%m-%d %H:%i:%s",
        ("DATETIME" | "TIMESTAMP", "INTERNAL") => "%Y%m%d%H%i%s",
        ("TIME", "USA") => "%h:%i:%s %p",
        ("TIME", "JIS" | "ISO") => "%H:%i:%s",
        ("TIME", "EUR") => "%H.%i.%s",
        ("TIME", "INTERNAL") => "%H%i%s",
        _ => return Ok(Value::Null),
    };
    Ok(Value::Text(f.into()))
}

// 名前付きロック（GET_LOCK）：名前 → (持ち主の接続番号, 取った回数)
type LockTable = (Mutex<HashMap<String, (u32, u32)>>, Condvar);
static LOCKS: std::sync::LazyLock<LockTable> = std::sync::LazyLock::new(|| (Mutex::new(HashMap::new()), Condvar::new()));

fn conn_id() -> u32 {
    match crate::infoschema::sys_var("pseudo_thread_id") {
        Some(Value::Int(i)) => i as u32,
        _ => 0,
    }
}

/// ロックの名前は大文字・小文字を区別しない（MySQL と同じ）
fn lock_name(v: &Value) -> String {
    v.to_string().to_lowercase()
}

fn get_lock(vals: &[Value]) -> Result<Value> {
    if vals[0].is_null() {
        return err("GET_LOCK のロックの名前が正しくありません（NULL）");
    }
    let name = lock_name(&vals[0]);
    if name.chars().count() > 64 {
        return err(format!("Incorrect user-level lock name '{}'（64 文字まで）", vals[0]));
    }
    let timeout = match vals[1].clone().coerce(DataType::Real) {
        Some(Value::Real(t)) => t,
        _ => 0.0,
    };
    let me = conn_id();
    let end = (timeout >= 0.0).then(|| std::time::Instant::now() + std::time::Duration::from_secs_f64(timeout.min(31_536_000.0)));
    let (m, cv) = &*LOCKS;
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match g.get_mut(&name) {
            None => {
                g.insert(name, (me, 1));
                return Ok(Value::Int(1));
            }
            Some((o, n)) if *o == me => {
                *n += 1;
                return Ok(Value::Int(1));
            }
            Some(_) => {}
        }
        if crate::executor::check_interrupt_now().is_err() {
            return Ok(Value::Null);
        }
        let wait = match end {
            Some(e) => {
                let now = std::time::Instant::now();
                if now >= e {
                    return Ok(Value::Int(0));
                }
                (e - now).min(std::time::Duration::from_millis(100))
            }
            None => std::time::Duration::from_millis(100),
        };
        g = cv.wait_timeout(g, wait).unwrap_or_else(|e| e.into_inner()).0;
    }
}

fn release_lock(name: &str) -> Value {
    let (m, cv) = &*LOCKS;
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let me = conn_id();
    match g.get_mut(name) {
        None => Value::Null,
        Some((o, _)) if *o != me => Value::Int(0),
        Some((_, n)) => {
            *n -= 1;
            if *n == 0 {
                g.remove(name);
                cv.notify_all();
            }
            Value::Int(1)
        }
    }
}

/// その接続の名前付きロックを全部外す（接続の終わりにも呼ぶ）。外した回数を返す
pub fn release_all_locks(conn: u32) -> u32 {
    let (m, cv) = &*LOCKS;
    let mut g = m.lock().unwrap_or_else(|e| e.into_inner());
    let mut count = 0;
    g.retain(|_, (o, n)| {
        if *o == conn {
            count += *n;
            false
        } else {
            true
        }
    });
    if count > 0 {
        cv.notify_all();
    }
    count
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundex_like_mysql() {
        assert_eq!(soundex("Robert"), "R163");
        assert_eq!(soundex("Rupert"), "R163");
        assert_eq!(soundex("Hello"), "H400");
        assert_eq!(soundex("Quadratically"), "Q36324");
    }

    #[test]
    fn inet_aton_short_forms() {
        assert_eq!(inet_aton("10.0.0.1"), Some(167772161));
        assert_eq!(inet_aton("127.1"), Some(2130706433));
        assert_eq!(inet_aton("1.2.3.256"), None);
    }
}
