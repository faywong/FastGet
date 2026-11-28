#![windows_subsystem = "windows"]

mod bencode;
mod bt;
mod ftp;
mod http;
mod sha1;
mod state;
mod win32;

use state::{format_bytes, DownloadState};
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use win32::*;

const IDC_URL: usize = 101;
const IDC_BROWSE_TORRENT: usize = 102;
const IDC_DIR: usize = 103;
const IDC_BROWSE_DIR: usize = 104;
const IDC_THREADS: usize = 105;
const IDC_START: usize = 106;
const IDC_CANCEL: usize = 107;
const IDC_PROGRESS: usize = 108;
const IDC_STATUS: usize = 109;
const IDC_LOG: usize = 110;
const TIMER_ID: usize = 1;

struct UiHandles {
    hwnd: HWND,
    url_edit: HWND,
    browse_torrent_btn: HWND,
    dir_edit: HWND,
    browse_dir_btn: HWND,
    threads_edit: HWND,
    start_btn: HWND,
    cancel_btn: HWND,
    progress: HWND,
    status_lbl: HWND,
    log_list: HWND,
    state: Arc<DownloadState>,
    logged_count: usize,
}

unsafe impl Send for UiHandles {}
static UI: Mutex<Option<UiHandles>> = Mutex::new(None);
static DEFAULT_DIR: OnceLock<String> = OnceLock::new();

fn get_default_download_dir() -> &'static str {
    DEFAULT_DIR.get_or_init(|| {
        if let Ok(profile) = std::env::var("USERPROFILE") {
            let dl = PathBuf::from(&profile).join("Downloads");
            if dl.is_dir() {
                return dl.to_string_lossy().into_owned();
            }
            return profile;
        }
        ".".to_string()
    })
}

unsafe fn create_child(
    parent: HWND,
    hinst: HINSTANCE,
    class: &str,
    text: &str,
    style: DWORD,
    id: usize,
    font: *mut std::ffi::c_void,
) -> HWND {
    let cls_w = to_wide(class);
    let txt_w = to_wide(text);
    let h = CreateWindowExW(
        0,
        cls_w.as_ptr(),
        txt_w.as_ptr(),
        WS_CHILD | WS_VISIBLE | style,
        0,
        0,
        10,
        10,
        parent,
        id as HMENU,
        hinst,
        std::ptr::null_mut(),
    );
    if !h.is_null() && !font.is_null() {
        SendMessageW(h, WM_SETFONT, font as WPARAM, 1);
    }
    h
}

unsafe fn layout_controls(ui: &UiHandles, width: i32, height: i32) {
    let m = 12;
    let w = (width - m * 2).max(200);
    let btn_w = 100;
    let row_h = 26;

    // Row 1: URL + Open .torrent
    MoveWindow(ui.url_edit, m, 30, w - btn_w - 8, row_h, 1);
    MoveWindow(ui.browse_torrent_btn, m + w - btn_w, 30, btn_w, row_h, 1);

    // Row 2: Save dir + Browse
    MoveWindow(ui.dir_edit, m, 82, w - btn_w - 8, row_h, 1);
    MoveWindow(ui.browse_dir_btn, m + w - btn_w, 82, btn_w, row_h, 1);

    // Row 3: Threads + Start + Cancel
    MoveWindow(ui.threads_edit, m + 70, 120, 50, row_h, 1);
    MoveWindow(ui.start_btn, m + w - 190, 120, 90, row_h, 1);
    MoveWindow(ui.cancel_btn, m + w - 90, 120, 90, row_h, 1);

    // Row 4: Progress bar + Status
    MoveWindow(ui.progress, m, 158, w, 22, 1);
    MoveWindow(ui.status_lbl, m, 186, w, 22, 1);

    // Row 5: Log list
    let log_h = (height - 220 - m).max(80);
    MoveWindow(ui.log_list, m, 214, w, log_h, 1);
}

