//! B+木インデックス。
//!
//! 木は「バイト列のキー」の集合を順番どおりに持つ。キーは
//!   値を並び順が保たれる形にしたもの + 行の場所（ページ 4 バイト + スロット 2 バイト）
//! なので、同じ値の行が複数あってもキーは重ならない。
//!
//! ページの形（スロット方式）：
//!   0     種類（3 = 葉、4 = 枝）
//!   1..3  キーの数 n
//!   3..7  葉：次の葉 / 枝：いちばん左の子
//!   7..9  項目の領域の先頭（項目はページの後ろから前へ詰める）
//!   9..   位置の表：キーの小さい順に、項目の位置 2 バイト × n
//!   項目  葉：[長さ 2][キー] / 枝：[長さ 2][キー][右の子 4]
//! キーを差し込むと、位置の表（2 バイト × 後ろのキーの数）をずらし、項目を領域の先頭に足すだけ
//! （キーの中身は動かないので、WAL の差分が小さい）。探すのは位置の表の二分探索。
//! 前の形（種類 1・2：項目を前から詰めて並べる）は読むだけ（作り直すときに捨てる）。
//!
//! 削除は位置の表から外すだけで、ページの統合はしない（項目の跡は、入りきらなくなったときに詰め直す）。
use crate::error::{exec_err, DbError, Result};
use crate::heap::RowId;
use crate::pager::{get_u16, get_u32, put_u16, put_u32, PageId, Pager, PAGE_SIZE};
use crate::value::{DataType, Value};

/// 1 つのキーの最大バイト数
pub const MAX_KEY: usize = 1000;
const HDR: usize = 9;
/// 前の形のページの頭の大きさ
const OLD_HDR: usize = 7;
const LEAF: u8 = 3;
const BRANCH: u8 = 4;

// ---------- キーの作り方 ----------

/// 型ごとの先頭の印（NULL がいちばん小さい）
pub fn type_tag(ty: DataType) -> u8 {
    match ty {
        DataType::Bool => 1,
        DataType::Int => 2,
        DataType::Real => 3,
        DataType::Text => 4,
        DataType::Decimal => 5,
        DataType::Date => 6,
        DataType::DateTime => 7,
        DataType::Time => 8,
        DataType::Blob => 9,
        DataType::Json => 10,
    }
}

fn put_escaped(out: &mut Vec<u8>, b: &[u8]) {
    for &c in b {
        if c == 0 {
            out.extend_from_slice(&[0, 0xFF]);
        } else {
            out.push(c);
        }
    }
    out.extend_from_slice(&[0, 0]);
}

/// 値を「バイト列で比べても同じ順になる」形にする
pub fn encode_value(v: &Value, out: &mut Vec<u8>) {
    match v {
        Value::Null => out.push(0),
        Value::Bool(b) => {
            out.push(1);
            out.push(*b as u8);
        }
        Value::Int(i) => {
            out.push(2);
            out.extend_from_slice(&((*i as u64) ^ (1 << 63)).to_be_bytes());
        }
        Value::Real(r) => {
            out.push(3);
            let r = if *r == 0.0 { 0.0 } else { *r }; // -0.0 と 0.0 を同じにする
            let b = r.to_bits();
            let b = if b >> 63 == 1 { !b } else { b | (1 << 63) };
            out.extend_from_slice(&b.to_be_bytes());
        }
        // 0x00 は 0x00 0xFF にし、終わりを 0x00 0x00 で示す（別の値の頭と重ならない）
        // 文字列は大文字・小文字をそろえた形で入れる（比べ方と同じ順にするため）
        Value::Text(s) => {
            out.push(4);
            out.reserve(s.len() + 2);
            // 変換の要らない文字列はそのまま（よくある場合）
            if crate::value::fold_is_identity(s) {
                put_escaped(out, s.as_bytes());
                return;
            }
            // 比べる形の文字を、間に文字列を作らずにそのまま書く
            let mut buf = [0u8; 4];
            for c in crate::value::fold_chars(s) {
                for &b in c.encode_utf8(&mut buf).as_bytes() {
                    if b == 0 {
                        out.extend_from_slice(&[0, 0xFF]);
                    } else {
                        out.push(b);
                    }
                }
            }
            out.extend_from_slice(&[0, 0]);
        }
        Value::Json(s) => {
            out.push(10);
            put_escaped(out, s.as_bytes());
        }
        Value::Blob(b) => {
            out.push(9);
            put_escaped(out, b);
        }
        // DECIMAL は列の小数の桁にそろえた値で入れる
        Value::Decimal(d) => {
            out.push(5);
            out.extend_from_slice(&((d.m as u128) ^ (1 << 127)).to_be_bytes());
        }
        Value::Date(n) | Value::DateTime(n) | Value::Time(n) => {
            out.push(match v {
                Value::Date(_) => 6,
                Value::DateTime(_) => 7,
                _ => 8,
            });
            out.extend_from_slice(&((*n as u64) ^ (1 << 63)).to_be_bytes());
        }
    }
}

