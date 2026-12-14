//! 设备连接状态实时反馈：监听 `adb track-devices` 并把变化推给前端。
//!
//! 这是 adb server 级订阅，不占设备 shell，不会像 800ms 轮询那样把手机 shell 打满。
//! 实测 `track-devices` 输出的 serial 带 4 位十六进制前缀，和 `adb devices -l` 的裸 serial
//! 不一致，因此事件只当作「列表变了」的信号；前端必须重新拉取权威列表再决定提示谁。
//! 子进程由本模块自己拥有并在所有退出路径上清理，不依赖前端退订。

use serde::{Deserialize, Serialize};
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;
use tauri::{AppHandle, Emitter};

use crate::adb;

pub const DEVICE_PRESENCE_EVENT: &str = "device-presence-changed";

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DevicePresence {
    /// track 输出的原始值，可能带 4 位十六进制前缀；仅用于诊断，不用于匹配设备。
    pub serial: String,
    pub state: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DevicePresenceEvent {
    pub devices: Vec<DevicePresence>,
}

/// 解析 `adb track-devices` 的一行：`<prefix><serial>\t<state>`。
/// USB 设备带前缀、网络设备不带；两者都不包含空行分隔，脏行直接跳过。
pub fn parse_track_line(line: &str) -> Option<DevicePresence> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let (serial, state) = line.split_once('\t')?;
    let serial = serial.trim();
    let state = state.trim();
    if serial.is_empty() || state.is_empty() {
        return None;
    }
    Some(DevicePresence {
        serial: serial.to_string(),
        state: state.to_string(),
    })
}

static RUNNING: AtomicBool = AtomicBool::new(false);
static CHILD: Mutex<Option<Child>> = Mutex::new(None);

/// 启动全局监听。幂等；adb 缺失或线程创建失败时静默降级，手动刷新路径不受影响。
pub fn start(app: &AppHandle) {
    if RUNNING.swap(true, Ordering::Relaxed) {
        return;
    }
    let Some(adb) = adb::locate() else {
        RUNNING.store(false, Ordering::Relaxed);
        return;
    };
    let thread_app = app.clone();
    if std::thread::Builder::new()
        .name("device-presence-monitor".to_string())
        .spawn(move || monitor_loop(thread_app, adb))
        .is_err()
    {
        RUNNING.store(false, Ordering::Relaxed);
        // 监听是增强功能：起不来时手动刷新仍然是完整可用的路径。
    }
}

/// 停止监听并 kill 子进程。可从任意退出路径调用，重复调用无副作用。
pub fn stop() {
    RUNNING.store(false, Ordering::Relaxed);
    stop_child();
}

fn stop_child() {
    let Ok(mut guard) = CHILD.lock() else {
        // 锁被毒化时不再碰子进程：宁可复位标志，也不让清理路径自己 panic。
        return;
    };
    if let Some(child) = guard.as_mut() {
        let _ = child.kill();
        let _ = child.wait();
    }
    *guard = None;
}

fn wait_backoff(ms: &mut u64) {
    if !RUNNING.load(Ordering::Relaxed) {
        return;
    }
    std::thread::sleep(Duration::from_millis(*ms));
    *ms = (*ms * 2).min(5000);
}

fn monitor_loop(app: AppHandle, adb: PathBuf) {
    let mut backoff_ms: u64 = 1000;
    while RUNNING.load(Ordering::Relaxed) {
        let mut child = match adb::command(&adb)
            .args(["track-devices"])
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(e) => {
                eprintln!("[device-monitor] 启动 adb track-devices 失败: {e}");
                wait_backoff(&mut backoff_ms);
                continue;
            }
        };
        let Some(stdout) = child.stdout.take() else {
            // 理论不会发生；别把没有 stdout 的子进程留在系统里。
            let _ = child.kill();
            let _ = child.wait();
            return;
        };
        {
            let Ok(mut guard) = CHILD.lock() else {
                let _ = child.kill();
                let _ = child.wait();
                return;
            };
            *guard = Some(child);
        }
        // 子进程由全局 CHILD 持有，这里只持有已取出的 stdout。
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        loop {
            if !RUNNING.load(Ordering::Relaxed) {
                break;
            }
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break, // EOF：adb server 重启或进程退出
                Ok(_) => {
                    backoff_ms = 1000;
                    if let Some(presence) = parse_track_line(&line) {
                        let _ = app.emit(
                            DEVICE_PRESENCE_EVENT,
                            DevicePresenceEvent {
                                devices: vec![presence],
                            },
                        );
                    }
                }
                Err(e) => {
                    eprintln!("[device-monitor] 读取 adb track-devices 失败: {e}");
                    break;
                }
            }
        }
        drop(reader);
        stop_child();
        wait_backoff(&mut backoff_ms);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_usb_line_with_transport_prefix() {
        // 实测输出：前缀与裸 serial 相连，中间没有 tab。
        let presence = parse_track_line("001407724S000011\tdevice\n").unwrap();
        assert_eq!(presence.serial, "001407724S000011");
        assert_eq!(presence.state, "device");
    }

    #[test]
    fn parses_network_device_without_prefix() {
        let presence = parse_track_line("127.0.0.1:5555\toffline").unwrap();
        assert_eq!(presence.serial, "127.0.0.1:5555");
        assert_eq!(presence.state, "offline");
    }

    #[test]
    fn keeps_state_text_with_spaces() {
        let presence = parse_track_line("0123SERIAL\tno permissions (check udev rules)").unwrap();
        assert_eq!(presence.state, "no permissions (check udev rules)");
    }

    #[test]
    fn skips_blank_and_malformed_lines() {
        assert!(parse_track_line("").is_none());
        assert!(parse_track_line("\n").is_none());
        assert!(parse_track_line("no-tab-here").is_none());
        assert!(parse_track_line("\tdevice").is_none());
        assert!(parse_track_line("serial\t").is_none());
    }
}
