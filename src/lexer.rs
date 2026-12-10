//! 字句解析：SQL の文字列をトークンに分ける。
use crate::error::{syntax_err, Result};
use std::fmt;

#[derive(Debug, Clone, PartialEq)]
pub enum Token {
    /// 名前やキーワード（日本語の名前も使える）
    Ident(String),
    /// `バッククォート` で囲んだ名前
    QIdent(String),
    Int(i64),
    Real(f64),
    /// 小数点のある数（DECIMAL として扱う）
    Dec(String),
    Str(String),
    /// X'0A0B' や 0x0A0B
    Hex(Vec<u8>),
    /// SELECT の直後の /*+ ... */（オプティマイザーのヒント。中身）
    Hint(String),
    LParen,
    RParen,
    Comma,
    /// : （ラベル）
    Colon,
    Semi,
    Star,
    Plus,
    Minus,
    Slash,
    Percent,
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
    Dot,
    Concat,
    Arrow,
    LongArrow,
    Amp,
    Pipe,
    Caret,
    Tilde,
    /// !（NOT。MySQL と同じく単項で、優先順位が高い）
    Bang,
    Shl,
    Shr,
    NullSafeEq,
    /// == と !==（文字を完全に一致で比べる。KuraSQL 独自）
    ExactEq,
    ExactNe,
    /// @名前（ユーザー変数）
    UserVar(String),
    /// @@名前・@@session.名前（システム変数）
    SysVar(String),
    /// :=
    Assign,
    /// ?（プリペアド文の値の場所）
    Param,
    Eof,
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Token::Ident(s) => f.write_str(s),
            Token::QIdent(s) => write!(f, "`{}`", s.replace('`', "``")),
            Token::Int(i) => write!(f, "{i}"),
            Token::Real(r) => write!(f, "{r}"),
            Token::Dec(d) => f.write_str(d),
            Token::Str(s) => write!(f, "'{}'", s.replace('\\', "\\\\").replace('\'', "''")),
            Token::Hex(b) => write!(f, "X'{}'", b.iter().map(|x| format!("{x:02X}")).collect::<String>()),
            Token::LParen => f.write_str("("),
            Token::RParen => f.write_str(")"),
            Token::Comma => f.write_str(","),
            Token::Semi => f.write_str(";"),
            Token::Star => f.write_str("*"),
            Token::Plus => f.write_str("+"),
            Token::Minus => f.write_str("-"),
            Token::Slash => f.write_str("/"),
            Token::Percent => f.write_str("%"),
            Token::Eq => f.write_str("="),
            Token::Ne => f.write_str("<>"),
            Token::Lt => f.write_str("<"),
            Token::Le => f.write_str("<="),
            Token::Gt => f.write_str(">"),
            Token::Ge => f.write_str(">="),
            Token::Dot => f.write_str("."),
            Token::Concat => f.write_str("||"),
            Token::Arrow => f.write_str("->"),
            Token::LongArrow => f.write_str("->>"),
            Token::Amp => f.write_str("&"),
            Token::Pipe => f.write_str("|"),
            Token::Caret => f.write_str("^"),
            Token::Tilde => f.write_str("~"),
            Token::Bang => f.write_str("!"),
            Token::Shl => f.write_str("<<"),
            Token::Shr => f.write_str(">>"),
            Token::NullSafeEq => f.write_str("<=>"),
            Token::ExactEq => f.write_str("=="),
            Token::ExactNe => f.write_str("!=="),
            Token::UserVar(v) => write!(f, "@{v}"),
            Token::SysVar(v) => write!(f, "@@{v}"),
            Token::Assign => f.write_str(":="),
            Token::Colon => f.write_str(":"),
            Token::Param => f.write_str("?"),
            Token::Eof => f.write_str("文の終わり"),
            Token::Hint(h) => write!(f, "/*+ {h} */"),
        }
    }
}

/// UTF-8 として読めないバイトを置く文字の先頭（私用の面の終わり近く）。
/// mysqldump の _binary '...' のように、SQL の文の中にバイナリの値がそのまま入っていることがあるため
const RAW_BASE: u32 = 0x10FE00;

