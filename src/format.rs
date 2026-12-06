//! 結果を表の形で表示する（日本語の幅も考える）
use crate::value::Value;

/// 画面上の幅（全角は 2）
pub fn display_width(s: &str) -> usize {
    s.chars()
        .map(|c| {
            let u = c as u32;
            let wide = matches!(u,
                0x1100..=0x115F
                | 0x2E80..=0x303E
                | 0x3041..=0x33FF
                | 0x3400..=0x4DBF
                | 0x4E00..=0x9FFF
                | 0xA000..=0xA4CF
                | 0xAC00..=0xD7A3
                | 0xF900..=0xFAFF
                | 0xFE30..=0xFE4F
                | 0xFF00..=0xFF60
                | 0xFFE0..=0xFFE6
                | 0x1F300..=0x1F64F
                | 0x1F900..=0x1F9FF
                | 0x20000..=0x3FFFD);
            if wide {
                2
            } else {
                1
            }
        })
        .sum()
}

fn pad(s: &str, w: usize, right: bool) -> String {
    let fill = " ".repeat(w.saturating_sub(display_width(s)));
    if right {
        format!("{fill}{s}")
    } else {
        format!("{s}{fill}")
    }
}

pub fn render_table(columns: &[String], rows: &[Vec<Value>]) -> String {
    let cells: Vec<Vec<String>> = rows
        .iter()
        .map(|r| r.iter().map(|v| v.to_string().replace('\n', "\\n")).collect())
        .collect();
    let mut w: Vec<usize> = columns.iter().map(|c| display_width(c)).collect();
    for r in &cells {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(display_width(c));
        }
    }
    let line: String = {
        let parts: Vec<String> = w.iter().map(|n| "-".repeat(n + 2)).collect();
        format!("+{}+", parts.join("+"))
    };
    let mut out = String::new();
    out.push_str(&line);
    out.push('\n');
    let head: Vec<String> = columns.iter().enumerate().map(|(i, c)| pad(c, w[i], false)).collect();
    out.push_str(&format!("| {} |\n", head.join(" | ")));
    out.push_str(&line);
    out.push('\n');
    for (ri, r) in cells.iter().enumerate() {
        let cs: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let right = matches!(rows[ri][i], Value::Int(_) | Value::Real(_) | Value::Decimal(_));
                pad(c, w[i], right)
            })
            .collect();
        out.push_str(&format!("| {} |\n", cs.join(" | ")));
    }
    out.push_str(&line);
    out
}
