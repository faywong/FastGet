use crate::state::{format_bytes, DownloadState};
use crate::win32::*;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Instant;

struct ParsedUrl {
    host: String,
    port: u16,
    path: String,
    is_https: bool,
}

fn crack_url(url: &str) -> Result<ParsedUrl, String> {
    let wide = to_wide(url);
    let mut host_buf = vec![0u16; 512];
    let mut path_buf = vec![0u16; 2048];
    let mut extra_buf = vec![0u16; 2048];
    let mut scheme_buf = vec![0u16; 32];

    let mut comps = URL_COMPONENTSW {
        dwStructSize: std::mem::size_of::<URL_COMPONENTSW>() as DWORD,
        lpszScheme: scheme_buf.as_mut_ptr(),
        dwSchemeLength: scheme_buf.len() as DWORD,
        nScheme: 0,
        lpszHostName: host_buf.as_mut_ptr(),
        dwHostNameLength: host_buf.len() as DWORD,
        nPort: 0,
        lpszUserName: std::ptr::null_mut(),
        dwUserNameLength: 0,
        lpszPassword: std::ptr::null_mut(),
        dwPasswordLength: 0,
        lpszUrlPath: path_buf.as_mut_ptr(),
        dwUrlPathLength: path_buf.len() as DWORD,
        lpszExtraInfo: extra_buf.as_mut_ptr(),
        dwExtraInfoLength: extra_buf.len() as DWORD,
    };

    unsafe {
        if WinHttpCrackUrl(wide.as_ptr(), 0, 0, &mut comps) == 0 {
            return Err(format!("Invalid URL (WinHTTP error {})", GetLastError()));
        }
    }

    let scheme = from_wide(&scheme_buf).to_ascii_lowercase();
    let is_https = match scheme.as_str() {
        "https" => true,
        "http" => false,
        _ => return Err(format!("Unsupported URL scheme: {}", scheme)),
    };
    let host = from_wide(&host_buf);
    let mut path = from_wide(&path_buf);
    let extra = from_wide(&extra_buf);
    if !extra.is_empty() {
        path.push_str(&extra);
    }
    if path.is_empty() {
        path.push('/');
    }

    Ok(ParsedUrl {
        host,
        port: comps.nPort,
        path,
        is_https,
    })
}

struct WinHttpHandle(HINTERNET);
impl Drop for WinHttpHandle {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                WinHttpCloseHandle(self.0);
            }
        }
    }
}

fn open_session() -> Result<WinHttpHandle, String> {
    let agent = to_wide("mini-axel/0.1");
    unsafe {
        let mut h = WinHttpOpen(
            agent.as_ptr(),
            WINHTTP_ACCESS_TYPE_AUTOMATIC_PROXY,
            WINHTTP_NO_PROXY_NAME,
            WINHTTP_NO_PROXY_BYPASS,
            0,
        );
        if h.is_null() {
            h = WinHttpOpen(
                agent.as_ptr(),
                WINHTTP_ACCESS_TYPE_DEFAULT_PROXY,
                WINHTTP_NO_PROXY_NAME,
                WINHTTP_NO_PROXY_BYPASS,
                0,
            );
        }
        if h.is_null() {
            return Err(format!("WinHttpOpen failed: {}", GetLastError()));
        }
        WinHttpSetTimeouts(h, 15_000, 15_000, 30_000, 30_000);
        Ok(WinHttpHandle(h))
    }
}

struct HttpProbe {
    status: u32,
    content_length: Option<u64>,
    accept_ranges: bool,
    filename: Option<String>,
}

fn query_raw_headers(h_req: HINTERNET) -> String {
    unsafe {
        let mut size: DWORD = 0;
        WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            WINHTTP_HEADER_NAME_BY_INDEX,
            std::ptr::null_mut(),
            &mut size,
            WINHTTP_NO_HEADER_INDEX,
        );
        if size == 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (size as usize / 2) + 2];
        if WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_RAW_HEADERS_CRLF,
            WINHTTP_HEADER_NAME_BY_INDEX,
            buf.as_mut_ptr() as *mut _,
            &mut size,
            WINHTTP_NO_HEADER_INDEX,
        ) != 0
        {
            from_wide(&buf)
        } else {
            String::new()
        }
    }
}

