//! 時刻と日付。
//!
//! - 履歴の時刻は UTC のマイクロ秒で持つ
//! - DATE は 1970-01-01 からの日数、DATETIME は「現地時間をそのまま」のマイクロ秒、
//!   TIME は 0 時からのマイクロ秒（マイナスや 24 時間超えもある）
use std::time::{SystemTime, UNIX_EPOCH};

pub const SEC_US: i64 = 1_000_000;
pub const DAY_US: i64 = 86_400 * SEC_US;

pub fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// その時刻（UTC 秒）での現地時間のずれ（秒）
#[cfg(windows)]
pub(crate) fn local_offset(utc_secs: i64) -> i64 {
    // Windows には tm_gmtoff が無いので、現地の日時を秒に直して UTC との差を取る
    // SAFETY: localtime_s は渡した tm に書くだけ
    unsafe {
        let t = utc_secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_s(&mut tm, &t) != 0 {
            return 0;
        }
        let days = days_from_civil(tm.tm_year as i64 + 1900, tm.tm_mon as i64 + 1, tm.tm_mday as i64);
        days * 86_400 + tm.tm_hour as i64 * 3600 + tm.tm_min as i64 * 60 + tm.tm_sec as i64 - utc_secs
    }
}

#[cfg(unix)]
pub(crate) fn local_offset(utc_secs: i64) -> i64 {
    // SAFETY: localtime_r は渡した tm に書くだけ
    unsafe {
        let t = utc_secs as libc::time_t;
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&t, &mut tm).is_null() {
            0
        } else {
            tm.tm_gmtoff as i64
        }
    }
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

pub fn days_in_month(y: i64, m: i64) -> i64 {
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    days_from_civil(ny, nm, 1) - days_from_civil(y, m, 1)
}

/// UTC → 現地時間（そのままの値）
pub fn utc_to_local(utc_us: i64) -> i64 {
    utc_us + local_offset(utc_us.div_euclid(SEC_US)) * SEC_US
}

/// 現地時間（そのままの値）→ UTC
pub fn local_to_utc(naive_us: i64) -> i64 {
    let secs = naive_us.div_euclid(SEC_US);
    let us = naive_us.rem_euclid(SEC_US);
    let o1 = local_offset(secs);
    let t = secs - o1;
    let o2 = local_offset(t);
    (if o2 != o1 { secs - o2 } else { t }) * SEC_US + us
}

/// 今の現地時間
pub fn now_local() -> i64 {
    utc_to_local(now_micros())
}

// ---------- 表示 ----------

/// ゼロの日付（'0000-00-00'）を表す日。実在のどの日付よりも小さい（並べるといちばん前。MySQL と同じ）
pub const ZERO_DAYS: i64 = -50_000_000;
/// ゼロの日時（'0000-00-00 00:00:00'）
pub const ZERO_DT: i64 = ZERO_DAYS * DAY_US;

pub fn format_date(days: i64) -> String {
    if days == ZERO_DAYS {
        return "0000-00-00".into();
    }
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}")
}

fn frac(us: i64) -> String {
    if us == 0 { String::new() } else { format!(".{us:06}") }
}

/// 現地時間のそのままの値を "2026-12-07 10:15:30" に
pub fn format_datetime(naive_us: i64) -> String {
    if naive_us == ZERO_DT {
        return "0000-00-00 00:00:00".into();
    }
    let days = naive_us.div_euclid(DAY_US);
    let rest = naive_us.rem_euclid(DAY_US);
    let s = rest / SEC_US;
    format!(
        "{} {:02}:{:02}:{:02}{}",
        format_date(days),
        s / 3600,
        s / 60 % 60,
        s % 60,
        frac(rest % SEC_US)
    )
}

pub fn format_time(us: i64) -> String {
    let sign = if us < 0 { "-" } else { "" };
    let a = us.unsigned_abs() as i64;
    let s = a / SEC_US;
    format!("{sign}{:02}:{:02}:{:02}{}", s / 3600, s / 60 % 60, s % 60, frac(a % SEC_US))
}

/// 履歴の時刻（UTC）を現地時間で表示する
pub fn format(utc_us: i64) -> String {
    format_datetime(utc_to_local(utc_us))
}

// ---------- 読み取り ----------

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

fn parse_frac(f: &str) -> Option<i64> {
    if f.is_empty() || f.len() > 9 {
        return None;
    }
    let f = &f[..f.len().min(6)];
    Some(num(f)? * 10i64.pow(6 - f.len() as u32))
}

fn parse_date_part(date: &str) -> Option<i64> {
    let (y, mo, d) = if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) {
        (num(&date[..4])?, num(&date[4..6])?, num(&date[6..])?)
    } else {
        let ds: Vec<&str> = date.split(['-', '/', '.']).collect();
        if ds.len() != 3 {
            return None;
        }
        (num(ds[0])?, num(ds[1])?, num(ds[2])?)
    };
    // ゼロの日付
    if (y, mo, d) == (0, 0, 0) {
        return Some(ZERO_DAYS);
    }
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    if civil_from_days(days) != (y, mo, d) {
        return None; // 2 月 30 日など
    }
    Some(days)
}

