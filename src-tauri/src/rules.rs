//! Rule engine.
//!
//! A filter is compiled once per query (regexes included), then evaluated against every
//! cached log entry. Compiling up front keeps the hot loop allocation-free and lets us
//! report invalid regexes to the UI before any work is done.

use crate::logcat::{normalize_datetime_value, normalize_time_value};
use crate::model::{Condition, FilterSpec, LogEntry, RuleGroup};
use regex::Regex;
use std::borrow::Cow;
use std::cmp::Ordering;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Logic {
    And,
    Or,
}

fn parse_logic(s: &str) -> Logic {
    if s.eq_ignore_ascii_case("OR") {
        Logic::Or
    } else {
        Logic::And
    }
}

fn with_case(pattern: &str, case_sensitive: bool) -> String {
    // Built-in templates already carry `(?i)`; avoid stacking duplicate flags.
    if case_sensitive || pattern.trim().is_empty() || pattern.starts_with("(?i)") {
        pattern.to_string()
    } else {
        format!("(?i){pattern}")
    }
}

fn eq_text(a: &str, b: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        a == b
    } else {
        a.eq_ignore_ascii_case(b)
    }
}

fn contains_text(hay: &str, needle: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        hay.contains(needle)
    } else {
        hay.to_lowercase().contains(&needle.to_lowercase())
    }
}

fn compare_values(a: &str, b: &str) -> Ordering {
    match (a.parse::<f64>(), b.parse::<f64>()) {
        (Ok(x), Ok(y)) => x.partial_cmp(&y).unwrap_or(Ordering::Equal),
        _ => a.cmp(b),
    }
}

struct CompiledCondition {
    field: String,
    op: String,
    value: String,
    negate: bool,
    case_sensitive: bool,
    regex: Option<Regex>,
    list: Vec<String>,
}

impl CompiledCondition {
    fn compile(c: &Condition) -> Result<Self, String> {
        let regex = if c.op == "regex" {
            Some(
                Regex::new(&with_case(&c.value, c.case_sensitive))
                    .map_err(|e| format!("条件正则无效 [{}]: {e}", c.value))?,
            )
        } else {
            None
        };
        let list = c
            .value
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        Ok(Self {
            field: c.field.clone(),
            op: c.op.clone(),
            value: c.value.clone(),
            negate: c.negate,
            case_sensitive: c.case_sensitive,
            regex,
            list,
        })
    }

    fn field_value<'a>(&self, e: &'a LogEntry) -> Cow<'a, str> {
        match self.field.as_str() {
            "level" => Cow::Borrowed(e.level.as_str()),
            "tag" => Cow::Borrowed(e.tag.as_str()),
            "message" => Cow::Borrowed(e.message.as_str()),
            "raw" => Cow::Borrowed(e.raw.as_str()),
            "package" => Cow::Borrowed(e.package.as_str()),
            "component" => Cow::Borrowed(e.component.as_str()),
            "timestamp" => Cow::Borrowed(e.timestamp.as_str()),
            "timeKey" => Cow::Borrowed(e.time_key.as_str()),
            "pid" => Cow::Owned(e.pid.to_string()),
            "tid" => Cow::Owned(e.tid.to_string()),
            _ => Cow::Borrowed(e.message.as_str()),
        }
    }

    fn matches(&self, e: &LogEntry) -> bool {
        let hay = self.field_value(e);
        let hay = hay.as_ref();
        let cs = self.case_sensitive;
        let ok = match self.op.as_str() {
            "contains" => contains_text(hay, &self.value, cs),
            "notContains" => !contains_text(hay, &self.value, cs),
            "equals" => eq_text(hay, &self.value, cs),
            "notEquals" => !eq_text(hay, &self.value, cs),
            "startsWith" => {
                if cs {
                    hay.starts_with(&self.value)
                } else {
                    hay.to_lowercase().starts_with(&self.value.to_lowercase())
                }
            }
            "endsWith" => {
                if cs {
                    hay.ends_with(&self.value)
                } else {
                    hay.to_lowercase().ends_with(&self.value.to_lowercase())
                }
            }
            "regex" => self.regex.as_ref().is_some_and(|r| r.is_match(hay)),
            "in" => self.list.iter().any(|v| eq_text(hay, v, cs)),
            "gte" => compare_values(hay, &self.value) != Ordering::Less,
            "lte" => compare_values(hay, &self.value) != Ordering::Greater,
            // Unknown operator: treat as pass-through rather than silently hiding data.
            _ => true,
        };
        if self.negate {
            !ok
        } else {
            ok
        }
    }
}

