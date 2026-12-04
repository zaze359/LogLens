//! Android device screen recording through `adb shell screenrecord`.
//!
//! Unlike `screencap`, `screenrecord` writes to a file on the device, so this module owns
//! three things the UI never sees: the adb child process, a bounded stderr reader, and the
//! temporary MP4 on the device. Every exit path (stop, cancel, time limit, workspace close,
//! app exit) goes through [`ScreenRecording::finish`], which signals the recorder, pulls the
//! file when asked to, and removes the device-side temp file.
//!
//! A clean stop matters: killing `adb` alone leaves `screenrecord` writing on the device and
//! the MP4 without a proper header. We send SIGINT to the remote recorder first and only kill
//! the local child if it ignores the signal.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::adb;

/// Android's `screenrecord --time-limit` hard limit is 180 seconds.
pub const MAX_DURATION_SECONDS: u32 = 180;
/// A pull of a 180s 1080p recording can take a while on USB 2.0.
const PULL_TIMEOUT: Duration = Duration::from_secs(600);
/// Give the remote recorder a few seconds to finalise the MP4 after SIGINT.
const STOP_GRACE: Duration = Duration::from_secs(5);
/// Give adb long enough to prove the recorder started (or failed) before returning to the UI.
const START_PROBE: Duration = Duration::from_millis(600);
/// stderr is diagnostic text; never let a chatty device grow it without bound.
const STDERR_MAX_BYTES: usize = 16 * 1024;

/// Status returned to the panel. `finished` means the recorder exited but its file has not
/// been pulled yet — the frontend finalises it by calling `stop_screen_recording`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ScreenRecordStatus {
    pub serial: String,
    pub running: bool,
    pub finished: bool,
    pub elapsed_seconds: u32,
    pub duration_seconds: u32,
    pub dest_path: String,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ScreenRecordResult {
    pub path: String,
    pub bytes: u64,
    pub elapsed_seconds: u32,
}

/// Pure helper: keep the serial usable inside a device path without inventing directories.
pub fn remote_path(serial: &str, stamp_millis: u128) -> String {
    let safe: String = serial
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    format!("/sdcard/loglens-record-{safe}-{stamp_millis}.mp4")
}

/// `adb -s <serial> shell screenrecord ...` with the serial bound before all other args.
pub fn record_args(serial: &str, seconds: u32, remote: &str) -> Vec<String> {
    vec![
        "-s".to_string(),
        serial.to_string(),
        "shell".to_string(),
        "screenrecord".to_string(),
        "--time-limit".to_string(),
        seconds.to_string(),
        remote.to_string(),
    ]
}

/// Validate the UI-supplied duration. Zero or >180 would be rejected by the device in a
/// confusing way ("Invalid number"), so fail here with a message the user can act on.
pub fn validate_duration(seconds: u32) -> Result<u32, String> {
    if seconds == 0 || seconds > MAX_DURATION_SECONDS {
        return Err(format!("录像时长需在 1 ~ {} 秒之间", MAX_DURATION_SECONDS));
    }
    Ok(seconds)
}

/// Validate the dialog-supplied destination. The parent must already exist: `adb pull`
/// does not create directories, and failing halfway through a recording is much worse.
pub fn validate_destination(path: &str) -> Result<PathBuf, String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("请选择 MP4 保存位置".to_string());
    }
    let dest = PathBuf::from(trimmed);
    let parent = dest
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(format!("保存目录不存在: {}", parent.display()));
    }
    Ok(dest)
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn drain_stderr<R: Read>(mut reader: R, sink: Arc<Mutex<Vec<u8>>>) {
    let mut chunk = [0u8; 4096];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let mut buf = sink.lock().unwrap_or_else(|p| p.into_inner());
                if buf.len() < STDERR_MAX_BYTES {
                    let room = STDERR_MAX_BYTES - buf.len();
                    buf.extend_from_slice(&chunk[..n.min(room)]);
                }
            }
            Err(_) => break,
        }
    }
}

fn first_error(stderr: &str, fallback: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| fallback.to_string())
}

/// Even a recorder that fails immediately may have created a zero-byte file. Every early
/// return from `start` has to remove it, otherwise a rejected recording litters /sdcard.
fn remove_remote(adb: &Path, serial: &str, remote: &str) {
    let script = format!("rm -f {}", adb::shell_quote(remote));
    let _ = adb::run(adb, &adb::control_shell_args(serial, &script));
}

