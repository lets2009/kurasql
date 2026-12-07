//! FULLTEXT インデックスと MATCH ... AGAINST。
//!
//! 語の切り方：英数字は単語ごと、かな・漢字などは 2 文字ずつ（MySQL の ngram と同じ考え方）。
//! 大文字・小文字、全角・半角の英数字は区別しない。
//! インデックスは「語 → 行」の B+木。語の出てくる回数は持たず、関連度は行の文字から数える。
use crate::btree;
use crate::catalog::{FtIndex, TableMeta};
use crate::error::{exec_err, Result};
use crate::heap::RowId;
use crate::pager::Pager;
use crate::value::Value;
use std::collections::HashMap;

/// 比べるための形（小文字・全角英数字を半角に）
pub fn fold(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '\u{FF01}'..='\u{FF5E}' => char::from_u32(c as u32 - 0xFEE0).unwrap_or(c),
            '\u{3000}' => ' ',
            c => c,
        })
        .flat_map(|c| c.to_lowercase())
        .collect()
}

/// かな・漢字など（2 文字ずつに切る文字）
fn is_cjk(c: char) -> bool {
    (c as u32) >= 0x2E80 && c.is_alphanumeric()
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// 文字を語に切る（同じ語も並べたまま）
pub fn tokens(text: &str) -> Vec<String> {
    let s: Vec<char> = fold(text).chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        if !is_word(s[i]) {
            i += 1;
            continue;
        }
        let cjk = is_cjk(s[i]);
        let mut j = i;
        while j < s.len() && is_word(s[j]) && is_cjk(s[j]) == cjk {
            j += 1;
        }
        if cjk {
            if j - i == 1 {
                out.push(s[i].to_string());
            } else {
                for k in i..j - 1 {
                    out.push(s[k..k + 2].iter().collect());
                }
            }
        } else {
            out.push(s[i..j].iter().collect());
        }
        i = j;
    }
    out
}

fn row_text(vals: &[Value], cols: &[usize]) -> Vec<String> {
    cols.iter()
        .filter_map(|&c| match &vals[c] {
            Value::Null => None,
            v => Some(v.to_string()),
        })
        .collect()
}

fn row_tokens(vals: &[Value], cols: &[usize]) -> Vec<String> {
    let mut v: Vec<String> = row_text(vals, cols).iter().flat_map(|t| tokens(t)).collect();
    v.sort();
    v.dedup();
    v
}

/// 行を FULLTEXT インデックスに足す
pub fn add(pager: &mut Pager, t: &mut TableMeta, k: usize, vals: &[Value], rid: RowId) -> Result<()> {
    let f = &mut t.fulltext[k];
    for tok in row_tokens(vals, &f.columns) {
        btree::insert(pager, &mut f.root, btree::index_key(&Value::Text(tok), rid))?;
    }
    f.docs += 1;
    Ok(())
}

/// 行を FULLTEXT インデックスから消す
pub fn remove(pager: &mut Pager, f: &FtIndex, vals: &[Value], rid: RowId) -> Result<()> {
    for tok in row_tokens(vals, &f.columns) {
        btree::remove(pager, f.root, &btree::index_key(&Value::Text(tok), rid))?;
    }
    Ok(())
}

/// 語を含む行
pub fn rids_of(pager: &mut Pager, f: &FtIndex, tok: &str) -> Result<Vec<RowId>> {
    let prefix = btree::value_prefix(&Value::Text(tok.to_string()));
    let mut out = Vec::new();
    btree::scan_from(pager, f.root, &prefix, |k| {
        if !k.starts_with(&prefix) {
            return false;
        }
        out.push(btree::rid_of(k));
        true
    })?;
    Ok(out)
}

/// 語を接頭辞に持つ語を含む行（ブールモードの 語*）
pub fn rids_with_prefix(pager: &mut Pager, f: &FtIndex, pre: &str) -> Result<Vec<RowId>> {
    // 値の符号化は「型の印 + 文字 + 終わりの印（2 バイト）」なので、終わりの印を外して接頭辞にする
    let mut prefix = btree::value_prefix(&Value::Text(pre.to_string()));
    prefix.truncate(prefix.len() - 2);
    let mut out = Vec::new();
    btree::scan_from(pager, f.root, &prefix, |k| {
        if !k.starts_with(&prefix) {
            return false;
        }
        out.push(btree::rid_of(k));
        true
    })?;
    out.sort_by_key(|r| (r.page, r.slot));
    out.dedup_by_key(|r| (r.page, r.slot));
    Ok(out)
}