struct CompiledGroup {
    logic: Logic,
    conditions: Vec<CompiledCondition>,
}

impl CompiledGroup {
    fn compile(g: &RuleGroup) -> Result<Self, String> {
        let mut conditions = Vec::with_capacity(g.conditions.len());
        for c in &g.conditions {
            if c.value.trim().is_empty() {
                continue;
            }
            conditions.push(CompiledCondition::compile(c)?);
        }
        Ok(Self {
            logic: parse_logic(&g.logic),
            conditions,
        })
    }

    fn matches(&self, e: &LogEntry) -> bool {
        if self.conditions.is_empty() {
            return true;
        }
        match self.logic {
            Logic::And => self.conditions.iter().all(|c| c.matches(e)),
            Logic::Or => self.conditions.iter().any(|c| c.matches(e)),
        }
    }
}

/// One search term, compiled once and reused for every entry.
///
/// Shared by the "filter" flavour of search (which narrows the result set) and by
/// `search_hits` ("find", which only reports where the term appears).
pub struct TextMatcher {
    needle: String,
    regex: Option<Regex>,
    case_sensitive: bool,
}

impl TextMatcher {
    /// `None` for a blank term, so callers can skip the scan instead of matching everything.
    pub fn new(term: &str, is_regex: bool, case_sensitive: bool) -> Result<Option<Self>, String> {
        if term.is_empty() {
            return Ok(None);
        }
        let regex = if is_regex {
            Some(
                Regex::new(&with_case(term, case_sensitive))
                    .map_err(|e| format!("搜索正则无效: {e}"))?,
            )
        } else {
            None
        };
        Ok(Some(Self {
            needle: if case_sensitive {
                term.to_string()
            } else {
                term.to_lowercase()
            },
            regex,
            case_sensitive,
        }))
    }

    pub fn is_match(&self, text: &str) -> bool {
        if let Some(re) = &self.regex {
            return re.is_match(text);
        }
        if self.case_sensitive {
            text.contains(&self.needle)
        } else {
            text.to_lowercase().contains(&self.needle)
        }
    }
}

struct QuickFilter {
    levels: Vec<String>,
    tags: Vec<String>,
    /// Lowercased tag fragments (unless case-sensitive) matched against the whole raw line.
    tag_contains: Vec<String>,
    pids: Vec<String>,
    packages: Vec<String>,
    /// Filter keyword. `find` is a separate field on `FilterSpec` and never lands here —
    /// it is matched by `LogSession::find` against the already-filtered rows.
    search: Option<TextMatcher>,
    case_sensitive: bool,
    excludes: Vec<String>,
    time_from: String,
    time_to: String,
    /// 带日期的区间端点（`YYYY-MM-DD HH:MM:SS.mmm`）。用户输入里没有日期时为空，
    /// 此时退回只比时刻的 `time_from` / `time_to`。
    datetime_from: String,
    datetime_to: String,
}

impl QuickFilter {
    fn compile(f: &FilterSpec) -> Result<Self, String> {
        let search = TextMatcher::new(&f.search, f.is_regex, f.case_sensitive)?;
        let excludes = f
            .exclude
            .split(',')
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let tag_contains = f
            .tag_contains
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .map(|s| {
                if f.case_sensitive {
                    s.to_string()
                } else {
                    s.to_lowercase()
                }
            })
            .collect();
        Ok(Self {
            levels: f.levels.iter().map(|s| s.to_uppercase()).collect(),
            tags: f.tags.clone(),
            tag_contains,
            pids: f.pids.clone(),
            packages: f.packages.clone(),
            search,
            case_sensitive: f.case_sensitive,
            excludes,
            time_from: normalize_time_value(&f.time_from),
            time_to: normalize_time_value(&f.time_to),
            datetime_from: normalize_datetime_value(&f.time_from),
            datetime_to: normalize_datetime_value(&f.time_to),
        })
    }

