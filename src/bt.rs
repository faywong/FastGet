use crate::bencode::{self, BVal};
use crate::http::http_get_bytes;
use crate::sha1::sha1;
use crate::state::{format_bytes, DownloadState};
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const BLOCK_SIZE: usize = 16 * 1024;

#[derive(Clone)]
struct FileEntry {
    path: PathBuf,
    length: u64,
    offset: u64,
}

struct TorrentMeta {
    info_hash: [u8; 20],
    name: String,
    piece_length: usize,
    pieces: Vec<[u8; 20]>,
    total_length: u64,
    files: Vec<FileEntry>,
}

impl TorrentMeta {
    fn from_info_bytes(info_bytes: &[u8], expected_hash: Option<[u8; 20]>) -> Result<Self, String> {
        let actual_hash = sha1(info_bytes);
        if let Some(exp) = expected_hash {
            if actual_hash != exp {
                return Err("Metadata SHA-1 mismatch".to_string());
            }
        }
        let (val, _) = bencode::decode(info_bytes)?;
        let name = val
            .dict_get(b"name")
            .and_then(|v| v.as_str())
            .unwrap_or("torrent_download")
            .to_string();
        let piece_length = val
            .dict_get(b"piece length")
            .and_then(|v| v.as_i64())
            .ok_or("Missing piece length")? as usize;
        let pieces_raw = val
            .dict_get(b"pieces")
            .and_then(|v| v.as_bytes())
            .ok_or("Missing pieces")?;
        if pieces_raw.len() % 20 != 0 {
            return Err("Invalid pieces length".to_string());
        }
        let pieces: Vec<[u8; 20]> = pieces_raw
            .chunks_exact(20)
            .map(|c| {
                let mut arr = [0u8; 20];
                arr.copy_from_slice(c);
                arr
            })
            .collect();

        let mut files = Vec::new();
        let total_length;
        if let Some(len) = val.dict_get(b"length").and_then(|v| v.as_i64()) {
            total_length = len as u64;
            files.push(FileEntry {
                path: PathBuf::from(&name),
                length: total_length,
                offset: 0,
            });
        } else if let Some(list) = val.dict_get(b"files").and_then(|v| v.as_list()) {
            let mut offset = 0u64;
            for item in list {
                let len = item
                    .dict_get(b"length")
                    .and_then(|v| v.as_i64())
                    .ok_or("Missing file length")? as u64;
                let parts = item
                    .dict_get(b"path")
                    .and_then(|v| v.as_list())
                    .ok_or("Missing file path")?;
                let mut rel = PathBuf::from(&name);
                for p in parts {
                    if let Some(s) = p.as_str() {
                        rel.push(sanitize_component(s));
                    }
                }
                files.push(FileEntry {
                    path: rel,
                    length: len,
                    offset,
                });
                offset += len;
            }
            total_length = offset;
        } else {
            return Err("Torrent info missing length and files".to_string());
        }

        Ok(Self {
            info_hash: actual_hash,
            name,
            piece_length,
            pieces,
            total_length,
            files,
        })
    }

    fn piece_size(&self, idx: usize) -> usize {
        if idx + 1 == self.pieces.len() {
            let rem = (self.total_length as usize) % self.piece_length;
            if rem == 0 {
                self.piece_length
            } else {
                rem
            }
        } else {
            self.piece_length
        }
    }
}

fn sanitize_component(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect()
}

fn generate_peer_id() -> [u8; 20] {
    let mut id = *b"-MA0100-000000000000";
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(123456789);
    let bytes = nanos.to_le_bytes();
    for i in 0..12 {
        let v = bytes[i % bytes.len()];
        id[8 + i] = b'0' + (v % 10);
    }
    id
}