// ---------- 検索の言葉 ----------

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Need {
    /// + 必ず含む
    Must,
    /// - 含まない
    Not,
    /// 印なし
    May,
}

#[derive(Debug, Clone)]
pub struct Term {
    pub need: Need,
    /// 語（2 文字ずつに切ったものなど）。phrase なら続けて現れること
    pub toks: Vec<String>,
    /// 語* （接頭辞）
    pub prefix: bool,
    /// "語句" や、かな・漢字の語（並んで現れること）
    pub phrase: bool,
    /// 元の文字（並びの判定用、fold 済み）
    pub text: String,
    /// ~ で関連度を下げる
    pub weak: bool,
}

/// ブールモードの検索の言葉を読む：+語 -語 "語句" 語* ~語（( ) > < は受け付けて無視）
pub fn parse_boolean(q: &str) -> Vec<Term> {
    let s: Vec<char> = fold(q).chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < s.len() {
        let mut need = Need::May;
        let mut weak = false;
        while i < s.len() && matches!(s[i], '+' | '-' | '~' | '>' | '<' | '(' | ')' | ' ' | '\t' | '\n') {
            match s[i] {
                '+' => need = Need::Must,
                '-' => need = Need::Not,
                '~' => weak = true,
                _ => {}
            }
            i += 1;
        }
        if i >= s.len() {
            break;
        }
        if s[i] == '"' {
            let st = i + 1;
            let mut j = st;
            while j < s.len() && s[j] != '"' {
                j += 1;
            }
            let text: String = s[st..j].iter().collect();
            i = j + 1;
            let toks = tokens(&text);
            if !toks.is_empty() {
                out.push(Term { need, toks, prefix: false, phrase: true, text, weak });
            }
            continue;
        }
        let st = i;
        while i < s.len() && !matches!(s[i], ' ' | '\t' | '\n' | '(' | ')' | '"') {
            i += 1;
        }
        let mut word: String = s[st..i].iter().collect();
        let prefix = word.ends_with('*');
        if prefix {
            word.pop();
        }
        let toks = tokens(&word);
        if toks.is_empty() {
            continue;
        }
        // かな・漢字の語は、2 文字ずつの語が並んで現れること（MySQL の ngram と同じ）
        let phrase = toks.len() > 1;
        out.push(Term { need, toks, prefix, phrase, text: word, weak });
    }
    out
}

/// 関連度を計算するための準備（検索の言葉と、語ごとの重み）
pub struct Query {
    pub terms: Vec<Term>,
    pub weights: HashMap<String, f64>,
}

/// 重みを文字にして式に埋め込む（語 \u{1} 重み \u{2} ...）
pub fn encode_weights(w: &HashMap<String, f64>) -> String {
    let mut v: Vec<String> = w.iter().map(|(k, x)| format!("{k}\u{1}{x}")).collect();
    v.sort();
    v.join("\u{2}")
}

pub fn decode_weights(s: &str) -> HashMap<String, f64> {
    s.split('\u{2}')
        .filter_map(|p| p.split_once('\u{1}'))
        .map(|(k, x)| (k.to_string(), x.parse().unwrap_or(1.0)))
        .collect()
}

/// 検索の言葉を読む（自然言語モードは、どの語も「印なし」）
pub fn parse_query(q: &str, boolean: bool) -> Vec<Term> {
    if boolean {
        return parse_boolean(q);
    }
    let mut toks = tokens(q);
    toks.sort();
    toks.dedup();
    toks.into_iter()
        .map(|t| Term { need: Need::May, text: t.clone(), toks: vec![t], prefix: false, phrase: false, weak: false })
        .collect()
}