unsafe fn browse_torrent_file(hwnd: HWND, url_edit: HWND) {
    let mut file_buf = vec![0u16; 1024];
    let filter: Vec<u16> = "Torrent Files (*.torrent)\0*.torrent\0All Files (*.*)\0*.*\0\0"
        .encode_utf16()
        .collect();
    let title = to_wide("Select .torrent file");

    let mut ofn: OPENFILENAMEW = std::mem::zeroed();
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as DWORD;
    ofn.hwndOwner = hwnd;
    ofn.lpstrFilter = filter.as_ptr();
    ofn.lpstrFile = file_buf.as_mut_ptr();
    ofn.nMaxFile = file_buf.len() as DWORD;
    ofn.lpstrTitle = title.as_ptr();
    ofn.Flags = OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST;

    if GetOpenFileNameW(&mut ofn) != 0 {
        let path = from_wide(&file_buf);
        set_window_text(url_edit, &path);
    }
}

unsafe fn browse_folder(hwnd: HWND, dir_edit: HWND) {
    let title = to_wide("Select download folder");
    let mut bi: BROWSEINFOW = std::mem::zeroed();
    bi.hwndOwner = hwnd;
    bi.lpszTitle = title.as_ptr();
    bi.ulFlags = BIF_RETURNONLYFSDIRS | BIF_NEWDIALOGSTYLE;

    let pidl = SHBrowseForFolderW(&mut bi);
    if !pidl.is_null() {
        let mut path_buf = vec![0u16; 1024];
        if SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) != 0 {
            let path = from_wide(&path_buf);
            set_window_text(dir_edit, &path);
        }
        CoTaskMemFree(pidl);
    }
}

unsafe fn start_download(ui: &mut UiHandles) {
    if ui.state.running.load(Ordering::Relaxed) {
        return;
    }

    let target = get_window_text(ui.url_edit).trim().to_string();
    let dir_str = get_window_text(ui.dir_edit).trim().to_string();
    let threads_str = get_window_text(ui.threads_edit).trim().to_string();
    let threads = threads_str.parse::<usize>().unwrap_or(8).clamp(1, 32);

    if target.is_empty() {
        let msg = to_wide("Please enter an HTTP/HTTPS, FTP/SFTP, magnet link, or .torrent path.");
        let cap = to_wide("FastGet");
        MessageBoxW(ui.hwnd, msg.as_ptr(), cap.as_ptr(), 0x30);
        return;
    }

    let save_dir = PathBuf::from(if dir_str.is_empty() {
        get_default_download_dir()
    } else {
        &dir_str
    });
    if !save_dir.exists() {
        if let Err(e) = std::fs::create_dir_all(&save_dir) {
            let msg = to_wide(&format!("Cannot create folder: {}", e));
            let cap = to_wide("Error");
            MessageBoxW(ui.hwnd, msg.as_ptr(), cap.as_ptr(), 0x10);
            return;
        }
    }

    ui.state.reset_for_start();
    ui.logged_count = 0;
    SendMessageW(ui.log_list, LB_RESETCONTENT, 0, 0);
    SendMessageW(ui.progress, PBM_SETPOS, 0, 0);
    EnableWindow(ui.start_btn, 0);
    EnableWindow(ui.cancel_btn, 1);

    let st = ui.state.clone();
    thread::spawn(move || {
        let lower = target.to_ascii_lowercase();
        let res = if lower.starts_with("http://") || lower.starts_with("https://") {
            if lower.ends_with(".torrent") {
                bt::run_bt_download(&target, &save_dir, threads, st.clone()).map(|_| ())
            } else {
                http::run_http_download(&target, &save_dir, threads, st.clone()).map(|_| ())
            }
        } else if lower.starts_with("ftp://") {
            ftp::run_ftp_download(&target, &save_dir, st.clone()).map(|_| ())
        } else if lower.starts_with("sftp://") {
            ftp::run_sftp_download(&target, &save_dir, st.clone()).map(|_| ())
        } else if lower.starts_with("magnet:") || PathBuf::from(&target).is_file() {
            bt::run_bt_download(&target, &save_dir, threads, st.clone()).map(|_| ())
        } else {
            Err("Unsupported input. Use http(s)://, ftp://, sftp://, magnet:, or a local .torrent file.".to_string())
        };

        if let Err(e) = res {
            st.set_status(&format!("Error: {}", e));
            st.log(format!("ERROR: {}", e));
        }
        st.speed_bps.store(0, Ordering::Relaxed);
        st.running.store(false, Ordering::Relaxed);
    });
}