fn query_status_code(h_req: HINTERNET) -> u32 {
    unsafe {
        let mut status: DWORD = 0;
        let mut size = std::mem::size_of::<DWORD>() as DWORD;
        WinHttpQueryHeaders(
            h_req,
            WINHTTP_QUERY_STATUS_CODE | WINHTTP_QUERY_FLAG_NUMBER,
            WINHTTP_HEADER_NAME_BY_INDEX,
            &mut status as *mut DWORD as *mut _,
            &mut size,
            WINHTTP_NO_HEADER_INDEX,
        );
        status
    }
}

fn parse_filename_from_headers(headers: &str) -> Option<String> {
    for line in headers.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("content-disposition:") {
            if let Some(pos) = lower.find("filename=") {
                let raw = line[pos + 9..].trim();
                let name = raw
                    .split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .trim_matches('"')
                    .trim_matches('\'');
                if !name.is_empty() {
                    return Some(sanitize_filename(name));
                }
            }
        }
    }
    None
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "download.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

fn filename_from_url(url: &str) -> String {
    let without_query = url.split('?').next().unwrap_or(url);
    let without_frag = without_query.split('#').next().unwrap_or(without_query);
    let last = without_frag.rsplit('/').next().unwrap_or("");
    if last.is_empty() || last.contains(':') {
        "download.bin".to_string()
    } else {
        sanitize_filename(last)
    }
}

fn send_request(
    session: HINTERNET,
    parsed: &ParsedUrl,
    verb: &str,
    range_header: Option<&str>,
) -> Result<(WinHttpHandle, WinHttpHandle), String> {
    let host_w = to_wide(&parsed.host);
    let verb_w = to_wide(verb);
    let path_w = to_wide(&parsed.path);
    let flags = if parsed.is_https { WINHTTP_FLAG_SECURE } else { 0 };

    unsafe {
        let h_conn = WinHttpConnect(session, host_w.as_ptr(), parsed.port, 0);
        if h_conn.is_null() {
            return Err(format!("WinHttpConnect failed: {}", GetLastError()));
        }
        let conn = WinHttpHandle(h_conn);

        let h_req = WinHttpOpenRequest(
            conn.0,
            verb_w.as_ptr(),
            path_w.as_ptr(),
            std::ptr::null(),
            WINHTTP_NO_REFERER,
            WINHTTP_DEFAULT_ACCEPT_TYPES,
            flags,
        );
        if h_req.is_null() {
            return Err(format!("WinHttpOpenRequest failed: {}", GetLastError()));
        }
        let req = WinHttpHandle(h_req);

        if let Some(range) = range_header {
            let hdr_w = to_wide(&format!("Range: {}\r\n", range));
            WinHttpAddRequestHeaders(req.0, hdr_w.as_ptr(), u32::MAX, WINHTTP_ADDREQ_FLAG_ADD);
        }

        if WinHttpSendRequest(
            req.0,
            WINHTTP_NO_ADDITIONAL_HEADERS,
            0,
            WINHTTP_NO_REQUEST_DATA,
            0,
            0,
            0,
        ) == 0
        {
            return Err(format!("WinHttpSendRequest failed: {}", GetLastError()));
        }

        if WinHttpReceiveResponse(req.0, std::ptr::null_mut()) == 0 {
            return Err(format!("WinHttpReceiveResponse failed: {}", GetLastError()));
        }

        Ok((conn, req))
    }
}

