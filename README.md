# FastGet

An ultra-small, zero-dependency multi-threaded downloader for Windows with a native Win32 GUI, supporting **HTTP/HTTPS**, **BitTorrent**, **FTP**, and **SFTP**.

## Features

- **Tiny binary**: Zero external Rust crate dependencies (`std` + native Windows `win32`/`winhttp` DLLs + built-in OpenSSH `sftp.exe`), compiled with `opt-level = "z"`, `lto = "fat"`, `panic = "abort"`, `strip = true`.
- **HTTP/HTTPS multi-threaded download**: Probes `Range` support and splits downloads into configurable concurrent byte-range threads via WinHTTP.
- **BitTorrent protocol**: Supports `.torrent` files (local or HTTP/HTTPS URL) and `magnet:` links (via BEP-9/BEP-10 `ut_metadata`), HTTP/HTTPS trackers, UDP trackers (BEP-15), multi-peer piece scheduling, and SHA-1 piece verification.
- **FTP (`ftp://`)**: Pure-Rust RFC 959 FTP client (`USER`/`PASS`, `TYPE I`, `SIZE`, `PASV`, `REST`, `RETR`) with support for `ftp://user:pass@host:port/path` and anonymous login.
- **SFTP (`sftp://`)**: Uses Windows built-in OpenSSH (`sftp.exe`) with key-based auth or password auth (`SSH_ASKPASS`), supporting `sftp://user[:pass]@host[:port]/path`.
- **Native Win32 GUI**: Standard Windows controls with live progress bar, transfer speed, and log output.

## Build & Test

```powershell
cargo test
cargo build --release
```