fn url_encode_bytes(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len() * 3);
    for &b in data {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

fn url_decode_str(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        } else if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_hex_20(s: &str) -> Option<[u8; 20]> {
    if s.len() != 40 {
        return None;
    }
    let mut out = [0u8; 20];
    for i in 0..20 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

fn decode_base32_20(s: &str) -> Option<[u8; 20]> {
    if s.len() != 32 {
        return None;
    }
    let mut bits = 0u64;
    let mut bit_count = 0u32;
    let mut out = Vec::with_capacity(20);
    for ch in s.to_ascii_uppercase().bytes() {
        let val = match ch {
            b'A'..=b'Z' => (ch - b'A') as u64,
            b'2'..=b'7' => (ch - b'2' + 26) as u64,
            _ => return None,
        };
        bits = (bits << 5) | val;
        bit_count += 5;
        if bit_count >= 8 {
            bit_count -= 8;
            out.push(((bits >> bit_count) & 0xFF) as u8);
        }
    }
    if out.len() == 20 {
        let mut arr = [0u8; 20];
        arr.copy_from_slice(&out);
        Some(arr)
    } else {
        None
    }
}

struct MagnetInfo {
    info_hash: [u8; 20],
    display_name: Option<String>,
    trackers: Vec<String>,
}

fn parse_magnet(uri: &str) -> Result<MagnetInfo, String> {
    let query = uri
        .strip_prefix("magnet:?")
        .ok_or_else(|| "Invalid magnet URI".to_string())?;
    let mut info_hash = None;
    let mut display_name = None;
    let mut trackers = Vec::new();

    for pair in query.split('&') {
        let mut kv = pair.splitn(2, '=');
        let k = kv.next().unwrap_or("");
        let v = kv.next().unwrap_or("");
        if k == "xt" {
            if let Some(hash_str) = v.strip_prefix("urn:btih:") {
                info_hash = decode_hex_20(hash_str).or_else(|| decode_base32_20(hash_str));
            }
        } else if k == "dn" {
            display_name = Some(url_decode_str(v));
        } else if k == "tr" {
            trackers.push(url_decode_str(v));
        }
    }

    let info_hash = info_hash.ok_or_else(|| "Magnet missing valid btih info_hash".to_string())?;
    Ok(MagnetInfo {
        info_hash,
        display_name,
        trackers,
    })
}

fn parse_torrent_file_bytes(raw: &[u8]) -> Result<(TorrentMeta, Vec<String>), String> {
    let (root, _) = bencode::decode(raw)?;
    let info_slice = bencode::extract_raw_dict_value(raw, b"info")
        .ok_or_else(|| "Torrent missing info dict".to_string())?;
    let meta = TorrentMeta::from_info_bytes(info_slice, None)?;

    let mut trackers = Vec::new();
    if let Some(ann) = root.dict_get(b"announce").and_then(|v| v.as_str()) {
        trackers.push(ann.to_string());
    }
    if let Some(list) = root.dict_get(b"announce-list").and_then(|v| v.as_list()) {
        for tier in list {
            if let Some(urls) = tier.as_list() {
                for u in urls {
                    if let Some(s) = u.as_str() {
                        if !trackers.contains(&s.to_string()) {
                            trackers.push(s.to_string());
                        }
                    }
                }
            }
        }
    }
    Ok((meta, trackers))
}

fn query_tracker(
    tracker_url: &str,
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    left: u64,
) -> Result<Vec<SocketAddr>, String> {
    if tracker_url.starts_with("http://") || tracker_url.starts_with("https://") {
        query_http_tracker(tracker_url, info_hash, peer_id, left)
    } else if tracker_url.starts_with("udp://") {
        query_udp_tracker(tracker_url, info_hash, peer_id, left)
    } else {
        Err(format!("Unsupported tracker scheme: {}", tracker_url))
    }
}

fn query_http_tracker(
    base: &str,
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    left: u64,
) -> Result<Vec<SocketAddr>, String> {
    let sep = if base.contains('?') { '&' } else { '?' };
    let url = format!(
        "{}{}info_hash={}&peer_id={}&port=6881&uploaded=0&downloaded=0&left={}&compact=1&event=started",
        base,
        sep,
        url_encode_bytes(info_hash),
        url_encode_bytes(peer_id),
        left
    );
    let body = http_get_bytes(&url)?;
    let (val, _) = bencode::decode(&body)?;
    if let Some(fail) = val.dict_get(b"failure reason").and_then(|v| v.as_str()) {
        return Err(format!("Tracker failure: {}", fail));
    }
    let mut peers = Vec::new();
    match val.dict_get(b"peers") {
        Some(BVal::Bytes(b)) => {
            for chunk in b.chunks_exact(6) {
                let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
                let port = u16::from_be_bytes([chunk[4], chunk[5]]);
                if port > 0 {
                    peers.push(SocketAddr::V4(SocketAddrV4::new(ip, port)));
                }
            }
        }
        Some(BVal::List(list)) => {
            for item in list {
                if let (Some(ip_s), Some(port)) = (
                    item.dict_get(b"ip").and_then(|v| v.as_str()),
                    item.dict_get(b"port").and_then(|v| v.as_i64()),
                ) {
                    if let Ok(ip) = ip_s.parse::<Ipv4Addr>() {
                        peers.push(SocketAddr::V4(SocketAddrV4::new(ip, port as u16)));
                    }
                }
            }
        }
        _ => {}
    }
    Ok(peers)
}

fn query_udp_tracker(
    url: &str,
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    left: u64,
) -> Result<Vec<SocketAddr>, String> {
    let rest = url.strip_prefix("udp://").ok_or("Not udp://")?;
    let host_port = rest.split('/').next().unwrap_or(rest);
    let addr = host_port
        .to_socket_addrs()
        .map_err(|e| format!("DNS failed: {}", e))?
        .find(|a| a.is_ipv4())
        .ok_or("No IPv4 address for UDP tracker")?;

    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("UDP bind: {}", e))?;
    sock.set_read_timeout(Some(Duration::from_secs(4))).ok();
    sock.set_write_timeout(Some(Duration::from_secs(4))).ok();
    sock.connect(addr).map_err(|e| format!("UDP connect: {}", e))?;

    let tx_id: u32 = 0x1234_5678;
    let mut conn_req = [0u8; 16];
    conn_req[0..8].copy_from_slice(&0x417_2710_1980u64.to_be_bytes());
    conn_req[8..12].copy_from_slice(&0u32.to_be_bytes()); // connect
    conn_req[12..16].copy_from_slice(&tx_id.to_be_bytes());
    sock.send(&conn_req).map_err(|e| format!("UDP send: {}", e))?;

    let mut conn_resp = [0u8; 16];
    let n = sock
        .recv(&mut conn_resp)
        .map_err(|e| format!("UDP recv: {}", e))?;
    if n < 16 {
        return Err("Short UDP connect response".to_string());
    }
    let action = u32::from_be_bytes([conn_resp[0], conn_resp[1], conn_resp[2], conn_resp[3]]);
    let r_tx = u32::from_be_bytes([conn_resp[4], conn_resp[5], conn_resp[6], conn_resp[7]]);
    if action != 0 || r_tx != tx_id {
        return Err("Invalid UDP connect response".to_string());
    }
    let conn_id = &conn_resp[8..16];

    let mut ann = [0u8; 98];
    ann[0..8].copy_from_slice(conn_id);
    ann[8..12].copy_from_slice(&1u32.to_be_bytes()); // announce
    ann[12..16].copy_from_slice(&tx_id.to_be_bytes());
    ann[16..36].copy_from_slice(info_hash);
    ann[36..56].copy_from_slice(peer_id);
    ann[64..72].copy_from_slice(&left.to_be_bytes());
    ann[80..84].copy_from_slice(&2u32.to_be_bytes()); // event = started
    ann[92..96].copy_from_slice(&(-1i32).to_be_bytes()); // num_want = -1
    ann[96..98].copy_from_slice(&6881u16.to_be_bytes());

    sock.send(&ann).map_err(|e| format!("UDP ann send: {}", e))?;
    let mut buf = [0u8; 2048];
    let n = sock
        .recv(&mut buf)
        .map_err(|e| format!("UDP ann recv: {}", e))?;
    if n < 20 {
        return Err("Short UDP announce response".to_string());
    }
    let mut peers = Vec::new();
    for chunk in buf[20..n].chunks_exact(6) {
        let ip = Ipv4Addr::new(chunk[0], chunk[1], chunk[2], chunk[3]);
        let port = u16::from_be_bytes([chunk[4], chunk[5]]);
        if port > 0 {
            peers.push(SocketAddr::V4(SocketAddrV4::new(ip, port)));
        }
    }
    Ok(peers)
}

fn gather_peers(
    trackers: &[String],
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    left: u64,
    state: &Arc<DownloadState>,
) -> Vec<SocketAddr> {
    let mut set = HashSet::new();
    for tr in trackers {
        if state.is_cancelled() {
            break;
        }
        match query_tracker(tr, info_hash, peer_id, left) {
            Ok(list) => {
                state.log(format!("Tracker {} -> {} peers", tr, list.len()));
                for p in list {
                    set.insert(p);
                }
            }
            Err(e) => {
                state.log(format!("Tracker {} failed: {}", tr, e));
            }
        }
    }
    set.into_iter().collect()
}

fn build_handshake(info_hash: &[u8; 20], peer_id: &[u8; 20]) -> [u8; 68] {
    let mut hs = [0u8; 68];
    hs[0] = 19;
    hs[1..20].copy_from_slice(b"BitTorrent protocol");
    hs[25] = 0x10; // BEP 10 extension protocol bit
    hs[28..48].copy_from_slice(info_hash);
    hs[48..68].copy_from_slice(peer_id);
    hs
}

fn read_peer_message(stream: &mut TcpStream) -> Result<Option<(u8, Vec<u8>)>, String> {
    let mut len_buf = [0u8; 4];
    stream
        .read_exact(&mut len_buf)
        .map_err(|e| format!("read len: {}", e))?;
    let len = u32::from_be_bytes(len_buf) as usize;
    if len == 0 {
        return Ok(None); // keep-alive
    }
    if len > 4 * 1024 * 1024 {
        return Err("Peer message too large".to_string());
    }
    let mut msg = vec![0u8; len];
    stream
        .read_exact(&mut msg)
        .map_err(|e| format!("read body: {}", e))?;
    let id = msg[0];
    Ok(Some((id, msg[1..].to_vec())))
}

fn send_peer_message(stream: &mut TcpStream, id: u8, payload: &[u8]) -> Result<(), String> {
    let len = (1 + payload.len()) as u32;
    let mut buf = Vec::with_capacity(4 + 1 + payload.len());
    buf.extend_from_slice(&len.to_be_bytes());
    buf.push(id);
    buf.extend_from_slice(payload);
    stream.write_all(&buf).map_err(|e| format!("write: {}", e))
}

fn fetch_magnet_metadata(
    peers: &[SocketAddr],
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
    state: &Arc<DownloadState>,
) -> Result<TorrentMeta, String> {
    state.set_status("Fetching magnet metadata (BEP-9)...");
    for &addr in peers.iter().take(20) {
        if state.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        if let Ok(meta) = fetch_metadata_from_peer(addr, info_hash, peer_id) {
            return Ok(meta);
        }
    }
    Err("Failed to fetch metadata from any peer".to_string())
}

fn fetch_metadata_from_peer(
    addr: SocketAddr,
    info_hash: &[u8; 20],
    peer_id: &[u8; 20],
) -> Result<TorrentMeta, String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(4))
        .map_err(|e| format!("connect: {}", e))?;
    stream.set_read_timeout(Some(Duration::from_secs(6))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(6))).ok();

    stream
        .write_all(&build_handshake(info_hash, peer_id))
        .map_err(|e| format!("hs write: {}", e))?;
    let mut hs_resp = [0u8; 68];
    stream
        .read_exact(&mut hs_resp)
        .map_err(|e| format!("hs read: {}", e))?;
    if &hs_resp[28..48] != info_hash || (hs_resp[25] & 0x10) == 0 {
        return Err("Peer lacks BEP-10 or hash mismatch".to_string());
    }

    // Send extended handshake (id=20, ext_id=0)
    let ext_hs = BVal::Dict(vec![(
        b"m".to_vec(),
        BVal::Dict(vec![(b"ut_metadata".to_vec(), BVal::Int(1))]),
    )]);
    let mut payload = vec![0u8];
    ext_hs.encode(&mut payload);
    send_peer_message(&mut stream, 20, &payload)?;

    let mut peer_ut_id: Option<u8> = None;
    let mut meta_size: usize = 0;
    let mut meta_buf: Vec<u8> = Vec::new();
    let mut received_pieces: HashSet<usize> = HashSet::new();
    let mut total_pieces = 0usize;

    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        let Some((id, data)) = read_peer_message(&mut stream)? else {
            continue;
        };
        if id != 20 || data.is_empty() {
            continue;
        }
        let ext_id = data[0];
        let body = &data[1..];
        if ext_id == 0 {
            let (val, _) = bencode::decode(body)?;
            if let Some(m) = val.dict_get(b"m") {
                if let Some(ut_id) = m.dict_get(b"ut_metadata").and_then(|v| v.as_i64()) {
                    peer_ut_id = Some(ut_id as u8);
                }
            }
            if let Some(sz) = val.dict_get(b"metadata_size").and_then(|v| v.as_i64()) {
                if sz > 0 && sz <= 16 * 1024 * 1024 {
                    meta_size = sz as usize;
                    meta_buf.resize(meta_size, 0);
                    total_pieces = (meta_size + BLOCK_SIZE - 1) / BLOCK_SIZE;
                    if let Some(ut_id) = peer_ut_id {
                        for p in 0..total_pieces {
                            let req = BVal::Dict(vec![
                                (b"msg_type".to_vec(), BVal::Int(0)),
                                (b"piece".to_vec(), BVal::Int(p as i64)),
                            ]);
                            let mut pl = vec![ut_id];
                            req.encode(&mut pl);
                            send_peer_message(&mut stream, 20, &pl)?;
                        }
                    }
                }
            }
        } else if ext_id == 1 && total_pieces > 0 {
            let (hdr, hdr_len) = bencode::decode(body)?;
            let msg_type = hdr.dict_get(b"msg_type").and_then(|v| v.as_i64());
            let piece_idx = hdr.dict_get(b"piece").and_then(|v| v.as_i64());
            if msg_type == Some(1) {
                if let Some(p) = piece_idx {
                    let p = p as usize;
                    if p < total_pieces {
                        let chunk = &body[hdr_len..];
                        let off = p * BLOCK_SIZE;
                        let end = (off + chunk.len()).min(meta_size);
                        meta_buf[off..end].copy_from_slice(&chunk[..end - off]);
                        received_pieces.insert(p);
                        if received_pieces.len() == total_pieces {
                            return TorrentMeta::from_info_bytes(&meta_buf, Some(*info_hash));
                        }
                    }
                }
            }
        }
    }
    Err("Metadata timeout".to_string())
}