/// "HH:MM[:SS[.ffffff]]" を 0 時からのマイクロ秒に
fn parse_clock(t: &str, max_hour: i64) -> Option<i64> {
    let (hms, fr) = match t.split_once('.') {
        Some((a, b)) => (a, parse_frac(b)?),
        None => (t, 0),
    };
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() < 2 || parts.len() > 3 {
        return None;
    }
    let h = num(parts[0])?;
    let mi = num(parts[1])?;
    let sec = if parts.len() == 3 { num(parts[2])? } else { 0 };
    if h > max_hour || mi > 59 || sec > 59 {
        return None;
    }
    Some((h * 3600 + mi * 60 + sec) * SEC_US + fr)
}

/// 日時を読む。(現地時間のそのままの値, 書かれていた時差（秒）)
fn parse_naive(s: &str) -> Option<(i64, Option<i64>)> {
    let s = s.trim();
    if !s.is_ascii() || s.len() < 8 {
        return None;
    }
    let split = s.find([' ', 'T']).unwrap_or(s.len());
    let days = parse_date_part(&s[..split])?;
    let mut rest = s[split..].trim_start_matches([' ', 'T']);
    let mut offset = None;
    if let Some(r) = rest.strip_suffix('Z') {
        offset = Some(0);
        rest = r;
    } else if rest.len() >= 6 {
        let tail = &rest[rest.len() - 6..];
        let sign = match tail.as_bytes()[0] {
            b'+' => 1,
            b'-' => -1,
            _ => 0,
        };
        if sign != 0 && tail.as_bytes()[3] == b':' {
            offset = Some(sign * (num(&tail[1..3])? * 3600 + num(&tail[4..6])? * 60));
            rest = &rest[..rest.len() - 6];
        }
    }
    let clock = if rest.is_empty() { 0 } else { parse_clock(rest, 23)? };
    if days == ZERO_DAYS {
        // ゼロの日時は 00:00:00 だけ。時差も付けない
        return (clock == 0).then_some((ZERO_DT, None));
    }
    Some((days * DAY_US + clock, offset))
}

/// 履歴の AS OF 用：時差が無ければ現地時間とみなし、UTC にする
pub fn parse(s: &str) -> Option<i64> {
    let (naive, off) = parse_naive(s)?;
    Some(match off {
        Some(o) => naive - o * SEC_US,
        None => local_to_utc(naive),
    })
}

/// DATETIME として読む（時差が書いてあれば現地時間に直す）
pub fn parse_datetime(s: &str) -> Option<i64> {
    let (naive, off) = parse_naive(s)?;
    Some(match off {
        Some(o) => utc_to_local(naive - o * SEC_US),
        None => naive,
    })
}

/// DATE として読む（時刻が付いていたら切り捨てる）
pub fn parse_date(s: &str) -> Option<i64> {
    Some(parse_datetime(s)?.div_euclid(DAY_US))
}

/// TIME として読む："10:15"、"-01:30:00"、"838:59:59"、"2 10:00:00"（2 日と 10 時間）
pub fn parse_time(s: &str) -> Option<i64> {
    let s = s.trim();
    let (neg, s) = match s.strip_prefix('-') {
        Some(r) => (true, r),
        None => (false, s),
    };
    let (days, clock) = match s.split_once(' ') {
        Some((d, c)) => (num(d)?, c),
        None => (0, s),
    };
    let v = if clock.contains(':') {
        days * DAY_US + parse_clock(clock, 838)?
    } else {
        // 101530 → 10:15:30
        let (body, fr) = match clock.split_once('.') {
            Some((a, b)) => (a, parse_frac(b)?),
            None => (clock, 0),
        };
        let n = num(body)?;
        let (h, mi, sec) = (n / 10000, n / 100 % 100, n % 100);
        if mi > 59 || sec > 59 {
            return None;
        }
        (h * 3600 + mi * 60 + sec) * SEC_US + fr
    };
    if v > 838 * 3600 * SEC_US + 59 * 60 * SEC_US + 59 * SEC_US + 999_999 {
        return None;
    }
    Some(if neg { -v } else { v })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip() {
        let t = parse("2026-12-07 10:15:30").unwrap();
        assert_eq!(format(t), "2026-12-07 10:15:30");
        let t = parse("2026-12-07 10:15:30.25").unwrap();
        assert_eq!(format(t), "2026-12-07 10:15:30.250000");
        assert_eq!(parse("2026-12-07T01:00:00Z"), parse("2026-12-07T10:00:00+09:00"));
        assert_eq!(parse("2026-02-30"), None);
        assert_eq!(parse("きのう"), None);
        assert_eq!(format_date(parse_date("2026-12-07 23:59").unwrap()), "2026-12-07");
        assert_eq!(format_date(parse_date("20240229").unwrap()), "2024-02-29");
        assert_eq!(format_time(parse_time("-01:30").unwrap()), "-01:30:00");
        assert_eq!(format_time(parse_time("2 10:00:00").unwrap()), "58:00:00");
        assert_eq!(format_time(parse_time("101530").unwrap()), "10:15:30");
        assert_eq!(days_in_month(2024, 2), 29);
    }
}
