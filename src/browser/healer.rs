use chrono::{Local, NaiveTime, Timelike};
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::state::{GeminiModelInfo, ModelAvailability, ThinkingLevel};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ParsedRateLimit {
    pub wait_seconds: u64,
    pub reason: String,
    pub is_hard_quota: bool,
}

/// Parses Gemini UI rate-limit, 5-minute cooldown, 5-hour cap, or clock-time reset messages.
pub fn parse_rate_limit_message(raw: &str) -> Option<ParsedRateLimit> {
    let lower = raw.to_lowercase();

    let limit_indicators = [
        "reached your limit",
        "reached the limit",
        "usage limit",
        "rate limit",
        "too many requests",
        "try again in",
        "try again at",
        "try again later",
        "quota",
        "high demand",
        "capacity",
        "limit for",
    ];

    if !limit_indicators.iter().any(|k| lower.contains(k)) {
        return None;
    }

    // 1. Explicit hours + optional minutes: e.g. "Try again in 5 hours", "in 4 hr 30 min"
    let re_hours = Regex::new(r"(?i)(?:in|after|wait)\s+(\d+)\s*(?:hours?|hrs?|h)\b(?:\s*(?:and\s*)?(\d+)\s*(?:minutes?|mins?|m)\b)?").ok()?;
    if let Some(caps) = re_hours.captures(&lower) {
        let hrs: u64 = caps.get(1)?.as_str().parse().ok()?;
        let mins: u64 = caps
            .get(2)
            .and_then(|m| m.as_str().parse().ok())
            .unwrap_or(0);
        let secs = (hrs * 3600) + (mins * 60) + 10; // +10s safety buffer
        return Some(ParsedRateLimit {
            wait_seconds: secs,
            reason: raw.trim().to_string(),
            is_hard_quota: hrs >= 1,
        });
    }

    // 2. Explicit minutes: e.g. "Try again in 5 minutes", "wait 15 mins"
    let re_mins = Regex::new(r"(?i)(?:in|after|wait)\s+(\d+)\s*(?:minutes?|mins?|m)\b").ok()?;
    if let Some(caps) = re_mins.captures(&lower) {
        let mins: u64 = caps.get(1)?.as_str().parse().ok()?;
        return Some(ParsedRateLimit {
            wait_seconds: (mins * 60) + 5,
            reason: raw.trim().to_string(),
            is_hard_quota: mins >= 60,
        });
    }

    // 3. Explicit seconds: e.g. "Try again in 45 seconds"
    let re_secs = Regex::new(r"(?i)(?:in|after|wait)\s+(\d+)\s*(?:seconds?|secs?|s)\b").ok()?;
    if let Some(caps) = re_secs.captures(&lower) {
        let secs: u64 = caps.get(1)?.as_str().parse().ok()?;
        return Some(ParsedRateLimit {
            wait_seconds: secs.max(5) + 2,
            reason: raw.trim().to_string(),
            is_hard_quota: false,
        });
    }

    // 4. Clock reset time: e.g. "Try again at 4:30 PM" or "until 16:30"
    let re_clock =
        Regex::new(r"(?i)(?:at|until|after)\s+(\d{1,2}):(\d{2})(?:\s*(am|pm))?").ok()?;
    if let Some(caps) = re_clock.captures(&lower) {
        let mut hour: u32 = caps.get(1)?.as_str().parse().ok()?;
        let minute: u32 = caps.get(2)?.as_str().parse().ok()?;
        if let Some(ampm) = caps.get(3) {
            let ap = ampm.as_str();
            if ap == "pm" && hour < 12 {
                hour += 12;
            } else if ap == "am" && hour == 12 {
                hour = 0;
            }
        }
        if let Some(target_time) = NaiveTime::from_hms_opt(hour, minute, 0) {
            let now = Local::now().time();
            let now_secs = now.num_seconds_from_midnight() as i64;
            let target_secs = target_time.num_seconds_from_midnight() as i64;
            let diff = if target_secs > now_secs {
                target_secs - now_secs
            } else {
                (86_400 - now_secs) + target_secs
            };
            return Some(ParsedRateLimit {
                wait_seconds: (diff as u64) + 15,
                reason: raw.trim().to_string(),
                is_hard_quota: diff > 1800,
            });
        }
    }

    // 5. Fallback default: 5-minute cooldown if message mentions a model limit, else 60s retry
    let default_wait = if lower.contains("limit") || lower.contains("quota") {
        300 // 5 minutes
    } else {
        60
    };

    Some(ParsedRateLimit {
        wait_seconds: default_wait,
        reason: raw.trim().to_string(),
        is_hard_quota: false,
    })
}

#[derive(Debug, Clone, Deserialize)]
pub struct RawDomModelItem {
    pub title: String,
    pub subtitle: String,
    pub is_new: bool,
    pub is_selected: bool,
    pub is_locked: bool,
    pub lock_reason: Option<String>,
}

