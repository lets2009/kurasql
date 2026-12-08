//! B+木インデックス。
//!
//! 木は「バイト列のキー」の集合を順番どおりに持つ。キーは
//!   値を並び順が保たれる形にしたもの + 行の場所（ページ 4 バイト + スロット 2 バイト）
//! なので、同じ値の行が複数あってもキーは重ならない。
//!
//! ページの形：
//!   0     種類（1 = 葉、2 = 枝）
//!   1..3  キーの数
//!   3..7  葉：次の葉 / 枝：いちばん左の子
//!   7..   葉：[長さ 2][キー] の並び / 枝：[長さ 2][キー][右の子 4] の並び
//!
//! 削除は葉からキーを外すだけで、ページの統合はしない（空いた葉はそのまま使い回す）。
use crate::error::{exec_err, DbError, Result};
use crate::heap::RowId;
use crate::pager::{get_u16, get_u32, put_u16, put_u32, PageId, Pager, PAGE_SIZE};
use crate::value::{DataType, Value};

/// 1 つのキーの最大バイト数
pub const MAX_KEY: usize = 1000;
const HDR: usize = 7;
/// 1 ページのキーの数の上限（キーは少なくとも 値の印 1 + 行の場所 6 バイト、長さ 2 バイト）
const MAX_ENTRIES: usize = PAGE_SIZE / 9 + 1;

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

fn read(pager: &mut Pager, pid: PageId) -> Result<Node> {
    let b = pager.page(pid)?;
    let leaf = match b[0] {
        1 => true,
        2 => false,
        _ => return Err(corrupt()),
    };
    let n = get_u16(b, 1) as usize;
    let link = get_u32(b, 3);
    let mut keys = Vec::with_capacity(n);
    let mut children = Vec::new();
    if !leaf {
        children.push(link);
    }
    let mut p = HDR;
    for _ in 0..n {
        if p + 2 > PAGE_SIZE {
            return Err(corrupt());
        }
        let len = get_u16(b, p) as usize;
        p += 2;
        let end = p + len + if leaf { 0 } else { 4 };
        if end > PAGE_SIZE {
            return Err(corrupt());
        }
        keys.push(b[p..p + len].to_vec());
        p += len;
        if !leaf {
            children.push(get_u32(b, p));
            p += 4;
        }
    }
    Ok(Node {
        leaf,
        keys,
        children,
        next: if leaf { link } else { 0 },
    })
}

fn size(n: &Node) -> usize {
    HDR + n
        .keys
        .iter()
        .map(|k| 2 + k.len() + if n.leaf { 0 } else { 4 })
        .sum::<usize>()
}

fn write(pager: &mut Pager, pid: PageId, n: &Node) -> Result<()> {
    let b = pager.page_mut(pid)?;
    b.fill(0);
    b[0] = if n.leaf { 1 } else { 2 };
    put_u16(b, 1, n.keys.len() as u16);
    put_u32(b, 3, if n.leaf { n.next } else { n.children[0] });
    let mut p = HDR;
    for (i, k) in n.keys.iter().enumerate() {
        put_u16(b, p, k.len() as u16);
        p += 2;
        b[p..p + k.len()].copy_from_slice(k);
        p += k.len();
        if !n.leaf {
            put_u32(b, p, n.children[i + 1]);
            p += 4;
        }
    }
    Ok(())
}

/// 枝で、key を探すときに降りる子の番号（キー <= key の数）
fn child_pos(n: &Node, key: &[u8]) -> usize {
    n.keys.partition_point(|k| k.as_slice() <= key)
}

// ---------- ページの上で直接（キーを写さずに）----------

