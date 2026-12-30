use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;

/// Active `adb logcat` stream. Dropping the handle kills and reaps the child
/// process immediately so no zombie `adb` processes accumulate.
pub struct LogcatStream {
    pub receiver: mpsc::Receiver<String>,
    child: Arc<Mutex<Option<Child>>>,
}

impl Drop for LogcatStream {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.child.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    }
}

/// Start streaming logcat from the given device.
///
/// `extra_args` are appended verbatim to the `adb logcat` invocation, so the user
/// can pass things like `-s unity:V`, `-t 200`, or any other filter the platform
/// supports. Empty strings inside the slice are skipped.
pub fn start_logcat(device_id: &str, extra_args: &[String]) -> LogcatStream {
    let (tx, rx) = mpsc::channel();
    let device = device_id.to_string();
    let args: Vec<String> = extra_args
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();

    let child_slot: Arc<Mutex<Option<Child>>> = Arc::new(Mutex::new(None));
    let child_for_thread = Arc::clone(&child_slot);

    thread::spawn(move || {
        let mut cmd = Command::new("adb");
        cmd.args(["-s", &device, "logcat", "-v", "threadtime"]);
        for arg in &args {
            cmd.arg(arg);
        }
        let child = cmd
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn();

        let mut child = match child {
            Ok(c) => c,
            Err(_) => return,
        };

        let stdout = match child.stdout.take() {
            Some(s) => s,
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return;
            }
        };

        if let Ok(mut guard) = child_for_thread.lock() {
            *guard = Some(child);
        }

        let reader = BufReader::new(stdout);
        for line in reader.lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break; // receiver dropped, stop streaming
                    }
                }
                Err(_) => break,
            }
        }

        if let Ok(mut guard) = child_for_thread.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    });

    LogcatStream { receiver: rx, child: child_slot }
}

pub fn clear_logcat(device_id: &str) -> bool {
    let output = Command::new("adb")
        .args(["-s", device_id, "logcat", "-c"])
        .output();

    output.map(|o| o.status.success()).unwrap_or(false)
}

/// Split a free-form filter string into discrete args for `adb logcat`.
///
/// Splits on whitespace while respecting single-quoted segments (so a user can
/// pass `-s '*:V' unity:E`). Empty tokens are dropped.
pub fn split_filter_args(filter: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_quote = false;
    for ch in filter.chars() {
        match ch {
            '\'' => in_quote = !in_quote,
            c if c.is_whitespace() && !in_quote => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}