/// Normalizes scraped Gemini menu items across different Google Account tiers
/// (e.g., accounts with Auto + 4 Hydrogen + 4 Neon + locked 4 Carbon vs accounts with only Auto + 4 Hydrogen).
pub fn normalize_discovered_models(raw_items: &[RawDomModelItem]) -> Vec<GeminiModelInfo> {
    let mut normalized = Vec::new();

    for item in raw_items {
        let combined = format!("{} {}", item.title, item.subtitle).to_lowercase();
        if combined.contains("thinking level") {
            continue;
        }

        let (id, pill_label) = if combined.contains("auto") {
            ("auto".to_string(), "Auto".to_string())
        } else if combined.contains("hydrogen") {
            ("4-hydrogen".to_string(), "Hydrogen".to_string())
        } else if combined.contains("neon") {
            ("4-neon".to_string(), "Neon".to_string())
        } else if combined.contains("carbon") {
            ("4-carbon".to_string(), "Carbon".to_string())
        } else if combined.contains("argon") {
            ("4-argon".to_string(), "Argon".to_string())
        } else {
            // Forward-compatible auto-discovery for any new Gemini model tier
            let slug: String = item
                .subtitle
                .chars()
                .chain(if item.subtitle.is_empty() {
                    item.title.chars().collect::<Vec<_>>()
                } else {
                    Vec::new()
                })
                .map(|c| {
                    if c.is_ascii_alphanumeric() {
                        c.to_ascii_lowercase()
                    } else {
                        '-'
                    }
                })
                .collect::<String>()
                .trim_matches('-')
                .to_string();
            let short = item
                .subtitle
                .split_whitespace()
                .last()
                .or_else(|| item.title.split_whitespace().next())
                .unwrap_or("Gemini")
                .to_string();
            (
                if slug.is_empty() {
                    "custom-model".into()
                } else {
                    slug
                },
                short,
            )
        };

        let availability = if item.is_locked {
            ModelAvailability::Locked {
                reason: item
                    .lock_reason
                    .clone()
                    .unwrap_or_else(|| "Locked on this Google account tier".into()),
            }
        } else {
            ModelAvailability::Available
        };

        normalized.push(GeminiModelInfo {
            id,
            menu_title: item.title.trim().to_string(),
            model_tag: if item.subtitle.trim().is_empty() {
                item.title.trim().to_string()
            } else {
                item.subtitle.trim().to_string()
            },
            pill_label,
            is_new: item.is_new,
            selected: item.is_selected,
            availability,
        });
    }

    normalized
}

pub fn parse_thinking_levels(raw_levels: &[String]) -> Vec<ThinkingLevel> {
    let mut out = Vec::new();
    for r in raw_levels {
        let lvl = ThinkingLevel::from_str_loose(r);
        if !out.contains(&lvl) {
            out.push(lvl);
        }
    }
    if out.is_empty() {
        vec![
            ThinkingLevel::Low,
            ThinkingLevel::Medium,
            ThinkingLevel::High,
        ]
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rate_limit_5_minutes_and_5_hours() {
        let five_min =
            parse_rate_limit_message("You've reached your limit. Try again in 5 minutes.")
                .unwrap();
        assert_eq!(five_min.wait_seconds, 305);
        assert!(!five_min.is_hard_quota);

        let five_hr =
            parse_rate_limit_message("Usage limit reached for 4 Neon. Try again in 5 hours.")
                .unwrap();
        assert_eq!(five_hr.wait_seconds, 5 * 3600 + 10);
        assert!(five_hr.is_hard_quota);

        assert!(parse_rate_limit_message("Yo! What's on your mind today?").is_none());
    }

    #[test]
    fn test_account_model_variations() {
        // Account 1: Auto, 4 Hydrogen, 4 Neon (unlocked), 4 Carbon (locked with padlock)
        let acct1 = vec![
            RawDomModelItem {
                title: "Auto".into(),
                subtitle: "Adapts to your needs".into(),
                is_new: false,
                is_selected: false,
                is_locked: false,
                lock_reason: None,
            },
            RawDomModelItem {
                title: "Everyday help".into(),
                subtitle: "4 Hydrogen".into(),
                is_new: false,
                is_selected: false,
                is_locked: false,
                lock_reason: None,
            },
            RawDomModelItem {
                title: "Deeper analysis".into(),
                subtitle: "4 Neon".into(),
                is_new: true,
                is_selected: true,
                is_locked: false,
                lock_reason: None,
            },
            RawDomModelItem {
                title: "Code & complex work".into(),
                subtitle: "4 Carbon".into(),
                is_new: false,
                is_selected: false,
                is_locked: true,
                lock_reason: Some("Lock icon detected".into()),
            },
        ];

        let models1 = normalize_discovered_models(&acct1);
        assert_eq!(models1.len(), 4);
        assert_eq!(models1[2].id, "4-neon");
        assert_eq!(models1[2].availability, ModelAvailability::Available);
        assert!(matches!(
            models1[3].availability,
            ModelAvailability::Locked { .. }
        ));

        // Account 2: Only Auto and 4 Hydrogen present in dropdown
        let acct2 = acct1[0..2].to_vec();
        let models2 = normalize_discovered_models(&acct2);
        assert_eq!(models2.len(), 2);
        assert!(models2.iter().all(|m| m.id != "4-neon" && m.id != "4-carbon"));
    }
}
