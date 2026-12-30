use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

#[derive(Debug, Clone)]
pub struct FileEntry {
    pub name: String,
    pub is_dir: bool,
    pub size: Option<u64>,
    pub path: String,
    pub mod_time: String,
}

pub fn list_files(device_id: &str, path: &str) -> Vec<FileEntry> {
    // Trailing slash forces symlink dereference (e.g. /sdcard -> /storage/self/primary).
    // -t sorts newest-first on the device so we don't have to parse dates here.
    let path_arg = if path.ends_with('/') { path.to_string() } else { format!("{}/", path) };
    let ls_cmd = format!("ls -la -t {}", shell_quote(&path_arg));
    let output = Command::new("adb")
        .args(["-s", device_id, "shell", &ls_cmd])
        .output();

    let mut entries: Vec<FileEntry> = match output {
        Ok(o) if o.status.success() => {
            let stdout = String::from_utf8_lossy(&o.stdout);
            stdout
                .lines()
                .skip(1)
                .filter_map(|l| {
                    let parts: Vec<&str> = l.split_whitespace().collect();
                    if parts.is_empty() || parts[0] == "total" { return None; }
                    if parts.len() < 8 { return None; }
                    let perms = parts[0];
                    if perms.starts_with('l') { return None; }
                    let is_dir = perms.starts_with('d');
                    let size = parts[4].parse().ok();
                    let mod_time = format!("{} {}", parts[5], parts[6]);
                    let name = if parts[7].contains(":object_r:") {
                        if parts.len() < 9 { return None; }
                        parts[8..].join(" ")
                    } else {
                        parts[7..].join(" ")
                    };
                    let name = match name.find(" -> ") {
                        Some(idx) => name[..idx].to_string(),
                        None => name,
                    };
                    if name == "." || name == ".." { return None; }
                    let sep = if path.ends_with('/') { "" } else { "/" };
                    let full_path = format!("{}{}{}", path, sep, name);
                    Some(FileEntry {
                        name,
                        is_dir,
                        size,
                        path: full_path,
                        mod_time,
                    })
                })
                .collect()
        }
        _ => Vec::new(),
    };

    // Directories first (alphabetical), then files (newest-first by mtime).
    entries.sort_by(|a, b| {
        match (a.is_dir, b.is_dir) {
            (true, false) => std::cmp::Ordering::Less,
            (false, true) => std::cmp::Ordering::Greater,
            (true, true) => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            (false, false) => {
                // Newest first; ties broken by name for stability.
                match b.mod_time.cmp(&a.mod_time) {
                    std::cmp::Ordering::Equal => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
                    other => other,
                }
            }
        }
    });
    entries
}


/// Blocking single-shot pull. Kept for use-cases that don't need progress
/// (`open_remote_media` uses it internally because the local destination is a
/// temp file the user never sees). Prefer `pull_file_streaming` for user-facing
/// downloads.
pub fn pull_file(device_id: &str, remote: &str, local: &str) -> Result<(), String> {
    let output = Command::new("adb")
        .args(["-s", device_id, "pull", remote, local])
        .output()
        .map_err(|e| e.to_string())?;

    if output.status.success() {
        Ok(())
    } else {
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let merged: Vec<String> = [stdout, stderr].into_iter().filter(|s| !s.is_empty()).collect();
        Err(if merged.is_empty() {
            "adb pull failed".to_string()
        } else {
            merged.join("; ")
        })
    }
}

// ─── Streaming transfers with progress ────────────────────────────────────────
//
// Modern adb's `pull`/`push` print little or no per-byte info on stdout/stderr
// (varies by version). To give the user real progress without depending on
// adb's output format we (a) run adb writing to a `*.partial` path and
// (b) spawn a tiny tailer thread that polls the partial file's size every
// ~100 ms and reports it against a known total — queried with `stat -c %s`
// for pulls, and just `std::fs::metadata` for pushes. The rename to the
// final path only happens on adb success, so a partial file is never exposed
// as "complete".
//
// The worker holds the channel's main `Sender` until after `child.wait()`
// returns. The tailer detects "transfer finished" naturally: every iteration
// tries `sender.send(...)`, and that fails (returning `Err`) once the worker
// drops its sender — which happens once the worker has already emitted the
// final `Done` event.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransferKind { Pull, Push, Install }

