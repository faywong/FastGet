# Mini-Axel

An ultra-small, zero-dependency multi-threaded HTTP/HTTPS and BitTorrent downloader for Windows with a native Win32 GUI.

## Features

- **Tiny binary**: Zero external Rust crate dependencies (`std` + native Windows `win32`/`winhttp` DLLs), compiled with `opt-level = "z"`, `lto = "fat"`, `panic = "abort"`, `strip = true`.
- **HTTP/HTTPS multi-threaded download** (axel-style): Probes `Range` support and splits downloads into configurable concurrent byte-range threads via WinHTTP.
- **BitTorrent protocol**: Supports `.torrent` files (local or HTTP/HTTPS URL) and `magnet:` links (via BEP-9/BEP-10 `ut_metadata`), HTTP/HTTPS trackers, UDP trackers (BEP-15), multi-peer piece scheduling, and SHA-1 piece verification.
- **Native Win32 GUI**: Standard Windows controls (`EDIT`, `BUTTON`, `msctls_progress32`, `LISTBOX`) with live speed, progress bar, and log output.

## Build

```powershell
cargo test
cargo build --release
```