struct PieceScheduler {
    done: Vec<bool>,
    in_flight: Vec<bool>,
    completed_count: usize,
}

impl PieceScheduler {
    fn new(num_pieces: usize) -> Self {
        Self {
            done: vec![false; num_pieces],
            in_flight: vec![false; num_pieces],
            completed_count: 0,
        }
    }

    fn pick_piece(&mut self, peer_have: &[bool]) -> Option<usize> {
        for i in 0..self.done.len() {
            if !self.done[i] && !self.in_flight[i] && peer_have.get(i).copied().unwrap_or(false) {
                self.in_flight[i] = true;
                return Some(i);
            }
        }
        None
    }

    fn mark_done(&mut self, idx: usize) {
        if !self.done[idx] {
            self.done[idx] = true;
            self.in_flight[idx] = false;
            self.completed_count += 1;
        }
    }

    fn release(&mut self, idx: usize) {
        if !self.done[idx] {
            self.in_flight[idx] = false;
        }
    }

    fn all_done(&self) -> bool {
        self.completed_count == self.done.len()
    }
}

fn write_piece_to_files(
    save_dir: &Path,
    meta: &TorrentMeta,
    piece_idx: usize,
    data: &[u8],
) -> Result<(), String> {
    let piece_global_start = piece_idx as u64 * meta.piece_length as u64;
    let piece_global_end = piece_global_start + data.len() as u64;

    for f in &meta.files {
        let f_start = f.offset;
        let f_end = f.offset + f.length;
        if piece_global_end <= f_start || piece_global_start >= f_end {
            continue;
        }
        let overlap_start = piece_global_start.max(f_start);
        let overlap_end = piece_global_end.min(f_end);
        let file_off = overlap_start - f_start;
        let data_off = (overlap_start - piece_global_start) as usize;
        let len = (overlap_end - overlap_start) as usize;

        let full_path = save_dir.join(&f.path);
        let mut file = OpenOptions::new()
            .write(true)
            .open(&full_path)
            .map_err(|e| format!("Open {}: {}", full_path.display(), e))?;
        file.seek(SeekFrom::Start(file_off))
            .map_err(|e| format!("Seek: {}", e))?;
        file.write_all(&data[data_off..data_off + len])
            .map_err(|e| format!("Write: {}", e))?;
    }
    Ok(())
}

