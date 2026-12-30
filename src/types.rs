use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, SecondsFormat};
use serde::{Deserialize, Serialize};

pub const ROUNDING: f64 = 1.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Backend {
    #[default]
    Claude,
    Agy,
    Codex,
}

impl Backend {
    pub const ALL: [Backend; 3] = [Backend::Claude, Backend::Agy, Backend::Codex];

    pub const fn as_str(self) -> &'static str {
        match self {
            Backend::Claude => "claude",
            Backend::Agy => "agy",
            Backend::Codex => "codex",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Backend::Claude => "Claude",
            Backend::Agy => "Antigravity",
            Backend::Codex => "Codex",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "claude" => Some(Backend::Claude),
            "agy" => Some(Backend::Agy),
            "codex" => Some(Backend::Codex),
            _ => None,
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Backend {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
            .ok_or_else(|| format!("unknown backend '{s}' (expected one of: claude, agy, codex)"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicError {
    pub code: String,
    pub message: String,
}

pub fn public_message(code: &str) -> &'static str {
    match code {
        "ENOCREDS" => "Credentials file is missing or unreadable.",
        "EBADCREDS" => "Credentials file is malformed or has no access token.",
        "EAUTH" => "Access token was rejected. Run any Claude Code command to refresh it.",
        "ERATE" => "Usage endpoint is rate limited.",
        "ENET" => "Cannot reach api.anthropic.com.",
        "EAPI" => "Usage endpoint returned an unexpected response.",
        "ENOCCUSAGE" => "ccusage is not installed or not on PATH.",
        "ETIMEOUT" => "ccusage did not finish within 20000ms.",
        "EPARSE" => "ccusage printed output that is not JSON.",
        "ECCUSAGE" => "ccusage exited with an error. See the ccquota log.",
        "EUNSUPPORTED" => "Cost breakdown is not available for this backend.",
        _ => "Poll failed.",
    }
}

pub fn public_message_for_backend(backend: Backend, code: &str) -> &'static str {
    match backend {
        Backend::Claude => public_message(code),
        Backend::Agy => match code {
            "ENOCREDS" => "Antigravity CLI (agy) is not installed or not authenticated.",
            "EBADCREDS" => "Antigravity credentials are missing or invalid.",
            "EAUTH" => "Antigravity session is not authenticated. Sign in with agy.",
            "ERATE" => "Antigravity usage endpoint is rate limited.",
            "ENET" => "Cannot reach Antigravity usage service.",
            "EAPI" => "agy usage returned an unexpected response.",
            "EUNSUPPORTED" => "ccusage does not track local Antigravity (agy) token accounting.",
            _ => public_message(code),
        },
        Backend::Codex => match code {
            "ENOCREDS" => "Codex CLI is not installed and no local session rate limits were found.",
            "EBADCREDS" => "Codex authentication is missing or invalid.",
            "EAUTH" => "Codex account authentication required. Run `codex login`.",
            "ERATE" => "Codex usage endpoint is rate limited.",
            "ENET" => "Cannot reach Codex usage service.",
            "EAPI" => "codex app-server returned an unexpected response.",
            "EUNSUPPORTED" => "Cost breakdown is not available for this backend.",
            _ => public_message(code),
        },
    }
}

pub fn format_iso_ms(epoch_ms: i64) -> String {
    DateTime::from_timestamp_millis(epoch_ms)
        .map(|dt| dt.to_rfc3339_opts(SecondsFormat::Millis, true))
        .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string())
}

pub fn parse_iso_ms(iso: &str) -> Option<i64> {
    let trimmed = iso.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.timestamp_millis());
    }
    if let Ok(dt) = DateTime::parse_from_str(trimmed, "%Y-%m-%dT%H:%M:%S%.f%z") {
        return Some(dt.timestamp_millis());
    }
    if trimmed.len() == 10 {
        if let Ok(date) = NaiveDate::parse_from_str(trimmed, "%Y-%m-%d") {
            return date
                .and_hms_opt(0, 0, 0)
                .map(|dt| dt.and_utc().timestamp_millis());
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReportLimit {
    pub percent: f64,
    #[serde(default)]
    pub resets_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fell: Option<bool>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportLimits {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<ReportLimit>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub weekly: Option<ReportLimit>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Report {
    pub v: u32,
    pub at: i64,
    #[serde(default)]
    pub limits: ReportLimits,
    #[serde(default)]
    pub mark: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_message_maps_known_codes_and_falls_back() {
        assert_eq!(
            public_message("ENOCREDS"),
            "Credentials file is missing or unreadable."
        );
        assert_eq!(
            public_message("EBADCREDS"),
            "Credentials file is malformed or has no access token."
        );
        assert_eq!(
            public_message("EAUTH"),
            "Access token was rejected. Run any Claude Code command to refresh it."
        );
        assert_eq!(public_message("ERATE"), "Usage endpoint is rate limited.");
        assert_eq!(public_message("ENET"), "Cannot reach api.anthropic.com.");
        assert_eq!(
            public_message("EAPI"),
            "Usage endpoint returned an unexpected response."
        );
        assert_eq!(public_message("EUNKNOWN"), "Poll failed.");
        assert_eq!(public_message("SOMETHING_ELSE"), "Poll failed.");
    }

    #[test]
    fn iso_ms_roundtrips_and_parses_rfc3339_variants() {
        assert_eq!(format_iso_ms(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(format_iso_ms(1_700_000_000_123), "2023-11-14T22:13:20.123Z");
        assert_eq!(
            parse_iso_ms("2023-11-14T22:13:20.123Z"),
            Some(1_700_000_000_123)
        );
        assert_eq!(
            parse_iso_ms("2023-11-14T22:13:20.123456+00:00"),
            Some(1_700_000_000_123)
        );
        assert_eq!(
            parse_iso_ms("2023-11-15T00:13:20.123+02:00"),
            Some(1_700_000_000_123)
        );
        assert_eq!(parse_iso_ms(""), None);
        assert_eq!(parse_iso_ms("not-a-timestamp"), None);
    }

    #[test]
    fn report_wire_schema_matches_camel_case_and_optional_fields() {
        let report = Report {
            v: 2,
            at: 1_700_000_000_000,
            limits: ReportLimits {
                session: None,
                weekly: Some(ReportLimit {
                    percent: 41.2,
                    resets_at: Some("2023-11-20T00:00:00.000Z".to_string()),
                    fell: None,
                }),
            },
            mark: Some("r3:120".to_string()),
        };
        let json = serde_json::to_value(&report).unwrap();
        assert_eq!(
            json,
            serde_json::json!({
                "v": 2,
                "at": 1_700_000_000_000i64,
                "limits": {
                    "weekly": {
                        "percent": 41.2,
                        "resetsAt": "2023-11-20T00:00:00.000Z"
                    }
                },
                "mark": "r3:120"
            })
        );
        let decoded: Report = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, report);
    }
}