pub fn value_prefix(v: &Value) -> Vec<u8> {
    let mut k = Vec::new();
    encode_value(v, &mut k);
    k
}

pub fn index_key(v: &Value, rid: RowId) -> Vec<u8> {
    let mut k = value_prefix(v);
    k.extend_from_slice(&rid.page.to_be_bytes());
    k.extend_from_slice(&rid.slot.to_be_bytes());
    k
}

pub fn rid_of(key: &[u8]) -> RowId {
    let n = key.len();
    RowId {
        page: u32::from_be_bytes(key[n - 6..n - 2].try_into().unwrap()),
        slot: u16::from_be_bytes(key[n - 2..].try_into().unwrap()),
    }
}
// ---------- ノード ----------

struct Node {
    leaf: bool,
    keys: Vec<Vec<u8>>,
    /// 枝だけ：keys.len() + 1 個
    children: Vec<PageId>,
    /// 葉だけ：次の葉
    next: PageId,
}

fn corrupt() -> DbError {
    DbError::Corrupt("インデックスのページを読めません".into())
}

/// ページのキーの数（形がおかしければエラー）
fn count(b: &[u8]) -> Result<usize> {
    if b[0] != LEAF && b[0] != BRANCH {
        return Err(corrupt());
    }
    let n = get_u16(b, 1) as usize;
    let top = get_u16(b, 7) as usize;
    if HDR + 2 * n > top || top > PAGE_SIZE {
        return Err(corrupt());
    }
    Ok(n)
}

/// i 番目（キーの小さい順）の項目の位置
fn slot(b: &[u8], i: usize) -> usize {
    get_u16(b, HDR + 2 * i) as usize
}

/// 項目の位置にあるキー
fn key_at(b: &[u8], off: usize) -> &[u8] {
    let len = get_u16(b, off) as usize;
    &b[off + 2..(off + 2 + len).min(PAGE_SIZE)]
}

/// 枝の項目の右の子
fn child_at(b: &[u8], off: usize) -> PageId {
    get_u32(b, off + 2 + get_u16(b, off) as usize)
}

/// 項目 1 つが使うバイト数（位置の表の 2 バイトも含む）
fn entry_size(leaf: bool, key: &[u8]) -> usize {
    2 + 2 + key.len() + if leaf { 0 } else { 4 }
}

fn read(pager: &mut Pager, pid: PageId) -> Result<Node> {
    let b = pager.page(pid)?;
    if b[0] == 1 || b[0] == 2 {
        return read_old(b);
    }
    let n = count(b)?;
    let leaf = b[0] == LEAF;
    let link = get_u32(b, 3);
    let mut keys = Vec::with_capacity(n);
    let mut children = Vec::new();
    if !leaf {
        children.push(link);
    }
    for i in 0..n {
        let off = slot(b, i);
        if off + 2 > PAGE_SIZE {
            return Err(corrupt());
        }
        let len = get_u16(b, off) as usize;
        if off + 2 + len + if leaf { 0 } else { 4 } > PAGE_SIZE {
            return Err(corrupt());
        }
        keys.push(b[off + 2..off + 2 + len].to_vec());
        if !leaf {
            children.push(child_at(b, off));
        }
    }
    Ok(Node { leaf, keys, children, next: if leaf { link } else { 0 } })
}

