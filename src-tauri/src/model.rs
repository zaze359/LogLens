//! Wire types shared between the Rust backend and the Vue frontend.
//! Every struct uses `camelCase` on the JSON boundary and tolerates missing fields,
//! so the frontend can evolve without breaking the IPC contract.

use crate::netcapture::NetworkCaptureStatus;
use crate::network::NetworkRequest;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct LogEntry {
    /// Position of this entry inside the parsed file (0-based).
    pub index: u32,
    /// Original first line, plus continuation lines joined by `\n`. Loss-free for export.
    pub raw: String,
    /// Display timestamp, e.g. `11-12 10:23:45.123` or `2026-11-12 10:23:45.123`.
    pub timestamp: String,
    /// Normalised `HH:MM:SS.mmm`, used for time range comparisons.
    pub time_key: String,
    /// Normalised `YYYY-MM-DD HH:MM:SS.mmm`, used when a range is given with a date.
    /// Logcat often has no year (`MM-DD`); those rows use `1970` as a placeholder year —
    /// it keeps same-year ordering and the UI strips it from labels.
    pub datetime_key: String,
    /// `V D I W E F A S ?` (`?` = line could not be parsed).
    pub level: String,
    pub tag: String,
    pub pid: u32,
    pub tid: u32,
    /// Package reconstructed from the pid (`ps` snapshot + `am_proc_start` /
    /// `Start proc` rows), or lifted out of an accessibility foreground event. Empty when
    /// the pid is unknown or belongs to a non-application process.
    pub package: String,
    /// `AccessibilityEvent.className` extracted from foreground-app events such as
    /// `onTopAppChanged: <packageName>/<className>`. The part before `/` is the
    /// `packageName` and lands in `package`; className may be an Activity, a widget
    /// (`android.widget.FrameLayout`), a dialog, etc. Empty for ordinary log lines.
    pub component: String,
    /// Message plus merged continuation lines (stack traces, long payloads).
    pub message: String,
    /// Number of continuation lines merged into this entry.
    pub continuation: u32,
    pub parse_ok: bool,
}

/// A single structured condition, e.g. `tag regex ^OkHttp`.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Condition {
    pub id: String,
    /// level | tag | message | raw | pid | tid | package | timestamp | timeKey
    pub field: String,
    /// contains | notContains | equals | notEquals | startsWith | endsWith | regex | in | gte | lte
    pub op: String,
    pub value: String,
    pub case_sensitive: bool,
    pub negate: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct RuleGroup {
    /// `AND` or `OR`
    pub logic: String,
    pub conditions: Vec<Condition>,
}

/// A named bucket of rules — pure classification, deliberately **not** bound to any
/// application. Built-in categories group the shipped templates by topic; users can add
/// their own categories (per business module, per app, per problem type, ...).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct RuleCategory {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Accent colour used by the category header (CSS colour string).
    pub color: String,
    pub builtin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct Rule {
    pub id: String,
    pub name: String,
    pub description: String,
    /// Accent colour used by the sidebar chip (CSS colour string).
    pub color: String,
    pub builtin: bool,
    /// Id of the owning `RuleCategory`. Empty string = uncategorised. Named `categoryId`
    /// rather than `group` because `RuleGroup` already means a set of conditions.
    pub category_id: String,
    /// Structured conditions (AND/OR). Rule matching itself is unaffected by categories.
    pub group: RuleGroup,
}

