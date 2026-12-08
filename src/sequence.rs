//! シーケンス（CREATE SEQUENCE・NEXTVAL）の番号の置き場。
//!
//! - 定義はカタログ（確定・取り消しに従う）。いま出せる番号はここ（確定・取り消しと関係なく進む。MariaDB と同じ）
//! - 番号は CACHE の数ずつまとめて確保し、確保した先の位置を `<データファイル>-seq` に書いて fsync してから出す。
//!   落ちて開き直したら、その位置から続ける（確保して出さなかった分は飛ぶが、同じ番号は二度と出さない）
//! - きちんと閉じたときは、次に出す番号そのものを書く（飛ばない）
//! - 置き場の名前は SeqMeta の id（作り直し・RESTART で変わる）。使わなくなった id は開くときに捨てる
use crate::catalog::SeqMeta;
use crate::error::{exec_err, DbError, Result};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// 1 つのシーケンスの位置
#[derive(Debug, Clone, Copy, PartialEq)]
struct Pos {
    /// 次に出す番号
    next: i64,
    /// 出し切った（CYCLE なし）
    done: bool,
}

#[derive(Debug, Clone, Copy)]
struct State {
    pos: Pos,
    /// ファイルに書いた位置までに、まだ出せる数（0 なら次に出す前に確保して書く）
    left: i64,
}

#[derive(Default)]
pub(crate) struct SeqStore {
    /// 書き出す先（None はファイルに書かない）
    path: Option<PathBuf>,
    /// ファイルに書いてある位置（id → 位置）
    saved: HashMap<u64, Pos>,
    /// 使っているシーケンス
    live: HashMap<u64, State>,
}

pub(crate) type Shared = Arc<Mutex<SeqStore>>;

/// データファイルの横に置く名前
pub(crate) fn file_for(db: &Path) -> PathBuf {
    let mut s = db.as_os_str().to_owned();
    s.push("-seq");
    PathBuf::from(s)
}

impl SeqStore {
    /// 置き場を開く（無ければ空）
    pub(crate) fn open(path: Option<PathBuf>) -> Result<SeqStore> {
        let mut saved = HashMap::new();
        if let Some(p) = &path
            && let Ok(text) = std::fs::read_to_string(p)
        {
            for line in text.lines() {
                let f: Vec<&str> = line.split_whitespace().collect();
                if let [id, next, done] = f[..]
                    && let (Ok(id), Ok(next)) = (id.parse::<u64>(), next.parse::<i64>())
                {
                    saved.insert(id, Pos { next, done: done == "1" });
                }
            }
        }
        Ok(SeqStore { path, saved, live: HashMap::new() })
    }

    /// カタログに無い id を捨てる（開くときだけ。確定前の DROP を取り消すことがあるので、それ以外では捨てない）
    pub(crate) fn prune(&mut self, defs: &[SeqMeta]) -> Result<()> {
        let n = self.saved.len();
        self.saved.retain(|id, _| defs.iter().any(|q| q.id == *id));
        if self.saved.len() != n { self.write() } else { Ok(()) }
    }

    fn state(&mut self, q: &SeqMeta) -> &mut State {
        let saved = self.saved.get(&q.id).copied();
        self.live.entry(q.id).or_insert_with(|| State { pos: saved.unwrap_or(Pos { next: q.origin, done: false }), left: 0 })
    }

    /// 定義が変わった（ALTER SEQUENCE）：確保していた分を捨て、確保した先から続ける（MariaDB と同じ）
    pub(crate) fn altered(&mut self, q: &SeqMeta) {
        let saved = self.saved.get(&q.id).copied();
        let st = self.state(q);
        if let Some(p) = saved {
            st.pos = p;
        }
        st.left = 0;
    }

    /// 次の番号を出す
    pub(crate) fn next(&mut self, q: &SeqMeta, db: &str) -> Result<i64> {
        let st = *self.state(q);
        if st.pos.done || st.pos.next < q.min || st.pos.next > q.max {
            return exec_err(format!("Sequence '{db}.{}' has run out（シーケンス {} の番号を使い切りました）", q.name, q.name));
        }
        let mut left = st.left;
        if left <= 0 {
            // CACHE の数だけ先へ進めた位置を書いてから出す
            let mut p = st.pos;
            for _ in 0..q.cache.max(1) {
                p = step(q, p);
                if p.done {
                    break;
                }
            }
            self.saved.insert(q.id, p);
            self.write()?;
            left = q.cache.max(1);
        }
        let v = st.pos.next;
        let s = self.live.get_mut(&q.id).expect("state");
        s.pos = step(q, st.pos);
        s.left = left - 1;
        Ok(v)
    }

