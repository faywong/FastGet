use crate::state::{format_bytes, DownloadState};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, PartialEq)]
pub struct TransferUrl {
    pub scheme: String,
    pub user: Option<String>,
    pub pass: Option<String>,
    pub host: String,
    pub port: u16,
    pub path: String,
    pub filename: String,
}

pub fn parse_transfer_url(url: &str) -> Result<TransferUrl, String> {
    let (scheme, rest) = if let Some(r) = url.strip_prefix("ftp://") {
        ("ftp", r)
    } else if let Some(r) = url.strip_prefix("sftp://") {
        ("sftp", r)
    } else {
        return Err("Not an ftp:// or sftp:// URL".to_string());
    };

    let (authority, path_part) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => return Err("URL missing remote file path".to_string()),
    };
    if path_part.len() <= 1 {
        return Err("URL missing remote filename".to_string());
    }

    let (userinfo, hostport) = match authority.rfind('@') {
        Some(idx) => (Some(&authority[..idx]), &authority[idx + 1..]),
        None => (None, authority),
    };

    let (user, pass) = match userinfo {
        Some(ui) => match ui.find(':') {
            Some(c) => (Some(ui[..c].to_string()), Some(ui[c + 1..].to_string())),
            None => (Some(ui.to_string()), None),
        },
        None => (None, None),
    };

    let default_port = if scheme == "ftp" { 21 } else { 22 };
    let (host, port) = match hostport.rfind(':') {
        Some(idx) => {
            let p = hostport[idx + 1..]
                .parse::<u16>()
                .map_err(|_| "Invalid port in URL".to_string())?;
            (hostport[..idx].to_string(), p)
        }
        None => (hostport.to_string(), default_port),
    };

    if host.is_empty() {
        return Err("Empty host in URL".to_string());
    }

    let raw_name = path_part.rsplit('/').next().unwrap_or("download.bin");
    let filename: String = raw_name
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            _ => c,
        })
        .collect();
    let filename = if filename.is_empty() {
        "download.bin".to_string()
    } else {
        filename
    };

    Ok(TransferUrl {
        scheme: scheme.to_string(),
        user,
        pass,
        host,
        port,
        path: path_part.to_string(),
        filename,
    })
}

fn read_ftp_response(reader: &mut BufReader<TcpStream>) -> Result<(u16, String), String> {
    let mut first_line = String::new();
    let n = reader
        .read_line(&mut first_line)
        .map_err(|e| format!("FTP read error: {}", e))?;
    if n == 0 {
        return Err("FTP server closed connection".to_string());
    }
    let trimmed = first_line.trim_end_matches(&['\r', '\n'][..]);
    if trimmed.len() < 3 {
        return Err(format!("Malformed FTP response: {}", trimmed));
    }
    let code = trimmed[..3]
        .parse::<u16>()
        .map_err(|_| format!("Invalid FTP code: {}", trimmed))?;

    let mut full = trimmed.to_string();
    if trimmed.as_bytes().get(3) == Some(&b'-') {
        let end_prefix = format!("{:03} ", code);
        loop {
            let mut line = String::new();
            let m = reader
                .read_line(&mut line)
                .map_err(|e| format!("FTP read error: {}", e))?;
            if m == 0 {
                break;
            }
            let t = line.trim_end_matches(&['\r', '\n'][..]);
            full.push('\n');
            full.push_str(t);
            if t.starts_with(&end_prefix) {
                break;
            }
        }
    }
    Ok((code, full))
}

fn send_ftp_cmd(
    reader: &mut BufReader<TcpStream>,
    cmd: &str,
) -> Result<(u16, String), String> {
    {
        let stream = reader.get_mut();
        stream
            .write_all(format!("{}\r\n", cmd).as_bytes())
            .map_err(|e| format!("FTP write error: {}", e))?;
    }
    read_ftp_response(reader)
}

