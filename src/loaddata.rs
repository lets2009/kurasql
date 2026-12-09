//! LOAD DATA [LOCAL] INFILE：区切り文字のファイル（CSV・TSV）を表に入れる
use crate::ast::{Expr, Insert, InsertSource, LoadData, LoadTarget};
use crate::error::{exec_err, DbError, Result};
use crate::value::{DataType, Value};
use crate::{Database, Output};

/// ファイルの中身を行と欄に分ける（MySQL の FIELDS・LINES の決まりに合わせる）。None は NULL
pub fn split_rows(text: &str, ld: &LoadData) -> Vec<Vec<Option<String>>> {
    let s: Vec<char> = text.chars().collect();
    let ft: Vec<char> = ld.fields_term.chars().collect();
    let lt: Vec<char> = ld.lines_term.chars().collect();
    let ls: Vec<char> = ld.lines_start.chars().collect();
    let at = |p: usize, pat: &[char]| !pat.is_empty() && s.len() >= p + pat.len() && s[p..p + pat.len()] == *pat;
    let unescape = |c: char| match c {
        '0' => '\0',
        'b' => '\u{8}',
        'n' => '\n',
        'r' => '\r',
        't' => '\t',
        'Z' => '\u{1a}',
        c => c,
    };
    let mut rows = Vec::new();
    let mut p = 0;
    while p < s.len() {
        // LINES STARTING BY：その文字列の後ろからが行。無ければその行は飛ばす
        if !ls.is_empty() {
            match (p..s.len()).find(|&i| at(i, &ls)) {
                Some(i) => p = i + ls.len(),
                None => break,
            }
        }
        let mut row = Vec::new();
        loop {
            let mut field = String::new();
            let mut quoted = false;
            let mut raw = true; // エスケープを含まない（\N の判定用）
            if let Some(q) = ld.enclosed
                && p < s.len()
                && s[p] == q
            {
                quoted = true;
                p += 1;
                while p < s.len() {
                    let c = s[p];
                    if Some(c) == ld.escaped && p + 1 < s.len() {
                        field.push(unescape(s[p + 1]));
                        p += 2;
                        raw = false;
                    } else if c == q {
                        if p + 1 < s.len() && s[p + 1] == q {
                            // "" は " 1 つ
                            field.push(q);
                            p += 2;
                        } else if p + 1 >= s.len() || at(p + 1, &ft) || at(p + 1, &lt) {
                            p += 1;
                            break;
                        } else {
                            field.push(c);
                            p += 1;
                        }
                    } else {
                        field.push(c);
                        p += 1;
                    }
                }
            } else {
                while p < s.len() && !at(p, &ft) && !at(p, &lt) {
                    let c = s[p];
                    if Some(c) == ld.escaped && p + 1 < s.len() {
                        if s[p + 1] == 'N' && field.is_empty() && raw {
                            field.push_str("\\N");
                            p += 2;
                            continue;
                        }
                        field.push(unescape(s[p + 1]));
                        p += 2;
                        raw = false;
                    } else {
                        field.push(c);
                        p += 1;
                    }
                }
            }
            let null = !quoted && raw && (field == "\\N" || (ld.enclosed.is_some() && field == "NULL"));
            row.push(if null { None } else { Some(field) });
            if at(p, &ft) {
                p += ft.len();
                continue;
            }
            if at(p, &lt) {
                p += lt.len();
            } else if p < s.len() {
                // 囲みの後ろに余計な文字：行の終わりまで進める
                while p < s.len() && !at(p, &lt) {
                    p += 1;
                }
                p += lt.len();
            }
            break;
        }
        rows.push(row);
    }
    rows
}

