//! 表の本体のページのつながりが、ファイルの中でどう並んでいるかを数える（調べ物用）
//!   cargo run --release --example chainstat ファイル 表
use kurasql::pager::{get_u32, Pager};

fn main() {
    let a: Vec<String> = std::env::args().collect();
    let mut p = Pager::open(&a[1]).unwrap();
    let cat = kurasql::catalog::Catalog::load(&mut p).unwrap();
    let t = &cat.tables[cat.find(&a[2]).unwrap()];
    let (mut pid, mut n, mut back, mut jumps) = (t.first_page, 0u64, 0u64, 0u64);
    let mut hist = [0u64; 8];
    let mut first_ids = Vec::new();
    while pid != 0 {
        let next = get_u32(p.page(pid).unwrap(), 0);
        n += 1;
        if n <= 40 {
            first_ids.push(pid);
        }
        if next != 0 && next != pid + 1 {
            jumps += 1;
            if next < pid {
                back += 1;
            } else {
                let d = (next - pid) as u64;
                let k = [8, 64, 256, 512, 1024, 4096, 65536].iter().position(|&x| d <= x).unwrap_or(7);
                hist[k] += 1;
            }
        }
        pid = next;
    }
    println!("ページ {n}・飛び {jumps}（後ろへ {back}）");
    println!("前への飛びの距離 ≤8 {} ≤64 {} ≤256 {} ≤512 {} ≤1024 {} ≤4096 {} ≤65536 {} それより先 {}", hist[0], hist[1], hist[2], hist[3], hist[4], hist[5], hist[6], hist[7]);
    println!("最初のページ {first_ids:?}");
}