    fn is_active(&self) -> bool {
        !self.levels.is_empty()
            || !self.tags.is_empty()
            || !self.tag_contains.is_empty()
            || !self.pids.is_empty()
            || !self.packages.is_empty()
            || self.search.is_some()
            || !self.excludes.is_empty()
            || !self.time_from.is_empty()
            || !self.time_to.is_empty()
    }

    fn matches(&self, e: &LogEntry) -> bool {
        if !self.levels.is_empty() && !self.levels.iter().any(|l| l == &e.level) {
            return false;
        }
        if !self.tags.is_empty() && !self.tags.iter().any(|t| t == &e.tag) {
            return false;
        }
        // Tag fragments match the raw line, not the parsed tag: a compound tag like
        // `hlutil:NetGuardBinder` is split at the colon by the parser, so its full text only
        // survives in `raw`. Multiple fragments are OR'd, consistent with `tags` / `pids`.
        if !self.tag_contains.is_empty() {
            let raw_folded: Cow<'_, str> = if self.case_sensitive {
                Cow::Borrowed(e.raw.as_str())
            } else {
                Cow::Owned(e.raw.to_lowercase())
            };
            if !self.tag_contains.iter().any(|t| raw_folded.contains(t.as_str())) {
                return false;
            }
        }
        if !self.pids.is_empty() && !self.pids.iter().any(|p| p == &e.pid.to_string()) {
            return false;
        }
        if !self.packages.is_empty() && !self.packages.iter().any(|p| p == &e.package) {
            return false;
        }
        // 输入带日期就按完整日期比较 —— 只有时刻时保持旧行为，避免把日期条件强加给
        // 不带日期的日志。
        if !self.datetime_from.is_empty() {
            match datetime_cmp(&e.datetime_key, &self.datetime_from) {
                Some(Ordering::Less) | None => return false,
                _ => {}
            }
        } else if !self.time_from.is_empty()
            && (e.time_key.is_empty() || e.time_key.as_str() < self.time_from.as_str())
        {
            return false;
        }
        if !self.datetime_to.is_empty() {
            match datetime_cmp(&e.datetime_key, &self.datetime_to) {
                Some(Ordering::Greater) | None => return false,
                _ => {}
            }
        } else if !self.time_to.is_empty()
            && (e.time_key.is_empty() || e.time_key.as_str() > self.time_to.as_str())
        {
            return false;
        }
        if self.search.is_none() && self.excludes.is_empty() {
            return true;
        }
        // `hay` is only needed for exclusions; a plain search term compares against the raw
        // line directly and lets `TextMatcher` decide how to fold case.
        if !self.excludes.is_empty() {
            let hay: Cow<'_, str> = if self.case_sensitive {
                Cow::Borrowed(e.raw.as_str())
            } else {
                Cow::Owned(e.raw.to_lowercase())
            };
            for keyword in &self.excludes {
                let needle = if self.case_sensitive {
                    keyword.clone()
                } else {
                    keyword.to_lowercase()
                };
                if hay.contains(&needle) {
                    return false;
                }
            }
        }
        match &self.search {
            Some(matcher) => matcher.is_match(&e.raw),
            None => true,
        }
    }
}

/// 带日期区间的比较。
///
/// 区间只写了月日（归一化后带占位年份 `1970-`）时忽略条目上的年份，让「11-12 10:00」
/// 在带真实年份的日志上也能按「每年这一天」生效。
fn datetime_cmp(value: &str, bound: &str) -> Option<Ordering> {
    if value.is_empty() {
        return None;
    }
    match bound.strip_prefix("1970-") {
        Some(bound_tail) => value.get(5..).map(|tail| tail.cmp(bound_tail)),
        None => Some(value.cmp(bound)),
    }
}

pub struct CompiledFilter {
    quick: QuickFilter,
    group: Option<CompiledGroup>,
    group_logic: Logic,
}

impl CompiledFilter {
    pub fn compile(f: &FilterSpec) -> Result<Self, String> {
        let group = match &f.group {
            Some(g) if !g.conditions.is_empty() => Some(CompiledGroup::compile(g)?),
            _ => None,
        };
        Ok(Self {
            quick: QuickFilter::compile(f)?,
            group,
            group_logic: parse_logic(&f.group_logic),
        })
    }

