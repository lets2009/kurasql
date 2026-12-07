//! 普段の言葉での問い合わせ（日本語のお願いを SQL に直す。今は読み取りだけ）。
//!
//! 例：「商品から値段が100円以下のものを抽出してほしい、先頭10件だけ出して」
//!   → SELECT * FROM `商品` WHERE `価格` <= 100 LIMIT 10
//!
//! 読み方（規則で読む。AI は使わない）：
//!   1. 文の中から実在する表の名前を探す（無ければ、出てくる列の名前から表を決める）
//!   2. その表の列名・別名（列のコメントの「別名：値段、金額」）・数・「」で囲んだ値・決まった言い回しを、
//!      長いものから順に当てて語に切る（かな・全角半角・大文字小文字の違いは無視）
//!   3. 「列 が 値 以下」→ 条件、「列 の 高い順」→ 並べ方、「先頭 10 件」→ 件数、「件数・合計・平均」→ 集計、
//!      「列 ごと」→ まとめ、のように当てはめる
//!   4. 名前の分からない値（りんご など）は、表の文字の列を実際に探して、入っている列を見つける
//!
//! 読めない語が残ったら、当て推量せずに知らせる。
use crate::ast::Statement;
use crate::error::{exec_err, DbError, Result};
use crate::value::{fold, fold_with_map, DataType, Value};
use crate::{Database, Output};

