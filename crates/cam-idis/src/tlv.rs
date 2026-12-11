//! IDIS 8016 番プロトコルの TLV 木
//!
//! 項目の形式（オフセットはメッセージ先頭＝8 バイトヘッダ込みからの絶対位置）:
//!   コンテナ: tag(u8) type=0(u8) next(u32) first_child(u32)            … 10 バイト
//!   値      : tag(u8) type(u8)   next(u32) len(u32) value[len]
//! next / first_child が 0 なら「次なし」「子なし」。

#[derive(Clone, Debug, PartialEq)]
pub enum Node {
    Container { tag: u8, children: Vec<Node> },
    Value { tag: u8, typ: u8, data: Vec<u8> },
}

impl Node {
    pub fn tag(&self) -> u8 {
        match self {
            Node::Container { tag, .. } | Node::Value { tag, .. } => *tag,
        }
    }
}

#[derive(Debug)]
pub struct TlvError(pub String);

impl std::fmt::Display for TlvError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TLV: {}", self.0)
    }
}

fn rd_u32(msg: &[u8], off: usize) -> Result<u32, TlvError> {
    msg.get(off..off + 4)
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .ok_or_else(|| TlvError(format!("範囲外 {off}")))
}

/// 兄弟の連なりを読む
pub fn parse_list(msg: &[u8], mut off: usize, depth: usize) -> Result<Vec<Node>, TlvError> {
    if depth > 32 {
        return Err(TlvError("深すぎる".into()));
    }
    let mut out = Vec::new();
    let mut guard = 0;
    while off != 0 {
        guard += 1;
        if guard > 10_000 {
            return Err(TlvError("項目が多すぎる".into()));
        }
        let tag = *msg.get(off).ok_or_else(|| TlvError(format!("範囲外 {off}")))?;
        let typ = *msg.get(off + 1).ok_or_else(|| TlvError(format!("範囲外 {off}")))?;
        let next = rd_u32(msg, off + 2)? as usize;
        if typ == 0 {
            let child = rd_u32(msg, off + 6)? as usize;
            let children = if child == 0 { Vec::new() } else { parse_list(msg, child, depth + 1)? };
            out.push(Node::Container { tag, children });
        } else {
            let len = rd_u32(msg, off + 6)? as usize;
            let data = msg
                .get(off + 10..off + 10 + len)
                .ok_or_else(|| TlvError(format!("値が範囲外 {off} len={len}")))?
                .to_vec();
            out.push(Node::Value { tag, typ, data });
        }
        if next != 0 && next <= off {
            return Err(TlvError(format!("next が後退 {off}->{next}")));
        }
        off = next;
    }
    Ok(out)
}

/// 兄弟の連なりを書く。`base` はこの連なりの先頭が置かれる絶対オフセット
pub fn write_list(nodes: &[Node], base: usize, out: &mut Vec<u8>) {
    let mut pos = base;
    for (i, n) in nodes.iter().enumerate() {
        let last = i + 1 == nodes.len();
        let start = out.len();
        match n {
            Node::Container { tag, children } => {
                out.extend_from_slice(&[*tag, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
                if !children.is_empty() {
                    let child_pos = pos + 10;
                    out[start + 6..start + 10].copy_from_slice(&(child_pos as u32).to_le_bytes());
                    write_list(children, child_pos, out);
                }
            }
            Node::Value { tag, typ, data } => {
                out.extend_from_slice(&[*tag, *typ, 0, 0, 0, 0]);
                out.extend_from_slice(&(data.len() as u32).to_le_bytes());
                out.extend_from_slice(data);
            }
        }
        let size = out.len() - start;
        let next = if last { 0 } else { pos + size };
        out[start + 2..start + 6].copy_from_slice(&(next as u32).to_le_bytes());
        pos += size;
    }
}

/// パス（タグの列）で値ノードを探す
pub fn find<'a>(nodes: &'a [Node], path: &[u8]) -> Option<&'a Node> {
    let (first, rest) = path.split_first()?;
    let n = nodes.iter().find(|n| n.tag() == *first)?;
    if rest.is_empty() {
        return Some(n);
    }
    match n {
        Node::Container { children, .. } => find(children, rest),
        Node::Value { .. } => None,
    }
}

pub fn find_mut<'a>(nodes: &'a mut [Node], path: &[u8]) -> Option<&'a mut Node> {
    let (first, rest) = path.split_first()?;
    let n = nodes.iter_mut().find(|n| n.tag() == *first)?;
    if rest.is_empty() {
        return Some(n);
    }
    match n {
        Node::Container { children, .. } => find_mut(children, rest),
        Node::Value { .. } => None,
    }
}

pub fn get_u32(nodes: &[Node], path: &[u8]) -> Option<u32> {
    match find(nodes, path)? {
        Node::Value { data, .. } if data.len() == 4 => {
            Some(u32::from_le_bytes([data[0], data[1], data[2], data[3]]))
        }
        Node::Value { data, .. } if data.len() == 1 => Some(u32::from(data[0])),
        _ => None,
    }
}

pub fn get_bytes<'a>(nodes: &'a [Node], path: &[u8]) -> Option<&'a [u8]> {
    match find(nodes, path)? {
        Node::Value { data, .. } => Some(data),
        Node::Container { .. } => None,
    }
}

/// u32 値を書き換える（型と長さはテンプレートのまま）
pub fn set_u32(nodes: &mut [Node], path: &[u8], v: u32) -> Result<(), TlvError> {
    match find_mut(nodes, path) {
        Some(Node::Value { data, .. }) if data.len() == 4 => {
            data.copy_from_slice(&v.to_le_bytes());
            Ok(())
        }
        _ => Err(TlvError(format!("u32 項目 {path:?} がない"))),
    }
}