/// 受け取った SQL のバイト列を文字列にする。UTF-8 として読めないバイトは、1 バイトずつ私用の文字に置く
pub fn decode_sql(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len());
    let mut rest = b;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                out.push_str(s);
                return out;
            }
            Err(e) => {
                let ok = e.valid_up_to();
                out.push_str(std::str::from_utf8(&rest[..ok]).unwrap_or_default());
                let bad = e.error_len().unwrap_or(rest.len() - ok);
                for &x in &rest[ok..ok + bad] {
                    out.push(char::from_u32(RAW_BASE + x as u32).unwrap_or('\u{FFFD}'));
                }
                rest = &rest[ok + bad..];
            }
        }
    }
}

/// decode_sql の逆：私用の文字に置いたバイトを元に戻す（バイナリの値に入れるとき）
pub fn raw_bytes(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.len());
    for c in s.chars() {
        let u = c as u32;
        if (RAW_BASE..RAW_BASE + 256).contains(&u) {
            out.push((u - RAW_BASE) as u8);
        } else {
            let mut b = [0u8; 4];
            out.extend_from_slice(c.encode_utf8(&mut b).as_bytes());
        }
    }
    out
}

pub fn tokenize(src: &str) -> Result<Vec<Token>> {
    Ok(tokenize_spans(src)?.0)
}

/// トークンごとの元の文字の範囲（文字の番号。始まり, 終わり）
pub type Spans = Vec<(usize, usize)>;