/// SQL ではなく普段の言葉の文か（日本語で始まる）
pub fn is_natural(text: &str) -> bool {
    let t = text.trim_start();
    match t.chars().next() {
        // 数字で始まっても、日本語があれば普段の言葉（「1万円以下の商品」など）
        Some(c) if c.is_ascii_digit() => !t.is_ascii(),
        Some(c) => !c.is_ascii() && c != '　',
        None => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Ph {
    Cmp(&'static str),
    Order(bool),
    /// 一番高い など（降順か）
    Sup(bool),
    /// 新しい順・古い順（日付の列で並べる。降順か）
    OrderDate(bool),
    /// 最新・一番古い（日付の列。降順か）
    SupDate(bool),
    /// N 番目（並べ方：None・Some((降順か, 日付か))）
    Nth(Option<(bool, bool)>),
    /// 種類（DISTINCT）
    Distinct,
    LimitPre,
    LimitUnit,
    ValUnit,
    Agg(&'static str),
    Group,
    Contains,
    Starts,
    Ends,
    Null(bool),
    Date(&'static str),
    Kara,
    Made,
    Or,
    /// が・は・の・を など
    Particle(&'static str),
    Filler,
    Sql,
    /// 書き換え（DELETE・UPDATE・INSERT）
    Write(&'static str),
}

#[derive(Debug, Clone, PartialEq)]
enum Tok {
    Table(String),
    Col(String),
    Num(String),
    Str(String),
    Word(String),
    P(Ph),
}

/// 言い回しの表（書いた形のまま。比べるときは fold する）
const PHRASES: &[(&str, Ph)] = &[
    ("以下", Ph::Cmp("<=")),
    ("以上", Ph::Cmp(">=")),
    ("未満", Ph::Cmp("<")),
    ("より小さい", Ph::Cmp("<")),
    ("より少ない", Ph::Cmp("<")),
    ("より安い", Ph::Cmp("<")),
    ("より低い", Ph::Cmp("<")),
    ("より短い", Ph::Cmp("<")),
    ("より前", Ph::Cmp("<")),
    ("以前", Ph::Cmp("<=")),
    ("を超える", Ph::Cmp(">")),
    ("を超えた", Ph::Cmp(">")),
    ("超え", Ph::Cmp(">")),
    ("より大きい", Ph::Cmp(">")),
    ("より多い", Ph::Cmp(">")),
    ("より高い", Ph::Cmp(">")),
    ("より長い", Ph::Cmp(">")),
    ("より後", Ph::Cmp(">")),
    ("より上", Ph::Cmp(">")),
    ("以降", Ph::Cmp(">=")),
    ("と同じ", Ph::Cmp("=")),
    ("に等しい", Ph::Cmp("=")),
    ("である", Ph::Cmp("=")),
    ("以外", Ph::Cmp("<>")),
    ("を除いて", Ph::Cmp("<>")),
    ("を除く", Ph::Cmp("<>")),
    ("番目に高い", Ph::Nth(Some((true, false)))),
    ("番目に大きい", Ph::Nth(Some((true, false)))),
    ("番目に多い", Ph::Nth(Some((true, false)))),
    ("番目に安い", Ph::Nth(Some((false, false)))),
    ("番目に低い", Ph::Nth(Some((false, false)))),
    ("番目に小さい", Ph::Nth(Some((false, false)))),
    ("番目に少ない", Ph::Nth(Some((false, false)))),
    ("番目に新しい", Ph::Nth(Some((true, true)))),
    ("番目に古い", Ph::Nth(Some((false, true)))),
    ("番目", Ph::Nth(None)),
    ("上から", Ph::Filler),
    ("何種類", Ph::Agg("COUNTD")),
    ("種類", Ph::Distinct),
    ("でない", Ph::Cmp("<>")),
    ("じゃない", Ph::Cmp("<>")),
    ("ではない", Ph::Cmp("<>")),
    ("高い順", Ph::Order(true)),
    ("大きい順", Ph::Order(true)),
    ("多い順", Ph::Order(true)),
    ("新しい順", Ph::OrderDate(true)),
    ("長い順", Ph::Order(true)),
    ("降順", Ph::Order(true)),
    ("安い順", Ph::Order(false)),
    ("低い順", Ph::Order(false)),
    ("小さい順", Ph::Order(false)),
    ("少ない順", Ph::Order(false)),
    ("古い順", Ph::OrderDate(false)),
    ("短い順", Ph::Order(false)),
    ("昇順", Ph::Order(false)),
    ("順", Ph::Order(false)),
    ("一番高い", Ph::Sup(true)),
    ("最も高い", Ph::Sup(true)),
    ("一番大きい", Ph::Sup(true)),
    ("一番多い", Ph::Sup(true)),
    ("一番新しい", Ph::SupDate(true)),
    ("最新", Ph::SupDate(true)),
    ("一番古い", Ph::SupDate(false)),
    ("最古", Ph::SupDate(false)),
    ("一番安い", Ph::Sup(false)),
    ("最も安い", Ph::Sup(false)),
    ("一番小さい", Ph::Sup(false)),
    ("一番少ない", Ph::Sup(false)),
    ("先頭", Ph::LimitPre),
    ("上位", Ph::LimitPre),
    ("最初の", Ph::LimitPre),
    ("トップ", Ph::LimitPre),
    ("件", Ph::LimitUnit),
    ("個", Ph::LimitUnit),
    ("つ", Ph::LimitUnit),
    ("行", Ph::LimitUnit),
    ("位", Ph::LimitUnit),
    ("円", Ph::ValUnit),
    ("ドル", Ph::ValUnit),
    ("%", Ph::ValUnit),
    ("％", Ph::ValUnit),
    ("歳", Ph::ValUnit),
    ("才", Ph::ValUnit),
    ("人", Ph::ValUnit),
    ("回", Ph::ValUnit),
    ("点", Ph::ValUnit),
    ("kg", Ph::ValUnit),
    ("件数", Ph::Agg("COUNT")),
    ("何件", Ph::Agg("COUNT")),
    ("何個", Ph::Agg("COUNT")),
    ("何人", Ph::Agg("COUNT")),
    ("いくつ", Ph::Agg("COUNT")),
    ("総数", Ph::Agg("COUNT")),
    ("数", Ph::Agg("COUNT")),
    ("合計", Ph::Agg("SUM")),
    ("総額", Ph::Agg("SUM")),
    ("総計", Ph::Agg("SUM")),
    ("平均", Ph::Agg("AVG")),
    ("最大", Ph::Agg("MAX")),
    ("最高", Ph::Agg("MAX")),
    ("最小", Ph::Agg("MIN")),
    ("最低", Ph::Agg("MIN")),
    ("ごと", Ph::Group),
    ("毎", Ph::Group),
    ("別", Ph::Group),
    ("を含む", Ph::Contains),
    ("を含んだ", Ph::Contains),
    ("が含まれる", Ph::Contains),
    ("が入っている", Ph::Contains),
    ("が入った", Ph::Contains),
    ("で始まる", Ph::Starts),
    ("から始まる", Ph::Starts),
    ("で終わる", Ph::Ends),
    ("が空でない", Ph::Null(false)),
    ("が空", Ph::Null(true)),
    ("が未入力", Ph::Null(true)),
    ("今日", Ph::Date("今日")),
    ("本日", Ph::Date("今日")),
    ("昨日", Ph::Date("昨日")),
    ("今週", Ph::Date("今週")),
    ("先週", Ph::Date("先週")),
    ("今月", Ph::Date("今月")),
    ("先月", Ph::Date("先月")),
    ("今年", Ph::Date("今年")),
    ("去年", Ph::Date("去年")),
    ("昨年", Ph::Date("去年")),
    ("から", Ph::Kara),
    ("まで", Ph::Made),
    ("または", Ph::Or),
    ("もしくは", Ph::Or),
    ("か", Ph::Particle("か")),
    ("が", Ph::Particle("が")),
    ("は", Ph::Particle("は")),
    ("を", Ph::Particle("を")),
    ("の", Ph::Particle("の")),
    ("に", Ph::Particle("に")),
    ("で", Ph::Particle("で")),
    ("と", Ph::Particle("と")),
    ("や", Ph::Particle("と")),
    ("、", Ph::Particle("と")),
    (",", Ph::Particle("と")),
    ("かつ", Ph::Particle("かつ")),
    ("って", Ph::Particle("は")),
    ("という", Ph::Particle("の")),
    ("っていう", Ph::Particle("の")),
    ("sqlにして", Ph::Sql),
    ("sqlで", Ph::Sql),
    ("sqlだと", Ph::Sql),
    ("削除", Ph::Write("DELETE")),
    ("消して", Ph::Write("DELETE")),
    ("消す", Ph::Write("DELETE")),
    ("追加", Ph::Write("INSERT")),
    ("登録", Ph::Write("INSERT")),
    ("入れて", Ph::Write("INSERT")),
    ("変更", Ph::Write("UPDATE")),
    ("更新", Ph::Write("UPDATE")),
    ("変えて", Ph::Write("UPDATE")),
    ("直して", Ph::Write("UPDATE")),
    ("抽出してほしい", Ph::Filler),
    ("抽出して", Ph::Filler),
    ("抽出", Ph::Filler),
    ("してほしい", Ph::Filler),
    ("してください", Ph::Filler),
    ("ください", Ph::Filler),
    ("下さい", Ph::Filler),
    ("見せて", Ph::Filler),
    ("出して", Ph::Filler),
    ("出す", Ph::Filler),
    ("表示して", Ph::Filler),
    ("表示", Ph::Filler),
    ("教えて", Ph::Filler),
    ("知りたい", Ph::Filler),
    ("調べて", Ph::Filler),
    ("探して", Ph::Filler),
    ("一覧", Ph::Filler),
    ("全部で", Ph::Filler),
    ("全部", Ph::Filler),
    ("全て", Ph::Filler),
    ("すべて", Ph::Filler),
    ("もの", Ph::Filler),
    ("データ", Ph::Filler),
    ("だけ", Ph::Filler),
    ("ほしい", Ph::Filler),
    ("欲しい", Ph::Filler),
    ("して", Ph::Filler),
    ("です", Ph::Filler),
    ("ですか", Ph::Filler),
    ("ある", Ph::Filler),
    ("あります", Ph::Filler),
    ("いる", Ph::Filler),
    ("みて", Ph::Filler),
    ("みたい", Ph::Filler),
    ("ね", Ph::Filler),
    ("よ", Ph::Filler),
    ("？", Ph::Filler),
    ("?", Ph::Filler),
    ("。", Ph::Filler),
    ("！", Ph::Filler),
    ("!", Ph::Filler),
    (" ", Ph::Filler),
];

/// 単語の区切りになる 1 文字（名前の分からない値は、ここまでを 1 語とする）
fn is_break(c: char) -> bool {
    matches!(c, 'が' | 'は' | 'を' | 'の' | 'に' | 'で' | 'と' | 'や' | 'も' | '、' | '。' | ',' | ' ' | '？' | '?' | '！' | '!' | '「' | '」' | '『' | '』')
}

/// 名前を ` で囲む。表をつなぐときの列は「表\u{1}列」の形で持ち、`表`.`列` にする
fn quote_ident(n: &str) -> String {
    match n.split_once('\u{1}') {
        Some((t, c)) => format!("`{}`.`{}`", t.replace('`', "``"), c.replace('`', "``")),
        None => format!("`{}`", n.replace('`', "``")),
    }
}

/// 列の見出し用の名前（表\u{1}列 なら列だけ）
fn bare(n: &str) -> &str {
    n.split_once('\u{1}').map(|(_, c)| c).unwrap_or(n)
}

/// 「山田さん」→「山田」（敬称を外す）
fn strip_honorific(w: &str) -> Option<&str> {
    ["さん", "様", "さま", "くん", "君", "ちゃん", "氏", "殿"].iter().find_map(|h| w.strip_suffix(h)).filter(|x| !x.is_empty())
}

fn quote_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''").replace('\\', "\\\\"))
}

/// 1 万・1,000・１２ などを数にする
fn parse_num(s: &str) -> Option<String> {
    let t: String = s.chars().filter(|c| *c != ',').collect();
    let (num, mul) = if let Some(x) = t.strip_suffix('万') {
        (x.to_string(), 10_000f64)
    } else if let Some(x) = t.strip_suffix('千') {
        (x.to_string(), 1_000f64)
    } else {
        (t.clone(), 1f64)
    };
    let v: f64 = num.parse().ok()?;
    let r = v * mul;
    Some(if r.fract() == 0.0 && r.abs() < 9e15 { format!("{}", r as i64) } else { format!("{r}") })
}

struct Dict {
    /// (fold した名前, 何か)
    names: Vec<(Vec<char>, Tok)>,
}

impl Dict {
    fn longest(&self, s: &[char], i: usize) -> Option<(usize, Tok)> {
        let mut best: Option<(usize, Tok)> = None;
        for (n, t) in &self.names {
            if !n.is_empty() && s.len() >= i + n.len() && s[i..i + n.len()] == n[..] && best.as_ref().is_none_or(|(l, _)| n.len() > *l) {
                best = Some((n.len(), t.clone()));
            }
        }
        best
    }
}

/// 「入荷した」「登録された」のような言い方が、列の名前の頭（2 文字以上）と同じならその列
fn column_by_stem(t: &crate::catalog::TableMeta, w: &str) -> Option<String> {
    let f = fold(w);
    let stem = ["された", "されている", "している", "した", "する", "の"].iter().find_map(|s| f.strip_suffix(&fold(s)))?;
    if stem.chars().count() < 2 {
        return None;
    }
    let hits: Vec<&crate::catalog::Column> = t.columns.iter().filter(|c| fold(&c.name).starts_with(stem)).collect();
    (hits.len() == 1).then(|| hits[0].name.clone())
}

/// 列のコメントの「別名：値段、金額」から別名を取り出す
fn aliases(comment: &str) -> Vec<String> {
    let Some(i) = comment.find("別名") else { return Vec::new() };
    let rest = comment[i + "別名".len()..].trim_start_matches([':', '：', ' ']);
    rest.split(['、', ',', '，', ' ', '/', '・'])
        .map(|w| w.trim().to_string())
        .take_while(|w| !w.is_empty() && !w.contains(['。', '\n']))
        .collect()
}

struct Query {
    table: String,
    select: Vec<String>,
    conds: Vec<String>,
    or_next: bool,
    group: Vec<String>,
    order: Vec<String>,
    limit: Option<String>,
    offset: Option<i64>,
    distinct: bool,
}

impl Database {
    /// 普段の言葉の文を SQL にする（実行はしない）
    pub fn natural_to_sql(&mut self, text: &str) -> Result<String> {
        match self.natural_to_sql_with(text, None) {
            // 分からない値があれば、外部キーの先の表もつないで探してみる（「山田さんの注文」）
            Err(e) if e.to_string().contains("分かりませんでした") => {
                let parents: Vec<usize> = self.natural_main_table(text).map(|ti| {
                    self.catalog.tables[ti].fks.iter().filter_map(|f| self.catalog.find(&f.ref_table)).collect()
                }).unwrap_or_default();
                for p in parents {
                    if let Ok(sql) = self.natural_to_sql_with(text, Some(p)) {
                        return Ok(sql);
                    }
                }
                Err(e)
            }
            r => r,
        }
    }

    /// 文に出てくる表が 1 つなら、その番号
    fn natural_main_table(&self, text: &str) -> Option<usize> {
        let fs = fold(text);
        let hits: Vec<usize> = (0..self.catalog.tables.len())
            .filter(|&i| {
                let t = &self.catalog.tables[i];
                std::iter::once(t.name.clone()).chain(aliases(&t.comment)).any(|n| !n.is_empty() && fs.contains(&fold(&n)))
            })
            .collect();
        (hits.len() == 1).then(|| hits[0])
    }

    fn natural_to_sql_with(&mut self, text: &str, extra: Option<usize>) -> Result<String> {
        let (folded, map) = fold_with_map(text);
        let orig: Vec<char> = text.chars().collect();
        let fs: Vec<char> = folded.clone();

        // 1. 表を決める（実在する表の名前、無ければ列の名前の当たりが多い表）
        let mut best_t: Option<(usize, usize)> = None; // (表の番号, 名前の長さ)
        for (ti, t) in self.catalog.tables.iter().enumerate() {
            if !self.can_see(&t.name) {
                continue;
            }
            let mut names = vec![t.name.clone()];
            names.extend(aliases(&t.comment));
            for n in names {
                let f: Vec<char> = fold(&n).chars().collect();
                if !f.is_empty() && fs.windows(f.len()).any(|w| w == f.as_slice()) && best_t.is_none_or(|(_, l)| f.len() > l) {
                    best_t = Some((ti, f.len()));
                }
            }
        }
        // 文に出てくる表（2 つまで。外部キーでつながっていれば、つなぐ）
        let mut mentioned: Vec<usize> = Vec::new();
        {
            let mut cands: Vec<(usize, Vec<char>)> = Vec::new();
            for (ti, t) in self.catalog.tables.iter().enumerate() {
                if !self.can_see(&t.name) {
                    continue;
                }
                for n in std::iter::once(t.name.clone()).chain(aliases(&t.comment)) {
                    cands.push((ti, fold(&n).chars().collect()));
                }
            }
            cands.sort_by_key(|(_, f)| std::cmp::Reverse(f.len()));
            let mut taken = vec![false; fs.len()];
            for (ti, f) in &cands {
                if f.is_empty() {
                    continue;
                }
                let mut i = 0;
                while i + f.len() <= fs.len() {
                    if fs[i..i + f.len()] == f[..] && !taken[i..i + f.len()].iter().any(|x| *x) {
                        taken[i..i + f.len()].iter_mut().for_each(|x| *x = true);
                        if !mentioned.contains(ti) {
                            mentioned.push(*ti);
                        }
                        i += f.len();
                    } else {
                        i += 1;
                    }
                }
            }
        }
        let mut join: Option<(usize, String)> = None; // (つなぐ表, ON の条件)
        if let Some(p) = extra
            && mentioned.len() == 1
            && !mentioned.contains(&p)
        {
            mentioned.push(p);
        }
        if mentioned.len() > 2 {
            return exec_err("普段の言葉でつなげる表は 2 つまでです（SQL で書いてください）");
        }
        if mentioned.len() == 2 {
            let (a, b) = (mentioned[0], mentioned[1]);
            let fk_between = |child: usize, parent: usize| -> Option<String> {
                let c = &self.catalog.tables[child];
                let p = &self.catalog.tables[parent];
                c.fks.iter().find(|f| f.ref_table.eq_ignore_ascii_case(&p.name)).map(|f| {
                    f.columns
                        .iter()
                        .zip(&f.ref_columns)
                        .map(|(&ci, pc)| format!("{} = {}", quote_ident(&format!("{}\u{1}{}", c.name, c.columns[ci].name)), quote_ident(&format!("{}\u{1}{}", p.name, pc))))
                        .collect::<Vec<_>>()
                        .join(" AND ")
                })
            };
            // 外部キーを持つ方（子）を FROM に、もう一方をつなぐ
            let (child, parent, on) = match (fk_between(a, b), fk_between(b, a)) {
                (Some(on), _) => (a, b, on),
                (None, Some(on)) => (b, a, on),
                _ => {
                    return exec_err(format!(
                        "表 {} と {} は外部キーでつながっていないので、つなぎ方が分かりません（SQL で書いてください）",
                        self.catalog.tables[a].name, self.catalog.tables[b].name
                    ))
                }
            };
            best_t = Some((child, 0));
            join = Some((parent, on));
        }
        let ti = match best_t {
            Some((ti, _)) => ti,
            None => {
                let mut score: Vec<(usize, usize)> = Vec::new();
                for (ti, t) in self.catalog.tables.iter().enumerate() {
                    if !self.can_see(&t.name) {
                        continue;
                    }
                    let hits = t
                        .columns
                        .iter()
                        .filter(|c| {
                            std::iter::once(c.name.clone()).chain(aliases(&c.comment)).any(|n| {
                                let f: Vec<char> = fold(&n).chars().collect();
                                f.len() > 1 && fs.windows(f.len()).any(|w| w == f.as_slice())
                            })
                        })
                        .count();
                    if hits > 0 {
                        score.push((ti, hits));
                    }
                }
                score.sort_by_key(|x| std::cmp::Reverse(x.1));
                let visible: Vec<usize> = (0..self.catalog.tables.len()).filter(|&i| self.can_see(&self.catalog.tables[i].name)).collect();
                match score.as_slice() {
                    // 表が 1 つしか無ければ、その表
                    [] if visible.len() == 1 => visible[0],
                    [] => return exec_err("どの表のことか分かりませんでした（表の名前を入れてください）"),
                    [a, b, ..] if a.1 == b.1 => {
                        return exec_err(format!(
                            "どの表のことか決められません（{} か {}）。表の名前を入れてください",
                            self.catalog.tables[a.0].name, self.catalog.tables[b.0].name
                        ))
                    }
                    [a, ..] => a.0,
                }
            }
        };
        // 使う表（つなぐなら 2 つ）。列は、つなぐときは「表\u{1}列」の名前で持つ
        let main = self.catalog.tables[ti].clone();
        let tabs: Vec<crate::catalog::TableMeta> = std::iter::once(main.clone()).chain(join.as_ref().map(|(p, _)| self.catalog.tables[*p].clone())).collect();
        let joined = tabs.len() > 1;
        let key = |tn: &str, cn: &str| if joined { format!("{tn}\u{1}{cn}") } else { cn.to_string() };
        // 外部キーの列（顧客番号 など）は、合計・一番 などの候補にしない
        let fk_cols: Vec<String> = main.fks.iter().flat_map(|f| f.columns.iter().map(|&c| main.columns[c].name.clone())).collect();
        let mut t = main.clone();
        t.columns = tabs
            .iter()
            .flat_map(|tb| {
                tb.columns.iter().map(|c| {
                    let mut c = c.clone();
                    c.name = key(&tb.name, &c.name);
                    c
                })
            })
            .collect();
        let from = match &join {
            Some((p, on)) => format!("{} JOIN {} ON {on}", quote_ident(&main.name), quote_ident(&self.catalog.tables[*p].name)),
            None => quote_ident(&main.name),
        };

        // 2. 語に切る
        let mut dict = Dict { names: Vec::new() };
        for tb in &tabs {
            for n in std::iter::once(tb.name.clone()).chain(aliases(&tb.comment)) {
                dict.names.push((fold(&n).chars().collect(), Tok::Table(tb.name.clone())));
            }
        }
        // 同じ名前の列が両方の表にあるときは、候補を \u{2} でつないでおき、後で決める
        let mut colnames: Vec<(Vec<char>, String)> = Vec::new();
        for tb in &tabs {
            for c in &tb.columns {
                for n in std::iter::once(c.name.clone()).chain(aliases(&c.comment)) {
                    colnames.push((fold(&n).chars().collect(), key(&tb.name, &c.name)));
                }
            }
        }
        for (f, k) in &colnames {
            if dict.names.iter().any(|(n, _)| n == f) {
                continue;
            }
            let all: Vec<String> = colnames.iter().filter(|(g, _)| g == f).map(|(_, k)| k.clone()).collect();
            let _ = k;
            dict.names.push((f.clone(), Tok::Col(all.join("\u{2}"))));
        }
        // 列の名前より言い回しを後に（同じ長さなら列の名前が勝つ）
        for (p, ph) in PHRASES {
            dict.names.push((fold(p).chars().collect(), Tok::P(*ph)));
        }
        let mut toks: Vec<Tok> = Vec::new();
        let mut i = 0;
        let src = |a: usize, b: usize| -> String {
            // fold した位置 a..b を元の文字に戻す
            let oa = map.get(a).copied().unwrap_or(orig.len());
            let ob = map.get(b).copied().unwrap_or(orig.len());
            orig[oa..ob].iter().collect()
        };
        while i < fs.len() {
            let c = fs[i];
            // 「」『』"" '' で囲んだ値
            let close = match c {
                '「' => Some('」'),
                '『' => Some('』'),
                '"' => Some('"'),
                '\'' => Some('\''),
                '“' => Some('”'),
                _ => None,
            };
            if let Some(cl) = close {
                let st = i + 1;
                let mut j = st;
                while j < fs.len() && fs[j] != cl {
                    j += 1;
                }
                let v = src(st, j);
                // 「」で囲んだのが表や列の名前なら、その名前として扱う
                let fv: Vec<char> = fold(&v).chars().collect();
                match dict.names.iter().find(|(n, t)| *n == fv && !matches!(t, Tok::P(_))) {
                    Some((_, t)) => toks.push(t.clone()),
                    None => toks.push(Tok::Str(v)),
                }
                i = j + 1;
                continue;
            }
            // 数
            if c.is_ascii_digit() || (c == '-' && fs.get(i + 1).is_some_and(|d| d.is_ascii_digit())) {
                let st = i;
                i += 1;
                while i < fs.len() && (fs[i].is_ascii_digit() || fs[i] == '.' || fs[i] == ',') {
                    i += 1;
                }
                if i < fs.len() && (fs[i] == '万' || fs[i] == '千') {
                    i += 1;
                }
                let raw: String = fs[st..i].iter().collect();
                match parse_num(&raw) {
                    Some(n) => toks.push(Tok::Num(n)),
                    None => toks.push(Tok::Word(raw)),
                }
                continue;
            }
            if let Some((len, tok)) = dict.longest(&fs, i) {
                // 1 文字の助詞は、名前の分からない語の途中なら区切りにしない（「のり」など）
                toks.push(tok);
                i += len;
                continue;
            }
            // 名前の分からない語：区切りの文字か、次の名前・言い回し・数の手前まで
            let st = i;
            i += 1;
            while i < fs.len()
                && !is_break(fs[i])
                && !fs[i].is_ascii_digit()
                && dict.longest(&fs, i).is_none_or(|(l, t)| l < 2 || t == Tok::P(Ph::Group))
            {
                i += 1;
            }
            toks.push(Tok::Word(src(st, i)));
        }

        // 同じ名前の列：直前に「表 の」があればその表、無ければ FROM の表のもの
        for k in 0..toks.len() {
            if let Tok::Col(c) = &toks[k]
                && c.contains('\u{2}')
            {
                let cands: Vec<String> = c.split('\u{2}').map(|x| x.to_string()).collect();
                let near = (k.saturating_sub(2)..k).rev().find_map(|j| match &toks[j] {
                    Tok::Table(tn) => cands.iter().find(|x| x.starts_with(&format!("{tn}\u{1}"))).cloned(),
                    _ => None,
                });
                let pick = near.or_else(|| cands.iter().find(|x| x.starts_with(&format!("{}\u{1}", main.name))).cloned()).unwrap_or_else(|| cands[0].clone());
                toks[k] = Tok::Col(pick);
            }
        }

        // 3. 組み立てる
        let write: Option<&'static str> = toks.iter().find_map(|t| match t {
            Tok::P(Ph::Write(w)) => Some(*w),
            _ => None,
        });
        if write.is_some() && joined {
            return exec_err("表をつないだ書き換えは、普段の言葉ではできません（SQL で書いてください）");
        }
        let mut sets: Vec<(String, String)> = Vec::new();
        let mut q = Query { table: t.name.clone(), select: Vec::new(), conds: Vec::new(), or_next: false, group: Vec::new(), order: Vec::new(), limit: None, offset: None, distinct: false };
        let colty = |n: &str| t.columns.iter().find(|c| c.name == n).map(|c| c.ty);
        let date_col = || -> Option<String> {
            let v: Vec<&crate::catalog::Column> = t.columns.iter().filter(|c| matches!(c.ty, DataType::Date | DataType::DateTime)).collect();
            (v.len() == 1).then(|| v[0].name.clone())
        };
        let lit = |tok: &Tok, col: Option<&str>| -> Option<String> {
            match tok {
                Tok::Num(n) => Some(if col.and_then(&colty) == Some(DataType::Text) { quote_str(n) } else { n.clone() }),
                Tok::Str(s) | Tok::Word(s) => Some(quote_str(s)),
                _ => None,
            }
        };
        let mut used = vec![false; toks.len()];
        let mut last_col: Option<String> = None;
        let mut aggs: Vec<(String, Option<String>)> = Vec::new();
        let mut k = 0;
        // 値の後ろの単位（円 など）を飛ばす
        let skip_unit = |toks: &[Tok], used: &mut [bool], j: usize| -> usize {
            let mut j = j;
            while j < toks.len() && toks[j] == Tok::P(Ph::ValUnit) {
                used[j] = true;
                j += 1;
            }
            j
        };
        // 並べる列を選ぶ：日付なら日付の列、そうでなければ直前の列か、数の列が 1 つならそれ
        let measures: Vec<String> = t
            .columns
            .iter()
            .filter(|c| matches!(c.ty, DataType::Int | DataType::Real | DataType::Decimal) && !c.primary_key && !c.auto_increment)
            .filter(|c| !(joined && !c.name.starts_with(&key(&main.name, ""))))
            .filter(|c| !fk_cols.iter().any(|f| bare(&c.name) == f))
            .map(|c| c.name.clone())
            .collect();
        let pick = |last: &Option<String>, by_date: bool| -> Option<String> {
            if by_date {
                last.clone().filter(|c| matches!(colty(c), Some(DataType::Date | DataType::DateTime))).or_else(date_col)
            } else {
                last.clone().or_else(|| (measures.len() == 1).then(|| measures[0].clone()))
            }
        };
        while k < toks.len() {
            let tk = toks[k].clone();
            match tk {
                Tok::Table(ref tn) => {
                    used[k] = true;
                    // 表 ごと → その表の名前の列（最初の文字の列）でまとめる
                    let mut j = k + 1;
                    if toks.get(j) == Some(&Tok::P(Ph::Particle("の"))) {
                        j += 1;
                    }
                    if toks.get(j) == Some(&Tok::P(Ph::Group)) && joined {
                        let tb = tabs.iter().find(|x| x.name == *tn).unwrap();
                        let shown = tb.columns.iter().find(|c| c.ty == DataType::Text).or_else(|| tb.columns.first()).map(|c| key(&tb.name, &c.name));
                        if let Some(g) = shown {
                            q.group.push(g);
                        }
                        for x in &mut used[k..=j] {
                            *x = true;
                        }
                        k = j + 1;
                        continue;
                    }
                }
                Tok::Col(ref c) if write == Some("UPDATE") && toks.get(k + 1) == Some(&Tok::P(Ph::Particle("を"))) && toks.get(k + 2).and_then(|x| lit(x, Some(c))).is_some() => {
                    // 列 を 値 に（変更）
                    let v = lit(&toks[k + 2], Some(c)).unwrap();
                    let j = skip_unit(&toks, &mut used, k + 3);
                    if toks.get(j) != Some(&Tok::P(Ph::Particle("に"))) {
                        return exec_err(format!("{} を何に変えるのか分かりません（「{} を 150 に変更」のように書いてください）", bare(c), bare(c)));
                    }
                    sets.push((c.clone(), v));
                    for x in &mut used[k..=j] {
                        *x = true;
                    }
                    k = j + 1;
                    continue;
                }
                Tok::Col(ref c) if write == Some("INSERT") => {
                    // 列 [が・は・を] 値（追加）
                    let mut j = k + 1;
                    if matches!(toks.get(j), Some(Tok::P(Ph::Particle("が" | "は" | "を" | "に")))) {
                        j += 1;
                    }
                    let Some(v) = toks.get(j).and_then(|x| lit(x, Some(c))) else {
                        return exec_err(format!("{} に入れる値が分かりません（「{} が りんご」のように書いてください）", bare(c), bare(c)));
                    };
                    let j = skip_unit(&toks, &mut used, j + 1);
                    sets.push((c.clone(), v));
                    for x in &mut used[k..j] {
                        *x = true;
                    }
                    k = j;
                    continue;
                }
                Tok::Col(ref c) => {
                    used[k] = true;
                    last_col = Some(c.clone());
                    // 列 が/は/の 値 [単位] 比べ方
                    let mut j = k + 1;
                    if matches!(toks.get(j), Some(Tok::P(Ph::Particle("が" | "は" | "の" | "に")))) {
                        j += 1;
                    }
                    // 列 が 3 番目に高い：数は条件ではなく「何番目か」
                    if matches!(toks.get(j), Some(Tok::Num(_))) && matches!(toks.get(j + 1), Some(Tok::P(Ph::Nth(_)))) {
                        for x in &mut used[k..j] {
                            *x = true;
                        }
                        k = j;
                        continue;
                    }
                    // 列 が 平均 より高い ／ 平均 以上
                    if let (Some(Tok::P(Ph::Agg(f))), Some(Tok::P(Ph::Cmp(op)))) = (toks.get(j), toks.get(j + 1))
                        && !matches!(*f, "COUNT" | "COUNTD")
                    {
                        q.add(format!("{} {op} (SELECT {f}({}) FROM {from})", quote_ident(c), quote_ident(c)));
                        for x in &mut used[k..=j + 1] {
                            *x = true;
                        }
                        k = j + 2;
                        continue;
                    }
                    if let Some(v) = toks.get(j).and_then(|x| lit(x, Some(c))) {
                        let vj = j;
                        let j2 = skip_unit(&toks, &mut used, j + 1);
                        match toks.get(j2) {
                            Some(Tok::P(Ph::Cmp(op))) => {
                                q.add(format!("{} {op} {v}", quote_ident(c)));
                                for x in &mut used[k..=j2] {
                                    *x = true;
                                }
                                k = j2 + 1;
                                continue;
                            }
                            Some(Tok::P(Ph::Kara)) => {
                                // 列 が 値 から 値 まで
                                let j3 = j2 + 1;
                                if let Some(v2) = toks.get(j3).and_then(|x| lit(x, Some(c))) {
                                    let j4 = skip_unit(&toks, &mut used, j3 + 1);
                                    let end = if toks.get(j4) == Some(&Tok::P(Ph::Made)) { j4 } else { j4.saturating_sub(1) };
                                    q.add(format!("{} BETWEEN {v} AND {v2}", quote_ident(c)));
                                    for x in &mut used[k..=end.max(j3)] {
                                        *x = true;
                                    }
                                    k = end.max(j3) + 1;
                                    continue;
                                }
                                q.add(format!("{} >= {v}", quote_ident(c)));
                                for x in &mut used[k..=j2] {
                                    *x = true;
                                }
                                k = j2 + 1;
                                continue;
                            }
                            Some(Tok::P(Ph::Made)) => {
                                q.add(format!("{} <= {v}", quote_ident(c)));
                                for x in &mut used[k..=j2] {
                                    *x = true;
                                }
                                k = j2 + 1;
                                continue;
                            }
                            Some(Tok::P(Ph::Contains)) | Some(Tok::P(Ph::Starts)) | Some(Tok::P(Ph::Ends)) => {
                                let ph = toks[j2].clone();
                                let raw = match &toks[vj] {
                                    Tok::Str(s) | Tok::Word(s) | Tok::Num(s) => s.clone(),
                                    _ => String::new(),
                                };
                                let pat = match ph {
                                    Tok::P(Ph::Contains) => format!("%{raw}%"),
                                    Tok::P(Ph::Starts) => format!("{raw}%"),
                                    _ => format!("%{raw}"),
                                };
                                q.add(format!("{} LIKE {}", quote_ident(c), quote_str(&pat)));
                                for x in &mut used[k..=j2] {
                                    *x = true;
                                }
                                k = j2 + 1;
                                continue;
                            }
                            _ if matches!(toks.get(k + 1), Some(Tok::P(Ph::Particle("が" | "は")))) => {
                                // 列 が 値（等しい）
                                q.add(format!("{} = {v}", quote_ident(c)));
                                for x in &mut used[k..j2] {
                                    *x = true;
                                }
                                k = j2;
                                continue;
                            }
                            _ => {}
                        }
                    }
                    // 列 が 空
                    if let Some(Tok::P(Ph::Null(is))) = toks.get(k + 1) {
                        q.add(format!("{} IS {}NULL", quote_ident(c), if *is { "" } else { "NOT " }));
                        used[k + 1] = true;
                        k += 2;
                        continue;
                    }
                    // 列 の 高い順 ／ 列 順
                    let mut j = k + 1;
                    if matches!(toks.get(j), Some(Tok::P(Ph::Particle("の" | "が" | "で")))) {
                        j += 1;
                    }
                    if let Some(Tok::P(Ph::Order(desc) | Ph::OrderDate(desc))) = toks.get(j) {
                        q.order.push(format!("{}{}", quote_ident(c), if *desc { " DESC" } else { "" }));
                        for x in &mut used[k..=j] {
                            *x = true;
                        }
                        k = j + 1;
                        continue;
                    }
                    // 列 ごと
                    let mut j = k + 1;
                    if matches!(toks.get(j), Some(Tok::P(Ph::Particle("の")))) {
                        j += 1;
                    }
                    if toks.get(j) == Some(&Tok::P(Ph::Group)) {
                        q.group.push(c.clone());
                        for x in &mut used[k..=j] {
                            *x = true;
                        }
                        k = j + 1;
                        continue;
                    }
                    // 列 の 合計 ／ 合計 の 列 は集計の側で
                    if let Some(Tok::P(Ph::Agg(f))) = toks.get(k + 2).filter(|_| toks.get(k + 1) == Some(&Tok::P(Ph::Particle("の"))))
                        && *f != "COUNT"
                    {
                        aggs.push((f.to_string(), Some(c.clone())));
                        for x in &mut used[k..=k + 2] {
                            *x = true;
                        }
                        k += 3;
                        continue;
                    }
                    // それ以外は、見せる列
                    if !q.select.contains(c) {
                        q.select.push(c.clone());
                    }
                }
                Tok::P(Ph::Agg(f)) if !matches!(f, "COUNT" | "COUNTD") && matches!(toks.get(k + 1), Some(Tok::P(Ph::Cmp(_)))) => {
                    // 平均より高い（列の名前なし）
                    let Some(c) = pick(&last_col, false) else { return exec_err("何の平均（合計）と比べるのか分かりません（列の名前を入れてください）") };
                    let Some(Tok::P(Ph::Cmp(op))) = toks.get(k + 1) else { unreachable!() };
                    q.add(format!("{} {op} (SELECT {f}({}) FROM {from})", quote_ident(&c), quote_ident(&c)));
                    used[k] = true;
                    used[k + 1] = true;
                    k += 2;
                    continue;
                }
                Tok::P(Ph::Agg(f)) => {
                    used[k] = true;
                    // 合計 の 列
                    if f != "COUNT"
                        && toks.get(k + 1) == Some(&Tok::P(Ph::Particle("の")))
                        && let Some(Tok::Col(c)) = toks.get(k + 2)
                    {
                        aggs.push((f.to_string(), Some(c.clone())));
                        used[k + 1] = true;
                        used[k + 2] = true;
                        k += 3;
                        continue;
                    }
                    // 合計金額（の を挟まない）
                    if f != "COUNT"
                        && let Some(Tok::Col(c)) = toks.get(k + 1)
                    {
                        q.select.retain(|x| x != c);
                        aggs.push((f.to_string(), Some(c.clone())));
                        used[k + 1] = true;
                        k += 2;
                        continue;
                    }
                    match f {
                        "COUNT" => aggs.push(("COUNT".into(), None)),
                        _ => match last_col.clone().or_else(|| {
                            let nums: Vec<&crate::catalog::Column> = t.columns.iter().filter(|c| matches!(c.ty, DataType::Int | DataType::Real | DataType::Decimal) && !c.primary_key && !c.auto_increment && !fk_cols.iter().any(|f| bare(&c.name) == f && c.name.starts_with(&key(&main.name, ""))) && !(joined && !c.name.starts_with(&key(&main.name, "")))).collect();
                            (nums.len() == 1).then(|| nums[0].name.clone())
                        }) {
                            Some(c) => {
                                q.select.retain(|x| *x != c);
                                aggs.push((f.to_string(), Some(c)))
                            }
                            None => return exec_err(format!("何の{}か分かりません（列の名前を入れてください）", if f == "SUM" { "合計" } else { "値" })),
                        },
                    }
                }
                Tok::P(Ph::Sup(desc)) => {
                    // 一番高い 列（無ければ、数の列が 1 つならそれ）
                    used[k] = true;
                    let col = match toks.get(k + 1) {
                        Some(Tok::Col(c)) => {
                            used[k + 1] = true;
                            Some(c.clone())
                        }
                        _ => {
                            let nums: Vec<&crate::catalog::Column> = t.columns.iter().filter(|c| matches!(c.ty, DataType::Int | DataType::Real | DataType::Decimal) && !c.primary_key && !c.auto_increment && !fk_cols.iter().any(|f| bare(&c.name) == f && c.name.starts_with(&key(&main.name, ""))) && !(joined && !c.name.starts_with(&key(&main.name, "")))).collect();
                            last_col.clone().or_else(|| (nums.len() == 1).then(|| nums[0].name.clone()))
                        }
                    };
                    let Some(c) = col else { return exec_err("何が一番なのか分かりません（列の名前を入れてください）") };
                    // 空（NULL）の行は「一番」から外す（小さい順だと先頭に来るため）
                    q.add(format!("{} IS NOT NULL", quote_ident(&c)));
                    q.order.push(format!("{}{}", quote_ident(&c), if desc { " DESC" } else { "" }));
                    q.limit = Some("1".into());
                }
                Tok::P(Ph::OrderDate(desc)) => {
                    used[k] = true;
                    let Some(c) = pick(&last_col, true) else { return exec_err("どの日付の列で並べるか分かりません（列の名前を入れてください）") };
                    q.order.push(format!("{}{}", quote_ident(&c), if desc { " DESC" } else { "" }));
                }
                Tok::P(Ph::SupDate(desc)) => {
                    used[k] = true;
                    let col = match toks.get(k + 1..k + 3) {
                        Some([Tok::P(Ph::Particle("の")), Tok::Col(c)]) if matches!(colty(c), Some(DataType::Date | DataType::DateTime)) => Some(c.clone()),
                        _ => pick(&last_col, true),
                    };
                    let Some(c) = col else { return exec_err("どの日付の列で比べるか分かりません（列の名前を入れてください）") };
                    q.add(format!("{} IS NOT NULL", quote_ident(&c)));
                    q.order.push(format!("{}{}", quote_ident(&c), if desc { " DESC" } else { "" }));
                    if q.limit.is_none() {
                        q.limit = Some("1".into());
                    }
                }
                Tok::P(Ph::Distinct) => {
                    used[k] = true;
                    q.distinct = true;
                    if let Some(c) = last_col.clone()
                        && !q.select.contains(&c)
                    {
                        q.select.push(c);
                    }
                }
                Tok::Num(ref n) if matches!(toks.get(k + 1), Some(Tok::P(Ph::Nth(_)))) => {
                    // 3 番目（に高い）
                    let Some(Tok::P(Ph::Nth(dir))) = toks.get(k + 1).cloned() else { unreachable!() };
                    let n: i64 = n.parse().unwrap_or(1);
                    if n < 1 {
                        return exec_err("何番目かは 1 以上にしてください");
                    }
                    if let Some((desc, by_date)) = dir {
                        let Some(c) = pick(&last_col, by_date) else { return exec_err("何の順で数えるか分かりません（列の名前を入れてください）") };
                        q.add(format!("{} IS NOT NULL", quote_ident(&c)));
                        q.order.push(format!("{}{}", quote_ident(&c), if desc { " DESC" } else { "" }));
                    }
                    q.limit = Some("1".into());
                    q.offset = Some(n - 1);
                    used[k] = true;
                    used[k + 1] = true;
                    k += 2;
                    continue;
                }
                Tok::P(Ph::Order(desc)) => {
                    // 列の無い「高い順」：直前の列
                    used[k] = true;
                    let Some(c) = last_col.clone() else { return exec_err("何の順に並べるか分かりません（列の名前を入れてください）") };
                    q.order.push(format!("{}{}", quote_ident(&c), if desc { " DESC" } else { "" }));
                }
                Tok::P(Ph::LimitPre) => {
                    used[k] = true;
                    if let Some(Tok::Num(n)) = toks.get(k + 1) {
                        q.limit = Some(n.clone());
                        used[k + 1] = true;
                        if toks.get(k + 2) == Some(&Tok::P(Ph::LimitUnit)) {
                            used[k + 2] = true;
                        }
                        k += 2;
                        continue;
                    }
                }
                Tok::Num(ref n) if {
                    let j = skip_unit(&toks, &mut used.clone(), k + 1);
                    matches!(toks.get(j), Some(Tok::P(Ph::Cmp(_) | Ph::Made)))
                } =>
                {
                    // 列の名前の無い「1万円以下」：直前の列か、数の列が 1 つならその列
                    let j = skip_unit(&toks, &mut used, k + 1);
                    let nums: Vec<&crate::catalog::Column> = t.columns.iter().filter(|c| matches!(c.ty, DataType::Int | DataType::Real | DataType::Decimal) && !c.primary_key && !c.auto_increment && !fk_cols.iter().any(|f| bare(&c.name) == f && c.name.starts_with(&key(&main.name, ""))) && !(joined && !c.name.starts_with(&key(&main.name, "")))).collect();
                    let Some(c) = last_col.clone().filter(|c| matches!(colty(c), Some(DataType::Int | DataType::Real | DataType::Decimal))).or_else(|| (nums.len() == 1).then(|| nums[0].name.clone())) else {
                        return exec_err(format!("{n} がどの列の値か分かりません（列の名前を入れてください）"));
                    };
                    let op = match &toks[j] {
                        Tok::P(Ph::Cmp(op)) => *op,
                        _ => "<=",
                    };
                    q.add(format!("{} {op} {n}", quote_ident(&c)));
                    for x in &mut used[k..=j] {
                        *x = true;
                    }
                    k = j + 1;
                    continue;
                }
                Tok::Num(ref n) if toks.get(k + 1) == Some(&Tok::P(Ph::LimitUnit)) => {
                    q.limit = Some(n.clone());
                    used[k] = true;
                    used[k + 1] = true;
                    k += 2;
                    continue;
                }
                Tok::P(Ph::Date(d)) => {
                    // 今月 の 列 ／ 列 が 今月
                    used[k] = true;
                    let col = match toks.get(k + 1..k + 3) {
                        Some([Tok::P(Ph::Particle("の")), Tok::Col(c)]) if matches!(colty(c), Some(DataType::Date | DataType::DateTime)) => Some(c.clone()),
                        _ => last_col.clone().filter(|c| matches!(colty(c), Some(DataType::Date | DataType::DateTime))).or_else(date_col),
                    };
                    let Some(c) = col else { return exec_err(format!("「{d}」がどの日付の列のことか分かりません")) };
                    let (a, b) = match d {
                        "今日" => ("CURDATE()", "CURDATE() + INTERVAL 1 DAY"),
                        "昨日" => ("CURDATE() - INTERVAL 1 DAY", "CURDATE()"),
                        "今週" => ("CURDATE() - INTERVAL WEEKDAY(CURDATE()) DAY", "CURDATE() - INTERVAL WEEKDAY(CURDATE()) DAY + INTERVAL 7 DAY"),
                        "先週" => ("CURDATE() - INTERVAL WEEKDAY(CURDATE()) DAY - INTERVAL 7 DAY", "CURDATE() - INTERVAL WEEKDAY(CURDATE()) DAY"),
                        "今月" => ("CURDATE() - INTERVAL (DAY(CURDATE()) - 1) DAY", "CURDATE() - INTERVAL (DAY(CURDATE()) - 1) DAY + INTERVAL 1 MONTH"),
                        "先月" => ("CURDATE() - INTERVAL (DAY(CURDATE()) - 1) DAY - INTERVAL 1 MONTH", "CURDATE() - INTERVAL (DAY(CURDATE()) - 1) DAY"),
                        "今年" => ("MAKEDATE(YEAR(CURDATE()), 1)", "MAKEDATE(YEAR(CURDATE()) + 1, 1)"),
                        _ => ("MAKEDATE(YEAR(CURDATE()) - 1, 1)", "MAKEDATE(YEAR(CURDATE()), 1)"),
                    };
                    q.add(format!("{} >= {a} AND {} < {b}", quote_ident(&c), quote_ident(&c)));
                }
                Tok::P(Ph::Or) => {
                    used[k] = true;
                    q.or_next = true;
                }
                Tok::Word(ref w) if column_by_stem(&t, w).is_some() => {
                    // 「入荷した」→ 列「入荷日」のような、列の名前の頭と同じ言い方
                    used[k] = true;
                    last_col = column_by_stem(&t, w);
                }
                Tok::Word(ref w) | Tok::Str(ref w) => {
                    // 名前の分からない値：「値 の 列」「値 は？」→ その値の入っている文字の列で探す
                    // 値 を含む（列なし）も
                    let next = toks.get(k + 1);
                    if matches!(next, Some(Tok::P(Ph::Contains | Ph::Starts | Ph::Ends))) {
                        let Some(c) = self.find_text_column(&from, &t, w, true)? else {
                            return exec_err(format!("「{w}」がどの列のことか分かりません"));
                        };
                        let pat = match next {
                            Some(Tok::P(Ph::Contains)) => format!("%{w}%"),
                            Some(Tok::P(Ph::Starts)) => format!("{w}%"),
                            _ => format!("%{w}"),
                        };
                        q.add(format!("{} LIKE {}", quote_ident(&c), quote_str(&pat)));
                        used[k] = true;
                        used[k + 1] = true;
                        k += 2;
                        continue;
                    }
                    // 値 以外 ／ 値 を除いて
                    if let Some(Tok::P(Ph::Cmp("<>"))) = next
                        && let Some(c) = self.find_text_column(&from, &t, w, false)?
                    {
                        q.add(format!("{} <> {}", quote_ident(&c), quote_str(w)));
                        used[k] = true;
                        used[k + 1] = true;
                        k += 2;
                        continue;
                    }
                    // りんご か みかん ／ りんご と みかん：同じ列の値なら IN にまとめる
                    let mut vals = vec![w.clone()];
                    let mut j = k + 1;
                    while matches!(toks.get(j), Some(Tok::P(Ph::Particle("か" | "と") | Ph::Or)))
                        && let Some(Tok::Word(v) | Tok::Str(v)) = toks.get(j + 1)
                    {
                        vals.push(v.clone());
                        j += 2;
                    }
                    if vals.len() > 1
                        && let Some(c) = self.find_text_column(&from, &t, w, false)?
                    {
                        let mut ok = true;
                        for v in &vals[1..] {
                            if self.find_text_column(&from, &t, v, false)?.as_deref() != Some(c.as_str()) {
                                ok = false;
                            }
                        }
                        if ok {
                            let list: Vec<String> = vals.iter().map(|v| quote_str(v)).collect();
                            q.add(format!("{} IN ({})", quote_ident(&c), list.join(", ")));
                            for x in &mut used[k..j] {
                                *x = true;
                            }
                            k = j;
                            continue;
                        }
                    }
                    // 1 語に見えて実は「りんごかみかん」：か・と・や の位置で分けて、どれも同じ列の値なら IN
                    if self.find_text_column(&from, &t, w, false)?.is_none()
                        && let Some((c, parts)) = self.split_values(&from, &t, w)?
                    {
                        let list: Vec<String> = parts.iter().map(|v| quote_str(v)).collect();
                        q.add(format!("{} IN ({})", quote_ident(&c), list.join(", ")));
                        used[k] = true;
                        k += 1;
                        continue;
                    }
                    let plain = strip_honorific(w).unwrap_or(w);
                    if let Some(c) = self.find_text_column(&from, &t, w, false)? {
                        q.add(format!("{} = {}", quote_ident(&c), quote_str(w)));
                        used[k] = true;
                    } else if plain != w
                        && let Some(c) = self.find_text_column(&from, &t, plain, false)?
                    {
                        q.add(format!("{} = {}", quote_ident(&c), quote_str(plain)));
                        used[k] = true;
                    } else if let Some(c) = self.find_text_column(&from, &t, w, true)? {
                        q.add(format!("{} LIKE {}", quote_ident(&c), quote_str(&format!("%{w}%"))));
                        used[k] = true;
                    }
                }
                Tok::P(Ph::Particle(_) | Ph::Filler | Ph::ValUnit | Ph::Kara | Ph::Made | Ph::LimitUnit | Ph::Sql | Ph::Group | Ph::Write(_)) => used[k] = true,
                _ => {}
            }
            k += 1;
        }
        // 読めなかった語
        let left: Vec<String> = toks
            .iter()
            .zip(&used)
            .filter(|(_, u)| !**u)
            .map(|(t, _)| match t {
                Tok::Word(w) | Tok::Str(w) | Tok::Num(w) => format!("「{w}」"),
                Tok::P(p) => PHRASES.iter().find(|(_, x)| x == p).map(|(w, _)| format!("「{w}」")).unwrap_or_default(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect();
        if !left.is_empty() {
            return exec_err(format!("{} が分かりませんでした（表 {} の列の値でも、言い回しでもありません）", left.join("・"), t.name));
        }

        // 4. SQL にする（書き換え）
        self.nl_count = None;
        if let Some(w) = write {
            let wh = if q.conds.is_empty() { String::new() } else { format!(" WHERE {}", q.conds.join("")) };
            let tn = quote_ident(&main.name);
            return match w {
                "INSERT" => {
                    if sets.is_empty() {
                        return exec_err("何を追加するのか分かりません（「名前が りんご、値段が 120 で追加」のように書いてください）");
                    }
                    let cols: Vec<String> = sets.iter().map(|(c, _)| quote_ident(c)).collect();
                    let vals: Vec<String> = sets.iter().map(|(_, v)| v.clone()).collect();
                    Ok(format!("INSERT INTO {tn} ({}) VALUES ({})", cols.join(", "), vals.join(", ")))
                }
                _ if q.conds.is_empty() => exec_err("どの行かの条件が無いので、全部の行が変わってしまいます（普段の言葉では受け付けません。SQL で書いてください）"),
                "UPDATE" => {
                    if sets.is_empty() {
                        return exec_err("何をどう変えるのか分かりません（「値段 を 150 に変更」のように書いてください）");
                    }
                    self.nl_count = Some(format!("SELECT COUNT(*) FROM {tn}{wh}"));
                    let st: Vec<String> = sets.iter().map(|(c, v)| format!("{} = {v}", quote_ident(c))).collect();
                    Ok(format!("UPDATE {tn} SET {}{wh}", st.join(", ")))
                }
                _ => {
                    self.nl_count = Some(format!("SELECT COUNT(*) FROM {tn}{wh}"));
                    Ok(format!("DELETE FROM {tn}{wh}"))
                }
            };
        }

        // 4. SQL にする
        let mut items: Vec<String> = Vec::new();
        if !q.group.is_empty() {
            items.extend(q.group.iter().map(|g| quote_ident(g)));
        }
        if aggs.is_empty() {
            if q.group.is_empty() {
                if q.select.is_empty() {
                    items.push(if joined { format!("{}.*", quote_ident(&main.name)) } else { "*".into() });
                } else {
                    items.extend(q.select.iter().map(|c| quote_ident(c)));
                }
            } else {
                items.push("COUNT(*) AS `件数`".into());
            }
        } else {
            for (f, c) in &aggs {
                let label = match f.as_str() {
                    "COUNT" => "件数",
                    "COUNTD" => "種類",
                    "SUM" => "合計",
                    "AVG" => "平均",
                    "MAX" => "最大",
                    _ => "最小",
                };
                items.push(match c {
                    None => format!("COUNT(*) AS `{label}`"),
                    Some(c) if f == "COUNTD" => format!("COUNT(DISTINCT {}) AS `{label}_{}`", quote_ident(c), bare(c).replace('`', "")),
                    Some(c) => format!("{f}({}) AS `{label}_{}`", quote_ident(c), bare(c).replace('`', "")),
                });
            }
        }
        let _ = &q.table;
        // つないだ先の表の列だけを見せるなら、同じ行を 1 つに（「1000円以上の顧客の名前」）
        let distinct = joined && aggs.is_empty() && q.group.is_empty() && !q.select.is_empty() && q.select.iter().all(|c| !c.starts_with(&key(&main.name, "")));
        let distinct = distinct || (q.distinct && aggs.is_empty());
        let mut sql = format!("SELECT {}{} FROM {from}", if distinct { "DISTINCT " } else { "" }, items.join(", "));
        if !q.conds.is_empty() {
            sql.push_str(&format!(" WHERE {}", q.conds.join("")));
        }
        if !q.group.is_empty() {
            sql.push_str(&format!(" GROUP BY {}", q.group.iter().map(|g| quote_ident(g)).collect::<Vec<_>>().join(", ")));
        }
        if !q.order.is_empty() {
            sql.push_str(&format!(" ORDER BY {}", q.order.join(", ")));
        }
        if let Some(n) = &q.limit {
            sql.push_str(&format!(" LIMIT {n}"));
        }
        if let Some(o) = q.offset.filter(|o| *o > 0) {
            sql.push_str(&format!(" OFFSET {o}"));
        }
        Ok(sql)
    }

    /// 「りんごかみかん」を か・と・や の位置で分け、全部が同じ文字の列の値になる分け方（列, 値）
    fn split_values(&mut self, from: &str, t: &crate::catalog::TableMeta, w: &str) -> Result<Option<(String, Vec<String>)>> {
        let cs: Vec<char> = w.chars().collect();
        let cuts: Vec<usize> = (1..cs.len().saturating_sub(1)).filter(|&i| matches!(cs[i], 'か' | 'と' | 'や')).collect();
        if cuts.is_empty() || cuts.len() > 8 {
            return Ok(None);
        }
        // 区切りの使い方を全部試す（少ない区切りから）
        let mut masks: Vec<u32> = (1..(1u32 << cuts.len())).collect();
        masks.sort_by_key(|m| m.count_ones());
        for m in masks {
            let mut parts = Vec::new();
            let mut st = 0;
            for (b, &i) in cuts.iter().enumerate() {
                if m & (1 << b) != 0 {
                    parts.push(cs[st..i].iter().collect::<String>());
                    st = i + 1;
                }
            }
            parts.push(cs[st..].iter().collect::<String>());
            if parts.iter().any(|p| p.is_empty()) {
                continue;
            }
            let mut col: Option<String> = None;
            let mut ok = true;
            for p in &parts {
                match self.find_text_column(from, t, p, false)? {
                    Some(c) if col.as_ref().is_none_or(|x| *x == c) => col = Some(c),
                    _ => {
                        ok = false;
                        break;
                    }
                }
            }
            if ok && let Some(c) = col {
                return Ok(Some((c, parts)));
            }
        }
        Ok(None)
    }

    /// 名前の分からない値が入っている文字の列（contains なら一部に含む列）。1 つに決まらなければ None
    fn find_text_column(&mut self, from: &str, t: &crate::catalog::TableMeta, w: &str, contains: bool) -> Result<Option<String>> {
        let mut hit = Vec::new();
        for c in t.columns.iter().filter(|c| c.ty == DataType::Text) {
            let cond = if contains { format!("{} LIKE {}", quote_ident(&c.name), quote_str(&format!("%{w}%"))) } else { format!("{} = {}", quote_ident(&c.name), quote_str(w)) };
            let sql = format!("SELECT 1 FROM {from} WHERE {cond} LIMIT 1");
            let Some(Statement::Select(s)) = crate::parser::parse(&sql)?.pop() else { continue };
            if !self.query(*s)?.1.is_empty() {
                hit.push(c.name.clone());
            }
        }
        Ok(if hit.len() == 1 { hit.pop() } else { None })
    }

    /// 普段の言葉の文を実行する。（解釈した SQL, 結果）
    pub fn ask(&mut self, text: &str) -> Result<(String, Output)> {
        // 確かめ中の書き換えへの返事
        let answer: String = fold(text).chars().filter(|c| !matches!(c, '。' | '.' | '！' | '!' | '、' | ' ' | '　')).collect();
        const YES: &[&str] = &["はい", "実行", "実行して", "ok", "おk", "お願いします", "おねがいします", "yes", "いいよ", "どうぞ", "やって"];
        const NO: &[&str] = &["いいえ", "やめる", "やめて", "やめます", "きゃんせる", "no", "とりけし", "取り消し", "中止"];
        if YES.iter().any(|y| fold(y) == answer) {
            let Some(sql) = self.session.pending_nl.take() else {
                return exec_err("確かめ中の書き換えがありません");
            };
            let st = crate::parser::parse(&sql)?.pop().ok_or_else(|| DbError::Exec("SQL を作れませんでした".into()))?;
            let out = self.execute_statement(st)?;
            self.session.warnings.insert(0, format!("実行：{sql}"));
            return Ok((sql, out));
        }
        if NO.iter().any(|y| fold(y) == answer) {
            return Ok(match self.session.pending_nl.take() {
                Some(sql) => (sql, Output::Message("取りやめました".into())),
                None => (String::new(), Output::Message("確かめ中の書き換えはありません".into())),
            });
        }
        let only_sql = fold(text).contains("sql");
        let sql = self.natural_to_sql(text)?;
        if only_sql {
            return Ok((sql.clone(), Output::Rows { columns: vec!["SQL".into()], rows: vec![vec![Value::Text(sql)]] }));
        }
        // 書き換えは、すぐには実行しない。何行が変わるかを見せて、返事（はい・いいえ）を待つ
        let verb = ["DELETE", "UPDATE", "INSERT"].into_iter().find(|w| sql.starts_with(w));
        if let Some(verb) = verb {
            let n = match self.nl_count.take() {
                Some(c) => match crate::parser::parse(&c)?.pop() {
                    Some(Statement::Select(s)) => self.query(*s)?.1.first().and_then(|r| r.first()).map(|v| v.to_string()).unwrap_or_default(),
                    _ => String::new(),
                },
                None => "1".into(),
            };
            let what = match verb {
                "DELETE" => "削除",
                "UPDATE" => "変更",
                _ => "追加",
            };
            let msg = format!("{n} 行を{what}します。よければ「はい」、やめるなら「いいえ」と送ってください");
            self.session.pending_nl = Some(sql.clone());
            return Ok((sql.clone(), Output::Rows { columns: vec!["確認".into(), "SQL".into()], rows: vec![vec![Value::Text(msg), Value::Text(sql)]] }));
        }
        let mut st = crate::parser::parse(&sql)?;
        let Some(st) = st.pop() else { return Err(DbError::Exec("SQL を作れませんでした".into())) };
        let out = self.execute_statement(st)?;
        self.session.warnings.insert(0, format!("解釈：{sql}"));
        Ok((sql, out))
    }
}

impl Query {
    fn add(&mut self, c: String) {
        if self.conds.is_empty() {
            self.conds.push(c);
        } else {
            self.conds.push(format!(" {} {c}", if self.or_next { "OR" } else { "AND" }));
        }
        self.or_next = false;
    }
}