/// 前の形（項目を前から詰めて並べる）のページを読む
fn read_old(b: &[u8]) -> Result<Node> {
    let leaf = b[0] == 1;
    let n = get_u16(b, 1) as usize;
    let link = get_u32(b, 3);
    let mut keys = Vec::with_capacity(n);
    let mut children = Vec::new();
    if !leaf {
        children.push(link);
    }
    let mut p = OLD_HDR;
    for _ in 0..n {
        if p + 2 > PAGE_SIZE {
            return Err(corrupt());
        }
        let len = get_u16(b, p) as usize;
        p += 2;
        if p + len + if leaf { 0 } else { 4 } > PAGE_SIZE {
            return Err(corrupt());
        }
        keys.push(b[p..p + len].to_vec());
        p += len;
        if !leaf {
            children.push(get_u32(b, p));
            p += 4;
        }
    }
    Ok(Node { leaf, keys, children, next: if leaf { link } else { 0 } })
}

fn size(n: &Node) -> usize {
    HDR + n.keys.iter().map(|k| entry_size(n.leaf, k)).sum::<usize>()
}

/// ノードをページに書く（項目は後ろから詰める。跡も消える）
fn write(pager: &mut Pager, pid: PageId, n: &Node) -> Result<()> {
    let b = pager.page_mut(pid)?;
    b.fill(0);
    b[0] = if n.leaf { LEAF } else { BRANCH };
    put_u16(b, 1, n.keys.len() as u16);
    put_u32(b, 3, if n.leaf { n.next } else { n.children[0] });
    let mut top = PAGE_SIZE;
    for (i, k) in n.keys.iter().enumerate() {
        let len = 2 + k.len() + if n.leaf { 0 } else { 4 };
        top -= len;
        put_u16(b, top, k.len() as u16);
        b[top + 2..top + 2 + k.len()].copy_from_slice(k);
        if !n.leaf {
            put_u32(b, top + 2 + k.len(), n.children[i + 1]);
        }
        put_u16(b, HDR + 2 * i, top as u16);
    }
    put_u16(b, 7, top as u16);
    Ok(())
}

/// 枝で、key を探すときに降りる子の番号（キー <= key の数）
fn child_pos(n: &Node, key: &[u8]) -> usize {
    n.keys.partition_point(|k| k.as_slice() <= key)
}

// ---------- ページの上で直接（キーを写さずに）----------

/// 枝のページで、key を探すときに降りる子（key 以下の最後のキーの右の子。無ければいちばん左の子）
fn branch_child(b: &[u8], key: &[u8]) -> Result<PageId> {
    if b[0] == 2 {
        let node = read_old(b)?;
        return Ok(node.children[child_pos(&node, key)]);
    }
    let n = count(b)?;
    // key 以下のキーの数（二分探索）
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if key_at(b, slot(b, mid)) <= key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(if lo == 0 { get_u32(b, 3) } else { child_at(b, slot(b, lo - 1)) })
}