    /// SETVAL(s, n, 使ったか)：先へ進めるときだけ変える。変えたら n、変えなければ NULL
    pub(crate) fn setval(&mut self, q: &SeqMeta, n: i64, used: bool) -> Result<Option<i64>> {
        let st = *self.state(q);
        let target = if used { step(q, Pos { next: n, done: false }) } else { Pos { next: n, done: false } };
        let ahead = if q.increment > 0 { target.next > st.pos.next } else { target.next < st.pos.next };
        if !(ahead || (target.done && !st.pos.done)) {
            return Ok(None);
        }
        self.saved.insert(q.id, target);
        self.write()?;
        let s = self.live.get_mut(&q.id).expect("state");
        s.pos = target;
        s.left = 0;
        Ok(Some(n))
    }

    /// 落ちたことにする（試験用）：閉じるときに書かない
    pub(crate) fn crashed(&mut self) {
        self.path = None;
    }

    fn lines(&self, exact: bool) -> String {
        let mut all: HashMap<u64, Pos> = self.saved.clone();
        if exact {
            for (id, s) in &self.live {
                all.insert(*id, s.pos);
            }
        }
        let mut ids: Vec<_> = all.keys().copied().collect();
        ids.sort();
        ids.iter().map(|id| format!("{id} {} {}\n", all[id].next, all[id].done as u8)).collect()
    }

    fn write(&self) -> Result<()> {
        if let Some(p) = &self.path {
            write_atomic(p, &self.lines(false))?;
        }
        Ok(())
    }

    /// BACKUP TO：確保済みの位置を写す（写しから開いても、元で出した番号と重ならない）
    pub(crate) fn copy_to(&self, dest: &Path) -> Result<()> {
        if self.saved.is_empty() && self.live.is_empty() {
            return Ok(());
        }
        let mut all = self.saved.clone();
        for (id, s) in &self.live {
            all.entry(*id).or_insert(s.pos);
        }
        let mut ids: Vec<_> = all.keys().copied().collect();
        ids.sort();
        let text: String = ids.iter().map(|id| format!("{id} {} {}\n", all[id].next, all[id].done as u8)).collect();
        write_atomic(&file_for(dest), &text)
    }
}

impl Drop for SeqStore {
    /// きちんと閉じるときは、次に出す番号そのものを書く（確保して出さなかった分を飛ばさない）
    fn drop(&mut self) {
        if let Some(p) = &self.path
            && !self.live.is_empty()
        {
            let _ = write_atomic(p, &self.lines(true));
        }
    }
}

/// 1 つ進める（範囲を出たら、CYCLE なら反対の端へ、無ければ出し切り）
fn step(q: &SeqMeta, p: Pos) -> Pos {
    if p.done {
        return p;
    }
    match p.next.checked_add(q.increment).filter(|n| (q.min..=q.max).contains(n)) {
        Some(n) => Pos { next: n, done: false },
        None if q.cycle => Pos { next: if q.increment > 0 { q.min } else { q.max }, done: false },
        None => Pos { next: p.next, done: true },
    }
}

/// 一時ファイルに書いて fsync し、名前を付け替える（途中で落ちても前の中身か新しい中身のどちらか）
fn write_atomic(path: &Path, text: &str) -> Result<()> {
    let io = DbError::Io;
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    {
        let mut f = std::fs::File::create(&tmp).map_err(io)?;
        f.write_all(text.as_bytes()).map_err(io)?;
        f.sync_all().map_err(io)?;
    }
    std::fs::rename(&tmp, path).map_err(io)?;
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(if dir.as_os_str().is_empty() { Path::new(".") } else { dir })
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// CREATE・ALTER SEQUENCE の指定
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeqOptions {
    pub start: Option<i64>,
    pub increment: Option<i64>,
    /// Some(None) は NO MINVALUE
    pub min: Option<Option<i64>>,
    pub max: Option<Option<i64>>,
    pub cache: Option<i64>,
    pub cycle: Option<bool>,
    /// ALTER の RESTART（Some(None) は START の値から）
    pub restart: Option<Option<i64>>,
}

/// 指定から定義を作る（base は ALTER の前の定義）
pub(crate) fn build(db: &str, name: &str, o: &SeqOptions, base: Option<&SeqMeta>) -> Result<SeqMeta> {
    // INCREMENT BY 0 は auto_increment_increment を使う（MariaDB と同じ）
    let increment = match o.increment.or(base.map(|b| b.increment)).unwrap_or(1) {
        0 => crate::infoschema::sys_var("auto_increment_increment").and_then(|v| v.to_string().parse().ok()).unwrap_or(1),
        n => n,
    };
    let up = increment > 0;
    // MariaDB と同じ端（i64 の端より 1 つ内側）
    let min = match o.min {
        Some(Some(n)) => n,
        Some(None) => if up { 1 } else { i64::MIN + 1 },
        None => base.map(|b| b.min).unwrap_or(if up { 1 } else { i64::MIN + 1 }),
    };
    let max = match o.max {
        Some(Some(n)) => n,
        Some(None) => if up { i64::MAX - 1 } else { -1 },
        None => base.map(|b| b.max).unwrap_or(if up { i64::MAX - 1 } else { -1 }),
    };
    let start = o.start.or(base.map(|b| b.start)).unwrap_or(if up { min } else { max });
    let cache = o.cache.or(base.map(|b| b.cache)).unwrap_or(1000).max(1);
    let cycle = o.cycle.or(base.map(|b| b.cycle)).unwrap_or(false);
    if min >= max || start < min || start > max {
        return exec_err(format!(
            "Sequence '{db}.{name}' has out of range value for options（MINVALUE {min} ≦ START {start} ≦ MAXVALUE {max} にしてください）"
        ));
    }
    let origin = match (&o.restart, base) {
        (Some(Some(n)), _) => *n,
        (Some(None), _) | (None, None) => start,
        (None, Some(b)) => b.origin,
    };
    if base.is_some() && o.restart.is_some() && !(min..=max).contains(&origin) {
        return exec_err(format!("Sequence '{db}.{name}' has out of range value for options（RESTART の値 {origin} が範囲の外です）"));
    }
    let id = match base {
        Some(b) if o.restart.is_none() => b.id,
        _ => new_id(),
    };
    Ok(SeqMeta { name: name.to_string(), id, start, origin, increment, min, max, cache, cycle })
}

fn new_id() -> u64 {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos() as u64).unwrap_or(0);
    // 時刻＋連番（同じ時刻に作っても重ならない）
    (t & !0xFFFF) | (N.fetch_add(1, Ordering::Relaxed) & 0xFFFF)
}