#[derive(Debug)]
pub enum TransferEvent {
    /// New bytes observed on the local side. Fires ~10×/sec while adb writes.
    Progress { bytes_done: u64, bytes_total: u64 },
    /// Final terminal state — emitted exactly once per transfer.
    Done(Result<(), String>),
}

/// Handle returned to the UI for an in-flight transfer. Polling the channel
/// from the event loop drives both the progress bar and the terminal-state
/// notification.
pub struct TransferHandle {
    pub label: String,
    pub receiver: mpsc::Receiver<TransferEvent>,
}

/// Shell-quote a path for `adb shell` (POSIX single-quote escaping).
pub(crate) fn shell_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// Try to fetch the byte size of a remote file via `stat`. Returns `None` on
/// any failure — the UI just shows indeterminate progress in that case.
pub(crate) fn remote_size(device_id: &str, path: &str) -> Option<u64> {
    let cmd = format!("stat -c %s {} 2>/dev/null", shell_quote(path));
    let output = Command::new("adb")
        .args(["-s", device_id, "shell", &cmd])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8_lossy(&output.stdout).trim().parse::<u64>().ok()
}

/// Drain a child stdout/stderr pipe on a background thread and return its
/// UTF-8 output so error messages from `adb`/`pm` can be surfaced.
fn collect_stream<R: Read + Send + 'static>(stream: Option<R>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stream {
            let _ = s.read_to_end(&mut buf);
        }
        String::from_utf8_lossy(&buf).into_owned()
    })
}

/// Spawn a non-blocking `adb pull`. Returns immediately; the caller drives
/// the channel via the run loop.
///
/// `known_size` is the file size we already parsed from `ls -la -t` in
/// `list_files` (or `find` in `list_remote_media`). It's the authoritative
/// total: relying on a separate `stat -c %s` shell-out here was unreliable
/// on-device and left the total at 0, which forced the progress bar into its
/// indeterminate state. We only fall back to `stat` when the caller had no
/// size (which shouldn't happen for the Files/Media tabs).
pub fn pull_file_streaming(
    device_id: &str,
    remote: &str,
    local: &str,
    known_size: Option<u64>,
) -> TransferHandle {
    let label = Path::new(local)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| local.to_string());

    let (tx, rx) = mpsc::channel();
    let bytes_total = known_size
        .filter(|&s| s > 0)
        .or_else(|| remote_size(device_id, remote))
        .unwrap_or(0);
    let device = device_id.to_string();
    let remote = remote.to_string();
    let local = local.to_string();
    let local_clone = local.clone();
    let partial = partial_path_for(Path::new(&local));

    // Worker closure: launch adb, drain pipes, finalize.
    std::thread::spawn(move || {
        run_transfer_worker(
            TransferKind::Pull,
            label,
            bytes_total,
            tx,
            partial.clone(),
            move || {
                let mut cmd = Command::new("adb");
                cmd.args(["-s", &device, "pull", &remote, &partial.to_string_lossy()]);
                cmd
            },
            // Finalize: rename partial → real path. Falls back to copy+unlink
            // if rename fails (e.g. cross-device link).
            move |p| rename_partial(p, Path::new(&local_clone)),
        );
    });
    let local_for_return = local.clone();
    TransferHandle { label: file_basename(Path::new(&local_for_return)), receiver: rx }
}

