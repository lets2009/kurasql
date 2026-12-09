//! 日付・時刻の関数
use crate::error::{exec_err, Result};
use crate::time::{self, civil_from_days, days_from_civil, days_in_month, DAY_US, SEC_US};
use crate::value::{DataType, Value};

const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
    "December",
];
const DAYS: [&str; 7] = ["Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday", "Sunday"];

/// 日時として読む（DATE は 0 時、TIME は今日の日付）。NULL は None。
pub fn to_dt(v: &Value) -> Result<Option<i64>> {
    Ok(match v {
        Value::Null => None,
        Value::DateTime(n) => Some(*n),
        Value::Date(d) => Some(d * DAY_US),
        Value::Time(t) => Some(time::now_local().div_euclid(DAY_US) * DAY_US + t),
        // 読めない日付（'2026-02-30' など）は NULL と警告 1292（MySQL と同じ。書き込みの値で厳格モードならエラー）
        Value::Text(s) => match time::parse_datetime(s) {
            Some(n) => Some(n),
            None => {
                crate::eval::warn_or_fail(format!("Incorrect datetime value: '{s}'（日付として読めません）"))?;
                None
            }
        },
        Value::Int(i) if *i >= 10000101 => {
            // 20261207 のような数
            match time::parse_datetime(&i.to_string()) {
                Some(n) => Some(n),
                None => {
                    crate::eval::warn_or_fail(format!("Incorrect datetime value: '{i}'（日付として読めません）"))?;
                    None
                }
            }
        }
        Value::Int(_) | Value::Real(_) | Value::Decimal(_) => {
            crate::eval::warn_or_fail(format!("Incorrect datetime value: '{}'（日付として読めません）", v.to_sql()))?;
            None
        }
        v => return exec_err(format!("{} は日付ではありません", v.to_sql())),
    })
}

/// 日付の無い時刻か（TIME の値、'10:00:00'・'-1:30' のような文字列）
fn is_time_like(v: &Value) -> bool {
    match v {
        Value::Time(_) => true,
        Value::Text(t) => {
            let t = t.trim();
            t.contains(':') && !t.contains('-') || t.starts_with('-') && !t[1..].contains('-') && t.contains(':')
        }
        _ => false,
    }
}

pub fn to_time(v: &Value) -> Result<Option<i64>> {
    Ok(match v {
        Value::Null => None,
        Value::Time(t) => Some(*t),
        Value::DateTime(n) => Some(n.rem_euclid(DAY_US)),
        Value::Date(_) => Some(0),
        Value::Text(s) => match time::parse_time(s).or_else(|| time::parse_datetime(s).map(|n| n.rem_euclid(DAY_US))) {
            Some(t) => Some(t),
            None => return exec_err(format!("'{s}' は時刻として読めません")),
        },
        v => return exec_err(format!("{} は時刻ではありません", v.to_sql())),
    })
}

fn is_date_only(v: &Value) -> bool {
    match v {
        Value::Date(_) => true,
        Value::Text(s) => !s.contains(':'),
        _ => false,
    }
}

fn unit_us(unit: &str) -> Option<i64> {
    Some(match unit {
        "MICROSECOND" => 1,
        "SECOND" => SEC_US,
        "MINUTE" => 60 * SEC_US,
        "HOUR" => 3600 * SEC_US,
        "DAY" => DAY_US,
        "WEEK" => 7 * DAY_US,
        _ => return None,
    })
}

fn unit_months(unit: &str) -> Option<i64> {
    Some(match unit {
        "MONTH" => 1,
        "QUARTER" => 3,
        "YEAR" => 12,
        _ => return None,
    })
}

/// 複合単位の部品（大きい順）
fn compound_unit(unit: &str) -> Option<Vec<&'static str>> {
    let all = ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND", "MICROSECOND"];
    let (a, b) = unit.split_once('_')?;
    let i = all.iter().position(|x| *x == a)?;
    let j = all.iter().position(|x| *x == b)?;
    let ok = match a {
        "YEAR" => b == "MONTH",
        "MONTH" => false,
        _ => j > i && i >= 2,
    };
    ok.then(|| all[i..=j].to_vec())
}