    pub fn matches(&self, e: &LogEntry) -> bool {
        let quick_ok = self.quick.matches(e);
        match &self.group {
            None => quick_ok,
            Some(group) => {
                if !self.quick.is_active() {
                    group.matches(e)
                } else if self.group_logic == Logic::Or {
                    quick_ok || group.matches(e)
                } else {
                    quick_ok && group.matches(e)
                }
            }
        }
    }
}

/// Return indices of all matching entries in file order.
pub fn compute_matches(entries: &[LogEntry], filter: &CompiledFilter) -> Vec<u32> {
    entries
        .iter()
        .enumerate()
        .filter_map(|(i, e)| {
            if filter.matches(e) {
                Some(i as u32)
            } else {
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Condition;

    fn entry(level: &str, tag: &str, message: &str) -> LogEntry {
        LogEntry {
            level: level.to_string(),
            tag: tag.to_string(),
            message: message.to_string(),
            raw: format!("{level}/{tag}: {message}"),
            time_key: "10:23:45.123".to_string(),
            parse_ok: true,
            ..Default::default()
        }
    }

    fn condition(field: &str, op: &str, value: &str) -> Condition {
        Condition {
            field: field.to_string(),
            op: op.to_string(),
            value: value.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn quick_level_and_exclude() {
        let entries = vec![
            entry("D", "OkHttp", "GET https://example.com"),
            entry("E", "AndroidRuntime", "NullPointerException"),
        ];
        let f = FilterSpec {
            levels: vec!["E".to_string()],
            exclude: "https".to_string(),
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        let hits = compute_matches(&entries, &compiled);
        assert_eq!(hits, vec![1]);
    }

    #[test]
    fn quick_tag_contains_matches_compound_tag_in_raw_line() {
        // `hlutil:NetGuardBinder` is split at the colon by the logcat parser (tag becomes
        // `hlutil`), so it can never appear in the facet dropdown. A typed fragment must
        // still find it by matching the whole raw line.
        let mut hit = entry("I", "hlutil", "bind service");
        hit.raw = "11-04 13:59:06.770  26670  26670 I hlutil:NetGuardBinder: bind service"
            .to_string();
        let miss = entry("I", "hlutil", "unrelated message");
        let entries = vec![hit, miss];
        let f = FilterSpec {
            tag_contains: vec!["NetGuardBinder".to_string()],
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert_eq!(compute_matches(&entries, &compiled), vec![0]);
    }

    #[test]
    fn quick_tag_contains_is_case_insensitive_and_or_ed() {
        let mut a = entry("I", "hlutil", "one");
        a.raw = "I hlutil:NetGuardBinder: one".to_string();
        let mut b = entry("I", "Other", "two");
        b.raw = "I ZygoteInit: two".to_string();
        let c = entry("I", "Third", "three");
        let entries = vec![a, b, c];
        // lower-case fragment still matches mixed-case raw; two fragments are OR'd.
        let f = FilterSpec {
            tag_contains: vec!["netguardbinder".to_string(), "zygote".to_string()],
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert_eq!(compute_matches(&entries, &compiled), vec![0, 1]);
    }

    #[test]
    fn dated_time_bounds_compare_the_whole_day() {
        let mut early = entry("I", "T", "first");
        early.time_key = "09:00:00.000".to_string();
        early.datetime_key = "2026-11-12 09:00:00.000".to_string();
        let mut late = entry("I", "T", "second");
        late.time_key = "09:00:00.000".to_string();
        late.datetime_key = "2026-11-13 09:00:00.000".to_string();

        // 同一天下午的区间：两天的 09:00 都不在范围内，证明比较的是日期而不是时刻。
        let f = FilterSpec {
            time_from: "2026-11-12 12:00".to_string(),
            time_to: "2026-11-12 23:59".to_string(),
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert!(compute_matches(&[early, late], &compiled).is_empty());
    }

    #[test]
    fn time_only_bounds_still_ignore_dates() {
        let mut early = entry("I", "T", "first");
        early.time_key = "09:00:00.000".to_string();
        early.datetime_key = "2026-11-12 09:00:00.000".to_string();
        let mut late = entry("I", "T", "second");
        late.time_key = "09:00:00.000".to_string();
        late.datetime_key = "2026-11-13 09:00:00.000".to_string();

        let f = FilterSpec {
            time_from: "08:00".to_string(),
            time_to: "10:00".to_string(),
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert_eq!(compute_matches(&[early, late], &compiled), vec![0, 1]);
    }

    #[test]
    fn month_day_bounds_match_entries_with_a_real_year() {
        let mut first = entry("I", "T", "first");
        first.time_key = "09:00:00.000".to_string();
        first.datetime_key = "2026-11-12 09:00:00.000".to_string();
        let mut second = entry("I", "T", "second");
        second.time_key = "10:00:00.000".to_string();
        second.datetime_key = "2026-11-13 10:00:00.000".to_string();

        // 手输只给月日：忽略条目年份，按「每年这一天」比较。
        let f = FilterSpec {
            time_from: "11-12 00:00".to_string(),
            time_to: "11-12 23:59".to_string(),
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert_eq!(compute_matches(&[first, second], &compiled), vec![0]);
    }

    #[test]
    fn quick_package_filter_matches_any_selected_app() {
        let mut app = entry("D", "OkHttp", "GET /api/paper");
        app.package = "com.example.sample.student".to_string();
        let mut other = entry("D", "OkHttp", "GET /api/home");
        other.package = "com.tencent.mm".to_string();
        let unnamed = entry("D", "logd", "audit");
        let entries = vec![app, other, unnamed];

        // Selecting several packages is an OR, matching the tag / pid behaviour.
        let f = FilterSpec {
            packages: vec![
                "com.example.sample.student".to_string(),
                "com.tencent.mm".to_string(),
            ],
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert_eq!(compute_matches(&entries, &compiled), vec![0, 1]);

        let single = FilterSpec {
            packages: vec!["com.tencent.mm".to_string()],
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&single).unwrap();
        assert_eq!(compute_matches(&entries, &compiled), vec![1]);
    }

    #[test]
    fn or_group_with_regex_and_negate() {
        let entries = vec![
            entry("W", "Choreographer", "Skipped 60 frames"),
            entry("I", "MyTag", "normal message"),
        ];
        let f = FilterSpec {
            group: Some(RuleGroup {
                logic: "OR".to_string(),
                conditions: vec![condition("message", "regex", r"Skipped \d+ frames")],
            }),
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&f).unwrap();
        assert_eq!(compute_matches(&entries, &compiled), vec![0]);

        let negated = FilterSpec {
            group: Some(RuleGroup {
                logic: "AND".to_string(),
                conditions: vec![Condition {
                    negate: true,
                    ..condition("tag", "regex", "^(Choreographer|OpenGLRenderer)$")
                }],
            }),
            ..Default::default()
        };
        let compiled = CompiledFilter::compile(&negated).unwrap();
        assert_eq!(compute_matches(&entries, &compiled), vec![1]);
    }

    #[test]
    fn filter_keyword_always_narrows() {
        let entries = vec![entry("I", "T", "alpha"), entry("I", "T", "beta")];
        let mut filter = FilterSpec::default();
        filter.search = "alpha".to_string();
        let compiled = CompiledFilter::compile(&filter).expect("筛选应能编译");
        assert_eq!(compute_matches(&entries, &compiled), vec![0u32]);
    }

    #[test]
    fn find_keyword_does_not_affect_the_matched_set() {
        // `find` is matched by `LogSession::find` against the filtered rows; the filter
        // compiler must ignore it entirely or "narrow first, then find" would break.
        let entries = vec![entry("I", "T", "alpha"), entry("I", "T", "beta")];
        let mut filter = FilterSpec::default();
        filter.search = "beta".to_string();
        filter.find = "alpha".to_string();
        let compiled = CompiledFilter::compile(&filter).expect("筛选应能编译");
        assert_eq!(compute_matches(&entries, &compiled), vec![1u32]);
    }

    #[test]
    fn invalid_regex_is_reported() {
        let f = FilterSpec {
            search: "(".to_string(),
            is_regex: true,
            ..Default::default()
        };
        assert!(CompiledFilter::compile(&f).is_err());
    }
}