/// Spawn a non-blocking `adb push` with real byte progress.
///
/// Writes to `<remote>.partial` on the device while a tailer polls its size
/// via `stat -c %s` against the local file's exact size, then atomically
/// renames to `<remote>` on success.
pub fn push_file_streaming(
    device_id: &str,
    local: &str,
    remote: &str,
) -> TransferHandle {
    let label = file_basename(Path::new(local));
    let (tx, rx) = mpsc::channel();
    let device = device_id.to_string();
    let remote_final = if remote.ends_with('/') {
        format!("{}{}", remote, label)
    } else {
        remote.to_string()
    };
    let local = local.to_string();

    std::thread::spawn(move || {
        run_push_worker(&device, &local, &remote_final, tx);
    });

    TransferHandle { label, receiver: rx }
}

/// Spawn a non-blocking APK install with real byte progress.
///
/// Streams the APK directly into `adb shell pm install -r -S <bytes>` (the
/// same streaming mechanism `adb install -r` uses internally), counting every
/// chunk written so the progress bar reflects real upload percentage.
pub fn install_file_streaming(device_id: &str, local: &str) -> TransferHandle {
    let label = file_basename(Path::new(local));
    let (tx, rx) = mpsc::channel();
    let device = device_id.to_string();
    let local = local.to_string();

    std::thread::spawn(move || {
        run_install_worker(&device, &local, tx);
    });

    TransferHandle { label, receiver: rx }
}

/// Worker body for `pull`. Splits into three stages:
///   1. Spawn the adb child + drain stdout/stderr.
///   2. Poll the local `.partial` file size while adb writes.
///   3. Finalize (rename or cleanup) and emit the terminal `Done` event.
fn run_transfer_worker<F, G>(
    _kind: TransferKind,
    _label: String,
    bytes_total: u64,
    tx: mpsc::Sender<TransferEvent>,
    partial_path: PathBuf,
    build_cmd: F,
    finalize: G,
) where
    F: FnOnce() -> Command + Send + 'static,
    G: FnOnce(&Path) + Send + 'static,
{
    let mut cmd = build_cmd();
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped()).stdin(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
            return;
        }
    };

    let t_out = collect_stream(child.stdout.take());
    let t_err = collect_stream(child.stderr.take());

    let done_flag = Arc::new(AtomicBool::new(false));
    let tail_done = Arc::clone(&done_flag);
    let tail_tx = tx.clone();
    let partial_for_tail = partial_path.clone();
    let total_for_tail = bytes_total;
    let tailer = std::thread::spawn(move || {
        let _ = tail_tx.send(TransferEvent::Progress { bytes_done: 0, bytes_total: total_for_tail });
        while !tail_done.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
            if tail_done.load(Ordering::Relaxed) {
                break;
            }
            let done = std::fs::metadata(&partial_for_tail)
                .map(|m| m.len())
                .unwrap_or(0);
            if tail_tx.send(TransferEvent::Progress {
                bytes_done: done,
                bytes_total: total_for_tail,
            }).is_err() {
                break;
            }
        }
    });

    let status = child.wait();
    done_flag.store(true, Ordering::Relaxed);
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    let _ = tailer.join();

    match status {
        Ok(s) if s.success() => {
            let final_size = std::fs::metadata(&partial_path)
                .map(|m| m.len())
                .unwrap_or(bytes_total);
            finalize(&partial_path);
            let _ = tx.send(TransferEvent::Progress {
                bytes_done: final_size.max(bytes_total),
                bytes_total: bytes_total.max(final_size),
            });
            let _ = tx.send(TransferEvent::Done(Ok(())));
        }
        Ok(s) => {
            let _ = std::fs::remove_file(&partial_path);
            let merged = [out.trim(), err.trim()]
                .into_iter()
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join("; ");
            let msg = if merged.is_empty() {
                format!("adb exited with code {}", s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".to_string()))
            } else {
                merged
            };
            let _ = tx.send(TransferEvent::Done(Err(msg)));
        }
        Err(e) => {
            let _ = std::fs::remove_file(&partial_path);
            let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
        }
    }
}