/// '1 2:30' のような量を、部品ごとの数にする（足りない分は左が 0）
fn compound_amount(n: &Value, parts: &[&str]) -> Result<(bool, Vec<i64>)> {
    let s = n.to_string();
    let t = s.trim();
    let (neg, t) = match t.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, t),
    };
    let mut nums: Vec<i64> = Vec::new();
    let mut cur = String::new();
    let mut frac = false;
    let mut last_frac = false;
    for c in t.chars().chain(std::iter::once(' ')) {
        if c.is_ascii_digit() {
            cur.push(c);
        } else {
            if !cur.is_empty() {
                nums.push(cur.parse().map_err(|_| crate::error::DbError::Exec(format!("INTERVAL の量 {s} が大きすぎます")))?);
                last_frac = frac;
                cur.clear();
            }
            frac = c == '.';
        }
    }
    // MICROSECOND の部品は、小数点の後ろなら 6 桁にそろえる（'1.5' SECOND_MICROSECOND は 1.5 秒）
    if parts.last() == Some(&"MICROSECOND") && last_frac {
        let digits = t.rsplit('.').next().unwrap_or("").chars().take_while(|c| c.is_ascii_digit()).count() as u32;
        if let Some(x) = nums.last_mut()
            && digits < 6
        {
            *x *= 10i64.pow(6 - digits);
        }
    }
    if nums.len() > parts.len() {
        return exec_err(format!("INTERVAL の量 {s} が単位 {} と合いません", parts.join("_")));
    }
    let mut out = vec![0; parts.len() - nums.len()];
    out.extend(nums);
    Ok((neg, out))
}

fn add_months(dt: i64, months: i64) -> i64 {
    let days = dt.div_euclid(DAY_US);
    let rest = dt.rem_euclid(DAY_US);
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m - 1) + months;
    let (ny, nm) = (total.div_euclid(12), total.rem_euclid(12) + 1);
    let nd = d.min(days_in_month(ny, nm));
    days_from_civil(ny, nm, nd) * DAY_US + rest
}

fn int_amount(n: &Value) -> Result<i64> {
    Ok(match n.clone().coerce(DataType::Int) {
        Some(Value::Int(i)) => i,
        _ => return exec_err(format!("INTERVAL の量 {} は数ではありません", n.to_sql())),
    })
}

/// 日付に INTERVAL を足す（sign が -1 なら引く）
pub fn add_interval(v: &Value, n: &Value, unit: &str, sign: i64) -> Result<Value> {
    if v.is_null() || n.is_null() {
        return Ok(Value::Null);
    }
    let unit = unit.to_ascii_uppercase();
    if let Value::Time(t) = v
        && let Some(u) = unit_us(&unit)
        && u < DAY_US
    {
        return Ok(Value::Time(t + sign * int_amount(n)? * u));
    }
    let Some(dt) = to_dt(v)? else { return Ok(Value::Null) };
    let out = if let Some(u) = unit_us(&unit) {
        let amount = if unit == "SECOND" {
            // 1.5 秒のような小数も使える
            match n.clone().coerce(DataType::Real) {
                Some(Value::Real(r)) => (r * SEC_US as f64).round() as i64,
                _ => int_amount(n)? * u,
            }
        } else {
            int_amount(n)? * u
        };
        dt + sign * amount
    } else if let Some(m) = unit_months(&unit) {
        add_months(dt, sign * int_amount(n)? * m)
    } else if let Some(parts) = compound_unit(&unit) {
        // '1 2' DAY_HOUR・'1:30' HOUR_MINUTE・'2-6' YEAR_MONTH など
        let (neg, nums) = compound_amount(n, &parts)?;
        let sign = if neg { -sign } else { sign };
        if unit == "YEAR_MONTH" {
            add_months(dt, sign * (nums[0] * 12 + nums[1]))
        } else {
            let us: i64 = parts.iter().zip(&nums).map(|(p, x)| x * unit_us(p).unwrap()).sum();
            dt + sign * us
        }
    } else {
        return exec_err(format!("INTERVAL の単位 {unit} は使えません（YEAR・MONTH・DAY・HOUR・MINUTE・SECOND など）"));
    };
    let day_unit = unit_months(&unit).is_some() || matches!(unit.as_str(), "DAY" | "WEEK" | "YEAR_MONTH");
    Ok(if is_date_only(v) && day_unit {
        Value::Date(out.div_euclid(DAY_US))
    } else {
        Value::DateTime(out)
    })
}