/// ページの中のキーの位置（長さの 2 バイトの位置）を並べる。終わりの位置を返す
fn entry_offsets(b: &[u8], leaf: bool, offs: &mut [u16; MAX_ENTRIES]) -> Result<(usize, usize)> {
    let n = get_u16(b, 1) as usize;
    if n > offs.len() {
        return Err(corrupt());
    }
    let extra = if leaf { 0 } else { 4 };
    let mut p = HDR;
    for o in offs.iter_mut().take(n) {
        if p + 2 > PAGE_SIZE {
            return Err(corrupt());
        }
        *o = p as u16;
        let len = get_u16(b, p) as usize;
        p += 2 + len + extra;
        if p > PAGE_SIZE {
            return Err(corrupt());
        }
    }
    Ok((n, p))
}

fn key_at(b: &[u8], off: u16) -> &[u8] {
    let p = off as usize;
    &b[p + 2..p + 2 + get_u16(b, p) as usize]
}

/// 枝のページで、key を探すときに降りる子（key 以下の最後のキーの右の子。無ければいちばん左の子）
fn branch_child(b: &[u8], key: &[u8]) -> Result<PageId> {
    let mut offs = [0u16; MAX_ENTRIES];
    let (n, _) = entry_offsets(b, false, &mut offs)?;
    // key 以下のキーの数（二分探索）
    let k = offs[..n].partition_point(|&o| key_at(b, o) <= key);
    if k == 0 {
        return Ok(get_u32(b, 3));
    }
    let o = offs[k - 1] as usize;
    let len = get_u16(b, o) as usize;
    Ok(get_u32(b, o + 2 + len))
}

