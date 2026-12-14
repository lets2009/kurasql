//! カタログ：テーブル・列・インデックス・制約の定義。データファイルの中にページのつながりとして保存する。
//!
//! カタログページの形：0..4 次のページ / 4..8 このページのデータ長 / 8.. データ
use crate::error::{DbError, Result};
use crate::pager::{get_u32, put_u32, PageId, Pager, PAGE_SIZE};
use crate::value::{DataType, TypeInfo};

const CAP: usize = PAGE_SIZE - 8;
const VERSION: &str = "hakodb-catalog-v13";
/// B+木のページが前の形（項目を前から詰めて並べる）。開くときにインデックスを作り直す
const VERSION_V12: &str = "hakodb-catalog-v12";
/// シーケンスが無い形式
const VERSION_V11: &str = "hakodb-catalog-v11";
/// 変更の通知を保存していなかった形式
const VERSION_V10: &str = "hakodb-catalog-v10";
/// ひらがな・カタカナを区別していた形式（インデックスのキーの作り方が違う）
const VERSION_V9: &str = "hakodb-catalog-v9";
/// 履歴のインデックスが無い形式
const VERSION_V8: &str = "hakodb-catalog-v8";
/// FULLTEXT インデックスが無い形式
const VERSION_V7: &str = "hakodb-catalog-v7";
/// 1 つ前の形式（生成列が無い）。読めるようにしておく
const VERSION_V6: &str = "hakodb-catalog-v6";

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub ty: DataType,
    /// 主キーの一部か
    pub primary_key: bool,
    pub not_null: bool,
    pub info: TypeInfo,
    /// 既定値（SQL の式の文字列）
    pub default: Option<String>,
    pub auto_increment: bool,
    /// ON UPDATE の式（CURRENT_TIMESTAMP など）
    pub on_update: Option<String>,
    pub comment: String,
    /// 生成列の式（GENERATED ALWAYS AS）
    pub generated: Option<String>,
    /// STORED（false は VIRTUAL。どちらも値は保存する）
    pub stored: bool,
}