/// TIMESTAMPDIFF(単位, a, b)：b - a
pub fn timestamp_diff(unit: &str, a: &Value, b: &Value) -> Result<Value> {
    let (Some(x), Some(y)) = (to_dt(a)?, to_dt(b)?) else { return Ok(Value::Null) };
    let unit = unit.to_ascii_uppercase();
    if let Some(u) = unit_us(&unit) {
        return Ok(Value::Int((y - x) / u));
    }
    let Some(per) = unit_months(&unit) else {
        return exec_err(format!("TIMESTAMPDIFF の単位 {unit} は使えません"));
    };
    let (ya, ma, da) = civil_from_days(x.div_euclid(DAY_US));
    let (yb, mb, db) = civil_from_days(y.div_euclid(DAY_US));
    let mut months = (yb * 12 + mb) - (ya * 12 + ma);
    // MySQL と同じく「日と時刻」が届いていなければ 1 減らす（1/31 → 2/28 は 0 か月）
    let (ka, kb) = ((da, x.rem_euclid(DAY_US)), (db, y.rem_euclid(DAY_US)));
    if months > 0 && kb < ka {
        months -= 1;
    } else if months < 0 && kb > ka {
        months += 1;
    }
    Ok(Value::Int(months / per))
}

/// 月曜 = 0
fn weekday(days: i64) -> i64 {
    (days + 3).rem_euclid(7)
}

/// 週の数え方の印（MySQL と同じ）：月曜始まり・年をまたいで数える・最初の週は週の始めの曜日を含む週
const WEEK_MONDAY_FIRST: i64 = 1;
const WEEK_YEAR: i64 = 2;
const WEEK_FIRST_WEEKDAY: i64 = 4;

/// WEEK のモード（0〜7）を週の数え方の印にする
fn week_mode(mode: i64) -> i64 {
    let mut f = mode & 7;
    if f & WEEK_MONDAY_FIRST == 0 {
        f ^= WEEK_FIRST_WEEKDAY;
    }
    f
}

/// 週の番号と、その週の属する年（MySQL の calc_week と同じ）
fn calc_week(days: i64, behaviour: i64) -> (i64, i64) {
    let (y, m, d) = civil_from_days(days);
    let mut first = days_from_civil(y, 1, 1);
    let monday_first = behaviour & WEEK_MONDAY_FIRST != 0;
    let mut week_year = behaviour & WEEK_YEAR != 0;
    let first_weekday = behaviour & WEEK_FIRST_WEEKDAY != 0;
    let mut wd = if monday_first { weekday(first) } else { (weekday(first) + 1) % 7 };
    let mut year = y;
    let year_days = |y: i64| days_from_civil(y + 1, 1, 1) - days_from_civil(y, 1, 1);
    if m == 1 && d <= 7 - wd {
        if !week_year && ((first_weekday && wd != 0) || (!first_weekday && wd >= 4)) {
            return (0, year);
        }
        week_year = true;
        year -= 1;
        let n = year_days(year);
        first -= n;
        wd = (wd + 53 * 7 - n) % 7;
    }
    let n = if (first_weekday && wd != 0) || (!first_weekday && wd >= 4) { days - (first + (7 - wd)) } else { days - (first - wd) };
    if week_year && n >= 52 * 7 {
        let w = (wd + year_days(year)) % 7;
        if (!first_weekday && w < 4) || (first_weekday && w == 0) {
            return (1, year + 1);
        }
    }
    (n / 7 + 1, year)
}

/// WEEK(日付, モード)
fn week(days: i64, mode: i64) -> i64 {
    calc_week(days, week_mode(mode)).0
}

/// YEARWEEK(日付, モード)：年 × 100 + 週
fn year_week(days: i64, mode: i64) -> i64 {
    let (w, y) = calc_week(days, week_mode(mode) | WEEK_YEAR);
    y * 100 + w
}