/// Worker for `adb push`. Pushes to `<remote>.partial` while polling the
/// device-side file size via `stat -c %s`, then renames to `<remote>`.
fn run_push_worker(
    device: &str,
    local: &str,
    remote_final: &str,
    tx: mpsc::Sender<TransferEvent>,
) {
    let bytes_total = std::fs::metadata(local).map(|m| m.len()).unwrap_or(0);
    let remote_partial = format!("{}.partial", remote_final);

    // Clear any stale .partial file so the tailer starts from 0 bytes.
    let _ = Command::new("adb")
        .args(["-s", device, "shell", &format!("rm -f {}", shell_quote(&remote_partial))])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    let mut cmd = Command::new("adb");
    cmd.args(["-s", device, "push", local, &remote_partial])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
            return;
        }
    };

    let t_out = collect_stream(child.stdout.take());
    let t_err = collect_stream(child.stderr.take());

    let done_flag = Arc::new(AtomicBool::new(false));
    let tail_done = Arc::clone(&done_flag);
    let tail_tx = tx.clone();
    let tail_device = device.to_string();
    let tail_remote = remote_partial.clone();
    let tailer = std::thread::spawn(move || {
        let _ = tail_tx.send(TransferEvent::Progress { bytes_done: 0, bytes_total });
        while !tail_done.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
            if tail_done.load(Ordering::Relaxed) {
                break;
            }
            let done = remote_size(&tail_device, &tail_remote).unwrap_or(0);
            let clamped = if bytes_total > 0 { done.min(bytes_total) } else { done };
            if tail_tx.send(TransferEvent::Progress {
                bytes_done: clamped,
                bytes_total,
            }).is_err() {
                break;
            }
        }
    });

    let status = child.wait();
    done_flag.store(true, Ordering::Relaxed);
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    let _ = tailer.join();

    match status {
        Ok(s) if s.success() => {
            let mv_cmd = format!(
                "mv -f {} {}",
                shell_quote(&remote_partial),
                shell_quote(remote_final)
            );
            match Command::new("adb").args(["-s", device, "shell", &mv_cmd]).output() {
                Ok(o) if o.status.success() => {
                    let _ = tx.send(TransferEvent::Progress {
                        bytes_done: bytes_total,
                        bytes_total,
                    });
                    let _ = tx.send(TransferEvent::Done(Ok(())));
                }
                Ok(o) => {
                    let _ = Command::new("adb")
                        .args(["-s", device, "shell", &format!("rm -f {}", shell_quote(&remote_partial))])
                        .status();
                    let mv_err = String::from_utf8_lossy(&o.stderr).trim().to_string();
                    let msg = if mv_err.is_empty() {
                        "failed to finalize pushed file on device".to_string()
                    } else {
                        mv_err
                    };
                    let _ = tx.send(TransferEvent::Done(Err(msg)));
                }
                Err(e) => {
                    let _ = Command::new("adb")
                        .args(["-s", device, "shell", &format!("rm -f {}", shell_quote(&remote_partial))])
                        .status();
                    let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
                }
            }
        }
        Ok(s) => {
            let _ = Command::new("adb")
                .args(["-s", device, "shell", &format!("rm -f {}", shell_quote(&remote_partial))])
                .status();
            let merged = [out.trim(), err.trim()]
                .into_iter()
                .filter(|x| !x.is_empty())
                .collect::<Vec<_>>()
                .join("; ");
            let msg = if merged.is_empty() {
                format!("adb push exited with code {}", s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".to_string()))
            } else {
                merged
            };
            let _ = tx.send(TransferEvent::Done(Err(msg)));
        }
        Err(e) => {
            let _ = Command::new("adb")
                .args(["-s", device, "shell", &format!("rm -f {}", shell_quote(&remote_partial))])
                .status();
            let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
        }
    }
}