pub fn run_bt_download(
    input: &str,
    save_dir: &Path,
    threads: usize,
    state: Arc<DownloadState>,
) -> Result<PathBuf, String> {
    let peer_id = generate_peer_id();
    let (meta, trackers) = if input.to_ascii_lowercase().starts_with("magnet:") {
        state.set_status("Parsing magnet link...");
        let mag = parse_magnet(input)?;
        state.log(format!(
            "Magnet: {}",
            mag.display_name.as_deref().unwrap_or("(unnamed)")
        ));
        if mag.trackers.is_empty() {
            return Err("Magnet link has no trackers (tr=); DHT is not enabled in minimal mode".to_string());
        }
        let peers = gather_peers(&mag.trackers, &mag.info_hash, &peer_id, 1, &state);
        if peers.is_empty() {
            return Err("No peers returned by trackers".to_string());
        }
        let meta = fetch_magnet_metadata(&peers, &mag.info_hash, &peer_id, &state)?;
        (meta, mag.trackers)
    } else if input.to_ascii_lowercase().starts_with("http://")
        || input.to_ascii_lowercase().starts_with("https://")
    {
        state.set_status("Downloading .torrent...");
        let raw = http_get_bytes(input)?;
        parse_torrent_file_bytes(&raw)?
    } else {
        let raw = fs::read(input).map_err(|e| format!("Read .torrent failed: {}", e))?;
        parse_torrent_file_bytes(&raw)?
    };

    state.total_bytes.store(meta.total_length, Ordering::Relaxed);
    state.log(format!(
        "Torrent: {} | Size: {} | Pieces: {} ({} each)",
        meta.name,
        format_bytes(meta.total_length),
        meta.pieces.len(),
        format_bytes(meta.piece_length as u64)
    ));

    // Pre-create files
    for f in &meta.files {
        let full = save_dir.join(&f.path);
        if let Some(parent) = full.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir failed: {}", e))?;
        }
        let file = File::create(&full).map_err(|e| format!("Create {}: {}", full.display(), e))?;
        file.set_len(f.length)
            .map_err(|e| format!("Pre-allocate {}: {}", full.display(), e))?;
    }

    state.set_status("Querying trackers...");
    let peers = gather_peers(&trackers, &meta.info_hash, &peer_id, meta.total_length, &state);
    if peers.is_empty() {
        return Err("No peers found from trackers".to_string());
    }

    state.set_status(&format!("Downloading from {} peers...", peers.len()));
    let meta = Arc::new(meta);
    let scheduler = Arc::new(Mutex::new(PieceScheduler::new(meta.pieces.len())));
    let peer_queue = Arc::new(Mutex::new(peers));
    let worker_count = threads.clamp(4, 24);

    // Speed monitor
    let monitor_done = Arc::new(AtomicUsize::new(0));
    let mon_done_flag = monitor_done.clone();
    let mon_state = state.clone();
    let mon_handle = thread::spawn(move || {
        let mut prev = 0u64;
        let mut last = Instant::now();
        while mon_done_flag.load(Ordering::Relaxed) == 0 && !mon_state.is_cancelled() {
            thread::sleep(Duration::from_millis(400));
            let cur = mon_state.downloaded_bytes.load(Ordering::Relaxed);
            let dt = last.elapsed().as_secs_f64();
            if dt > 0.0 {
                mon_state
                    .speed_bps
                    .store(((cur.saturating_sub(prev)) as f64 / dt) as u64, Ordering::Relaxed);
            }
            prev = cur;
            last = Instant::now();
        }
    });

    let mut handles = Vec::with_capacity(worker_count);
    for _ in 0..worker_count {
        let pq = peer_queue.clone();
        let sched = scheduler.clone();
        let m = meta.clone();
        let st = state.clone();
        let dir = save_dir.to_path_buf();
        handles.push(thread::spawn(move || {
            loop {
                if st.is_cancelled() {
                    break;
                }
                if sched.lock().map(|s| s.all_done()).unwrap_or(true) {
                    break;
                }
                let next_peer = {
                    let mut q = pq.lock().unwrap();
                    if q.is_empty() {
                        None
                    } else {
                        Some(q.remove(0))
                    }
                };
                let Some(addr) = next_peer else {
                    break;
                };
                let _ = peer_worker(addr, &peer_id, &m, &sched, &dir, &st);
            }
        }));
    }

    for h in handles {
        let _ = h.join();
    }
    monitor_done.store(1, Ordering::Relaxed);
    let _ = mon_handle.join();

    if state.is_cancelled() {
        return Err("Cancelled by user".to_string());
    }

    let all_done = scheduler.lock().map(|s| s.all_done()).unwrap_or(false);
    if !all_done {
        return Err("Download incomplete (all peers disconnected)".to_string());
    }

    state.set_status(&format!("Completed: {}", meta.name));
    state.log(format!("Torrent saved to {}", save_dir.join(&meta.name).display()));
    Ok(save_dir.join(&meta.name))
}