fn ordinal(d: i64) -> String {
    let suf = match (d % 10, d % 100) {
        (1, x) if x != 11 => "st",
        (2, x) if x != 12 => "nd",
        (3, x) if x != 13 => "rd",
        _ => "th",
    };
    format!("{d}{suf}")
}

/// DATE_FORMAT の書式（%Y-%m-%d %H:%i:%s など）
pub fn date_format(dt: i64, fmt: &str) -> String {
    let days = dt.div_euclid(DAY_US);
    let rest = dt.rem_euclid(DAY_US);
    let (y, m, d) = civil_from_days(days);
    let secs = rest / SEC_US;
    let (h, mi, s, us) = (secs / 3600, secs / 60 % 60, secs % 60, rest % SEC_US);
    let h12 = if h % 12 == 0 { 12 } else { h % 12 };
    let wd = weekday(days);
    let mut out = String::new();
    let mut it = fmt.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let Some(f) = it.next() else { break };
        let piece = match f {
            'Y' => format!("{y:04}"),
            'y' => format!("{:02}", y.rem_euclid(100)),
            'm' => format!("{m:02}"),
            'c' => m.to_string(),
            'M' => MONTHS[(m - 1) as usize].to_string(),
            'b' => MONTHS[(m - 1) as usize][..3].to_string(),
            'd' => format!("{d:02}"),
            'e' => d.to_string(),
            'D' => ordinal(d),
            'H' => format!("{h:02}"),
            'k' => h.to_string(),
            'h' | 'I' => format!("{h12:02}"),
            'l' => h12.to_string(),
            'i' => format!("{mi:02}"),
            's' | 'S' => format!("{s:02}"),
            'f' => format!("{us:06}"),
            'p' => (if h < 12 { "AM" } else { "PM" }).to_string(),
            'T' => format!("{h:02}:{mi:02}:{s:02}"),
            'r' => format!("{h12:02}:{mi:02}:{s:02} {}", if h < 12 { "AM" } else { "PM" }),
            'W' => DAYS[wd as usize].to_string(),
            'a' => DAYS[wd as usize][..3].to_string(),
            'w' => ((wd + 1) % 7).to_string(),
            'j' => format!("{:03}", days - days_from_civil(y, 1, 1) + 1),
            'U' => format!("{:02}", calc_week(days, WEEK_FIRST_WEEKDAY).0),
            'u' => format!("{:02}", calc_week(days, WEEK_MONDAY_FIRST).0),
            'V' => format!("{:02}", calc_week(days, WEEK_YEAR | WEEK_FIRST_WEEKDAY).0),
            'v' => format!("{:02}", calc_week(days, WEEK_YEAR | WEEK_MONDAY_FIRST).0),
            'X' => format!("{:04}", calc_week(days, WEEK_YEAR | WEEK_FIRST_WEEKDAY).1),
            'x' => format!("{:04}", calc_week(days, WEEK_YEAR | WEEK_MONDAY_FIRST).1),
            c => c.to_string(),
        };
        out.push_str(&piece);
    }
    out
}