fn probe_url(session: HINTERNET, parsed: &ParsedUrl) -> Result<HttpProbe, String> {
    // Try Range: bytes=0-0 first so we simultaneously learn Content-Range total & range support
    if let Ok((_conn, req)) = send_request(session, parsed, "GET", Some("bytes=0-0")) {
        let status = query_status_code(req.0);
        let headers = query_raw_headers(req.0);
        let filename = parse_filename_from_headers(&headers);
        if status == 206 {
            let mut total = None;
            for line in headers.lines() {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("content-range:") {
                    if let Some(slash) = line.rfind('/') {
                        if let Ok(len) = line[slash + 1..].trim().parse::<u64>() {
                            total = Some(len);
                        }
                    }
                }
            }
            if total.is_some() {
                return Ok(HttpProbe {
                    status,
                    content_length: total,
                    accept_ranges: true,
                    filename,
                });
            }
        }
        if (200..300).contains(&status) {
            let mut cl = None;
            let mut accept_ranges = false;
            for line in headers.lines() {
                let lower = line.to_ascii_lowercase();
                if lower.starts_with("content-length:") {
                    if let Ok(len) = line["content-length:".len()..].trim().parse::<u64>() {
                        cl = Some(len);
                    }
                } else if lower.starts_with("accept-ranges:") && lower.contains("bytes") {
                    accept_ranges = true;
                }
            }
            return Ok(HttpProbe {
                status,
                content_length: cl,
                accept_ranges,
                filename,
            });
        }
    }

    // Fallback HEAD
    let (_conn, req) = send_request(session, parsed, "HEAD", None)?;
    let status = query_status_code(req.0);
    let headers = query_raw_headers(req.0);
    let filename = parse_filename_from_headers(&headers);
    let mut cl = None;
    let mut accept_ranges = false;
    for line in headers.lines() {
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("content-length:") {
            if let Ok(len) = line["content-length:".len()..].trim().parse::<u64>() {
                cl = Some(len);
            }
        } else if lower.starts_with("accept-ranges:") && lower.contains("bytes") {
            accept_ranges = true;
        }
    }
    Ok(HttpProbe {
        status,
        content_length: cl,
        accept_ranges,
        filename,
    })
}

/// Simple synchronous HTTP GET into memory (also reused by BT HTTP tracker).
pub fn http_get_bytes(url: &str) -> Result<Vec<u8>, String> {
    let parsed = crack_url(url)?;
    let session = open_session()?;
    let (_conn, req) = send_request(session.0, &parsed, "GET", None)?;
    let status = query_status_code(req.0);
    if !(200..300).contains(&status) {
        return Err(format!("HTTP status {}", status));
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 16384];
    loop {
        let mut read: DWORD = 0;
        let ok = unsafe {
            WinHttpReadData(
                req.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as DWORD,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(format!("WinHttpReadData failed: {}", unsafe { GetLastError() }));
        }
        if read == 0 {
            break;
        }
        out.extend_from_slice(&buf[..read as usize]);
    }
    Ok(out)
}

pub fn run_http_download(
    url: &str,
    save_dir: &Path,
    threads: usize,
    state: Arc<DownloadState>,
) -> Result<PathBuf, String> {
    let parsed = crack_url(url)?;
    let session = open_session()?;

    state.set_status("Probing URL...");
    state.log(format!("HTTP: probing {}", url));
    let probe = probe_url(session.0, &parsed)?;
    if !(200..300).contains(&probe.status) {
        return Err(format!("Server returned HTTP {}", probe.status));
    }

    let filename = probe.filename.unwrap_or_else(|| filename_from_url(url));
    let final_path = save_dir.join(&filename);
    let part_path = save_dir.join(format!("{}.part", filename));

    let total = probe.content_length.unwrap_or(0);
    state.total_bytes.store(total, Ordering::Relaxed);

    let effective_threads = if probe.accept_ranges && total >= 64 * 1024 {
        threads.clamp(1, 32)
    } else {
        1
    };

    state.log(format!(
        "File: {} | Size: {} | Threads: {} (Range: {})",
        filename,
        if total > 0 {
            format_bytes(total)
        } else {
            "unknown".to_string()
        },
        effective_threads,
        probe.accept_ranges
    ));

    if effective_threads == 1 {
        download_single(session.0, &parsed, &part_path, state.clone())?;
    } else {
        download_multi(url, &part_path, total, effective_threads, state.clone())?;
    }

    if state.is_cancelled() {
        return Err("Cancelled by user".to_string());
    }

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).map_err(|e| format!("Rename failed: {}", e))?;
    state.set_status(&format!("Completed: {}", filename));
    state.log(format!("Saved to {}", final_path.display()));
    Ok(final_path)
}

