//! 正確な小数（DECIMAL）。値 = m / 10^s。38 桁まで。
// add・sub などは、あふれたら None を返す（+ や - とは違う）ので標準の演算子にはしない
#![allow(clippy::should_implement_trait)]
use std::cmp::Ordering;
use std::fmt;

pub const MAX_SCALE: u8 = 30;
pub const MAX_PREC: u8 = 38;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Decimal {
    pub m: i128,
    pub s: u8,
}

fn pow10(n: u32) -> Option<i128> {
    10i128.checked_pow(n)
}

/// 割って、0.5 以上は 0 から遠い側へ丸める
fn div_round(n: i128, d: i128) -> i128 {
    let q = n / d;
    let r = n % d;
    if r != 0 && r.unsigned_abs() * 2 >= d.unsigned_abs() {
        q + if (n < 0) != (d < 0) { -1 } else { 1 }
    } else {
        q
    }
}

impl Decimal {
    pub fn new(m: i128, s: u8) -> Decimal {
        Decimal { m, s }
    }

    pub fn from_i64(i: i64) -> Decimal {
        Decimal { m: i as i128, s: 0 }
    }

    /// "12.340"、"-0.5"、"1e3" などを読む
    pub fn parse(text: &str) -> Option<Decimal> {
        let t = text.trim();
        let (mant, exp) = match t.find(['e', 'E']) {
            Some(p) => (&t[..p], t[p + 1..].parse::<i32>().ok()?),
            None => (t, 0),
        };
        let (neg, body) = match mant.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, mant.strip_prefix('+').unwrap_or(mant)),
        };
        let (ip, fp) = match body.split_once('.') {
            Some((a, b)) => (a, b),
            None => (body, ""),
        };
        if (ip.is_empty() && fp.is_empty()) || !ip.bytes().all(|b| b.is_ascii_digit()) || !fp.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let digits = format!("{ip}{fp}");
        let digits = digits.trim_start_matches('0');
        if digits.len() > MAX_PREC as usize {
            return None;
        }
        let mut m: i128 = if digits.is_empty() { 0 } else { digits.parse().ok()? };
        let mut s = fp.len() as i32 - exp;
        if s < 0 {
            m = m.checked_mul(pow10((-s) as u32)?)?;
            s = 0;
        }
        let mut d = Decimal { m: if neg { -m } else { m }, s: s.min(255) as u8 };
        if d.s > MAX_SCALE {
            d = d.rescale(MAX_SCALE)?;
        }
        Some(d)
    }

    pub fn from_f64(f: f64) -> Option<Decimal> {
        if !f.is_finite() {
            return None;
        }
        Decimal::parse(&format!("{f}"))
    }

    pub fn to_f64(self) -> f64 {
        self.to_string().parse().unwrap_or(f64::NAN)
    }

    /// 小数の桁数を変える（減らすときは四捨五入）
    pub fn rescale(self, s: u8) -> Option<Decimal> {
        if s >= self.s {
            Some(Decimal { m: self.m.checked_mul(pow10((s - self.s) as u32)?)?, s })
        } else {
            Some(Decimal { m: div_round(self.m, pow10((self.s - s) as u32)?), s })
        }
    }

    /// 桁数を変えても値が変わらないときだけ
    pub fn rescale_exact(self, s: u8) -> Option<Decimal> {
        let r = self.rescale(s)?;
        if r.cmp_dec(&self) == Ordering::Equal { Some(r) } else { None }
    }

    fn align(a: Decimal, b: Decimal) -> Option<(i128, i128, u8)> {
        let s = a.s.max(b.s);
        Some((a.rescale(s)?.m, b.rescale(s)?.m, s))
    }

    pub fn add(self, o: Decimal) -> Option<Decimal> {
        let (a, b, s) = Decimal::align(self, o)?;
        Some(Decimal { m: a.checked_add(b)?, s })
    }

    pub fn sub(self, o: Decimal) -> Option<Decimal> {
        self.add(o.neg())
    }

    pub fn mul(self, o: Decimal) -> Option<Decimal> {
        let d = Decimal { m: self.m.checked_mul(o.m)?, s: self.s + o.s };
        if d.s > MAX_SCALE { d.rescale(MAX_SCALE) } else { Some(d) }
    }

    /// 割り算。小数の桁は割られる数の桁 + extra（MySQL は +4）。0 で割ったら None。
    pub fn div(self, o: Decimal, extra: u8) -> Option<Decimal> {
        if o.m == 0 {
            return None;
        }
        let t = (self.s + extra).min(MAX_SCALE);
        let e = (t + o.s - self.s) as u32;
        let num = self.m.checked_mul(pow10(e)?)?;
        Some(Decimal { m: div_round(num, o.m), s: t })
    }

    pub fn rem(self, o: Decimal) -> Option<Decimal> {
        let (a, b, s) = Decimal::align(self, o)?;
        if b == 0 {
            return None;
        }
        Some(Decimal { m: a % b, s })
    }

    pub fn neg(self) -> Decimal {
        Decimal { m: -self.m, s: self.s }
    }

    pub fn abs(self) -> Decimal {
        Decimal { m: self.m.abs(), s: self.s }
    }

    pub fn is_zero(self) -> bool {
        self.m == 0
    }

    pub fn is_integral(self) -> bool {
        self.s == 0 || self.m % pow10(self.s as u32).unwrap_or(1) == 0
    }

    /// 整数に四捨五入
    pub fn round_i64(self) -> Option<i64> {
        i64::try_from(self.rescale(0)?.m).ok()
    }

    pub fn floor(self) -> i128 {
        let p = pow10(self.s as u32).unwrap_or(1);
        self.m.div_euclid(p)
    }

    pub fn ceil(self) -> i128 {
        -self.neg().floor()
    }

    /// d 桁目で丸める（d が負なら 10 の位などで丸める）。truncate なら切り捨て。
    pub fn round_to(self, d: i32, truncate: bool) -> Option<Decimal> {
        let keep = d.clamp(-38, MAX_SCALE as i32);
        if keep >= self.s as i32 {
            return Some(self);
        }
        let drop = (self.s as i32 - keep) as u32;
        let p = pow10(drop)?;
        let q = if truncate { self.m / p } else { div_round(self.m, p) };
        if keep >= 0 {
            Some(Decimal { m: q, s: keep as u8 })
        } else {
            Some(Decimal { m: q.checked_mul(pow10((-keep) as u32)?)?, s: 0 })
        }
    }

    /// 末尾の 0 を取る
    pub fn normalize(self) -> Decimal {
        let mut d = self;
        while d.s > 0 && d.m % 10 == 0 {
            d.m /= 10;
            d.s -= 1;
        }
        d
    }

    /// 整数部分の桁数
    pub fn int_digits(self) -> u32 {
        let ip = (self.m / pow10(self.s as u32).unwrap_or(1)).unsigned_abs();
        if ip == 0 { 0 } else { ip.to_string().len() as u32 }
    }

    pub fn cmp_dec(&self, o: &Decimal) -> Ordering {
        match Decimal::align(*self, *o) {
            Some((a, b, _)) => a.cmp(&b),
            None => self.to_f64().partial_cmp(&o.to_f64()).unwrap_or(Ordering::Equal),
        }
    }
}