fn peer_worker(
    addr: SocketAddr,
    peer_id: &[u8; 20],
    meta: &Arc<TorrentMeta>,
    scheduler: &Arc<Mutex<PieceScheduler>>,
    save_dir: &Path,
    state: &Arc<DownloadState>,
) -> Result<(), String> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(4))
        .map_err(|e| format!("connect: {}", e))?;
    stream.set_read_timeout(Some(Duration::from_secs(10))).ok();
    stream.set_write_timeout(Some(Duration::from_secs(10))).ok();

    stream
        .write_all(&build_handshake(&meta.info_hash, peer_id))
        .map_err(|e| format!("hs write: {}", e))?;
    let mut hs_resp = [0u8; 68];
    stream
        .read_exact(&mut hs_resp)
        .map_err(|e| format!("hs read: {}", e))?;
    if &hs_resp[28..48] != &meta.info_hash {
        return Err("Info hash mismatch".to_string());
    }

    send_peer_message(&mut stream, 2, &[])?; // interested

    let num_pieces = meta.pieces.len();
    let mut peer_have = vec![false; num_pieces];
    let mut choked = true;
    let mut current_piece: Option<usize> = None;
    let mut piece_buf: Vec<u8> = Vec::new();
    let mut piece_blocks_done = 0usize;
    let mut piece_total_blocks = 0usize;
    let mut next_block_to_req = 0usize;
    let mut in_flight_blocks = 0usize;

    loop {
        if state.is_cancelled() {
            if let Some(p) = current_piece.take() {
                scheduler.lock().unwrap().release(p);
            }
            return Ok(());
        }

        if !choked {
            if current_piece.is_none() {
                let picked = scheduler.lock().unwrap().pick_piece(&peer_have);
                if let Some(p) = picked {
                    let psz = meta.piece_size(p);
                    piece_buf.clear();
                    piece_buf.resize(psz, 0);
                    piece_blocks_done = 0;
                    piece_total_blocks = (psz + BLOCK_SIZE - 1) / BLOCK_SIZE;
                    next_block_to_req = 0;
                    in_flight_blocks = 0;
                    current_piece = Some(p);
                } else if scheduler.lock().unwrap().all_done() {
                    return Ok(());
                }
            }

            if let Some(p) = current_piece {
                let psz = piece_buf.len();
                while in_flight_blocks < 8 && next_block_to_req < piece_total_blocks {
                    let off = next_block_to_req * BLOCK_SIZE;
                    let len = BLOCK_SIZE.min(psz - off);
                    let mut req = [0u8; 12];
                    req[0..4].copy_from_slice(&(p as u32).to_be_bytes());
                    req[4..8].copy_from_slice(&(off as u32).to_be_bytes());
                    req[8..12].copy_from_slice(&(len as u32).to_be_bytes());
                    send_peer_message(&mut stream, 6, &req)?;
                    next_block_to_req += 1;
                    in_flight_blocks += 1;
                }
            }
        }

        let msg = match read_peer_message(&mut stream) {
            Ok(m) => m,
            Err(e) => {
                if let Some(p) = current_piece.take() {
                    scheduler.lock().unwrap().release(p);
                }
                return Err(e);
            }
        };

        let Some((id, payload)) = msg else {
            continue;
        };

        match id {
            0 => choked = true,
            1 => choked = false,
            4 => {
                if payload.len() >= 4 {
                    let idx = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]])
                        as usize;
                    if idx < num_pieces {
                        peer_have[idx] = true;
                    }
                }
            }
            5 => {
                for (byte_idx, &b) in payload.iter().enumerate() {
                    for bit in 0..8 {
                        let piece_idx = byte_idx * 8 + bit;
                        if piece_idx < num_pieces && (b & (1 << (7 - bit))) != 0 {
                            peer_have[piece_idx] = true;
                        }
                    }
                }
            }
            7 => {
                if payload.len() < 8 {
                    continue;
                }
                let idx =
                    u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]) as usize;
                let begin =
                    u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]) as usize;
                let block = &payload[8..];

                if current_piece == Some(idx) && begin + block.len() <= piece_buf.len() {
                    piece_buf[begin..begin + block.len()].copy_from_slice(block);
                    piece_blocks_done += 1;
                    in_flight_blocks = in_flight_blocks.saturating_sub(1);
                    state
                        .downloaded_bytes
                        .fetch_add(block.len() as u64, Ordering::Relaxed);

                    if piece_blocks_done >= piece_total_blocks {
                        let hash = sha1(&piece_buf);
                        if hash == meta.pieces[idx] {
                            write_piece_to_files(save_dir, meta, idx, &piece_buf)?;
                            scheduler.lock().unwrap().mark_done(idx);
                        } else {
                            state.log(format!("Piece #{} SHA-1 mismatch from {}", idx, addr));
                            scheduler.lock().unwrap().release(idx);
                        }
                        current_piece = None;
                    }
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_magnet_hex_and_base32() {
        let hex = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Ubuntu+ISO&tr=http%3A%2F%2Ftracker.example%2Fann";
        let m = parse_magnet(hex).unwrap();
        assert_eq!(m.display_name.as_deref(), Some("Ubuntu ISO"));
        assert_eq!(m.trackers, vec!["http://tracker.example/ann"]);
        assert_eq!(m.info_hash[0], 0x01);
        assert_eq!(m.info_hash[19], 0x67);

        let b32 = "magnet:?xt=urn:btih:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
        let m2 = parse_magnet(b32).unwrap();
        assert_eq!(m2.info_hash, [0u8; 20]);
    }
}