unsafe fn refresh_ui(ui: &mut UiHandles) {
    let total = ui.state.total_bytes.load(Ordering::Relaxed);
    let done = ui.state.downloaded_bytes.load(Ordering::Relaxed);
    let speed = ui.state.speed_bps.load(Ordering::Relaxed);
    let running = ui.state.running.load(Ordering::Relaxed);

    let permille = if total > 0 {
        ((done.min(total) as f64 / total as f64) * 1000.0) as usize
    } else {
        0
    };
    SendMessageW(ui.progress, PBM_SETPOS, permille, 0);

    let status_base = ui
        .state
        .status
        .lock()
        .map(|s| s.clone())
        .unwrap_or_default();

    let status_line = if total > 0 {
        let pct = (done.min(total) as f64 / total as f64) * 100.0;
        format!(
            "{} | {} / {} ({:.1}%) | {}/s",
            status_base,
            format_bytes(done),
            format_bytes(total),
            pct,
            format_bytes(speed)
        )
    } else if done > 0 {
        format!("{} | {} | {}/s", status_base, format_bytes(done), format_bytes(speed))
    } else {
        status_base
    };
    set_window_text(ui.status_lbl, &status_line);

    if let Ok(logs) = ui.state.logs.lock() {
        if logs.len() < ui.logged_count {
            SendMessageW(ui.log_list, LB_RESETCONTENT, 0, 0);
            ui.logged_count = 0;
        }
        while ui.logged_count < logs.len() {
            if let Some(line) = logs.get(ui.logged_count) {
                let w = to_wide(line);
                SendMessageW(ui.log_list, LB_ADDSTRING, 0, w.as_ptr() as LPARAM);
            }
            ui.logged_count += 1;
        }
        let count = SendMessageW(ui.log_list, LB_GETCOUNT, 0, 0);
        if count > 250 {
            SendMessageW(ui.log_list, LB_DELETESTRING, 0, 0);
        }
    }

    if !running {
        EnableWindow(ui.start_btn, 1);
        EnableWindow(ui.cancel_btn, 0);
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: UINT,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_CREATE => {
            let hinst = GetModuleHandleW(std::ptr::null());
            let font = GetStockObject(DEFAULT_GUI_FONT);

            let _lbl1 = create_child(
                hwnd,
                hinst,
                "STATIC",
                "URL (HTTP/S, FTP/SFTP, Magnet) or .torrent file:",
                0,
                0,
                font,
            );
            MoveWindow(_lbl1, 12, 10, 300, 18, 0);

            let url_edit = create_child(
                hwnd,
                hinst,
                "EDIT",
                "",
                WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL,
                IDC_URL,
                font,
            );
            let browse_torrent_btn = create_child(
                hwnd,
                hinst,
                "BUTTON",
                "Open .torrent",
                WS_TABSTOP | BS_PUSHBUTTON,
                IDC_BROWSE_TORRENT,
                font,
            );

            let _lbl2 = create_child(hwnd, hinst, "STATIC", "Save Folder:", 0, 0, font);
            MoveWindow(_lbl2, 12, 62, 200, 18, 0);

            let dir_edit = create_child(
                hwnd,
                hinst,
                "EDIT",
                get_default_download_dir(),
                WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL,
                IDC_DIR,
                font,
            );
            let browse_dir_btn = create_child(
                hwnd,
                hinst,
                "BUTTON",
                "Browse...",
                WS_TABSTOP | BS_PUSHBUTTON,
                IDC_BROWSE_DIR,
                font,
            );

            let _lbl3 = create_child(hwnd, hinst, "STATIC", "Threads:", 0, 0, font);
            MoveWindow(_lbl3, 12, 124, 60, 20, 0);

            let threads_edit = create_child(
                hwnd,
                hinst,
                "EDIT",
                "8",
                WS_BORDER | WS_TABSTOP,
                IDC_THREADS,
                font,
            );
            let start_btn = create_child(
                hwnd,
                hinst,
                "BUTTON",
                "Start",
                WS_TABSTOP | BS_PUSHBUTTON,
                IDC_START,
                font,
            );
            let cancel_btn = create_child(
                hwnd,
                hinst,
                "BUTTON",
                "Cancel",
                WS_TABSTOP | BS_PUSHBUTTON,
                IDC_CANCEL,
                font,
            );
            EnableWindow(cancel_btn, 0);

            let progress = create_child(
                hwnd,
                hinst,
                "msctls_progress32",
                "",
                PBS_SMOOTH,
                IDC_PROGRESS,
                font,
            );
            SendMessageW(progress, PBM_SETRANGE32, 0, 1000);

            let status_lbl = create_child(hwnd, hinst, "STATIC", "Ready", 0, IDC_STATUS, font);
            let log_list = create_child(
                hwnd,
                hinst,
                "LISTBOX",
                "",
                WS_BORDER | WS_VSCROLL | LBS_NOINTEGRALHEIGHT,
                IDC_LOG,
                font,
            );

            let handles = UiHandles {
                hwnd,
                url_edit,
                browse_torrent_btn,
                dir_edit,
                browse_dir_btn,
                threads_edit,
                start_btn,
                cancel_btn,
                progress,
                status_lbl,
                log_list,
                state: DownloadState::new(),
                logged_count: 0,
            };
            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);
            layout_controls(&handles, rc.right - rc.left, rc.bottom - rc.top);
            if let Ok(mut guard) = UI.lock() {
                *guard = Some(handles);
            }
            SetTimer(hwnd, TIMER_ID, 200, std::ptr::null());
            0
        }
        WM_SIZE => {
            let width = (lparam & 0xFFFF) as i32;
            let height = ((lparam >> 16) & 0xFFFF) as i32;
            if let Ok(guard) = UI.lock() {
                if let Some(ui) = guard.as_ref() {
                    layout_controls(ui, width, height);
                }
            }
            0
        }
        WM_COMMAND => {
            let id = wparam & 0xFFFF;
            if let Ok(mut guard) = UI.lock() {
                if let Some(ui) = guard.as_mut() {
                    match id {
                        IDC_BROWSE_TORRENT => browse_torrent_file(hwnd, ui.url_edit),
                        IDC_BROWSE_DIR => browse_folder(hwnd, ui.dir_edit),
                        IDC_START => start_download(ui),
                        IDC_CANCEL => {
                            ui.state.cancel.store(true, Ordering::Relaxed);
                            ui.state.set_status("Cancelling...");
                        }
                        _ => {}
                    }
                }
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_ID {
                if let Ok(mut guard) = UI.lock() {
                    if let Some(ui) = guard.as_mut() {
                        refresh_ui(ui);
                    }
                }
            }
            0
        }
        WM_DESTROY => {
            KillTimer(hwnd, TIMER_ID);
            if let Ok(guard) = UI.lock() {
                if let Some(ui) = guard.as_ref() {
                    ui.state.cancel.store(true, Ordering::Relaxed);
                }
            }
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    if let Ok(pass) = std::env::var("FASTGET_SFTP_PASS") {
        if !pass.is_empty() && std::env::args().any(|a| a.contains("askpass") || a.contains("password") || a.contains("Password")) {
            println!("{}", pass);
            return;
        }
        // OpenSSH passes the prompt string as argv[1] to SSH_ASKPASS
        if !pass.is_empty() && std::env::args().len() > 1 {
            println!("{}", pass);
            return;
        }
    }
    unsafe {
        let icc = INITCOMMONCONTROLSEX {
            dwSize: std::mem::size_of::<INITCOMMONCONTROLSEX>() as DWORD,
            dwICC: 0x0000_0020, // ICC_PROGRESS_CLASS
        };
        InitCommonControlsEx(&icc);

        let hinst = GetModuleHandleW(std::ptr::null());
        let class_name = to_wide("FastGetWnd");
        let title = to_wide("FastGet");

        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as UINT,
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinst,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: (COLOR_BTNFACE + 1) as HBRUSH,
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
            hIconSm: std::ptr::null_mut(),
        };

        RegisterClassExW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            640,
            440,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinst,
            std::ptr::null_mut(),
        );

        ShowWindow(hwnd, SW_SHOW);
        UpdateWindow(hwnd);

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}
