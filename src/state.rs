use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub struct DownloadState {
    pub total_bytes: AtomicU64,
    pub downloaded_bytes: AtomicU64,
    pub speed_bps: AtomicU64,
    pub running: AtomicBool,
    pub cancel: AtomicBool,
    pub status: Mutex<String>,
    pub logs: Mutex<VecDeque<String>>,
}

impl DownloadState {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            total_bytes: AtomicU64::new(0),
            downloaded_bytes: AtomicU64::new(0),
            speed_bps: AtomicU64::new(0),
            running: AtomicBool::new(false),
            cancel: AtomicBool::new(false),
            status: Mutex::new("Ready".to_string()),
            logs: Mutex::new(VecDeque::with_capacity(200)),
        })
    }

    pub fn reset_for_start(&self) {
        self.total_bytes.store(0, Ordering::Relaxed);
        self.downloaded_bytes.store(0, Ordering::Relaxed);
        self.speed_bps.store(0, Ordering::Relaxed);
        self.cancel.store(false, Ordering::Relaxed);
        self.running.store(true, Ordering::Relaxed);
        self.set_status("Starting...");
        if let Ok(mut logs) = self.logs.lock() {
            logs.clear();
        }
    }

    pub fn set_status(&self, msg: &str) {
        if let Ok(mut s) = self.status.lock() {
            *s = msg.to_string();
        }
    }

    pub fn log(&self, msg: impl Into<String>) {
        if let Ok(mut logs) = self.logs.lock() {
            if logs.len() >= 200 {
                logs.pop_front();
            }
            logs.push_back(msg.into());
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}