/// トークンと、それぞれの元の文字の範囲
pub fn tokenize_spans(src: &str) -> Result<(Vec<Token>, Spans)> {
    let cs: Vec<char> = src.chars().collect();
    let n = cs.len();
    let mut i = 0;
    let mut out = Vec::new();
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut st = 0;
    let at = |k: usize| -> char { if k < n { cs[k] } else { '\0' } };
    // 版つきコメント /*!40101 ... */ の中にいるか（中身は SQL として読む。mysqldump が使う）
    let mut in_versioned = false;

    while i < n {
        // 前の回で足したトークンの範囲を記録する
        while spans.len() < out.len() {
            spans.push((st, i));
        }
        st = i;
        let c = cs[i];
        if c.is_whitespace() {
            i += 1;
            continue;
        }
        // コメント
        if (c == '-' && at(i + 1) == '-') || c == '#' {
            while i < n && cs[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if in_versioned && c == '*' && at(i + 1) == '/' {
            in_versioned = false;
            i += 2;
            continue;
        }
        // /*!版 ... */：MySQL の版が「版」以上なら中身を実行する（KuraSQL は 8.0.36 として振る舞う）
        if c == '/' && at(i + 1) == '*' && at(i + 2) == '!' && !in_versioned {
            let mut j = i + 3;
            while j < n && j < i + 9 && cs[j].is_ascii_digit() {
                j += 1;
            }
            let digits: String = cs[i + 3..j].iter().collect();
            let ok = match digits.len() {
                0 => true,
                // 999999 は KuraSQL だけが読む印（MySQL は版が新しすぎて読み飛ばす。SHOW CREATE TABLE の HISTORY=OFF など）
                5 | 6 => digits.parse::<u32>().is_ok_and(|v| v <= 80036 || v == 999_999),
                _ => false,
            };
            if ok {
                in_versioned = true;
                i = j;
                continue;
            }
        }
        // SELECT /*+ MAX_EXECUTION_TIME(1000) */：ヒントとして渡す（ほかの場所の /*+ */ はコメント）
        if c == '/' && at(i + 1) == '*' && at(i + 2) == '+' && matches!(out.last(), Some(Token::Ident(k)) if k.eq_ignore_ascii_case("SELECT")) {
            let st = i + 3;
            let mut j = st;
            while j < n && !(cs[j] == '*' && at(j + 1) == '/') {
                j += 1;
            }
            if j >= n {
                return syntax_err("/*+ コメントが閉じられていません");
            }
            out.push(Token::Hint(cs[st..j].iter().collect::<String>().trim().to_string()));
            i = j + 2;
            continue;
        }
        if c == '/' && at(i + 1) == '*' {
            i += 2;
            while i < n && !(cs[i] == '*' && at(i + 1) == '/') {
                i += 1;
            }
            if i >= n {
                return syntax_err("/* コメントが閉じられていません");
            }
            i += 2;
            continue;
        }
        // @変数・@@システム変数
        if c == '@' {
            let sys = at(i + 1) == '@';
            let mut j = i + if sys { 2 } else { 1 };
            let name: String = if !sys && matches!(at(j), '\'' | '"' | '`') {
                let q = cs[j];
                j += 1;
                let st = j;
                while j < n && cs[j] != q {
                    j += 1;
                }
                if j >= n {
                    return syntax_err("@ の後の名前が閉じられていません");
                }
                let nm: String = cs[st..j].iter().collect();
                j += 1;
                nm
            } else {
                let st = j;
                while j < n && (cs[j].is_alphanumeric() || matches!(cs[j], '_' | '.' | '$')) {
                    j += 1;
                }
                cs[st..j].iter().collect()
            };
            if name.is_empty() {
                return syntax_err("@ の後に名前が必要です");
            }
            out.push(if sys { Token::SysVar(name) } else { Token::UserVar(name) });
            i = j;
            continue;
        }
        if c == ':' && at(i + 1) == '=' {
            out.push(Token::Assign);
            i += 2;
            continue;
        }
        // ラベル（名前: BEGIN ... END 名前）
        if c == ':' {
            out.push(Token::Colon);
            i += 1;
            continue;
        }
        if c == '?' {
            out.push(Token::Param);
            i += 1;
            continue;
        }
        // 2 進：B'0101' / 0b0101（バイト列。上の桁から 8 ビットずつ）
        if ((c == 'b' || c == 'B') && at(i + 1) == '\'') || (c == '0' && at(i + 1) == 'b' && matches!(at(i + 2), '0' | '1')) {
            let quoted = c != '0';
            let st = i + 2;
            let mut j = st;
            while j < n && (if quoted { cs[j] != '\'' } else { matches!(cs[j], '0' | '1') }) {
                j += 1;
            }
            if quoted && j >= n {
                return syntax_err("B'...' が閉じられていません");
            }
            let bits: String = cs[st..j].iter().collect();
            if !bits.chars().all(|x| x == '0' || x == '1') {
                return syntax_err(format!("B'{bits}' は 0 と 1 で書いてください"));
            }
            let pad = (8 - bits.len() % 8) % 8;
            let full = format!("{}{bits}", "0".repeat(pad));
            let bytes: Vec<u8> = full.as_bytes().chunks(8).map(|ch| ch.iter().fold(0u8, |a, b| (a << 1) | (b - b'0'))).collect();
            out.push(Token::Hex(bytes));
            i = if quoted { j + 1 } else { j };
            continue;
        }
        // 16 進：X'0A0B' / 0x0A0B
        if (c == 'x' || c == 'X') && at(i + 1) == '\'' {
            let st = i + 2;
            let mut j = st;
            while j < n && cs[j] != '\'' {
                j += 1;
            }
            if j >= n {
                return syntax_err("X'...' が閉じられていません");
            }
            let h: String = cs[st..j].iter().collect();
            out.push(Token::Hex(hex_bytes(&h)?));
            i = j + 1;
            continue;
        }
        if c == '0' && (at(i + 1) == 'x' || at(i + 1) == 'X') && at(i + 2).is_ascii_hexdigit() {
            let st = i + 2;
            let mut j = st;
            while j < n && cs[j].is_ascii_hexdigit() {
                j += 1;
            }
            let h: String = cs[st..j].iter().collect();
            out.push(Token::Hex(hex_bytes(&h)?));
            i = j;
            continue;
        }
        // 数
        if c.is_ascii_digit() || (c == '.' && at(i + 1).is_ascii_digit()) {
            let start = i;
            let mut is_real = false;
            while i < n && cs[i].is_ascii_digit() {
                i += 1;
            }
            if at(i) == '.' {
                is_real = true;
                i += 1;
                while i < n && cs[i].is_ascii_digit() {
                    i += 1;
                }
            }
            if matches!(at(i), 'e' | 'E')
                && (at(i + 1).is_ascii_digit()
                    || (matches!(at(i + 1), '+' | '-') && at(i + 2).is_ascii_digit()))
            {
                is_real = true;
                i += 2;
                while i < n && cs[i].is_ascii_digit() {
                    i += 1;
                }
            }
            let s: String = cs[start..i].iter().collect();
            if is_real && s.contains(['e', 'E']) {
                out.push(Token::Real(s.parse().unwrap()));
            } else if is_real {
                out.push(Token::Dec(s));
            } else {
                match s.parse::<i64>() {
                    Ok(v) => out.push(Token::Int(v)),
                    // 整数に入らない大きな数は DECIMAL
                    Err(_) => out.push(Token::Dec(s)),
                }
            }
            continue;
        }
        // 文字列
        if c == '\'' || c == '"' {
            let q = c;
            i += 1;
            let mut s = String::new();
            loop {
                if i >= n {
                    return syntax_err("文字列が閉じられていません");
                }
                let ch = cs[i];
                if ch == q {
                    if at(i + 1) == q {
                        s.push(q);
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                if ch == '\\' && i + 1 < n {
                    let e = cs[i + 1];
                    // MySQL と同じく \% と \_ は LIKE のためにそのまま残す
                    if e == '%' || e == '_' {
                        s.push('\\');
                    }
                    s.push(match e {
                        'n' => '\n',
                        't' => '\t',
                        'r' => '\r',
                        '0' => '\0',
                        other => other,
                    });
                    i += 2;
                    continue;
                }
                s.push(ch);
                i += 1;
            }
            out.push(Token::Str(s));
            continue;
        }
        // `名前`
        if c == '`' {
            i += 1;
            let mut s = String::new();
            loop {
                if i >= n {
                    return syntax_err("` が閉じられていません");
                }
                if cs[i] == '`' {
                    if at(i + 1) == '`' {
                        s.push('`');
                        i += 2;
                        continue;
                    }
                    i += 1;
                    break;
                }
                s.push(cs[i]);
                i += 1;
            }
            out.push(Token::QIdent(s));
            continue;
        }
        // 名前・キーワード
        if c.is_alphabetic() || c == '_' {
            let start = i;
            while i < n && (cs[i].is_alphanumeric() || cs[i] == '_') {
                i += 1;
            }
            out.push(Token::Ident(cs[start..i].iter().collect()));
            continue;
        }
        // 記号
        let three: String = [c, at(i + 1), at(i + 2)].iter().collect();
        if three == "!==" {
            out.push(Token::ExactNe);
            i += 3;
            continue;
        }
        if three == "<=>" || three == "->>" {
            out.push(if three == "<=>" { Token::NullSafeEq } else { Token::LongArrow });
            i += 3;
            continue;
        }
        let two: String = [c, at(i + 1)].iter().collect();
        let (tok, len) = match two.as_str() {
            "->" => (Token::Arrow, 2),
            "<<" => (Token::Shl, 2),
            ">>" => (Token::Shr, 2),
            "&&" => (Token::Ident("AND".into()), 2),
            "<=" => (Token::Le, 2),
            ">=" => (Token::Ge, 2),
            "<>" | "!=" => (Token::Ne, 2),
            "==" => (Token::ExactEq, 2),
            "||" => (Token::Concat, 2),
            _ => match c {
                '(' => (Token::LParen, 1),
                ')' => (Token::RParen, 1),
                ',' => (Token::Comma, 1),
                ';' => (Token::Semi, 1),
                '*' => (Token::Star, 1),
                '+' => (Token::Plus, 1),
                '-' => (Token::Minus, 1),
                '/' => (Token::Slash, 1),
                '%' => (Token::Percent, 1),
                '=' => (Token::Eq, 1),
                '<' => (Token::Lt, 1),
                '>' => (Token::Gt, 1),
                '.' => (Token::Dot, 1),
                '&' => (Token::Amp, 1),
                '|' => (Token::Pipe, 1),
                '^' => (Token::Caret, 1),
                '~' => (Token::Tilde, 1),
                '!' => (Token::Bang, 1),
                _ => return syntax_err(format!("使えない文字 '{c}' があります")),
            },
        };
        out.push(tok);
        i += len;
    }
    while spans.len() < out.len() {
        spans.push((st, i));
    }
    out.push(Token::Eof);
    spans.push((n, n));
    Ok((out, spans))
}

fn hex_bytes(h: &str) -> Result<Vec<u8>> {
    let h = if h.len() % 2 == 1 { format!("0{h}") } else { h.to_string() };
    (0..h.len())
        .step_by(2)
        .map(|k| u8::from_str_radix(&h[k..k + 2], 16).or_else(|_| syntax_err(format!("16 進の書き方が正しくありません（{h}）"))))
        .collect()
}
