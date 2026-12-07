//! `claude/utils/usageLimits.ts`.

use happy_protocol::state::{UsageLimitStatus, UsageLimitWindow, UsageLimits};
use happy_protocol::Nullable;
use serde_json::{Number, Value};

#[derive(Debug, Clone, PartialEq)]
pub struct UnboundRateLimit {
    pub status: UsageLimitStatus,
    pub utilization: Option<f64>,
    pub resets_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct UsageLimitsPatch {
    pub captured_at: i64,
    pub windows: Vec<UsageLimitWindow>,
    pub unbound: Option<UnboundRateLimit>,
    pub replace: bool,
}

fn num(f: f64) -> Number {
    if f.fract() == 0.0 && f.abs() < 9e15 { Number::from(f as i64) } else { Number::from_f64(f).unwrap_or_else(|| Number::from(0)) }
}

fn nul_num(v: Option<f64>) -> Nullable<Number> {
    v.map(|f| Nullable::Value(num(f))).unwrap_or(Nullable::Null)
}

fn nul_i64(v: Option<i64>) -> Nullable<i64> {
    v.map(Nullable::Value).unwrap_or(Nullable::Null)
}

pub fn synthesize_status(u: Option<f64>) -> Option<UsageLimitStatus> {
    let u = u.filter(|u| u.is_finite())?;
    Some(if u >= 100.0 {
        UsageLimitStatus::Rejected
    } else if u >= 90.0 {
        UsageLimitStatus::AllowedWarning
    } else {
        UsageLimitStatus::Allowed
    })
}

fn round1(x: f64) -> f64 {
    (x * 10.0).round() / 10.0
}

fn event_utilization(u: Option<f64>) -> Option<f64> {
    let u = u.filter(|u| u.is_finite())?;
    let pct = if u <= 1.0 { u * 100.0 } else { u };
    Some(round1(pct).clamp(0.0, 100.0))
}

fn event_resets_at(n: Option<f64>) -> Option<i64> {
    let n = n.filter(|n| n.is_finite() && *n > 0.0)?;
    Some(if n < 1e12 { (n * 1000.0).round() as i64 } else { n.round() as i64 })
}

/// `fromRateLimitEvent(rate_limit_info)`: a window when `rateLimitType` is set, else unbound.
pub fn from_rate_limit_event(info: &Value) -> (Option<UsageLimitWindow>, Option<UnboundRateLimit>) {
    let status: UsageLimitStatus = match serde_json::from_value(info["status"].clone()) {
        Ok(s) => s,
        Err(_) => return (None, None),
    };
    let utilization = event_utilization(info["utilization"].as_f64());
    let resets_at = event_resets_at(info["resetsAt"].as_f64());
    match info["rateLimitType"].as_str() {
        Some(t) => (
            Some(UsageLimitWindow { id: t.into(), label: None, status: Some(status), utilization: nul_num(utilization), resets_at: nul_i64(resets_at), extra: Default::default() }),
            None,
        ),
        None => (None, Some(UnboundRateLimit { status, utilization, resets_at })),
    }
}

/// `windowsFromGetUsage(rate_limits)`.
pub fn windows_from_get_usage(rate_limits: &Value) -> Vec<UsageLimitWindow> {
    let mut out = Vec::new();
    for (id, v) in rate_limits.as_object().into_iter().flatten() {
        if id == "extra_usage" || !v.is_object() || (v.get("utilization").is_none() && v.get("resets_at").is_none()) {
            continue;
        }
        let u = v["utilization"].as_f64().filter(|u| u.is_finite()).map(|u| u.clamp(0.0, 100.0));
        let resets = v["resets_at"].as_str().and_then(parse_iso_ms);
        out.push(UsageLimitWindow { id: id.clone(), label: None, status: synthesize_status(u), utilization: nul_num(u), resets_at: nul_i64(resets), extra: Default::default() });
    }
    out
}

/// Minimal ISO-8601 (`YYYY-MM-DDTHH:MM:SS[.fff](Z|±HH:MM)`) -> epoch ms.
pub fn parse_iso_ms(s: &str) -> Option<i64> {
    let (date, rest) = s.split_once('T')?;
    let mut d = date.split('-').map(|p| p.parse::<i64>());
    let (y, mo, da) = (d.next()?.ok()?, d.next()?.ok()?, d.next()?.ok()?);
    let (time, offset_min) = if let Some(t) = rest.strip_suffix('Z') {
        (t, 0)
    } else if let Some(i) = rest.rfind(['+', '-']) {
        let (t, off) = rest.split_at(i);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let mut o = off[1..].split(':');
        (t, sign * (o.next()?.parse::<i64>().ok()? * 60 + o.next().unwrap_or("0").parse::<i64>().ok()?))
    } else {
        (rest, 0)
    };
    let mut t = time.split(':');
    let (h, mi) = (t.next()?.parse::<i64>().ok()?, t.next()?.parse::<i64>().ok()?);
    let sec: f64 = t.next().unwrap_or("0").parse().ok()?;
    // days from civil (Howard Hinnant)
    let y2 = if mo <= 2 { y - 1 } else { y };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * (if mo > 2 { mo - 3 } else { mo + 9 }) + 2) / 5 + da - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    Some(((days * 86400 + h * 3600 + mi * 60 - offset_min * 60) as f64 * 1000.0 + sec * 1000.0).round() as i64)
}

/// `mergeUsageLimits(current, patch)`.
pub fn merge(current: Option<&UsageLimits>, patch: &UsageLimitsPatch) -> UsageLimits {
    let mut windows: Vec<UsageLimitWindow> = if !patch.replace { current.map(|c| c.windows.clone()).unwrap_or_default() } else { vec![] };
    for inc in &patch.windows {
        match windows.iter().position(|w| w.id == inc.id) {
            Some(i) => {
                let old = windows[i].clone();
                let mut n = inc.clone();
                if !matches!(n.utilization, Nullable::Value(_)) {
                    n.utilization = old.utilization;
                }
                if !matches!(n.resets_at, Nullable::Value(_)) {
                    n.resets_at = old.resets_at;
                }
                windows[i] = n;
            }
            None => windows.push(inc.clone()),
        }
    }
    if let Some(u) = &patch.unbound {
        let mut target = None;
        let mut best = -1.0;
        for (i, w) in windows.iter().enumerate() {
            if let Nullable::Value(n) = &w.utilization {
                let v = n.as_f64().unwrap_or(-1.0);
                if v > best {
                    best = v;
                    target = Some(i);
                }
            }
        }
        let target = target.or_else(|| windows.iter().position(|w| w.id == "plan"));
        match target {
            Some(i) => {
                let w = &mut windows[i];
                w.status = Some(u.status);
                if let Some(x) = u.utilization {
                    w.utilization = Nullable::Value(num(x));
                }
                if let Some(r) = u.resets_at {
                    w.resets_at = Nullable::Value(r);
                }
            }
            None => windows.push(UsageLimitWindow { id: "plan".into(), label: None, status: Some(u.status), utilization: nul_num(u.utilization), resets_at: nul_i64(u.resets_at), extra: Default::default() }),
        }
    }
    UsageLimits { captured_at: patch.captured_at, windows, extra: Default::default() }
}