/// Device ROMs fail with `INVALID_LAYER_STACK` when the display is off / locked. Keep the
/// raw message (it is the evidence) but add the one action that actually fixes it.
fn explain_start_error(detail: String) -> String {
    if detail.contains("INVALID_LAYER_STACK") {
        format!("{detail}。请先点亮并解锁设备屏幕再试")
    } else {
        detail
    }
}

/// Owns one in-flight recording. Dropped only after [`Self::finish`] (or a failed start,
/// where the child is killed explicitly), so the device never keeps an unowned recorder.
pub struct ScreenRecording {
    adb: PathBuf,
    serial: String,
    remote_path: String,
    dest_path: PathBuf,
    duration_seconds: u32,
    started_at: Instant,
    child: Child,
    stderr: Arc<Mutex<Vec<u8>>>,
    reader: Option<JoinHandle<()>>,
    finished: bool,
    error: String,
}

impl ScreenRecording {
    /// Spawn the recorder and give it a short probe window so an unsupported device fails
    /// at "start" instead of leaving the panel waiting for a status that never arrives.
    pub fn start(
        adb: &Path,
        serial: &str,
        dest_path: &str,
        duration_seconds: u32,
    ) -> Result<Self, String> {
        let duration_seconds = validate_duration(duration_seconds)?;
        let dest_path = validate_destination(dest_path)?;
        let serial = serial.trim();
        if serial.is_empty() {
            return Err("请先选择一台已授权的设备".to_string());
        }
        let remote = remote_path(serial, now_millis());
        let args = record_args(serial, duration_seconds, &remote);

        let mut child = adb::command(adb)
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("无法启动 adb screenrecord: {e}"))?;
        let stderr = Arc::new(Mutex::new(Vec::new()));
        let reader_stderr = child
            .stderr
            .take()
            .ok_or_else(|| "无法读取录像错误输出".to_string())?;
        let sink = Arc::clone(&stderr);
        let reader = std::thread::spawn(move || drain_stderr(reader_stderr, sink));
        let started_at = Instant::now();

        let probe_start = Instant::now();
        while probe_start.elapsed() < START_PROBE {
            let status = match child.try_wait() {
                Ok(status) => status,
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    let _ = reader.join();
                    remove_remote(adb, serial, &remote);
                    return Err(format!("等待录像命令失败: {e}"));
                }
            };
            if let Some(status) = status {
                let _ = reader.join();
                remove_remote(adb, serial, &remote);
                let detail = stderr_text(&stderr);
                if status.success() {
                    return Err("录像命令提前退出，未生成视频".to_string());
                }
                return Err(format!(
                    "无法开始录像: {}",
                    explain_start_error(first_error(
                        &detail,
                        &format!("退出码 {}", status.code().unwrap_or(-1))
                    ))
                ));
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        Ok(Self {
            adb: adb.to_path_buf(),
            serial: serial.to_string(),
            remote_path: remote,
            dest_path,
            duration_seconds,
            started_at,
            child,
            stderr,
            reader: Some(reader),
            finished: false,
            error: String::new(),
        })
    }

    /// Non-blocking state refresh for the 500ms UI poll. Joining the stderr reader is safe
    /// here: the child has exited, so its stderr pipe is at EOF.
    fn refresh(&mut self) {
        if self.finished {
            return;
        }
        let exited = match self.child.try_wait() {
            Ok(status) => status,
            Err(_) => return,
        };
        if let Some(status) = exited {
            self.finished = true;
            if let Some(reader) = self.reader.take() {
                let _ = reader.join();
            }
            if !status.success() {
                self.error = first_error(
                    &stderr_text(&self.stderr),
                    &format!("录像异常退出（退出码 {}）", status.code().unwrap_or(-1)),
                );
            }
        }
    }

    pub fn status(&self) -> ScreenRecordStatus {
        ScreenRecordStatus {
            serial: self.serial.clone(),
            running: !self.finished,
            finished: self.finished,
            elapsed_seconds: self
                .started_at
                .elapsed()
                .as_secs()
                .min(self.duration_seconds as u64) as u32,
            duration_seconds: self.duration_seconds,
            dest_path: self.dest_path.to_string_lossy().into_owned(),
            error: self.error.clone(),
        }
    }

    pub fn poll(&mut self) -> ScreenRecordStatus {
        self.refresh();
        self.status()
    }