impl Column {
    pub fn new(name: &str, ty: DataType, info: TypeInfo) -> Column {
        Column {
            name: name.into(),
            ty,
            primary_key: false,
            not_null: false,
            info,
            default: None,
            auto_increment: false,
            on_update: None,
            comment: String::new(),
            generated: None,
            stored: false,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IndexMeta {
    pub name: String,
    /// 列の位置（複数列なら左から）
    pub columns: Vec<usize>,
    pub unique: bool,
    /// B+木の根のページ
    pub root: PageId,
    /// 列ごとの前の部分の長さ（name(10) の 10。0 は全部）。表示のためだけで、キーは値の全部で作る
    pub prefix: Vec<u32>,
    /// 列ごとの DESC（表示のためだけ）
    pub desc: Vec<bool>,
}

impl IndexMeta {
    pub fn prefix_of(&self, k: usize) -> u32 {
        self.prefix.get(k).copied().unwrap_or(0)
    }
    pub fn desc_of(&self, k: usize) -> bool {
        self.desc.get(k).copied().unwrap_or(false)
    }
}

/// 構文の段階でインデックスの列名に付けた印（name\u{1}10\u{1}D）を分ける：(名前, 前の部分の長さ, DESC か)
pub fn split_index_col(s: &str) -> (&str, u32, bool) {
    let mut it = s.split('\u{1}');
    let name = it.next().unwrap_or(s);
    let len = it.next().and_then(|x| x.parse().ok()).unwrap_or(0);
    let desc = it.next() == Some("D");
    (name, len, desc)
}

/// FULLTEXT インデックス（語 → 行 の B+木）
#[derive(Debug, Clone)]
pub struct FtIndex {
    pub name: String,
    pub columns: Vec<usize>,
    pub root: PageId,
    /// 入っている行の数（関連度の計算に使う）
    pub docs: i64,
}

/// 主キーのインデックスの名前
pub const PRIMARY: &str = "PRIMARY";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FkAction {
    Restrict,
    NoAction,
    Cascade,
    SetNull,
}

impl FkAction {
    pub fn sql(self) -> &'static str {
        match self {
            FkAction::Restrict => "RESTRICT",
            FkAction::NoAction => "NO ACTION",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
        }
    }
    fn to_u8(self) -> u8 {
        match self {
            FkAction::Restrict => 0,
            FkAction::NoAction => 1,
            FkAction::Cascade => 2,
            FkAction::SetNull => 3,
        }
    }
    fn from_u8(b: u8) -> FkAction {
        match b {
            0 => FkAction::Restrict,
            2 => FkAction::Cascade,
            3 => FkAction::SetNull,
            _ => FkAction::NoAction,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ForeignKey {
    pub name: String,
    pub columns: Vec<usize>,
    pub ref_table: String,
    pub ref_columns: Vec<String>,
    pub on_delete: FkAction,
    pub on_update: FkAction,
}

#[derive(Debug, Clone)]
pub struct Check {
    pub name: String,
    /// SQL の式の文字列
    pub expr: String,
}

#[derive(Debug, Clone)]
pub struct TableMeta {
    pub name: String,
    pub columns: Vec<Column>,
    pub first_page: PageId,
    pub last_page: PageId,
    pub indexes: Vec<IndexMeta>,
    /// AUTO_INCREMENT で最後に使った値
    pub auto_inc: i64,
    pub checks: Vec<Check>,
    pub fks: Vec<ForeignKey>,
    pub comment: String,
    pub fulltext: Vec<FtIndex>,
    /// 履歴のインデックス（主キー → 終わった版）の根。0 = 無い
    pub hist_root: PageId,
    /// HISTORY = OFF：終わった版を残さない（だれも読まなくなったら消す。履歴のインデックスも持たない）
    pub no_history: bool,
    /// 空きのできた本体のページ（行を入れる候補。ファイルには残さない。表のページを捨てたら空にする）
    pub space: Vec<PageId>,
    /// 終わった版を残す期間（秒。0 は無期限。None は既定の期間 kurasql_history_retention に従う）
    pub retention: Option<i64>,
    /// 履歴の置き場（終わった版のページのつながり。本体とは別にして、今の行を読むときに読まない）
    pub hist_first: PageId,
    pub hist_last: PageId,
    /// 履歴の置き場の、空きのできたページ（ファイルには残さない）
    pub hist_space: Vec<PageId>,
}

impl TableMeta {
    pub fn col_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name.eq_ignore_ascii_case(name))
    }

    pub fn index_pos(&self, name: &str) -> Option<usize> {
        self.indexes.iter().position(|i| i.name.eq_ignore_ascii_case(name))
    }

    pub fn primary(&self) -> Option<&IndexMeta> {
        self.indexes.iter().find(|i| i.name == PRIMARY)
    }

    pub fn auto_col(&self) -> Option<usize> {
        self.columns.iter().position(|c| c.auto_increment)
    }

    /// 左端がこの列の並びになっているインデックス
    pub fn index_on(&self, cols: &[usize]) -> Option<&IndexMeta> {
        self.indexes.iter().find(|i| i.columns.len() >= cols.len() && i.columns[..cols.len()] == *cols)
    }

    pub fn col_names(&self, cols: &[usize]) -> Vec<String> {
        cols.iter().map(|&i| self.columns[i].name.clone()).collect()
    }
}

/// ビュー（名前の付いた SELECT）
#[derive(Debug, Clone)]
pub struct ViewMeta {
    pub name: String,
    pub columns: Option<Vec<String>>,
    /// SELECT の文字列
    pub sql: String,
    /// WITH CHECK OPTION
    pub check_option: bool,
}

/// ログインできるユーザー（パスワードはハッシュを 2 回かけた値だけを持つ）
#[derive(Debug, Clone)]
pub struct UserMeta {
    pub name: String,
    /// '%'・'localhost'・'192.168.%' など
    pub host: String,
    /// SHA256(SHA256(パスワード)) の 16 進（caching_sha2_password 用）
    pub sha2: String,
    /// SHA1(SHA1(パスワード)) の 16 進（mysql_native_password 用）
    pub native: String,
    /// パスワードが空
    pub empty: bool,
    /// ロール（ログインできない。CREATE ROLE で作る）
    pub role: bool,
}

/// ロールを与えた記録（ユーザーかロール → ロール）
#[derive(Debug, Clone, PartialEq)]
pub struct RoleEdge {
    pub to_name: String,
    pub to_host: String,
    pub role_name: String,
    pub role_host: String,
    pub admin: bool,
}

/// 権限（GRANT ... ON db.table TO user）
#[derive(Debug, Clone)]
pub struct GrantMeta {
    pub name: String,
    pub host: String,
    /// "*" はすべて
    pub db: String,
    pub table: String,
    pub privs: Vec<String>,
    pub grant_option: bool,
}

/// 履歴のインデックスの新しい形の印
const HIST_KEYS_V2: u32 = 0x4849_5332;

#[derive(Debug, Clone, Default)]
pub struct Catalog {
    pub tables: Vec<TableMeta>,
    pub views: Vec<ViewMeta>,
    pub users: Vec<UserMeta>,
    pub grants: Vec<GrantMeta>,
    /// 前の形式から読んだ：文字のキーの作り方が変わったので、インデックスを作り直す必要がある
    pub needs_reindex: bool,
    /// 前の形式の履歴のインデックス（キーに版の始まった時刻が無い）：開くときに作り直す
    pub old_hist_keys: bool,
    /// 変更の通知を入れるページのつながり
    pub changes: ChangeStore,
    /// シーケンス（CREATE SEQUENCE）
    pub sequences: Vec<SeqMeta>,
    /// ロールを与えた記録
    pub role_edges: Vec<RoleEdge>,
    /// 既定のロール（ユーザー名, ホスト, ロール名, ロールのホスト）
    pub default_roles: Vec<(String, String, String, String)>,
    /// トリガー（同じ表・時・操作のものは、この並びの順に動く）
    pub triggers: Vec<TriggerMeta>,
    /// ストアドプロシージャ・関数
    pub routines: Vec<RoutineMeta>,
}

/// ストアドプロシージャ・関数の定義
#[derive(Debug, Clone, PartialEq)]
pub struct RoutineMeta {
    pub name: String,
    pub function: bool,
    /// かっこの中の引数（書いたまま）
    pub params: String,
    /// 関数の戻り値の型（表示用。プロシージャは空）
    pub returns: String,
    /// 特性（DETERMINISTIC・COMMENT 'x' など。書いたまま）
    pub characteristics: Vec<String>,
    pub comment: String,
    /// 本文（書いたまま）
    pub body: String,
    pub created: i64,
    pub definer: String,
}

impl RoutineMeta {
    /// 読み直すための CREATE 文（DEFINER 無し）
    pub fn create_sql(&self) -> String {
        let kind = if self.function { "FUNCTION" } else { "PROCEDURE" };
        let ret = if self.function { format!(" RETURNS {}", self.returns) } else { String::new() };
        let ch: String = self.characteristics.iter().map(|c| format!("\n    {c}")).collect();
        format!("CREATE {kind} `{}`({}){ret}{ch}\n{}", self.name.replace('`', "``"), self.params, self.body)
    }
}

/// トリガーの定義
#[derive(Debug, Clone, PartialEq)]
pub struct TriggerMeta {
    pub name: String,
    pub table: String,
    /// BEFORE・AFTER
    pub timing: String,
    /// INSERT・UPDATE・DELETE
    pub event: String,
    /// 本文（書いたまま。動かすときにこれを読む）
    pub body: String,
    /// 作った時刻（マイクロ秒）
    pub created: i64,
    /// 作った人（user@host）
    pub definer: String,
}

/// シーケンスの定義。いま出せる番号は sequence.rs が別のファイルに持つ（確定・取り消しと関係なく進む）
#[derive(Debug, Clone, PartialEq)]
pub struct SeqMeta {
    pub name: String,
    /// 番号の置き場での名前（作り直し・RESTART のたびに変わる。同じ名前で作り直しても前の番号を引き継がない）
    pub id: u64,
    /// START WITH（SHOW CREATE SEQUENCE に出す）
    pub start: i64,
    /// この id で最初に出す番号（RESTART WITH のとき start と違う）
    pub origin: i64,
    pub increment: i64,
    pub min: i64,
    pub max: i64,
    /// まとめて確保する数（1 = NOCACHE）
    pub cache: i64,
    pub cycle: bool,
}

/// 変更の通知の置き場（行と同じページの形。確定と同じ WAL で書く）
#[derive(Debug, Clone, Copy, Default)]
pub struct ChangeStore {
    pub first_page: PageId,
    pub last_page: PageId,
    /// 入っている通知の数
    pub count: u32,
    /// 最後の通知の番号
    pub seq: u64,
}

impl Catalog {
    pub fn find(&self, name: &str) -> Option<usize> {
        self.tables.iter().position(|t| t.name.eq_ignore_ascii_case(name))
    }

    pub fn find_sequence(&self, name: &str) -> Option<usize> {
        self.sequences.iter().position(|q| q.name.eq_ignore_ascii_case(name))
    }

    pub fn find_view(&self, name: &str) -> Option<usize> {
        self.views.iter().position(|v| v.name.eq_ignore_ascii_case(name))
    }

    pub fn load(pager: &mut Pager) -> Result<Catalog> {
        let mut bytes = Vec::new();
        let mut pid = pager.catalog_page();
        while pid != 0 {
            let b = pager.page(pid)?;
            let len = get_u32(b, 4) as usize;
            if len > CAP {
                return Err(DbError::Corrupt("カタログページの長さが不正です".into()));
            }
            bytes.extend_from_slice(&b[8..8 + len]);
            pid = get_u32(b, 0);
        }
        if bytes.is_empty() {
            return Ok(Catalog::default());
        }
        Self::decode(&bytes)
    }

    pub fn save(&self, pager: &mut Pager) -> Result<()> {
        let bytes = self.encode();
        let mut pid = pager.catalog_page();
        let mut prev: PageId = 0;
        for chunk in bytes.chunks(CAP) {
            // 前回のページがあれば使い回す
            let cur = if pid != 0 {
                let c = pid;
                pid = get_u32(pager.page(c)?, 0);
                c
            } else {
                pager.allocate()?
            };
            if prev == 0 {
                if pager.catalog_page() != cur {
                    pager.set_catalog_page(cur);
                }
            } else {
                put_u32(pager.page_mut(prev)?, 0, cur);
            }
            let b = pager.page_mut(cur)?;
            put_u32(b, 0, 0);
            put_u32(b, 4, chunk.len() as u32);
            b[8..8 + chunk.len()].copy_from_slice(chunk);
            prev = cur;
        }
        // 余ったページは空きに戻す
        while pid != 0 {
            let next = get_u32(pager.page(pid)?, 0);
            pager.free(pid)?;
            pid = next;
        }
        Ok(())
    }

    /// 新しいページ（空きページの小さい番号から）に書き直して、前のページを空きに戻す。
    /// OPTIMIZE・VACUUM で、ファイルの終わりに取ったカタログのページがあると切り詰められないので、前の方へ移す
    pub fn save_fresh(&self, pager: &mut Pager) -> Result<()> {
        let mut old = Vec::new();
        let mut pid = pager.catalog_page();
        while pid != 0 {
            old.push(pid);
            pid = get_u32(pager.page(pid)?, 0);
        }
        pager.set_catalog_page(0);
        self.save(pager)?;
        for p in old {
            pager.free(p)?;
        }
        Ok(())
    }

    fn encode(&self) -> Vec<u8> {
        let mut w = Writer(Vec::new());
        w.str(VERSION);
        w.u32(self.tables.len() as u32);
        for t in &self.tables {
            w.str(&t.name);
            w.u32(t.first_page);
            w.u32(t.last_page);
            w.i64(t.auto_inc);
            w.str(&t.comment);
            w.u32(t.columns.len() as u32);
            for c in &t.columns {
                w.str(&c.name);
                w.u8(c.ty.to_u8());
                w.u8((c.primary_key as u8) | ((c.not_null as u8) << 1) | ((c.auto_increment as u8) << 2) | ((c.stored as u8) << 3));
                w.opt(&c.default);
                w.opt(&c.on_update);
                w.str(&c.comment);
                w.opt(&c.generated);
                let i = &c.info;
                w.str(&i.display);
                w.u32(i.len.unwrap_or(u32::MAX));
                for b in [i.prec, i.scale, i.fsp, i.int_bits, i.unsigned as u8] {
                    w.u8(b);
                }
                w.u32(i.enums.len() as u32);
                for e in &i.enums {
                    w.str(e);
                }
            }
            w.u32(t.indexes.len() as u32);
            for ix in &t.indexes {
                w.str(&ix.name);
                w.usizes(&ix.columns);
                w.u8(ix.unique as u8);
                w.u32(ix.root);
            }
            w.u32(t.checks.len() as u32);
            for c in &t.checks {
                w.str(&c.name);
                w.str(&c.expr);
            }
            w.u32(t.fks.len() as u32);
            for f in &t.fks {
                w.str(&f.name);
                w.usizes(&f.columns);
                w.str(&f.ref_table);
                w.u32(f.ref_columns.len() as u32);
                for c in &f.ref_columns {
                    w.str(c);
                }
                w.u8(f.on_delete.to_u8());
                w.u8(f.on_update.to_u8());
            }
            w.u32(t.fulltext.len() as u32);
            for f in &t.fulltext {
                w.str(&f.name);
                w.usizes(&f.columns);
                w.u32(f.root);
                w.i64(f.docs);
            }
            w.u32(t.hist_root);
        }
        w.u32(self.views.len() as u32);
        for v in &self.views {
            w.str(&v.name);
            w.opt(&v.columns.as_ref().map(|c| c.join("\u{1}")));
            w.str(&v.sql);
            w.u8(v.check_option as u8);
        }
        w.u32(self.users.len() as u32);
        for u in &self.users {
            w.str(&u.name);
            w.str(&u.host);
            w.str(&u.sha2);
            w.str(&u.native);
            w.u8(u.empty as u8);
        }
        w.u32(self.grants.len() as u32);
        for g in &self.grants {
            w.str(&g.name);
            w.str(&g.host);
            w.str(&g.db);
            w.str(&g.table);
            w.str(&g.privs.join(","));
            w.u8(g.grant_option as u8);
        }
        w.u32(self.changes.first_page);
        w.u32(self.changes.last_page);
        w.u32(self.changes.count);
        w.i64(self.changes.seq as i64);
        w.u32(self.sequences.len() as u32);
        for q in &self.sequences {
            w.str(&q.name);
            w.i64(q.id as i64);
            for n in [q.start, q.origin, q.increment, q.min, q.max, q.cache] {
                w.i64(n);
            }
            w.u8(q.cycle as u8);
        }
        // 履歴を残さない表（後ろに足した。前の版の KuraSQL は読み飛ばす）
        let nh: Vec<&TableMeta> = self.tables.iter().filter(|t| t.no_history).collect();
        w.u32(nh.len() as u32);
        for t in nh {
            w.str(&t.name);
        }
        // ロール・ロールを与えた記録・既定のロール（後ろに足した。前の版の KuraSQL は読み飛ばす）
        let roles: Vec<&UserMeta> = self.users.iter().filter(|u| u.role).collect();
        w.u32(roles.len() as u32);
        for u in roles {
            w.str(&u.name);
            w.str(&u.host);
        }
        w.u32(self.role_edges.len() as u32);
        for e in &self.role_edges {
            for s in [&e.to_name, &e.to_host, &e.role_name, &e.role_host] {
                w.str(s);
            }
            w.u8(e.admin as u8);
        }
        w.u32(self.default_roles.len() as u32);
        for (a, b, c, d) in &self.default_roles {
            for s in [a, b, c, d] {
                w.str(s);
            }
        }
        // トリガー（後ろに足した。前の版の KuraSQL は読み飛ばす）
        w.u32(self.triggers.len() as u32);
        for t in &self.triggers {
            for s in [&t.name, &t.table, &t.timing, &t.event, &t.body] {
                w.str(s);
            }
            w.i64(t.created);
            w.str(&t.definer);
        }
        // ストアドプロシージャ・関数（後ろに足した）
        w.u32(self.routines.len() as u32);
        for r in &self.routines {
            w.str(&r.name);
            w.u8(r.function as u8);
            for s in [&r.params, &r.returns, &r.characteristics.join("\u{1}"), &r.comment, &r.body] {
                w.str(s);
            }
            w.i64(r.created);
            w.str(&r.definer);
        }
        // インデックスの前の部分の長さと DESC（後ろに足した。前の版の KuraSQL は読み飛ばす）
        let marked: Vec<(&TableMeta, &IndexMeta)> = self
            .tables
            .iter()
            .flat_map(|t| t.indexes.iter().map(move |ix| (t, ix)))
            .filter(|(_, ix)| ix.prefix.iter().any(|p| *p > 0) || ix.desc.iter().any(|d| *d))
            .collect();
        w.u32(marked.len() as u32);
        for (t, ix) in marked {
            w.str(&t.name);
            w.str(&ix.name);
            w.u32(ix.columns.len() as u32);
            for k in 0..ix.columns.len() {
                w.u32(ix.prefix_of(k));
                w.u8(ix.desc_of(k) as u8);
            }
        }
        // 履歴のインデックスのキーが「主キー + 時刻 + 位置」の形である印（後ろに足した）
        w.u32(HIST_KEYS_V2);
        // 表ごとの履歴を残す期間（後ろに足した）
        let rt: Vec<(&String, i64)> = self.tables.iter().filter_map(|t| t.retention.map(|r| (&t.name, r))).collect();
        w.u32(rt.len() as u32);
        for (n, r) in rt {
            w.str(n);
            w.i64(r);
        }
        // 表ごとの履歴の置き場（後ろに足した）
        let hs: Vec<&TableMeta> = self.tables.iter().filter(|t| t.hist_first != 0).collect();
        w.u32(hs.len() as u32);
        for t in hs {
            w.str(&t.name);
            w.u32(t.hist_first);
            w.u32(t.hist_last);
        }
        w.0
    }

    fn decode(bytes: &[u8]) -> Result<Catalog> {
        let mut r = Reader { b: bytes, p: 0 };
        let v = r.str()?;
        let v6 = v == VERSION_V6;
        let v7 = v == VERSION_V7;
        let v8 = v == VERSION_V8;
        let v9 = v == VERSION_V9;
        let v10 = v == VERSION_V10;
        let v11 = v == VERSION_V11;
        let v12 = v == VERSION_V12;
        if v != VERSION && !v12 && !v11 && !v6 && !v7 && !v8 && !v9 && !v10 {
            return Err(DbError::Corrupt("古い形式の KuraSQL ファイルです（作り直してください）".into()));
        }
        let nt = r.u32()?;
        let mut tables = Vec::new();
        for _ in 0..nt {
            let name = r.str()?;
            let first_page = r.u32()?;
            let last_page = r.u32()?;
            let auto_inc = r.i64()?;
            let comment = r.str()?;
            let nc = r.u32()?;
            let mut columns = Vec::new();
            for _ in 0..nc {
                let cname = r.str()?;
                let ty = DataType::from_u8(r.u8()?).ok_or_else(|| DbError::Corrupt("列の型が不明です".into()))?;
                let flags = r.u8()?;
                let default = r.opt()?;
                let on_update = r.opt()?;
                let ccomment = r.str()?;
                let generated = if v6 { None } else { r.opt()? };
                let display = r.str()?;
                let len = r.u32()?;
                let (prec, scale, fsp, int_bits, unsigned) = (r.u8()?, r.u8()?, r.u8()?, r.u8()?, r.u8()? != 0);
                let ne = r.u32()?;
                let mut enums = Vec::new();
                for _ in 0..ne {
                    enums.push(r.str()?);
                }
                columns.push(Column {
                    name: cname,
                    ty,
                    primary_key: flags & 1 != 0,
                    not_null: flags & 2 != 0,
                    auto_increment: flags & 4 != 0,
                    info: TypeInfo {
                        len: (len != u32::MAX).then_some(len),
                        prec,
                        scale,
                        fsp,
                        int_bits,
                        unsigned,
                        enums,
                        display,
                    },
                    default,
                    on_update,
                    comment: ccomment,
                    generated,
                    stored: flags & 8 != 0,
                });
            }
            let ncols = columns.len();
            let check_cols = |v: Vec<usize>| -> Result<Vec<usize>> {
                if v.iter().all(|&c| c < ncols) {
                    Ok(v)
                } else {
                    Err(DbError::Corrupt("列の番号が不正です".into()))
                }
            };
            let ni = r.u32()?;
            let mut indexes = Vec::new();
            for _ in 0..ni {
                let iname = r.str()?;
                let cols = check_cols(r.usizes()?)?;
                let unique = r.u8()? != 0;
                let root = r.u32()?;
                indexes.push(IndexMeta {
                    name: iname,
                    columns: cols,
                    unique,
                    root,
                    ..Default::default()
                });
            }
            let nch = r.u32()?;
            let mut checks = Vec::new();
            for _ in 0..nch {
                let cname = r.str()?;
                let expr = r.str()?;
                checks.push(Check { name: cname, expr });
            }
            let nf = r.u32()?;
            let mut fks = Vec::new();
            for _ in 0..nf {
                let fname = r.str()?;
                let cols = check_cols(r.usizes()?)?;
                let ref_table = r.str()?;
                let nr = r.u32()?;
                let mut ref_columns = Vec::new();
                for _ in 0..nr {
                    ref_columns.push(r.str()?);
                }
                let on_delete = FkAction::from_u8(r.u8()?);
                let on_update = FkAction::from_u8(r.u8()?);
                fks.push(ForeignKey {
                    name: fname,
                    columns: cols,
                    ref_table,
                    ref_columns,
                    on_delete,
                    on_update,
                });
            }
            let mut fulltext = Vec::new();
            if !v6 && !v7 {
                for _ in 0..r.u32()? {
                    let name = r.str()?;
                    let columns = check_cols(r.usizes()?)?;
                    let root = r.u32()?;
                    let docs = r.i64()?;
                    fulltext.push(FtIndex { name, columns, root, docs });
                }
            }
            let hist_root = if !v6 && !v7 && !v8 { r.u32()? } else { 0 };
            // 前の版で保存した型名（bool・integer・int(11)）を MySQL の正式な形に
            for c in &mut columns {
                c.info.normalize_display(c.ty);
            }
            tables.push(TableMeta {
                name,
                columns,
                first_page,
                last_page,
                indexes,
                auto_inc,
                checks,
                fks,
                comment,
                fulltext,
                hist_root,
                no_history: false,
                space: Vec::new(),
                retention: None,
                hist_first: 0,
                hist_last: 0,
                hist_space: Vec::new(),
            });
        }
        let nv = r.u32()?;
        let mut views = Vec::new();
        for _ in 0..nv {
            let name = r.str()?;
            let columns = r.opt()?.map(|c| c.split('\u{1}').map(|x| x.to_string()).collect());
            let sql = r.str()?;
            let check_option = if v6 { false } else { r.u8()? != 0 };
            views.push(ViewMeta { name, columns, sql, check_option });
        }
        let nu = r.u32()?;
        let mut users = Vec::new();
        for _ in 0..nu {
            let name = r.str()?;
            let host = r.str()?;
            let sha2 = r.str()?;
            let native = r.str()?;
            let empty = r.u8()? != 0;
            users.push(UserMeta { name, host, sha2, native, empty, role: false });
        }
        let ng = r.u32()?;
        let mut grants = Vec::new();
        for _ in 0..ng {
            let name = r.str()?;
            let host = r.str()?;
            let db = r.str()?;
            let table = r.str()?;
            let privs: Vec<String> = r.str()?.split(',').filter(|x| !x.is_empty()).map(|x| x.to_string()).collect();
            let grant_option = r.u8()? != 0;
            grants.push(GrantMeta { name, host, db, table, privs, grant_option });
        }
        let changes = if v == VERSION || v12 || v11 {
            ChangeStore { first_page: r.u32()?, last_page: r.u32()?, count: r.u32()?, seq: r.i64()? as u64 }
        } else {
            ChangeStore::default()
        };
        // v10 までは かな の区別が違うので作り直す（v10 は同じなので要らない）
        let mut sequences = Vec::new();
        if v == VERSION || v12 {
            for _ in 0..r.u32()? {
                let name = r.str()?;
                let id = r.i64()? as u64;
                let mut n = [0i64; 6];
                for x in &mut n {
                    *x = r.i64()?;
                }
                let cycle = r.u8()? != 0;
                sequences.push(SeqMeta { name, id, start: n[0], origin: n[1], increment: n[2], min: n[3], max: n[4], cache: n[5], cycle });
            }
        }
        // 履歴を残さない表（無ければ読まない：前の版の KuraSQL が書いたファイル）
        if (v == VERSION || v12) && r.p < r.b.len() {
            for _ in 0..r.u32()? {
                let name = r.str()?;
                if let Some(t) = tables.iter_mut().find(|t| t.name == name) {
                    t.no_history = true;
                }
            }
        }
        // ロール（無ければ読まない）
        let mut role_edges = Vec::new();
        let mut default_roles = Vec::new();
        if (v == VERSION || v12) && r.p < r.b.len() {
            for _ in 0..r.u32()? {
                let (name, host) = (r.str()?, r.str()?);
                if let Some(u) = users.iter_mut().find(|u| u.name == name && u.host == host) {
                    u.role = true;
                }
            }
            for _ in 0..r.u32()? {
                let (to_name, to_host, role_name, role_host) = (r.str()?, r.str()?, r.str()?, r.str()?);
                let admin = r.u8()? != 0;
                role_edges.push(RoleEdge { to_name, to_host, role_name, role_host, admin });
            }
            for _ in 0..r.u32()? {
                default_roles.push((r.str()?, r.str()?, r.str()?, r.str()?));
            }
        }
        // トリガー（無ければ読まない）
        let mut triggers = Vec::new();
        if (v == VERSION || v12) && r.p < r.b.len() {
            for _ in 0..r.u32()? {
                let (name, table, timing, event, body) = (r.str()?, r.str()?, r.str()?, r.str()?, r.str()?);
                let created = r.i64()?;
                let definer = r.str()?;
                triggers.push(TriggerMeta { name, table, timing, event, body, created, definer });
            }
        }
        // ストアドプロシージャ・関数（無ければ読まない）
        let mut routines = Vec::new();
        if (v == VERSION || v12) && r.p < r.b.len() {
            for _ in 0..r.u32()? {
                let name = r.str()?;
                let function = r.u8()? != 0;
                let (params, returns, ch, comment, body) = (r.str()?, r.str()?, r.str()?, r.str()?, r.str()?);
                let created = r.i64()?;
                let definer = r.str()?;
                let characteristics = if ch.is_empty() { Vec::new() } else { ch.split('\u{1}').map(String::from).collect() };
                routines.push(RoutineMeta { name, function, params, returns, characteristics, comment, body, created, definer });
            }
        }
        if (v == VERSION || v12) && r.p < r.b.len() {
            for _ in 0..r.u32()? {
                let (tn, iname) = (r.str()?, r.str()?);
                let n = r.u32()? as usize;
                let mut prefix = Vec::with_capacity(n);
                let mut desc = Vec::with_capacity(n);
                for _ in 0..n {
                    prefix.push(r.u32()?);
                    desc.push(r.u8()? != 0);
                }
                if let Some(ix) = tables.iter_mut().find(|t| t.name == tn).and_then(|t| t.indexes.iter_mut().find(|ix| ix.name == iname)) {
                    ix.prefix = prefix;
                    ix.desc = desc;
                }
            }
        }
        let hist_v2 = r.p + 4 <= r.b.len() && r.u32()? == HIST_KEYS_V2;
        if hist_v2 && r.p < r.b.len() {
            for _ in 0..r.u32()? {
                let (n, v) = (r.str()?, r.i64()?);
                if let Some(t) = tables.iter_mut().find(|t| t.name == n) {
                    t.retention = Some(v);
                }
            }
            if r.p < r.b.len() {
                for _ in 0..r.u32()? {
                    let (n, f, l) = (r.str()?, r.u32()?, r.u32()?);
                    if let Some(t) = tables.iter_mut().find(|t| t.name == n) {
                        t.hist_first = f;
                        t.hist_last = l;
                    }
                }
            }
        }
        let old_hist_keys = !hist_v2 && tables.iter().any(|t| t.hist_root != 0);
        Ok(Catalog { tables, views, users, grants, needs_reindex: v != VERSION, old_hist_keys, changes, sequences, role_edges, default_roles, triggers, routines })
    }
}

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, b: u8) {
        self.0.push(b);
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn i64(&mut self, v: i64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn str(&mut self, s: &str) {
        self.u32(s.len() as u32);
        self.0.extend_from_slice(s.as_bytes());
    }
    fn opt(&mut self, s: &Option<String>) {
        match s {
            Some(x) => {
                self.u8(1);
                self.str(x);
            }
            None => self.u8(0),
        }
    }
    fn usizes(&mut self, v: &[usize]) {
        self.u32(v.len() as u32);
        for &x in v {
            self.u32(x as u32);
        }
    }
}

struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl Reader<'_> {
    fn take(&mut self, n: usize) -> Result<&[u8]> {
        let s = self
            .b
            .get(self.p..self.p + n)
            .ok_or_else(|| DbError::Corrupt("カタログが途中で切れています".into()))?;
        self.p += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }
    fn u32(&mut self) -> Result<u32> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn i64(&mut self) -> Result<i64> {
        Ok(i64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn str(&mut self) -> Result<String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec()).map_err(|_| DbError::Corrupt("カタログの文字が不正です".into()))
    }
    fn opt(&mut self) -> Result<Option<String>> {
        Ok(if self.u8()? == 1 { Some(self.str()?) } else { None })
    }
    fn usizes(&mut self) -> Result<Vec<usize>> {
        let n = self.u32()?;
        (0..n).map(|_| Ok(self.u32()? as usize)).collect()
    }
}