impl Database {
    pub(crate) fn load_data(&mut self, ld: LoadData) -> Result<Output> {
        let bytes = match &ld.data {
            Some(b) => b.clone(),
            None => std::fs::read(&ld.file).map_err(|e| DbError::Exec(format!("ファイル {} を読めません：{e}", ld.file)))?,
        };
        let text = String::from_utf8(bytes).map_err(|_| DbError::Exec(format!("ファイル {} が UTF-8 ではありません", ld.file)))?;
        let rows = split_rows(&text, &ld);
        let ti = self.table_index(&ld.table)?;
        let t = self.catalog.tables[ti].clone();
        let targets: Vec<LoadTarget> = match &ld.targets {
            Some(v) => v.clone(),
            None => t.columns.iter().filter(|c| c.generated.is_none()).map(|c| LoadTarget::Column(c.name.clone())).collect(),
        };
        let mut columns: Vec<String> = targets
            .iter()
            .filter_map(|x| match x {
                LoadTarget::Column(c) => Some(c.clone()),
                LoadTarget::Var(_) => None,
            })
            .collect();
        columns.extend(ld.set.iter().map(|(c, _)| c.clone()));
        let default = || Expr::Function { name: "DEFAULT".into(), args: Vec::new(), star: false, distinct: false };
        let mut values = Vec::new();
        for row in rows.into_iter().skip(ld.skip as usize) {
            let mut out = Vec::with_capacity(columns.len());
            let mut vars: Vec<(String, Value)> = Vec::new();
            let mut cols: Vec<(String, Value)> = Vec::new();
            for (i, tg) in targets.iter().enumerate() {
                let v = match row.get(i) {
                    None => None,
                    Some(None) => Some(Value::Null),
                    Some(Some(s)) => Some(Value::Text(s.clone())),
                };
                match tg {
                    LoadTarget::Var(n) => vars.push((n.to_lowercase(), v.unwrap_or(Value::Null))),
                    LoadTarget::Column(c) => {
                        let ty = t.col_index(c).map(|ci| t.columns[ci].ty);
                        // 空の欄は、文字以外の列では NULL にする（MySQL は 0 にして警告）
                        let v = match v {
                            Some(Value::Text(s)) if s.is_empty() && !matches!(ty, Some(DataType::Text) | None) => Some(Value::Null),
                            v => v,
                        };
                        if let Some(v) = &v {
                            cols.push((c.to_lowercase(), v.clone()));
                        }
                        out.push(match v {
                            Some(v) => Expr::Literal(v),
                            None => default(),
                        });
                    }
                }
            }
            for (_, e) in &ld.set {
                let mut e = e.clone();
                bind_load_values(&mut e, &vars, &cols);
                out.push(e);
            }
            values.push(out);
        }
        if values.is_empty() {
            return Ok(Output::Affected(0));
        }
        // LOCAL は重複を飛ばすのが既定（MySQL と同じ）
        let ignore = ld.ignore || (ld.local && !ld.replace);
        let replace = ld.replace;
        let (out, records, dups, _) =
            self.insert_counted(Insert { table: ld.table, columns: Some(columns), source: InsertSource::Values(values), replace, ignore, on_dup: None })?;
        // MySQL と同じ「Records・Deleted・Skipped・Warnings」（REPLACE は置き換えた数、それ以外は飛ばした数）
        let (deleted, skipped) = if replace { (dups, 0) } else { (0, dups) };
        self.session.info = Some(format!("Records: {records}  Deleted: {deleted}  Skipped: {skipped}  Warnings: {}", crate::eval::warning_count()));
        Ok(out)
    }
}

/// SET の式の @変数・列を、その行の値にする
fn bind_load_values(e: &mut Expr, vars: &[(String, Value)], cols: &[(String, Value)]) {
    match e {
        Expr::UserVar(n) => {
            if let Some((_, v)) = vars.iter().find(|(x, _)| *x == n.to_lowercase()) {
                *e = Expr::Literal(v.clone());
            }
        }
        Expr::Column { table: None, name } => {
            if let Some((_, v)) = cols.iter().find(|(x, _)| *x == name.to_lowercase()) {
                *e = Expr::Literal(v.clone());
            }
        }
        _ => {
            for c in e.children_mut() {
                bind_load_values(c, vars, cols);
            }
        }
    }
}

/// LOAD DATA の書き方の誤り
pub fn check_load(ld: &LoadData) -> Result<()> {
    if ld.lines_term.is_empty() {
        return exec_err("LINES TERMINATED BY に空の文字列は使えません");
    }
    if ld.fields_term.is_empty() && ld.enclosed.is_none() {
        return exec_err("FIELDS TERMINATED BY に空の文字列は使えません");
    }
    Ok(())
}