fn parse_pasv_addr(resp: &str) -> Result<SocketAddrV4, String> {
    let start = resp.find('(').ok_or("PASV missing '('")?;
    let end = resp[start..].find(')').ok_or("PASV missing ')'")? + start;
    let nums: Vec<u8> = resp[start + 1..end]
        .split(',')
        .filter_map(|s| s.trim().parse::<u8>().ok())
        .collect();
    if nums.len() != 6 {
        return Err(format!("Invalid PASV tuple: {}", &resp[start + 1..end]));
    }
    let ip = Ipv4Addr::new(nums[0], nums[1], nums[2], nums[3]);
    let port = ((nums[4] as u16) << 8) | (nums[5] as u16);
    Ok(SocketAddrV4::new(ip, port))
}

pub fn run_ftp_download(
    url: &str,
    save_dir: &Path,
    state: Arc<DownloadState>,
) -> Result<PathBuf, String> {
    let parsed = parse_transfer_url(url)?;
    state.set_status("Connecting to FTP server...");
    state.log(format!("FTP: connecting {}:{}", parsed.host, parsed.port));

    let ctrl = TcpStream::connect((parsed.host.as_str(), parsed.port))
        .map_err(|e| format!("FTP connect failed: {}", e))?;
    ctrl.set_read_timeout(Some(Duration::from_secs(20))).ok();
    ctrl.set_write_timeout(Some(Duration::from_secs(20))).ok();
    let mut reader = BufReader::new(ctrl);

    let (code, msg) = read_ftp_response(&mut reader)?;
    if code != 220 {
        return Err(format!("Unexpected FTP greeting {}: {}", code, msg));
    }

    let user = parsed.user.as_deref().unwrap_or("anonymous");
    let pass = parsed.pass.as_deref().unwrap_or("anonymous@fastget");
    let (code, msg) = send_ftp_cmd(&mut reader, &format!("USER {}", user))?;
    if code == 331 {
        let (code2, msg2) = send_ftp_cmd(&mut reader, &format!("PASS {}", pass))?;
        if code2 != 230 {
            return Err(format!("FTP login failed ({}): {}", code2, msg2));
        }
    } else if code != 230 {
        return Err(format!("FTP USER rejected ({}): {}", code, msg));
    }

    let (code, msg) = send_ftp_cmd(&mut reader, "TYPE I")?;
    if code != 200 {
        return Err(format!("FTP TYPE I failed ({}): {}", code, msg));
    }

    if let Ok((213, size_msg)) = send_ftp_cmd(&mut reader, &format!("SIZE {}", parsed.path)) {
        if let Some(sz_str) = size_msg.split_whitespace().nth(1) {
            if let Ok(sz) = sz_str.parse::<u64>() {
                state.total_bytes.store(sz, Ordering::Relaxed);
                state.log(format!("FTP file size: {}", format_bytes(sz)));
            }
        }
    }

    let (code, pasv_msg) = send_ftp_cmd(&mut reader, "PASV")?;
    if code != 227 {
        return Err(format!("FTP PASV failed ({}): {}", code, pasv_msg));
    }
    let data_addr = parse_pasv_addr(&pasv_msg)?;
    let mut data_stream =
        TcpStream::connect(data_addr).map_err(|e| format!("FTP data connect failed: {}", e))?;
    data_stream
        .set_read_timeout(Some(Duration::from_secs(20)))
        .ok();

    let (code, retr_msg) = send_ftp_cmd(&mut reader, &format!("RETR {}", parsed.path))?;
    if code != 150 && code != 125 {
        return Err(format!("FTP RETR failed ({}): {}", code, retr_msg));
    }

    let final_path = save_dir.join(&parsed.filename);
    let part_path = save_dir.join(format!("{}.part", parsed.filename));
    let mut out = File::create(&part_path).map_err(|e| format!("Create file failed: {}", e))?;

    state.set_status("Downloading via FTP...");
    let mut buf = [0u8; 32768];
    let mut last_tick = Instant::now();
    let mut tick_bytes = 0u64;

    loop {
        if state.is_cancelled() {
            let _ = send_ftp_cmd(&mut reader, "QUIT");
            return Err("Cancelled by user".to_string());
        }
        let n = data_stream
            .read(&mut buf)
            .map_err(|e| format!("FTP data read error: {}", e))?;
        if n == 0 {
            break;
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("Write error: {}", e))?;
        state.downloaded_bytes.fetch_add(n as u64, Ordering::Relaxed);
        tick_bytes += n as u64;

        let elapsed = last_tick.elapsed().as_secs_f64();
        if elapsed >= 0.4 {
            state
                .speed_bps
                .store((tick_bytes as f64 / elapsed) as u64, Ordering::Relaxed);
            tick_bytes = 0;
            last_tick = Instant::now();
        }
    }
    drop(out);
    drop(data_stream);

    let _ = read_ftp_response(&mut reader);
    let _ = send_ftp_cmd(&mut reader, "QUIT");

    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).map_err(|e| format!("Rename failed: {}", e))?;
    state.set_status(&format!("Completed: {}", parsed.filename));
    state.log(format!("Saved to {}", final_path.display()));
    Ok(final_path)
}