/// STR_TO_DATE：書式に合わせて読む。時刻の指定が無ければ DATE を返す
pub fn str_to_date(s: &str, fmt: &str) -> Option<Value> {
    let sc: Vec<char> = s.chars().collect();
    let mut i = 0;
    let (mut y, mut m, mut d, mut h, mut mi, mut sec, mut us) = (-1i64, 0i64, 0i64, 0i64, 0i64, 0i64, 0i64);
    let mut pm: Option<bool> = None;
    let mut has_time = false;
    let num = |i: &mut usize, max: usize| -> Option<i64> {
        let st = *i;
        while *i < sc.len() && *i - st < max && sc[*i].is_ascii_digit() {
            *i += 1;
        }
        if st == *i {
            return None;
        }
        sc[st..*i].iter().collect::<String>().parse().ok()
    };
    let mut it = fmt.chars();
    while let Some(c) = it.next() {
        if c != '%' {
            if sc.get(i) != Some(&c) {
                return None;
            }
            i += 1;
            continue;
        }
        match it.next()? {
            'Y' => y = num(&mut i, 4)?,
            'y' => {
                let v = num(&mut i, 2)?;
                y = if v < 70 { 2000 + v } else { 1900 + v };
            }
            'm' | 'c' => m = num(&mut i, 2)?,
            'd' | 'e' => d = num(&mut i, 2)?,
            'H' | 'k' | 'h' | 'I' | 'l' => {
                h = num(&mut i, 2)?;
                has_time = true;
            }
            'i' => {
                mi = num(&mut i, 2)?;
                has_time = true;
            }
            's' | 'S' => {
                sec = num(&mut i, 2)?;
                has_time = true;
            }
            'f' => {
                let st = i;
                let v = num(&mut i, 6)?;
                us = v * 10i64.pow(6 - (i - st) as u32);
                has_time = true;
            }
            'p' => {
                let w: String = sc.get(i..i + 2)?.iter().collect::<String>().to_ascii_uppercase();
                pm = Some(w == "PM");
                i += 2;
            }
            'T' => {
                h = num(&mut i, 2)?;
                if sc.get(i) != Some(&':') {
                    return None;
                }
                i += 1;
                mi = num(&mut i, 2)?;
                if sc.get(i) != Some(&':') {
                    return None;
                }
                i += 1;
                sec = num(&mut i, 2)?;
                has_time = true;
            }
            'M' | 'b' => {
                let rest: String = sc[i..].iter().collect::<String>().to_ascii_lowercase();
                let (k, name) = MONTHS.iter().enumerate().find_map(|(k, n)| {
                    let n = n.to_ascii_lowercase();
                    if rest.starts_with(&n) {
                        Some((k, n))
                    } else if rest.starts_with(&n[..3]) {
                        Some((k, n[..3].to_string()))
                    } else {
                        None
                    }
                })?;
                m = k as i64 + 1;
                i += name.len();
            }
            '%' => {
                if sc.get(i) != Some(&'%') {
                    return None;
                }
                i += 1;
            }
            _ => return None,
        }
    }
    if i != sc.len() {
        return None;
    }
    if let Some(p) = pm {
        h = h % 12 + if p { 12 } else { 0 };
    }
    // 日付の部分が無く時刻だけなら TIME（MySQL と同じ）
    if y < 0 && m == 0 && d == 0 {
        if !has_time || h > 838 || mi > 59 || sec > 59 {
            return None;
        }
        return Some(Value::Time((h * 3600 + mi * 60 + sec) * SEC_US + us));
    }
    // 月・日が足りない日付（'2026' を '%Y'）は、MySQL の既定（NO_ZERO_IN_DATE）と同じく NULL
    if y < 0 {
        y = 0;
    }
    if !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) || h > 23 || mi > 59 || sec > 59 {
        return None;
    }
    let days = days_from_civil(y, m, d);
    Some(if has_time {
        Value::DateTime(days * DAY_US + (h * 3600 + mi * 60 + sec) * SEC_US + us)
    } else {
        Value::Date(days)
    })
}

/// 日付から部分を取り出す（YEAR・MONTH・EXTRACT など）
pub fn part(unit: &str, v: &Value) -> Result<Value> {
    let unit = unit.to_ascii_uppercase();
    if matches!(unit.as_str(), "HOUR" | "MINUTE" | "SECOND" | "MICROSECOND") {
        let Some(t) = to_time(v)? else { return Ok(Value::Null) };
        let a = t.abs();
        let s = a / SEC_US;
        return Ok(Value::Int(match unit.as_str() {
            "HOUR" => s / 3600,
            "MINUTE" => s / 60 % 60,
            "SECOND" => s % 60,
            _ => a % SEC_US,
        }));
    }
    let Some(dt) = to_dt(v)? else { return Ok(Value::Null) };
    let days = dt.div_euclid(DAY_US);
    let (y, m, d) = civil_from_days(days);
    Ok(Value::Int(match unit.as_str() {
        "YEAR" => y,
        "MONTH" => m,
        "DAY" | "DAYOFMONTH" => d,
        "QUARTER" => (m - 1) / 3 + 1,
        "WEEK" => week(days, 0),
        "DAYOFWEEK" => (weekday(days) + 1) % 7 + 1,
        "WEEKDAY" => weekday(days),
        "DAYOFYEAR" => days - days_from_civil(y, 1, 1) + 1,
        "YEAR_MONTH" => y * 100 + m,
        _ => return exec_err(format!("日付の単位 {unit} は使えません")),
    }))
}