    /// SIGINT the *device-side* recorder so the MP4 gets a valid header, then wait briefly.
    /// `pkill` is deliberately scoped to `screenrecord`: adb does not expose the remote pid
    /// of a `adb shell` child, and this app only ever runs one recording per device.
    fn signal_stop(&mut self) -> Result<(), String> {
        if !self.finished {
            let script = format!(
                "pkill -INT screenrecord 2>/dev/null || kill -INT $(pidof screenrecord) 2>/dev/null || true"
            );
            let _ = adb::run(&self.adb, &adb::control_shell_args(&self.serial, &script));
            let wait_start = Instant::now();
            while wait_start.elapsed() < STOP_GRACE {
                match self.child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) => std::thread::sleep(Duration::from_millis(25)),
                    Err(e) => {
                        let _ = self.child.kill();
                        let _ = self.child.wait();
                        return Err(format!("等待录像结束失败: {e}"));
                    }
                }
            }
            if self
                .child
                .try_wait()
                .map_err(|e| format!("等待录像结束失败: {e}"))?
                .is_none()
            {
                // Last resort: the local adb child must never outlive the panel.
                let _ = self.child.kill();
                let _ = self.child.wait();
                let _ = adb::run(
                    &self.adb,
                    &adb::control_shell_args(
                        &self.serial,
                        "pkill -9 screenrecord 2>/dev/null || true",
                    ),
                );
            }
        }
        self.refresh();
        if let Some(reader) = self.reader.take() {
            let _ = reader.join();
        }
        if !self.error.is_empty() {
            return Err(self.error.clone());
        }
        Ok(())
    }

    fn delete_remote(&self) {
        remove_remote(&self.adb, &self.serial, &self.remote_path);
    }

    /// Single exit path. `save=true` pulls the finished MP4 to the dialog-selected path;
    /// `save=false` just drops the device-side temp file.
    pub fn finish(mut self, save: bool) -> Result<Option<ScreenRecordResult>, String> {
        if let Err(e) = self.signal_stop() {
            // 中途失败（锁屏 / 设备断开）也可能已经建了临时文件：先清再报错。
            self.delete_remote();
            return Err(e);
        }
        if !save {
            self.delete_remote();
            return Ok(None);
        }
        let pull = adb::control_args(
            &self.serial,
            &[
                "pull".to_string(),
                self.remote_path.clone(),
                self.dest_path.to_string_lossy().into_owned(),
            ],
        );
        let output = adb::exec(&self.adb, &pull, PULL_TIMEOUT)?;
        if output.exit_code != 0 {
            self.delete_remote();
            let detail = first_error(&output.stderr, &format!("退出码 {}", output.exit_code));
            return Err(format!("拉取录像文件失败: {detail}"));
        }
        let bytes = fs::metadata(&self.dest_path)
            .map_err(|e| format!("读取录像文件失败: {e}"))?
            .len();
        self.delete_remote();
        Ok(Some(ScreenRecordResult {
            path: self.dest_path.to_string_lossy().into_owned(),
            bytes,
            elapsed_seconds: self.status().elapsed_seconds,
        }))
    }
}

fn stderr_text(stderr: &Arc<Mutex<Vec<u8>>>) -> String {
    let buf = stderr.lock().unwrap_or_else(|p| p.into_inner());
    String::from_utf8_lossy(&buf).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_args_bind_serial_and_time_limit_before_the_output_file() {
        assert_eq!(
            record_args("S1", 30, "/sdcard/a.mp4"),
            vec![
                "-s",
                "S1",
                "shell",
                "screenrecord",
                "--time-limit",
                "30",
                "/sdcard/a.mp4"
            ]
        );
    }

    #[test]
    fn remote_path_replaces_unsafe_serial_characters_and_caps_length() {
        let path = remote_path("abc:def/123456789012345678901234567890123456", 42);
        assert_eq!(
            path,
            "/sdcard/loglens-record-abc_def_123456789012345678901234-42.mp4"
        );
    }

    #[test]
    fn duration_rejects_out_of_range_values() {
        assert_eq!(validate_duration(1).unwrap(), 1);
        assert_eq!(validate_duration(180).unwrap(), 180);
        assert!(validate_duration(0).is_err());
        assert!(validate_duration(181).is_err());
    }

    #[test]
    fn first_error_prefers_the_first_non_empty_line() {
        assert_eq!(
            first_error("  \n  Invalid number  \nmore", "fallback"),
            "Invalid number"
        );
        assert_eq!(first_error("", "fallback"), "fallback");
    }

    #[test]
    fn locked_display_failure_gets_an_actionable_hint() {
        let hinted = explain_start_error("ERROR: INVALID_LAYER_STACK".to_string());
        assert!(hinted.contains("点亮并解锁"));
        assert_eq!(explain_start_error("other".to_string()), "other");
    }
}