/// All quick filters plus an optional structured rule group.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct FilterSpec {
    pub levels: Vec<String>,
    pub tags: Vec<String>,
    /// Free-text tag fragments typed by the user. Unlike `tags` (exact values picked from
    /// the facet dropdown), these match against the raw line with a substring test. This
    /// is what makes compound tags such as `hlutil:NetGuardBinder` searchable even though
    /// the logcat parser treats the colon as the tag/message separator and stores only
    /// `hlutil` in `LogEntry.tag`.
    pub tag_contains: Vec<String>,
    pub pids: Vec<String>,
    /// Application packages (or the package part of a sub-process). Any of them matches.
    pub packages: Vec<String>,
    /// Filter keyword: narrows the result set like every other quick filter. Matches the
    /// whole raw line, stack traces included. Export follows this, not `find`.
    pub search: String,
    /// Find keyword: a *separate* input from `search`. It never narrows the result set —
    /// `search_hits` reports where it appears inside the rows `search` already matched, and
    /// the UI turns that into "3 / 27" plus jump-to-next. Both can be filled at once, which
    /// is what "narrow first, then search within the results" needs.
    pub find: String,
    /// Find has its own flags: the find bar lives next to the log table, not the filter
    /// bar, so its regex/case switches must be independent of the filter's.
    pub find_is_regex: bool,
    pub find_case_sensitive: bool,
    pub is_regex: bool,
    pub case_sensitive: bool,
    /// Comma separated keywords; any hit removes the entry.
    pub exclude: String,
    /// `HH:MM:SS` (optionally with `.mmm`) — inclusive.
    pub time_from: String,
    pub time_to: String,
    pub group: Option<RuleGroup>,
    /// How the quick filters combine with `group`: `AND` (default) or `OR`.
    pub group_logic: String,
    /// `asc` | `desc`
    pub order: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct NameCount {
    pub name: String,
    pub count: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct FileInfo {
    pub session_id: String,
    pub path: String,
    pub file_name: String,
    pub size_bytes: u64,
    pub total_lines: u32,
    pub entry_count: u32,
    pub unparsed_lines: u32,
    pub levels: Vec<String>,
    pub tags: Vec<String>,
    pub pids: Vec<String>,
    pub packages: Vec<String>,
    /// Where the entries came from: `file` (imported log file) or `stream` (live device stream).
    pub source: String,
    /// Device serial for the `stream` source, empty for files.
    pub device: String,
    /// True while a live `adb logcat` stream is still appending to this session.
    pub streaming: bool,
}

/// Options for attaching a live `adb logcat` stream to a connected device.
///
/// There is deliberately only one capture mode: a live stream that keeps appending
/// until the user stops it. A one-shot dump looks identical in the UI and then silently
/// freezes, which reads as "the app stopped updating" — and `adb logcat` already replays
/// the existing buffer on start, so a live stream also covers "look at what already
/// happened".
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceCaptureOptions {
    pub serial: String,
    /// `main` / `system` / `crash` / `events` / `all`. Empty = adb's default buffers.
    pub buffers: Vec<String>,
    /// Run `adb logcat -c` first, so the stream starts from a clean buffer. Default off:
    /// wiping the device buffer destroys evidence and cannot be undone.
    pub clear_before: bool,
}

/// Health of a live capture, polled by the UI while `streaming` is true.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct StreamStatus {
    pub session_id: String,
    pub running: bool,
    /// Entries already parsed into the session (including the ones appended by this poll).
    pub entry_count: u32,
    pub total_lines: u32,
    pub unparsed_lines: u32,
    /// Non-empty when the stream ended abnormally (`adb` error, device unplugged, ...).
    pub error: String,
    /// True when this poll appended entries, in which case the facet lists below are fresh.
    /// The UI keeps its previous lists while this is false instead of clearing the filters.
    pub facets_updated: bool,
    pub levels: Vec<String>,
    pub tags: Vec<String>,
    pub pids: Vec<String>,
    pub packages: Vec<String>,
}

/// Result of a `find` query: where the search term appears inside the *filtered* set.
///
/// `total` counts every hit while `indices` is capped (a term like `e` can match hundreds of
/// thousands of entries; the UI only needs enough to jump around, and `truncated` says the
/// exact counts stop here).
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchHits {
    pub total: u32,
    /// Entry indices, in display order, capped at the requested limit.
    pub indices: Vec<u32>,
    pub truncated: bool,
}

/// One remembered search keyword. The `mode`/flags are kept so reusing an entry restores
/// exactly how the term was meant to be interpreted, not just the raw text.
#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct SearchHistoryEntry {
    pub keyword: String,
    /// `filter` | `find`
    pub mode: String,
    pub is_regex: bool,
    pub case_sensitive: bool,
    /// Epoch millis; newest first.
    pub ts: u64,
}