/// 行の関連度（0 は当たらない）
pub fn score(q: &Query, texts: &[String]) -> f64 {
    let mut counts: HashMap<String, f64> = HashMap::new();
    let mut all_toks: Vec<String> = Vec::new();
    for t in texts {
        for tok in tokens(t) {
            *counts.entry(tok.clone()).or_default() += 1.0;
            all_toks.push(tok);
        }
    }
    let folded: Vec<String> = texts.iter().map(|t| fold(t)).collect();
    let w = |t: &str| q.weights.get(t).copied().unwrap_or(1.0);
    let mut total = 0.0;
    let mut any_may = false;
    let mut has_must = false;
    for term in &q.terms {
        let hit: f64 = if term.prefix && !term.phrase {
            counts.iter().filter(|(k, _)| k.starts_with(&term.toks[0])).map(|(k, n)| n * w(k)).sum()
        } else if term.phrase {
            // 並んで現れるか：語を並べた形が行の語の並びの中にあるか
            let n = term.toks.len();
            let mut found = 0.0;
            if all_toks.len() >= n {
                for st in 0..=all_toks.len() - n {
                    let tail_ok = |k: usize| if term.prefix && k == n - 1 { all_toks[st + k].starts_with(&term.toks[k]) } else { all_toks[st + k] == term.toks[k] };
                    if (0..n).all(tail_ok) {
                        found += 1.0;
                    }
                }
            }
            // 語句の区切り（記号など）が違っても、文字が続いていればよい
            if found == 0.0 && !term.text.is_empty() && folded.iter().any(|f| f.contains(term.text.trim_matches('*'))) {
                found = 1.0;
            }
            found * term.toks.iter().map(|t| w(t)).sum::<f64>() / n as f64
        } else {
            counts.get(&term.toks[0]).map(|n| n * w(&term.toks[0])).unwrap_or(0.0)
        };
        match term.need {
            Need::Not if hit > 0.0 => return 0.0,
            Need::Not => {}
            Need::Must if hit == 0.0 => return 0.0,
            Need::Must => {
                has_must = true;
                total += if term.weak { hit * 0.5 } else { hit };
            }
            Need::May => {
                if hit > 0.0 {
                    any_may = true;
                }
                total += if term.weak { hit * 0.5 } else { hit };
            }
        }
    }
    if !has_must && !any_may {
        return 0.0;
    }
    total
}

/// 表の中から、列の並びが合う FULLTEXT インデックスを探す
pub fn find_index(t: &TableMeta, cols: &[usize]) -> Option<usize> {
    let mut want = cols.to_vec();
    want.sort();
    t.fulltext.iter().position(|f| {
        let mut c = f.columns.clone();
        c.sort();
        c == want
    })
}

/// 語ごとの重み：idf² （idf = ln(1 + 行の数 / 語を含む行の数)）
pub fn weights(pager: &mut Pager, f: &FtIndex, terms: &[Term]) -> Result<HashMap<String, f64>> {
    let n = f.docs.max(1) as f64;
    let mut out = HashMap::new();
    for term in terms {
        for tok in &term.toks {
            if out.contains_key(tok) {
                continue;
            }
            let df = rids_of(pager, f, tok)?.len() as f64;
            let idf = if df == 0.0 { 0.0 } else { (1.0 + n / df).ln() };
            out.insert(tok.clone(), idf * idf);
        }
    }
    Ok(out)
}

/// WHERE の MATCH で当たりうる行（None は絞れない）
pub fn candidates(pager: &mut Pager, f: &FtIndex, q: &Query) -> Result<Option<Vec<RowId>>> {
    let key = |r: &RowId| (r.page, r.slot);
    let rows_of = |pager: &mut Pager, term: &Term| -> Result<Vec<RowId>> {
        // 語句・かな漢字の語は最初の語で絞る（並びは後で確かめる）
        let mut v = if term.prefix && term.toks.len() == 1 { rids_with_prefix(pager, f, &term.toks[0])? } else { rids_of(pager, f, &term.toks[0])? };
        v.sort_by_key(key);
        v.dedup_by_key(|r| key(r));
        Ok(v)
    };
    let musts: Vec<&Term> = q.terms.iter().filter(|t| t.need == Need::Must).collect();
    if let Some(first) = musts.first() {
        // + の語をすべて含む行
        let mut cur = rows_of(pager, first)?;
        for t in &musts[1..] {
            let other: std::collections::HashSet<(u32, u16)> = rows_of(pager, t)?.iter().map(key).collect();
            cur.retain(|r| other.contains(&key(r)));
        }
        return Ok(Some(cur));
    }
    let mays: Vec<&Term> = q.terms.iter().filter(|t| t.need == Need::May).collect();
    if mays.is_empty() {
        return Ok(Some(Vec::new()));
    }
    let mut all = Vec::new();
    for t in mays {
        all.extend(rows_of(pager, t)?);
    }
    all.sort_by_key(key);
    all.dedup_by_key(|r| key(r));
    Ok(Some(all))
}

pub fn not_found(cols: &str) -> Result<usize> {
    exec_err(format!("MATCH ({cols}) に合う FULLTEXT インデックスがありません（列の並びをインデックスと同じにしてください）"))
}