/// key が入る（入っている）葉
fn find_leaf(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<PageId> {
    let mut pid = root;
    loop {
        let b = pager.page(pid)?;
        match b[0] {
            1 => return Ok(pid),
            2 => pid = branch_child(b, key)?,
            _ => return Err(corrupt()),
        }
    }
}

/// 葉で、key 以上の最初のキーのバイト位置・それが key と同じか・使っているバイトの終わり
fn leaf_seek(b: &[u8], key: &[u8]) -> Result<(usize, bool, usize)> {
    let mut offs = [0u16; MAX_ENTRIES];
    let (n, end) = entry_offsets(b, true, &mut offs)?;
    // key 以上の最初のキー（二分探索）
    let k = offs[..n].partition_point(|&o| key_at(b, o) < key);
    if k == n {
        return Ok((end, false, end));
    }
    let o = offs[k];
    Ok((o as usize, key_at(b, o) == key, end))
}

// ---------- 操作 ----------

/// 空の木を作り、根のページを返す
pub fn create(pager: &mut Pager) -> Result<PageId> {
    let pid = pager.allocate()?;
    write(
        pager,
        pid,
        &Node {
            leaf: true,
            keys: vec![],
            children: vec![],
            next: 0,
        },
    )?;
    Ok(pid)
}

fn insert_rec(pager: &mut Pager, pid: PageId, key: Vec<u8>) -> Result<Option<(Vec<u8>, PageId)>> {
    let mut node = read(pager, pid)?;
    if node.leaf {
        match node.keys.binary_search(&key) {
            Ok(_) => return Ok(None),
            Err(pos) => node.keys.insert(pos, key),
        }
    } else {
        let i = child_pos(&node, &key);
        match insert_rec(pager, node.children[i], key)? {
            None => return Ok(None),
            Some((sep, right)) => {
                node.keys.insert(i, sep);
                node.children.insert(i + 1, right);
            }
        }
    }
    if size(&node) <= PAGE_SIZE {
        write(pager, pid, &node)?;
        return Ok(None);
    }

    // 入りきらないので半分に分ける（バイト数でおよそ半分）
    let total = size(&node) - HDR;
    let mut acc = 0;
    let mut mid = 0;
    for (i, k) in node.keys.iter().enumerate() {
        acc += 2 + k.len() + if node.leaf { 0 } else { 4 };
        if acc >= total / 2 {
            mid = i;
            break;
        }
    }
    let mid = mid.clamp(1, node.keys.len() - 2);
    let right_pid = pager.allocate()?;
    let (left, right, sep) = if node.leaf {
        let right_keys = node.keys.split_off(mid);
        let sep = right_keys[0].clone();
        let right = Node {
            leaf: true,
            keys: right_keys,
            children: vec![],
            next: node.next,
        };
        node.next = right_pid;
        (node, right, sep)
    } else {
        let mut right_keys = node.keys.split_off(mid);
        let sep = right_keys.remove(0);
        let right_children = node.children.split_off(mid + 1);
        let right = Node {
            leaf: false,
            keys: right_keys,
            children: right_children,
            next: 0,
        };
        (node, right, sep)
    };
    write(pager, pid, &left)?;
    write(pager, right_pid, &right)?;
    Ok(Some((sep, right_pid)))
}

/// キーを入れる。根が分かれたら root が新しいページに変わる。
pub fn insert(pager: &mut Pager, root: &mut PageId, key: Vec<u8>) -> Result<()> {
    if key.len() > MAX_KEY {
        return exec_err(format!(
            "インデックスに入れる値が長すぎます（{} バイト。{} バイトまで）",
            key.len(),
            MAX_KEY
        ));
    }
    // よくある場合：葉に空きがあれば、その場に差し込む
    let leaf = find_leaf(pager, *root, &key)?;
    let (off, found, end) = leaf_seek(pager.page(leaf)?, &key)?;
    if found {
        return Ok(());
    }
    let need = 2 + key.len();
    if end + need <= PAGE_SIZE {
        let b = pager.page_mut(leaf)?;
        b.copy_within(off..end, off + need);
        put_u16(b, off, key.len() as u16);
        b[off + 2..off + need].copy_from_slice(&key);
        let n = get_u16(b, 1);
        put_u16(b, 1, n + 1);
        return Ok(());
    }
    // 入りきらない：分ける（上から順に）
    if let Some((sep, right)) = insert_rec(pager, *root, key)? {
        let new_root = pager.allocate()?;
        write(
            pager,
            new_root,
            &Node {
                leaf: false,
                keys: vec![sep],
                children: vec![*root, right],
                next: 0,
            },
        )?;
        *root = new_root;
    }
    Ok(())
}

/// キーを外す。あったら true。
pub fn remove(pager: &mut Pager, root: PageId, key: &[u8]) -> Result<bool> {
    let leaf = find_leaf(pager, root, key)?;
    let (off, found, end) = leaf_seek(pager.page(leaf)?, key)?;
    if !found {
        return Ok(false);
    }
    let b = pager.page_mut(leaf)?;
    let len = 2 + key.len();
    b.copy_within(off + len..end, off);
    b[end - len..end].fill(0);
    let n = get_u16(b, 1);
    put_u16(b, 1, n - 1);
    Ok(true)
}

/// start 以上のキーを小さい順に f に渡す。f が false を返したら止める。
pub fn scan_from(
    pager: &mut Pager,
    root: PageId,
    start: &[u8],
    mut f: impl FnMut(&[u8]) -> bool,
) -> Result<()> {
    let mut pid = find_leaf(pager, root, start)?;
    let mut first = true;
    loop {
        let b = pager.page(pid)?;
        if b[0] != 1 {
            return Err(corrupt());
        }
        let n = get_u16(b, 1) as usize;
        let mut p = HDR;
        for _ in 0..n {
            let len = get_u16(b, p) as usize;
            if p + 2 + len > PAGE_SIZE {
                return Err(corrupt());
            }
            let k = &b[p + 2..p + 2 + len];
            p += 2 + len;
            if first && k < start {
                continue;
            }
            if !f(k) {
                return Ok(());
            }
        }
        first = false;
        pid = get_u32(b, 3);
        if pid == 0 {
            return Ok(());
        }
    }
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

/// 木のページをすべて空きに戻す
pub fn free_all(pager: &mut Pager, root: PageId) -> Result<()> {
    let node = read(pager, root)?;
    for &c in &node.children {
        free_all(pager, c)?;
    }
    pager.free(root)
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