fn download_single(
    session: HINTERNET,
    parsed: &ParsedUrl,
    part_path: &Path,
    state: Arc<DownloadState>,
) -> Result<(), String> {
    state.set_status("Downloading (1 thread)...");
    let (_conn, req) = send_request(session, parsed, "GET", None)?;
    let mut file = File::create(part_path).map_err(|e| format!("Create file failed: {}", e))?;
    let mut buf = [0u8; 32768];
    let mut last_tick = Instant::now();
    let mut tick_bytes = 0u64;

    loop {
        if state.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        let mut read: DWORD = 0;
        let ok = unsafe {
            WinHttpReadData(
                req.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as DWORD,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(format!("Read error: {}", unsafe { GetLastError() }));
        }
        if read == 0 {
            break;
        }
        file.write_all(&buf[..read as usize])
            .map_err(|e| format!("Write error: {}", e))?;
        let n = read as u64;
        state.downloaded_bytes.fetch_add(n, Ordering::Relaxed);
        tick_bytes += n;

        let elapsed = last_tick.elapsed().as_secs_f64();
        if elapsed >= 0.4 {
            state
                .speed_bps
                .store((tick_bytes as f64 / elapsed) as u64, Ordering::Relaxed);
            tick_bytes = 0;
            last_tick = Instant::now();
        }
    }
    Ok(())
}

fn download_multi(
    url: &str,
    part_path: &Path,
    total: u64,
    threads: usize,
    state: Arc<DownloadState>,
) -> Result<(), String> {
    // Pre-allocate .part file
    {
        let f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(part_path)
            .map_err(|e| format!("Open part file failed: {}", e))?;
        f.set_len(total)
            .map_err(|e| format!("Pre-allocate failed: {}", e))?;
    }

    let meta_path = PathBuf::from(format!("{}.meta", part_path.display()));
    let _ = fs::remove_file(&meta_path);

    state.set_status(&format!("Downloading ({} threads)...", threads));

    let chunk_size = total / threads as u64;
    let mut handles = Vec::with_capacity(threads);
    let url_owned = url.to_string();

    // Speed monitor thread
    let monitor_state = state.clone();
    let monitor_done = Arc::new(AtomicU64::new(0));
    let monitor_done_flag = monitor_done.clone();
    let monitor_handle = thread::spawn(move || {
        let mut prev = 0u64;
        let mut last = Instant::now();
        while monitor_done_flag.load(Ordering::Relaxed) == 0 && !monitor_state.is_cancelled() {
            thread::sleep(std::time::Duration::from_millis(400));
            let cur = monitor_state.downloaded_bytes.load(Ordering::Relaxed);
            let dt = last.elapsed().as_secs_f64();
            if dt > 0.0 {
                let speed = ((cur.saturating_sub(prev)) as f64 / dt) as u64;
                monitor_state.speed_bps.store(speed, Ordering::Relaxed);
            }
            prev = cur;
            last = Instant::now();
        }
    });

    for idx in 0..threads {
        let start = idx as u64 * chunk_size;
        let end = if idx == threads - 1 {
            total - 1
        } else {
            (idx as u64 + 1) * chunk_size - 1
        };
        let u = url_owned.clone();
        let p = part_path.to_path_buf();
        let st = state.clone();

        handles.push(thread::spawn(move || -> Result<(), String> {
            download_range_with_retry(idx, &u, &p, start, end, st)
        }));
    }

    let mut first_err: Option<String> = None;
    for h in handles {
        match h.join() {
            Ok(Ok(())) => {}
            Ok(Err(e)) => {
                if first_err.is_none() {
                    first_err = Some(e);
                }
                state.cancel.store(true, Ordering::Relaxed);
            }
            Err(_) => {
                if first_err.is_none() {
                    first_err = Some("Worker thread panicked".to_string());
                }
                state.cancel.store(true, Ordering::Relaxed);
            }
        }
    }

    monitor_done.store(1, Ordering::Relaxed);
    let _ = monitor_handle.join();

    if let Some(err) = first_err {
        return Err(err);
    }
    Ok(())
}

fn download_range_with_retry(
    idx: usize,
    url: &str,
    part_path: &Path,
    start: u64,
    end: u64,
    state: Arc<DownloadState>,
) -> Result<(), String> {
    let mut offset = start;
    let mut attempts = 0;

    loop {
        if state.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        match download_range_once(url, part_path, offset, end, &state) {
            Ok(done_up_to) => {
                offset = done_up_to;
                if offset > end {
                    state.log(format!("Thread #{} finished ({}-{})", idx + 1, start, end));
                    return Ok(());
                }
            }
            Err(e) => {
                attempts += 1;
                if attempts >= 3 || state.is_cancelled() {
                    return Err(format!("Thread #{} failed: {}", idx + 1, e));
                }
                state.log(format!(
                    "Thread #{} retry {}/3 at {}: {}",
                    idx + 1,
                    attempts,
                    offset,
                    e
                ));
                thread::sleep(std::time::Duration::from_millis(500));
            }
        }
    }
}

fn download_range_once(
    url: &str,
    part_path: &Path,
    start: u64,
    end: u64,
    state: &Arc<DownloadState>,
) -> Result<u64, String> {
    let parsed = crack_url(url)?;
    let session = open_session()?;
    let range = format!("bytes={}-{}", start, end);
    let (_conn, req) = send_request(session.0, &parsed, "GET", Some(&range))?;
    let status = query_status_code(req.0);
    if status != 206 && status != 200 {
        return Err(format!("Unexpected HTTP {}", status));
    }

    let mut file = OpenOptions::new()
        .write(true)
        .open(part_path)
        .map_err(|e| format!("Open file failed: {}", e))?;
    file.seek(SeekFrom::Start(start))
        .map_err(|e| format!("Seek failed: {}", e))?;

    let mut pos = start;
    let mut buf = [0u8; 32768];
    while pos <= end {
        if state.is_cancelled() {
            return Err("Cancelled".to_string());
        }
        let mut read: DWORD = 0;
        let ok = unsafe {
            WinHttpReadData(
                req.0,
                buf.as_mut_ptr() as *mut _,
                buf.len() as DWORD,
                &mut read,
            )
        };
        if ok == 0 {
            return Err(format!("WinHttpReadData error {}", unsafe { GetLastError() }));
        }
        if read == 0 {
            break;
        }
        let remain = (end - pos + 1) as usize;
        let take = remain.min(read as usize);
        file.write_all(&buf[..take])
            .map_err(|e| format!("Write error: {}", e))?;
        pos += take as u64;
        state.downloaded_bytes.fetch_add(take as u64, Ordering::Relaxed);
    }

    Ok(pos)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Read;
    use std::net::TcpListener;

    #[test]
    fn test_http_multithread_range_download() {
        let payload: Vec<u8> = (0..(128 * 1024)).map(|i| (i % 251) as u8).collect();
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let data_arc = Arc::new(payload.clone());

        // Serve 1 probe + 4 range threads (plus potential retries)
        let server = thread::spawn(move || {
            for stream in listener.incoming().take(5) {
                let Ok(mut s) = stream else { break };
                let d = data_arc.clone();
                thread::spawn(move || {
                    let mut req_buf = [0u8; 2048];
                    let n = s.read(&mut req_buf).unwrap_or(0);
                    let req = String::from_utf8_lossy(&req_buf[..n]);
                    let mut range_opt = None;
                    for line in req.lines() {
                        let lower = line.to_ascii_lowercase();
                        if let Some(val) = lower.strip_prefix("range: bytes=") {
                            let mut parts = val.trim().split('-');
                            if let (Some(a), Some(b)) = (parts.next(), parts.next()) {
                                if let (Ok(start), Ok(end)) = (a.parse::<usize>(), b.parse::<usize>())
                                {
                                    range_opt = Some((start, end));
                                }
                            }
                        }
                    }
                    if let Some((start, end)) = range_opt {
                        let end = end.min(d.len() - 1);
                        let slice = &d[start..=end];
                        let hdr = format!(
                            "HTTP/1.1 206 Partial Content\r\nContent-Length: {}\r\nContent-Range: bytes {}-{}/{}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            slice.len(),
                            start,
                            end,
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(slice);
                    } else {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                            d.len()
                        );
                        let _ = s.write_all(hdr.as_bytes());
                        let _ = s.write_all(&d);
                    }
                });
            }
        });

        let tmp_dir = std::env::temp_dir().join("mini_axel_http_test");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let state = DownloadState::new();
        let url = format!("http://127.0.0.1:{}/testfile.bin", port);
        let out_path = run_http_download(&url, &tmp_dir, 4, state).unwrap();
        let downloaded = fs::read(&out_path).unwrap();
        assert_eq!(downloaded, payload);

        let _ = fs::remove_dir_all(&tmp_dir);
        let _ = server.join();
    }
}