fn find_leaf(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<PageId> {
    let mut pid = root;
    loop {
        let b = pager.page(pid)?;
        match b[0] {
            LEAF | 1 => return Ok(pid),
            BRANCH | 2 => pid = branch_child(b, key)?,
            _ => return Err(corrupt()),
        }
    }
}

/// 葉のページで、key 以上の最初のキーの順番と、それが key と同じか（二分探索）
fn leaf_seek(b: &[u8], key: &[u8]) -> Result<(usize, bool)> {
    let n = count(b)?;
    let (mut lo, mut hi) = (0, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if key_at(b, slot(b, mid)) < key {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok((lo, lo < n && key_at(b, slot(b, lo)) == key))
}

/// 木の段の数（葉だけなら 1）
pub fn depth(pager: &mut Pager, root: PageId) -> Result<usize> {
    let mut pid = root;
    for d in 1..64 {
        let b = pager.page(pid)?;
        match b[0] {
            BRANCH => pid = get_u32(b, 3),
            _ => return Ok(d),
        }
    }
    Ok(64)
}

/// key が木の中のどのあたりか（0 = 先頭、1 = 終わり）の見積もり。上の 4 段だけを見る（範囲の行数の見積もり用）
pub fn rank(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<f64> {
    let (mut pid, mut base, mut width) = (root, 0.0f64, 1.0f64);
    for _ in 0..4 {
        let b = pager.page(pid)?;
        match b[0] {
            LEAF => {
                let n = count(b)?;
                let (pos, _) = leaf_seek(b, key)?;
                return Ok(base + width * pos as f64 / n.max(1) as f64);
            }
            BRANCH => {
                let n = count(b)?;
                let (mut lo, mut hi) = (0, n);
                while lo < hi {
                    let mid = (lo + hi) / 2;
                    if key_at(b, slot(b, mid)) <= key {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                let k = (n + 1) as f64;
                base += width * lo as f64 / k;
                width /= k;
                pid = if lo == 0 { get_u32(b, 3) } else { child_at(b, slot(b, lo - 1)) };
            }
            _ => break,
        }
    }
    Ok(base + width * 0.5)
}

// ---------- 操作 ----------

/// 空の木を作り、根のページを返す
pub fn create(pager: &mut Pager) -> Result<PageId> {
    // 新しい木は自分のページのまとまりを持つ（葉がファイルの中で続く）
    let pid = pager.allocate_in(None)?;
    write(pager, pid, &Node { leaf: true, keys: vec![], children: vec![], next: 0 })?;
    Ok(pid)
}

fn insert_rec(pager: &mut Pager, pid: PageId, key: Vec<u8>, owner: PageId) -> Result<Option<(Vec<u8>, PageId)>> {
    let mut node = read(pager, pid)?;
    if node.leaf {
        match node.keys.binary_search(&key) {
            Ok(_) => return Ok(None),
            Err(pos) => node.keys.insert(pos, key),
        }
    } else {
        let i = child_pos(&node, &key);
        match insert_rec(pager, node.children[i], key, owner)? {
            None => return Ok(None),
            Some((sep, right)) => {
                node.keys.insert(i, sep);
                node.children.insert(i + 1, right);
            }
        }
    }
    if size(&node) <= PAGE_SIZE {
        // 入る（跡を詰め直して書く）
        write(pager, pid, &node)?;
        return Ok(None);
    }

    // 入りきらないので半分に分ける（バイト数でおよそ半分）
    let total = size(&node) - HDR;
    let mut acc = 0;
    let mut mid = 0;
    for (i, k) in node.keys.iter().enumerate() {
        acc += entry_size(node.leaf, k);
        if acc >= total / 2 {
            mid = i;
            break;
        }
    }
    let mid = mid.clamp(1, node.keys.len() - 2);
    let right_pid = pager.allocate_in(Some(owner))?;
    let (left, right, sep) = if node.leaf {
        let right_keys = node.keys.split_off(mid);
        let sep = right_keys[0].clone();
        let right = Node { leaf: true, keys: right_keys, children: vec![], next: node.next };
        node.next = right_pid;
        (node, right, sep)
    } else {
        let mut right_keys = node.keys.split_off(mid);
        let sep = right_keys.remove(0);
        let right_children = node.children.split_off(mid + 1);
        let right = Node { leaf: false, keys: right_keys, children: right_children, next: 0 };
        (node, right, sep)
    };
    write(pager, pid, &left)?;
    write(pager, right_pid, &right)?;
    Ok(Some((sep, right_pid)))
}

/// キーを入れる。根が分かれたら root が新しいページに変わる。
pub fn insert(pager: &mut Pager, root: &mut PageId, key: Vec<u8>) -> Result<()> {
    if key.len() > MAX_KEY {
        return exec_err(format!("インデックスに入れる値が長すぎます（{} バイト。{} バイトまで）", key.len(), MAX_KEY));
    }
    // よくある場合：葉に空きがあれば、その場に差し込む（項目を足し、位置の表をずらす）
    let leaf = find_leaf(pager, *root, &key)?;
    let b = pager.page(leaf)?;
    if b[0] == LEAF {
        let (k, found) = leaf_seek(b, &key)?;
        if found {
            return Ok(());
        }
        let n = get_u16(b, 1) as usize;
        let top = get_u16(b, 7) as usize;
        let item = 2 + key.len();
        if HDR + 2 * (n + 1) + item <= top {
            let b = pager.page_mut(leaf)?;
            let at = top - item;
            put_u16(b, at, key.len() as u16);
            b[at + 2..top].copy_from_slice(&key);
            b.copy_within(HDR + 2 * k..HDR + 2 * n, HDR + 2 * (k + 1));
            put_u16(b, HDR + 2 * k, at as u16);
            put_u16(b, 1, (n + 1) as u16);
            put_u16(b, 7, at as u16);
            return Ok(());
        }
    }
    // 入りきらない（跡を詰め直せば入るなら詰め直す。それでもだめなら分ける。上から順に）
    if let Some((sep, right)) = insert_rec(pager, *root, key, *root)? {
        let new_root = pager.allocate_in(Some(*root))?;
        pager.rename_owner(*root, new_root);
        write(pager, new_root, &Node { leaf: false, keys: vec![sep], children: vec![*root, right], next: 0 })?;
        *root = new_root;
    }
    Ok(())
}

/// キーを外す。あったら true。
pub fn remove(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<bool> {
    let leaf = find_leaf(pager, root, key)?;
    let b = pager.page(leaf)?;
    if b[0] != LEAF {
        // 前の形のページ：組み立て直して書く
        let mut node = read(pager, leaf)?;
        let Ok(i) = node.keys.binary_search_by(|k| k.as_slice().cmp(key)) else { return Ok(false) };
        node.keys.remove(i);
        write(pager, leaf, &node)?;
        return Ok(true);
    }
    let (k, found) = leaf_seek(b, key)?;
    if !found {
        return Ok(false);
    }
    let n = get_u16(b, 1) as usize;
    let top = get_u16(b, 7) as usize;
    let off = slot(b, k);
    let b = pager.page_mut(leaf)?;
    b.copy_within(HDR + 2 * (k + 1)..HDR + 2 * n, HDR + 2 * k);
    put_u16(b, HDR + 2 * (n - 1), 0);
    put_u16(b, 1, (n - 1) as u16);
    // 領域の先頭の項目なら、その分を空きに戻す（ほかは跡として残し、入りきらないときに詰め直す）
    if off == top {
        put_u16(b, 7, (top + 2 + key.len()) as u16);
    }
    Ok(true)
}

/// start 以上のキーを小さい順に f に渡す。f が false を返したら止める。
pub fn scan_from(pager: &mut Pager, root: PageId, start: &[u8], mut f: impl FnMut(&[u8]) -> bool) -> Result<()> {
    let mut pid = find_leaf(pager, root, start)?;
    let mut first = true;
    loop {
        let b = pager.page(pid)?;
        if b[0] == 1 {
            // 前の形の葉
            let node = read_old(b)?;
            for k in &node.keys {
                if first && k.as_slice() < start {
                    continue;
                }
                if !f(k) {
                    return Ok(());
                }
            }
        } else {
            if b[0] != LEAF {
                return Err(corrupt());
            }
            let n = count(b)?;
            let from = if first { leaf_seek(b, start)?.0 } else { 0 };
            for i in from..n {
                let off = slot(b, i);
                if off + 2 > PAGE_SIZE || off + 2 + get_u16(b, off) as usize > PAGE_SIZE {
                    return Err(corrupt());
                }
                if !f(key_at(b, off)) {
                    return Ok(());
                }
            }
        }
        first = false;
        pid = get_u32(b, 3);
        if pid == 0 {
            return Ok(());
        }
    }
}

/// upper 以下のキー（upper で始まるキーも含む）を大きい順に f に渡す。f が false を返したら止める。
/// upper が None なら最後のキーから。
pub fn scan_back(pager: &mut Pager, root: PageId, upper: Option<&[u8]>, mut f: impl FnMut(&[u8]) -> bool) -> Result<()> {
    // upper より後ろのキーか（upper で始まるキーは含める）
    let beyond = |k: &[u8]| upper.is_some_and(|u| k > u && !k.starts_with(u));
    fn walk(pager: &mut Pager, pid: PageId, beyond: &dyn Fn(&[u8]) -> bool, f: &mut dyn FnMut(&[u8]) -> bool) -> Result<bool> {
        let node = read(pager, pid)?;
        if node.leaf {
            for k in node.keys.iter().rev() {
                if beyond(k) {
                    continue;
                }
                if !f(k) {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        // 子 i のキーは keys[i-1] 以上 keys[i] 未満。keys[i] が upper より後ろなら、子 i+1 から先は読まない
        let last = node.keys.iter().position(|k| beyond(k)).unwrap_or(node.keys.len());
        for i in (0..=last.min(node.children.len() - 1)).rev() {
            if !walk(pager, node.children[i], beyond, f)? {
                return Ok(false);
            }
        }
        Ok(true)
    }
    walk(pager, root, &beyond, &mut f)?;
    Ok(())
}

/// キーの数。枝から葉のページ番号を全部集め、番号の順に読んで葉ごとの数を足す
/// （数えるだけなので並び順は要らない。葉はファイルの中で散らばるので、番号順の方が読むのが速い）
pub fn count_keys(pager: &mut Pager, root: PageId) -> Result<i64> {
    let mut level = vec![root];
    loop {
        let b = pager.page(level[0])?;
        if !matches!(b[0], BRANCH | 2) {
            break;
        }
        let mut next = Vec::new();
        for &pid in &level {
            let b = pager.page(pid)?;
            match b[0] {
                BRANCH => {
                    let n = count(b)?;
                    next.push(get_u32(b, 3));
                    for i in 0..n {
                        next.push(child_at(b, slot(b, i)));
                    }
                }
                2 => next.extend(read_old(b)?.children),
                _ => return Err(corrupt()),
            }
        }
        next.sort_unstable();
        level = next;
    }
    // 葉は持ち主ごとのまとまりに続いて並ぶので、続いた範囲ごとに先読みを頼みながら読む
    const AHEAD: usize = 2048;
    pager.prefetch_runs(&level[..level.len().min(AHEAD)], true);
    let mut n = 0i64;
    let res = (|| -> Result<()> {
        for (i, &pid) in level.iter().enumerate() {
            if i % AHEAD == 0 && i + AHEAD < level.len() {
                pager.prefetch_runs(&level[i + AHEAD..(i + 2 * AHEAD).min(level.len())], true);
            }
            let b = pager.page(pid)?;
            n += match b[0] {
                1 => read_old(b)?.keys.len(),
                LEAF => count(b)?,
                _ => return Err(corrupt()),
            } as i64;
        }
        Ok(())
    })();
    pager.prefetch_runs(&[], false);
    res.map(|_| n)
}

/// その値のキーが 1 つでもあるか
pub fn contains_value(pager: &mut Pager, root: PageId, v: &Value) -> Result<bool> {
    let prefix = value_prefix(v);
    let mut found = false;
    scan_from(pager, root, &prefix, |k| {
        found = k.starts_with(&prefix);
        false
    })?;
    Ok(found)
}

/// この先頭を持つキーが 1 つでもあるか（複数列のキーの重複を調べる）
pub fn contains_prefix(pager: &mut Pager, root: PageId, prefix: &[u8]) -> Result<bool> {
    let mut found = false;
    scan_from(pager, root, prefix, |k| {
        found = k.starts_with(prefix);
        false
    })?;
    Ok(found)
}

/// 木のページをすべて空きに戻す（前の形の木も）
pub fn free_all(pager: &mut Pager, root: PageId) -> Result<()> {
    let node = read(pager, root)?;
    for &c in &node.children {
        free_all(pager, c)?;
    }
    pager.free(root)
}

/// 木のページを全部集める（読むだけ。読めないページがあればエラー）
pub fn collect_pages(pager: &mut Pager, root: PageId, out: &mut Vec<PageId>) -> Result<()> {
    let node = read(pager, root)?;
    out.push(root);
    for &c in &node.children {
        collect_pages(pager, c, out)?;
    }
    Ok(())
}

/// 木のページ数（information_schema.TABLES の INDEX_LENGTH 用）
pub fn page_count(pager: &mut Pager, root: PageId) -> Result<i64> {
    if root == 0 {
        return Ok(0);
    }
    let node = read(pager, root)?;
    let mut n = 1;
    for &c in &node.children {
        n += page_count(pager, c)?;
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rnd(seed: &mut u64) -> u64 {
        *seed ^= *seed << 13;
        *seed ^= *seed >> 7;
        *seed ^= *seed << 17;
        *seed
    }

    /// 大きい順に読む：全部・上限つき・途中で止める
    #[test]
    fn scan_back_matches_reverse_order() {
        let path = std::env::temp_dir().join(format!("kurasql-btree-back-{}.hdb", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let mut pager = Pager::open(&path).unwrap();
        let mut root = create(&mut pager).unwrap();
        let mut keys: Vec<Vec<u8>> = (0..5000u32).map(|i| (i * 7 % 5000).to_be_bytes().to_vec()).collect();
        for k in &keys {
            insert(&mut pager, &mut root, k.clone()).unwrap();
        }
        keys.sort();
        let mut got = Vec::new();
        scan_back(&mut pager, root, None, |k| {
            got.push(k.to_vec());
            true
        })
        .unwrap();
        let mut rev = keys.clone();
        rev.reverse();
        assert_eq!(got, rev);
        let up = 1234u32.to_be_bytes();
        let mut got = Vec::new();
        scan_back(&mut pager, root, Some(&up), |k| {
            got.push(k.to_vec());
            got.len() < 10
        })
        .unwrap();
        let want: Vec<Vec<u8>> = (1225..=1234u32).rev().map(|i| i.to_be_bytes().to_vec()).collect();
        assert_eq!(got, want);
        drop(pager);
        for s in ["", "-wal", "-wal2", "-dblwr"] {
            let _ = std::fs::remove_file(format!("{}{s}", path.display()));
        }
    }

    /// 足す・外すを繰り返しても、集合と同じ中身・順番になる（分かれる・詰め直すも含む）
    #[test]
    fn random_insert_remove_matches_a_set() {
        let dir = std::env::temp_dir().join(format!("kurasql-btree-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut pager = Pager::open(dir.join("b.hdb")).unwrap();
        let mut root = create(&mut pager).unwrap();
        let mut set = std::collections::BTreeSet::new();
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for step in 0..30_000 {
            let len = 4 + (rnd(&mut seed) % 40) as usize;
            let k: Vec<u8> = (0..len).map(|_| (rnd(&mut seed) % 8) as u8).collect();
            if rnd(&mut seed).is_multiple_of(3) {
                assert_eq!(remove(&mut pager, root, &k).unwrap(), set.remove(&k), "{step}");
            } else {
                insert(&mut pager, &mut root, k.clone()).unwrap();
                set.insert(k);
            }
            if step % 5000 == 4999 {
                let mut got = Vec::new();
                scan_from(&mut pager, root, &[], |k| {
                    got.push(k.to_vec());
                    true
                })
                .unwrap();
                assert_eq!(got, set.iter().cloned().collect::<Vec<_>>(), "{step}");
                // 途中から
                let start = vec![3u8, 3];
                let mut got = Vec::new();
                scan_from(&mut pager, root, &start, |k| {
                    got.push(k.to_vec());
                    true
                })
                .unwrap();
                assert_eq!(got, set.range(start.clone()..).cloned().collect::<Vec<_>>());
            }
        }
        drop(pager);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