pub fn run_sftp_download(
    url: &str,
    save_dir: &Path,
    state: Arc<DownloadState>,
) -> Result<PathBuf, String> {
    let parsed = parse_transfer_url(url)?;
    let sftp_bin = if Path::new(r"C:\Windows\System32\OpenSSH\sftp.exe").exists() {
        r"C:\Windows\System32\OpenSSH\sftp.exe"
    } else {
        "sftp"
    };

    let final_path = save_dir.join(&parsed.filename);
    let part_path = save_dir.join(format!("{}.part", parsed.filename));
    let _ = fs::remove_file(&part_path);

    let target = match &parsed.user {
        Some(u) => format!("{}@{}", u, parsed.host),
        None => parsed.host.clone(),
    };

    state.set_status("Downloading via SFTP...");
    state.log(format!(
        "SFTP: connecting {}:{} -> {}",
        target, parsed.port, parsed.path
    ));

    let mut cmd = Command::new(sftp_bin);
    cmd.creation_flags(CREATE_NO_WINDOW)
        .arg("-P")
        .arg(parsed.port.to_string())
        .arg("-o")
        .arg("StrictHostKeyChecking=accept-new")
        .arg("-b")
        .arg("-")
        .arg(&target)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(pass) = &parsed.pass {
        if let Ok(exe) = std::env::current_exe() {
            cmd.env("SSH_ASKPASS", exe)
                .env("SSH_ASKPASS_REQUIRE", "force")
                .env("DISPLAY", "1")
                .env("FASTGET_SFTP_PASS", pass)
                .arg("-o")
                .arg("BatchMode=no");
        }
    } else {
        cmd.arg("-o").arg("BatchMode=yes");
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch OpenSSH sftp: {}", e))?;

    if let Some(mut stdin) = child.stdin.take() {
        let batch = format!(
            "get \"{}\" \"{}\"\nbye\n",
            parsed.path.replace('"', "\\\""),
            part_path.to_string_lossy().replace('\\', "/")
        );
        let _ = stdin.write_all(batch.as_bytes());
    }

    let mut prev_bytes = 0u64;
    let mut last_tick = Instant::now();
    loop {
        if state.is_cancelled() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Cancelled by user".to_string());
        }
        if let Ok(meta) = fs::metadata(&part_path) {
            let cur = meta.len();
            state.downloaded_bytes.store(cur, Ordering::Relaxed);
            let dt = last_tick.elapsed().as_secs_f64();
            if dt >= 0.4 {
                state
                    .speed_bps
                    .store(((cur.saturating_sub(prev_bytes)) as f64 / dt) as u64, Ordering::Relaxed);
                prev_bytes = cur;
                last_tick = Instant::now();
            }
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    let mut err_msg = String::new();
                    if let Some(mut stderr) = child.stderr.take() {
                        let _ = stderr.read_to_string(&mut err_msg);
                    }
                    return Err(format!(
                        "SFTP exited with {}: {}",
                        status,
                        err_msg.trim()
                    ));
                }
                break;
            }
            Ok(None) => thread::sleep(Duration::from_millis(250)),
            Err(e) => return Err(format!("SFTP wait error: {}", e)),
        }
    }

    if let Ok(meta) = fs::metadata(&part_path) {
        state.downloaded_bytes.store(meta.len(), Ordering::Relaxed);
        state.total_bytes.store(meta.len(), Ordering::Relaxed);
    }
    if final_path.exists() {
        let _ = fs::remove_file(&final_path);
    }
    fs::rename(&part_path, &final_path).map_err(|e| format!("Rename failed: {}", e))?;
    state.set_status(&format!("Completed: {}", parsed.filename));
    state.log(format!("Saved to {}", final_path.display()));
    Ok(final_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    #[test]
    fn test_parse_ftp_and_sftp_urls() {
        let f = parse_transfer_url("ftp://user:secret@example.com:2121/pub/file.iso").unwrap();
        assert_eq!(f.scheme, "ftp");
        assert_eq!(f.user.as_deref(), Some("user"));
        assert_eq!(f.pass.as_deref(), Some("secret"));
        assert_eq!(f.host, "example.com");
        assert_eq!(f.port, 2121);
        assert_eq!(f.path, "/pub/file.iso");
        assert_eq!(f.filename, "file.iso");

        let s = parse_transfer_url("sftp://deploy@10.0.0.5/var/log/app.tar.gz").unwrap();
        assert_eq!(s.scheme, "sftp");
        assert_eq!(s.user.as_deref(), Some("deploy"));
        assert_eq!(s.pass, None);
        assert_eq!(s.port, 22);
        assert_eq!(s.filename, "app.tar.gz");
    }

    #[test]
    fn test_ftp_download_local_server() {
        let payload = b"FastGet FTP protocol test payload 0123456789abcdef!".to_vec();
        let ctrl_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let ctrl_port = ctrl_listener.local_addr().unwrap().port();
        let data_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let data_port = data_listener.local_addr().unwrap().port();
        let p1 = (data_port >> 8) as u8;
        let p2 = (data_port & 0xFF) as u8;
        let payload_clone = payload.clone();

        let srv = thread::spawn(move || {
            let (mut ctrl, _) = ctrl_listener.accept().unwrap();
            ctrl.write_all(b"220 FastGet Mock FTP Ready\r\n").unwrap();
            let mut reader = BufReader::new(ctrl.try_clone().unwrap());
            let mut line = String::new();
            loop {
                line.clear();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let cmd = line.trim();
                if cmd.starts_with("USER ") {
                    ctrl.write_all(b"331 Password required\r\n").unwrap();
                } else if cmd.starts_with("PASS ") {
                    ctrl.write_all(b"230 Logged in\r\n").unwrap();
                } else if cmd == "TYPE I" {
                    ctrl.write_all(b"200 Binary mode\r\n").unwrap();
                } else if cmd.starts_with("SIZE ") {
                    ctrl.write_all(format!("213 {}\r\n", payload_clone.len()).as_bytes())
                        .unwrap();
                } else if cmd == "PASV" {
                    ctrl.write_all(
                        format!("227 Entering Passive Mode (127,0,0,1,{},{})\r\n", p1, p2)
                            .as_bytes(),
                    )
                    .unwrap();
                } else if cmd.starts_with("RETR ") {
                    let (mut data, _) = data_listener.accept().unwrap();
                    ctrl.write_all(b"150 Opening data connection\r\n").unwrap();
                    data.write_all(&payload_clone).unwrap();
                    drop(data);
                    ctrl.write_all(b"226 Transfer complete\r\n").unwrap();
                } else if cmd == "QUIT" {
                    ctrl.write_all(b"221 Goodbye\r\n").unwrap();
                    break;
                }
            }
        });

        let tmp_dir = std::env::temp_dir().join("fastget_ftp_test");
        let _ = fs::remove_dir_all(&tmp_dir);
        fs::create_dir_all(&tmp_dir).unwrap();

        let state = DownloadState::new();
        let url = format!("ftp://test:pw@127.0.0.1:{}/hello.bin", ctrl_port);
        let out_path = run_ftp_download(&url, &tmp_dir, state).unwrap();
        assert_eq!(fs::read(&out_path).unwrap(), payload);

        let _ = fs::remove_dir_all(&tmp_dir);
        let _ = srv.join();
    }
}