/// Progress of a file import, emitted as `log-open-progress` while `open_log_file` runs.
///
/// Carries `requestId` because the frontend may have several imports in flight and must only
/// apply the events belonging to the one it is displaying. `totalBytes` is 0 until the file
/// has been stat'ed, which the UI treats as "size unknown, show an indeterminate bar".
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct OpenProgress {
    pub request_id: String,
    pub bytes_read: u64,
    pub total_bytes: u64,
    /// Entries parsed so far (not lines): one entry may cover a whole stack trace.
    pub entries: u32,
    /// `parsing` while reading the file, `indexing` while building facet lists afterwards.
    /// The second phase is what keeps the bar from sitting at 100% with no explanation.
    pub phase: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct QueryResult {
    /// Total entries in the file (before filtering).
    pub total: u32,
    /// Entries matching the filter.
    pub matched: u32,
    pub entries: Vec<LogEntry>,
    /// Level distribution of matched entries.
    pub level_counts: Vec<NameCount>,
    /// Top 10 tags of matched entries.
    pub top_tags: Vec<NameCount>,
    pub elapsed_ms: u64,
}

/// 命中日志在时间轴上的分布：把条目按 `time_key` 均匀分桶。
///
/// 轴本身取自整份日志（从第一条到最后一条有时间戳的条目），分桶计数只统计命中结果，
/// 且统计时会忽略 `time_from` / `time_to` —— 选中一段区间不该让轴上的其他时间段消失，
/// 否则用户就失去了「区间外还有多少日志」的参照。
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct TimeTimeline {
    /// 轴的起点标签。带年份时为 `YYYY-MM-DD HH:MM:SS.mmm`，只有月日时为 `MM-DD HH:MM:SS.mmm`。
    pub start: String,
    /// 轴的终点标签，格式同 `start`。
    pub end: String,
    /// 轴起点的绝对毫秒（以 1970-01-01 为原点），供前端把像素换算回时间。
    pub start_ms: u64,
    /// 轴终点的绝对毫秒。
    pub end_ms: u64,
    /// 轴上是否带日期；`false` 表示日志只有时刻，没有可用的日期。
    pub has_date: bool,
    /// 日期是否带真实年份；`false` 时年份是占位值，展示与筛选都不该包含它。
    pub has_year: bool,
    /// 每个等宽桶内命中的条数；空数组表示这份日志没有可用的时间戳。
    pub bins: Vec<u32>,
    /// 命中有时间戳的条目数（= `bins` 之和）。
    pub total: u32,
    /// 命中但读不出时间戳的条目数 —— 它们落在轴外，计数里只能单独说明。
    pub untimed: u32,
}

// --- Device network capture -------------------------------------------------
//
// Traffic sessions are deliberately kept separate from log sessions: a request has
// method / status / duration columns, not tag / level / pid. The two timelines share
// `time_key` (`HH:MM:SS.mmm`) so the UI can correlate them later.

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct CdpCaptureOptions {
    pub serial: String,
    /// `webview_devtools_remote_<pid>` from the capability probe.
    pub socket: String,
    /// Local TCP port for `adb forward`. 0 = pick the default.
    pub port: u16,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyCaptureOptions {
    pub serial: String,
    /// Local TCP port for the built-in proxy. 0 = pick the default.
    pub port: u16,
    /// Domains whose TLS the built-in proxy may terminate (`a.example.com`, `*.example.com`).
    /// Empty = metadata only, which is the default and the only honest answer on a device
    /// that does not trust our CA.
    pub decrypt_hosts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct NetworkSessionInfo {
    pub id: String,
    pub label: String,
    /// `cdp` | `file`
    pub source: String,
    pub device: String,
    pub streaming: bool,
    pub count: u32,
    /// 原生采集绑定时识别到的设备 IP。为空表示没读到 —— 其流量会归入独立代理页，
    /// UI 据此提示用户，而不是让人对着空表格猜。
    pub device_ip: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct NetworkPollResult {
    pub id: String,
    /// Full current list. Captures are short and bounded, so a full snapshot is cheaper
    /// and far less error-prone than reconciling incremental indices in the UI.
    pub requests: Vec<NetworkRequest>,
    pub status: NetworkCaptureStatus,
    pub added: u32,
}

/// One page of an oversized response body, read on demand from its on-disk copy.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct BodyChunk {
    /// UTF-8 text for the requested character range.
    pub text: String,
    /// Total character count of the full body, so the UI can show progress.
    pub total: usize,
    /// Character offset for the next page.
    pub next_offset: usize,
    /// True when `next_offset` reached `total`.
    pub done: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ProxyState {
    pub serial: String,
    pub proxy: String,
    /// Value that will be put back on restore; empty means "delete the setting".
    pub original: String,
    pub active: bool,
}

// --- Client self-diagnostics ------------------------------------------------
//
// Deliberately NOT the log entries the user is analysing: these are LogLens's own
// failures (panic / uncaught frontend error / failed command). Kept out of the parsing
// pipeline so a 300MB import can never turn into 300MB of diagnostics.

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ErrorRecord {
    pub id: String,
    /// Epoch millis when the failure happened (or last repeated).
    pub ts: i64,
    /// `panic` | `error` | `warning` | `info`（抓包流程快照）
    pub level: String,
    /// `rust` | `frontend` | `flow`（统一流程快照）
    pub source: String,
    /// Command name, module or JS handler that reported it.
    pub scope: String,
    pub message: String,
    /// Backtrace / JS stack, empty when unavailable.
    pub detail: String,
    /// Identical failures inside a short window fold into one record.
    pub count: u32,
}