/// SHOW CREATE SEQUENCE の文
pub(crate) fn create_sql(q: &SeqMeta) -> String {
    format!(
        "CREATE SEQUENCE `{}` start with {} minvalue {} maxvalue {} increment by {} {} {} ENGINE=InnoDB",
        q.name.replace('`', "``"),
        q.start,
        q.min,
        q.max,
        q.increment,
        if q.cache <= 1 { "nocache".to_string() } else { format!("cache {}", q.cache) },
        if q.cycle { "cycle" } else { "nocycle" }
    )
}

/// 式の計算から使うための、文の間だけ置く情報
pub(crate) struct Ctx {
    pub store: Shared,
    pub defs: Vec<SeqMeta>,
    /// この接続で最後に出した番号（名前は小文字）
    pub last: HashMap<String, i64>,
    pub db: String,
}

thread_local! {
    pub(crate) static CTX: std::cell::RefCell<Option<Ctx>> = const { std::cell::RefCell::new(None) };
}

fn with<T>(name: &str, f: impl FnOnce(&mut Ctx, &SeqMeta) -> Result<T>) -> Result<T> {
    CTX.with(|c| {
        let mut c = c.borrow_mut();
        let unknown = || DbError::Exec(format!("Unknown SEQUENCE: '{name}'（シーケンス {name} がありません）"));
        let ctx = c.as_mut().ok_or_else(unknown)?;
        let q = ctx.defs.iter().find(|q| q.name.eq_ignore_ascii_case(name)).cloned().ok_or_else(unknown)?;
        f(ctx, &q)
    })
}

/// NEXTVAL(s)
pub(crate) fn nextval(name: &str) -> Result<i64> {
    with(name, |c, q| {
        let v = c.store.lock().unwrap_or_else(|e| e.into_inner()).next(q, &c.db)?;
        c.last.insert(q.name.to_lowercase(), v);
        Ok(v)
    })
}

/// LASTVAL(s)：この接続で最後に出した番号（まだなら NULL）
pub(crate) fn lastval(name: &str) -> Result<Option<i64>> {
    with(name, |c, q| Ok(c.last.get(&q.name.to_lowercase()).copied()))
}

/// SETVAL(s, n [, 使ったか])
pub(crate) fn setval(name: &str, n: i64, used: bool) -> Result<Option<i64>> {
    with(name, |c, q| c.store.lock().unwrap_or_else(|e| e.into_inner()).setval(q, n, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn seq(o: SeqOptions) -> SeqMeta {
        build("d", "s", &o, None).unwrap()
    }

    #[test]
    fn cycle_and_run_out() {
        let q = seq(SeqOptions { min: Some(Some(1)), max: Some(Some(3)), cache: Some(2), cycle: Some(true), ..Default::default() });
        let mut s = SeqStore::default();
        let got: Vec<i64> = (0..7).map(|_| s.next(&q, "d").unwrap()).collect();
        assert_eq!(got, vec![1, 2, 3, 1, 2, 3, 1]);
        let q = seq(SeqOptions { max: Some(Some(2)), ..Default::default() });
        assert_eq!(s.next(&q, "d").unwrap(), 1);
        assert_eq!(s.next(&q, "d").unwrap(), 2);
        assert!(s.next(&q, "d").unwrap_err().to_string().contains("has run out"));
        let q = seq(SeqOptions { increment: Some(-2), ..Default::default() });
        assert_eq!(s.next(&q, "d").unwrap(), -1);
        assert_eq!(s.next(&q, "d").unwrap(), -3);
    }
}