impl fmt::Display for Decimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let neg = self.m < 0;
        let ds = self.m.unsigned_abs().to_string();
        let s = self.s as usize;
        let body = if s == 0 {
            ds
        } else {
            let padded = if ds.len() <= s { format!("{}{}", "0".repeat(s + 1 - ds.len()), ds) } else { ds };
            let (a, b) = padded.split_at(padded.len() - s);
            format!("{a}.{b}")
        };
        if neg { write!(f, "-{body}") } else { f.write_str(&body) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn d(s: &str) -> Decimal {
        Decimal::parse(s).unwrap()
    }
    #[test]
    fn basics() {
        assert_eq!(d("12.340").to_string(), "12.340");
        assert_eq!(d("-0.5").to_string(), "-0.5");
        assert_eq!(d("1e3").to_string(), "1000");
        assert_eq!(d("0.1").add(d("0.2")).unwrap().to_string(), "0.3");
        assert_eq!(d("7").div(d("2"), 4).unwrap().to_string(), "3.5000");
        assert_eq!(d("1").div(d("3"), 4).unwrap().to_string(), "0.3333");
        assert_eq!(d("2.675").rescale(2).unwrap().to_string(), "2.68");
        assert_eq!(d("-2.675").rescale(2).unwrap().to_string(), "-2.68");
        assert_eq!(d("1234.5").round_to(-2, false).unwrap().to_string(), "1200");
        assert_eq!(d("1.50").cmp_dec(&d("1.5")), Ordering::Equal);
        assert_eq!(d("-1.5").floor(), -2);
        assert_eq!(d("123.45").int_digits(), 3);
    }
}