/// 日付の関数。当てはまらなければ None。
pub fn call(name: &str, vals: &[Value]) -> Option<Result<Value>> {
    let arg = |i: usize| vals.get(i).cloned().unwrap_or(Value::Null);
    let need = |n: usize| -> Result<()> {
        if vals.len() != n {
            exec_err(format!("{name} には引数が {n} つ必要です"))
        } else {
            Ok(())
        }
    };
    let fsp = |i: usize| -> i64 {
        match vals.get(i) {
            Some(Value::Int(f)) => (*f).clamp(0, 6),
            _ => 0,
        }
    };
    let round_fsp = |n: i64, f: i64| -> i64 {
        let unit = 10i64.pow(6 - f as u32);
        n - n.rem_euclid(unit)
    };
    let r: Result<Value> = (|| {
        Ok(match name {
            "NOW" | "CURRENT_TIMESTAMP" | "LOCALTIME" | "LOCALTIMESTAMP" | "SYSDATE" => {
                Value::DateTime(round_fsp(time::now_local(), fsp(0)))
            }
            "UTC_TIMESTAMP" => Value::DateTime(round_fsp(time::now_micros(), fsp(0))),
            "CURDATE" | "CURRENT_DATE" => Value::Date(time::now_local().div_euclid(DAY_US)),
            "UTC_DATE" => Value::Date(time::now_micros().div_euclid(DAY_US)),
            "CURTIME" | "CURRENT_TIME" => Value::Time(round_fsp(time::now_local().rem_euclid(DAY_US), fsp(0))),
            "UTC_TIME" => Value::Time(round_fsp(time::now_micros().rem_euclid(DAY_US), fsp(0))),
            "DATE" => {
                need(1)?;
                match to_dt(&arg(0))? {
                    Some(n) => Value::Date(n.div_euclid(DAY_US)),
                    None => Value::Null,
                }
            }
            "TIME" => {
                need(1)?;
                match to_time(&arg(0))? {
                    Some(t) => Value::Time(t),
                    None => Value::Null,
                }
            }
            "TIMESTAMP" => {
                need(1)?;
                match to_dt(&arg(0))? {
                    Some(n) => Value::DateTime(n),
                    None => Value::Null,
                }
            }
            "YEAR" | "MONTH" | "DAY" | "DAYOFMONTH" | "HOUR" | "MINUTE" | "SECOND" | "MICROSECOND" | "QUARTER"
            | "DAYOFWEEK" | "WEEKDAY" | "DAYOFYEAR" => {
                need(1)?;
                part(name, &arg(0))?
            }
            "WEEK" | "WEEKOFYEAR" => {
                let Some(dt) = to_dt(&arg(0))? else { return Ok(Value::Null) };
                let mode = if name == "WEEKOFYEAR" { 3 } else { match arg(1) { Value::Int(m) => m, _ => 0 } };
                Value::Int(week(dt.div_euclid(DAY_US), mode))
            }
            "YEARWEEK" => {
                let Some(dt) = to_dt(&arg(0))? else { return Ok(Value::Null) };
                let mode = match arg(1) {
                    Value::Int(m) => m,
                    _ => 0,
                };
                Value::Int(year_week(dt.div_euclid(DAY_US), mode))
            }
            "EXTRACT" => {
                need(2)?;
                part(&arg(0).to_string(), &arg(1))?
            }
            "LAST_DAY" => {
                need(1)?;
                let Some(dt) = to_dt(&arg(0))? else { return Ok(Value::Null) };
                let (y, m, _) = civil_from_days(dt.div_euclid(DAY_US));
                Value::Date(days_from_civil(y, m, days_in_month(y, m)))
            }
            "DAYNAME" | "MONTHNAME" => {
                need(1)?;
                let Some(dt) = to_dt(&arg(0))? else { return Ok(Value::Null) };
                let days = dt.div_euclid(DAY_US);
                let (_, m, _) = civil_from_days(days);
                Value::Text(if name == "DAYNAME" { DAYS[weekday(days) as usize] } else { MONTHS[(m - 1) as usize] }.into())
            }
            "DATEDIFF" => {
                need(2)?;
                match (to_dt(&arg(0))?, to_dt(&arg(1))?) {
                    (Some(a), Some(b)) => Value::Int(a.div_euclid(DAY_US) - b.div_euclid(DAY_US)),
                    _ => Value::Null,
                }
            }
            "TIMEDIFF" => {
                need(2)?;
                // 時刻どうし（'10:00:00' など日付の無いもの）は時刻の差
                if is_time_like(&arg(0)) && is_time_like(&arg(1)) {
                    return Ok(match (to_time(&arg(0))?, to_time(&arg(1))?) {
                        (Some(a), Some(b)) => Value::Time(a - b),
                        _ => Value::Null,
                    });
                }
                match (to_dt(&arg(0))?, to_dt(&arg(1))?) {
                    (Some(a), Some(b)) => Value::Time(a - b),
                    _ => Value::Null,
                }
            }
            "TIMESTAMPDIFF" => {
                need(3)?;
                timestamp_diff(&arg(0).to_string(), &arg(1), &arg(2))?
            }
            "TIMESTAMPADD" => {
                need(3)?;
                add_interval(&arg(2), &arg(1), &arg(0).to_string(), 1)?
            }
            "DATE_FORMAT" | "TIME_FORMAT" => {
                need(2)?;
                let dt = if name == "TIME_FORMAT" { to_time(&arg(0))? } else { to_dt(&arg(0))? };
                match dt {
                    // TIME_FORMAT：%H・%k は 24 時を超えても全部の時間（MySQL と同じ：'25:30:00' は 25）
                    Some(n) if !arg(1).is_null() && name == "TIME_FORMAT" => {
                        let a = n.abs();
                        let hours = a / (3600 * SEC_US);
                        let sign = if n < 0 { "-" } else { "" };
                        let fmt = arg(1).to_string();
                        let mut f2 = String::new();
                        let mut it = fmt.chars();
                        while let Some(c) = it.next() {
                            if c != '%' {
                                f2.push(c);
                                continue;
                            }
                            match it.next() {
                                Some('H') => f2.push_str(&format!("{sign}{hours:02}")),
                                Some('k') => f2.push_str(&format!("{sign}{hours}")),
                                Some(x) => {
                                    f2.push('%');
                                    f2.push(x);
                                }
                                None => {}
                            }
                        }
                        Value::Text(date_format(a % DAY_US, &f2))
                    }
                    Some(n) if !arg(1).is_null() => Value::Text(date_format(n, &arg(1).to_string())),
                    _ => Value::Null,
                }
            }
            "STR_TO_DATE" => {
                need(2)?;
                if arg(0).is_null() || arg(1).is_null() {
                    return Ok(Value::Null);
                }
                str_to_date(&arg(0).to_string(), &arg(1).to_string()).unwrap_or(Value::Null)
            }
            "UNIX_TIMESTAMP" => match vals.first() {
                None => Value::Int(time::now_micros() / SEC_US),
                Some(v) => match to_dt(v)? {
                    Some(n) => Value::Int(time::local_to_utc(n).div_euclid(SEC_US)),
                    None => Value::Null,
                },
            },
            "FROM_UNIXTIME" => {
                let Some(Value::Int(sec)) = vals.first().cloned().and_then(|v| v.coerce(DataType::Int)) else {
                    return Ok(Value::Null);
                };
                let dt = time::utc_to_local(sec * SEC_US);
                match vals.get(1) {
                    Some(f) => Value::Text(date_format(dt, &f.to_string())),
                    None => Value::DateTime(dt),
                }
            }
            "MAKEDATE" => {
                need(2)?;
                match (arg(0).coerce(DataType::Int), arg(1).coerce(DataType::Int)) {
                    (Some(Value::Int(y)), Some(Value::Int(n))) if n > 0 => Value::Date(days_from_civil(y, 1, 1) + n - 1),
                    _ => Value::Null,
                }
            }
            "MAKETIME" => {
                need(3)?;
                match (arg(0).coerce(DataType::Int), arg(1).coerce(DataType::Int), arg(2).coerce(DataType::Int)) {
                    (Some(Value::Int(h)), Some(Value::Int(m)), Some(Value::Int(s))) => {
                        Value::Time((h * 3600 + m * 60 + s) * SEC_US)
                    }
                    _ => Value::Null,
                }
            }
            "SEC_TO_TIME" => {
                need(1)?;
                match arg(0).coerce(DataType::Int) {
                    Some(Value::Int(s)) => Value::Time(s * SEC_US),
                    _ => Value::Null,
                }
            }
            "TIME_TO_SEC" => {
                need(1)?;
                match to_time(&arg(0))? {
                    Some(t) => Value::Int(t / SEC_US),
                    None => Value::Null,
                }
            }
            "TO_DAYS" => {
                need(1)?;
                match to_dt(&arg(0))? {
                    // MySQL は 0 年からの日数
                    Some(n) => Value::Int(n.div_euclid(DAY_US) + 719528),
                    None => Value::Null,
                }
            }
            "FROM_DAYS" => {
                need(1)?;
                match arg(0).coerce(DataType::Int) {
                    Some(Value::Int(n)) => Value::Date(n - 719528),
                    _ => Value::Null,
                }
            }
            "DATE_ADD" | "ADDDATE" | "DATE_SUB" | "SUBDATE" => {
                need(2)?;
                let sign = if name.ends_with("SUB") || name == "SUBDATE" { -1 } else { 1 };
                // ADDDATE(d, 3) は 3 日
                add_interval(&arg(0), &arg(1), "DAY", sign)?
            }
            "ADDTIME" | "SUBTIME" => {
                need(2)?;
                let sign = if name == "SUBTIME" { -1 } else { 1 };
                let Some(t) = to_time(&arg(1))? else { return Ok(Value::Null) };
                match arg(0) {
                    Value::Null => Value::Null,
                    Value::Time(a) => Value::Time(a + sign * t),
                    v if is_time_like(&v) => match to_time(&v)? {
                        Some(a) => Value::Time(a + sign * t),
                        None => Value::Null,
                    },
                    v => match to_dt(&v)? {
                        Some(n) => Value::DateTime(n + sign * t),
                        None => Value::Null,
                    },
                }
            }
            _ => return Err(crate::error::DbError::Exec(String::new())),
        })
    })();
    match r {
        Err(crate::error::DbError::Exec(m)) if m.is_empty() => None,
        r => Some(r),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(s: &str) -> Value {
        Value::Date(time::parse_date(s).unwrap())
    }
    #[test]
    fn intervals() {
        assert_eq!(add_interval(&d("2024-01-31"), &Value::Int(1), "MONTH", 1).unwrap().to_string(), "2024-02-29");
        assert_eq!(add_interval(&d("2026-12-31"), &Value::Int(1), "DAY", 1).unwrap().to_string(), "2027-01-01");
        assert_eq!(
            add_interval(&d("2026-12-07"), &Value::Int(90), "MINUTE", 1).unwrap().to_string(),
            "2026-12-07 01:30:00"
        );
        assert_eq!(timestamp_diff("MONTH", &d("2026-01-31"), &d("2026-02-28")).unwrap(), Value::Int(0));
        assert_eq!(timestamp_diff("MONTH", &d("2026-01-15"), &d("2026-03-15")).unwrap(), Value::Int(2));
        assert_eq!(timestamp_diff("YEAR", &d("2000-12-07"), &d("2026-12-06")).unwrap(), Value::Int(25));
        assert_eq!(date_format(time::parse_datetime("2026-12-07 15:04:05").unwrap(), "%Y年%m月%d日 %W %h:%i %p"), "2026年12月07日 Monday 03:04 PM");
        assert_eq!(str_to_date("07/12/2026", "%d/%m/%Y"), Some(d("2026-12-07")));
        assert_eq!(part("DAYOFWEEK", &d("2026-12-06")).unwrap(), Value::Int(1)); // 日曜
        assert_eq!(part("WEEKDAY", &d("2026-12-07")).unwrap(), Value::Int(0)); // 月曜
    }
}