/// Worker for APK installation. Streams the APK file into
/// `adb shell pm install -r -S <size>` and reports bytes written.
fn run_install_worker(
    device: &str,
    local: &str,
    tx: mpsc::Sender<TransferEvent>,
) {
    let mut file = match std::fs::File::open(local) {
        Ok(f) => f,
        Err(e) => {
            let _ = tx.send(TransferEvent::Done(Err(format!("open failed: {}", e))));
            return;
        }
    };
    let bytes_total = file.metadata().map(|m| m.len()).unwrap_or(0);
    if bytes_total == 0 {
        let _ = tx.send(TransferEvent::Done(Err("APK file is empty".to_string())));
        return;
    }

    let _ = tx.send(TransferEvent::Progress { bytes_done: 0, bytes_total });

    let mut cmd = Command::new("adb");
    cmd.args(["-s", device, "shell", "pm", "install", "-r", "-S", &bytes_total.to_string()])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
            return;
        }
    };

    let t_out = collect_stream(child.stdout.take());
    let t_err = collect_stream(child.stderr.take());

    let mut bytes_done: u64 = 0;
    let mut buf = [0u8; 64 * 1024];
    let mut last_emit = Instant::now();
    if let Some(mut stdin) = child.stdin.take() {
        loop {
            match file.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if stdin.write_all(&buf[..n]).is_err() {
                        break;
                    }
                    bytes_done += n as u64;
                    if last_emit.elapsed() >= Duration::from_millis(80) {
                        let _ = tx.send(TransferEvent::Progress { bytes_done, bytes_total });
                        last_emit = Instant::now();
                    }
                }
                Err(e) => {
                    drop(stdin);
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = tx.send(TransferEvent::Done(Err(format!("read failed: {}", e))));
                    return;
                }
            }
        }
        let _ = stdin.flush();
    }
    let _ = tx.send(TransferEvent::Progress { bytes_done, bytes_total });

    let status = child.wait();
    let out = t_out.join().unwrap_or_default();
    let err = t_err.join().unwrap_or_default();
    let merged = [out.trim(), err.trim()]
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("; ");

    match status {
        Ok(s) if s.success() && out.contains("Success") => {
            let _ = tx.send(TransferEvent::Progress { bytes_done: bytes_total, bytes_total });
            let _ = tx.send(TransferEvent::Done(Ok(())));
        }
        Ok(s) => {
            let msg = if merged.is_empty() {
                format!("adb install exited with code {}", s.code().map(|c| c.to_string()).unwrap_or_else(|| "?".to_string()))
            } else {
                merged
            };
            let _ = tx.send(TransferEvent::Done(Err(msg)));
        }
        Err(e) => {
            let _ = tx.send(TransferEvent::Done(Err(e.to_string())));
        }
    }
}

/// `<local>.partial` — what adb pulls to so the user's destination only ever
/// appears once the transfer succeeded.
fn partial_path_for(real: &Path) -> PathBuf {
    let parent = real.parent().unwrap_or_else(|| Path::new("."));
    let name = real.file_name().and_then(|s| s.to_str()).unwrap_or("transfer");
    parent.join(format!("{}.partial", name))
}

/// Filename-only string for a path.
fn file_basename(p: &Path) -> String {
    p.file_name().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Move `partial` → `final`. On cross-device link failure, copy-and-unlink.
fn rename_partial(partial: &Path, final_path: &Path) {
    match std::fs::rename(partial, final_path) {
        Ok(()) => {}
        Err(_) => {
            // Fallback: copy bytes. We don't have `std::fs::copy`'s
            // short-circuit optimization, but it's the same effect here — and
            // ordinary `rename` should succeed for any realistic
            // media_save_dir setup.
            if let Ok(mut src) = std::fs::File::open(partial) {
                if let Ok(mut dst) = std::fs::File::create(final_path) {
                    let _ = std::io::copy(&mut src, &mut dst);
                    let _ = std::fs::remove_file(partial);
                }
            }
        }
    }
}
