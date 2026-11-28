#[derive(Debug, Clone, PartialEq)]
pub enum BVal {
    Int(i64),
    Bytes(Vec<u8>),
    List(Vec<BVal>),
    Dict(Vec<(Vec<u8>, BVal)>),
}

impl BVal {
    pub fn dict_get(&self, key: &[u8]) -> Option<&BVal> {
        match self {
            BVal::Dict(entries) => entries.iter().find(|(k, _)| k.as_slice() == key).map(|(_, v)| v),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            BVal::Bytes(b) => std::str::from_utf8(b).ok(),
            _ => None,
        }
    }

    pub fn as_bytes(&self) -> Option<&[u8]> {
        match self {
            BVal::Bytes(b) => Some(b),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            BVal::Int(n) => Some(*n),
            _ => None,
        }
    }

    pub fn as_list(&self) -> Option<&[BVal]> {
        match self {
            BVal::List(l) => Some(l),
            _ => None,
        }
    }

    pub fn encode(&self, out: &mut Vec<u8>) {
        match self {
            BVal::Int(n) => {
                out.push(b'i');
                out.extend_from_slice(n.to_string().as_bytes());
                out.push(b'e');
            }
            BVal::Bytes(b) => {
                out.extend_from_slice(b.len().to_string().as_bytes());
                out.push(b':');
                out.extend_from_slice(b);
            }
            BVal::List(items) => {
                out.push(b'l');
                for item in items {
                    item.encode(out);
                }
                out.push(b'e');
            }
            BVal::Dict(entries) => {
                out.push(b'd');
                for (k, v) in entries {
                    out.extend_from_slice(k.len().to_string().as_bytes());
                    out.push(b':');
                    out.extend_from_slice(k);
                    v.encode(out);
                }
                out.push(b'e');
            }
        }
    }
}

pub fn decode(data: &[u8]) -> Result<(BVal, usize), String> {
    if data.is_empty() {
        return Err("Unexpected EOF in bencode".to_string());
    }
    match data[0] {
        b'i' => {
            let end = data
                .iter()
                .position(|&b| b == b'e')
                .ok_or_else(|| "Unterminated bencode int".to_string())?;
            let s = std::str::from_utf8(&data[1..end]).map_err(|_| "Invalid int utf8".to_string())?;
            let n = s
                .parse::<i64>()
                .map_err(|_| format!("Invalid bencode int: {}", s))?;
            Ok((BVal::Int(n), end + 1))
        }
        b'l' => {
            let mut pos = 1;
            let mut list = Vec::new();
            while pos < data.len() && data[pos] != b'e' {
                let (val, used) = decode(&data[pos..])?;
                list.push(val);
                pos += used;
            }
            if pos >= data.len() {
                return Err("Unterminated bencode list".to_string());
            }
            Ok((BVal::List(list), pos + 1))
        }
        b'd' => {
            let mut pos = 1;
            let mut entries = Vec::new();
            while pos < data.len() && data[pos] != b'e' {
                let (kval, kused) = decode(&data[pos..])?;
                pos += kused;
                let key = match kval {
                    BVal::Bytes(b) => b,
                    _ => return Err("Bencode dict key must be bytes".to_string()),
                };
                let (val, vused) = decode(&data[pos..])?;
                pos += vused;
                entries.push((key, val));
            }
            if pos >= data.len() {
                return Err("Unterminated bencode dict".to_string());
            }
            Ok((BVal::Dict(entries), pos + 1))
        }
        b'0'..=b'9' => {
            let colon = data
                .iter()
                .position(|&b| b == b':')
                .ok_or_else(|| "Missing colon in bencode bytes".to_string())?;
            let len_str =
                std::str::from_utf8(&data[..colon]).map_err(|_| "Invalid length".to_string())?;
            let len = len_str
                .parse::<usize>()
                .map_err(|_| format!("Invalid bytes len: {}", len_str))?;
            let start = colon + 1;
            let end = start + len;
            if end > data.len() {
                return Err("Bencode bytes truncated".to_string());
            }
            Ok((BVal::Bytes(data[start..end].to_vec()), end))
        }
        other => Err(format!("Unexpected bencode byte: {}", other)),
    }
}

/// Find the exact raw byte slice of a top-level dictionary's value for `target_key`.
pub fn extract_raw_dict_value<'a>(data: &'a [u8], target_key: &[u8]) -> Option<&'a [u8]> {
    if data.first().copied() != Some(b'd') {
        return None;
    }
    let mut pos = 1;
    while pos < data.len() && data[pos] != b'e' {
        let (kval, kused) = decode(&data[pos..]).ok()?;
        pos += kused;
        let v_start = pos;
        let (_, vused) = decode(&data[pos..]).ok()?;
        pos += vused;
        if let BVal::Bytes(k) = kval {
            if k.as_slice() == target_key {
                return Some(&data[v_start..pos]);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_bencode_roundtrip_and_raw_info() {
        let raw = b"d8:announce15:http://test/ann4:infod4:name4:test6:lengthi123eee";
        let (val, used) = decode(raw).unwrap();
        assert_eq!(used, raw.len());
        assert_eq!(val.dict_get(b"announce").unwrap().as_str(), Some("http://test/ann"));
        let info_slice = extract_raw_dict_value(raw, b"info").unwrap();
        assert_eq!(info_slice, b"d4:name4:test6:lengthi123ee");
    }
}
