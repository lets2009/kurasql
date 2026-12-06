//! 時刻：内部は UTC のマイクロ秒。読み書きはこのマシンの現地時間。
use std::time::{SystemTime, UNIX_EPOCH};

pub fn now_micros() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as i64)
        .unwrap_or(0)
}

/// その時刻（UTC 秒）での現地時間のずれ（秒）
fn local_offset(utc_secs: i64) -> i64 {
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

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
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

/// 現地時間で "2026-12-07 10:15:30"（端数があれば .123456 も）
pub fn format(micros: i64) -> String {
    let secs = micros.div_euclid(1_000_000);
    let us = micros.rem_euclid(1_000_000);
    let local = secs + local_offset(secs);
    let (y, m, d) = civil_from_days(local.div_euclid(86400));
    let s = local.rem_euclid(86400);
    let base = format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        s / 3600,
        s / 60 % 60,
        s % 60
    );
    if us == 0 {
        base
    } else {
        format!("{base}.{us:06}")
    }
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// "2026-12-01"、"2026-12-01 10:00"、"2026-12-01 10:00:00.5"、"2026-12-01T10:00:00+09:00" などを読む。
/// ずれ（+09:00 や Z）が無ければ現地時間とみなす。
pub fn parse(s: &str) -> Option<i64> {
    let s = s.trim();
    if !s.is_ascii() || s.len() < 10 {
        return None;
    }
    let date = &s[..10];
    let mut rest = &s[10..];
    let ds: Vec<&str> = date.split(['-', '/']).collect();
    if ds.len() != 3 {
        return None;
    }
    let (y, mo, d) = (num(ds[0])?, num(ds[1])?, num(ds[2])?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let days = days_from_civil(y, mo, d);
    if civil_from_days(days) != (y, mo, d) {
        return None; // 2 月 30 日など
    }

    // 時刻のずれ指定
    let mut offset: Option<i64> = None;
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

    let (mut h, mut mi, mut sec, mut us) = (0, 0, 0, 0);
    if !rest.is_empty() {
        let t = rest.strip_prefix(' ').or_else(|| rest.strip_prefix('T'))?;
        let (hms, frac) = match t.split_once('.') {
            Some((a, b)) => (a, Some(b)),
            None => (t, None),
        };
        let parts: Vec<&str> = hms.split(':').collect();
        if parts.len() < 2 || parts.len() > 3 {
            return None;
        }
        h = num(parts[0])?;
        mi = num(parts[1])?;
        if parts.len() == 3 {
            sec = num(parts[2])?;
        }
        if h > 23 || mi > 59 || sec > 59 {
            return None;
        }
        if let Some(f) = frac {
            if f.is_empty() || f.len() > 6 {
                return None;
            }
            us = num(f)? * 10i64.pow(6 - f.len() as u32);
        }
    }
    let naive = days * 86400 + h * 3600 + mi * 60 + sec;
    let secs = match offset {
        Some(o) => naive - o,
        None => {
            let o1 = local_offset(naive);
            let t = naive - o1;
            let o2 = local_offset(t);
            if o2 != o1 { naive - o2 } else { t }
        }
    };
    Some(secs * 1_000_000 + us)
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
    }
}
