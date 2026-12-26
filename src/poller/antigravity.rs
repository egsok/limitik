use std::io::Read;
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde::Deserialize;

use super::{parse_iso8601, PollError};
use crate::models::{limit_slug, UsageData, UsageLimit, UsageSection};

const CREATE_NO_WINDOW: u32 = 0x08000000;
const USAGE_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_OUTPUT: u64 = 1024 * 1024;

pub(super) fn poll_antigravity() -> Result<UsageData, PollError> {
    let local = crate::known_folders::local_app_data_dir().ok_or(PollError::AgyMissing)?;
    let mut child = usage_command(&local)?.spawn().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            PollError::AgyMissing
        } else {
            PollError::AgyFailed
        }
    })?;
    let output = wait_for_usage(&mut child, USAGE_TIMEOUT)?;
    parse_usage(&output)
}

// Only the official per-user install. Never search PATH or the current directory.
pub(super) fn usage_command(local: &Path) -> Result<Command, PollError> {
    if !local.is_absolute() {
        return Err(PollError::AgyMissing);
    }
    let mut command = Command::new(local.join(r"agy\bin\agy.exe"));
    command
        .args(["usage", "--json"])
        .current_dir(local)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .creation_flags(CREATE_NO_WINDOW);
    Ok(command)
}

pub(super) fn wait_for_usage(child: &mut Child, timeout: Duration) -> Result<Vec<u8>, PollError> {
    let result = collect_output(child, timeout);
    if result.is_err() && child.kill().is_ok() {
        let _ = child.wait();
    }
    result
}

fn collect_output(child: &mut Child, timeout: Duration) -> Result<Vec<u8>, PollError> {
    let start = Instant::now();
    let stdout = child.stdout.take().ok_or(PollError::AgyFailed)?;
    // Drain while the CLI runs: waiting for exit first can deadlock on a full pipe.
    let reader = std::thread::Builder::new()
        .spawn(move || {
            let mut bytes = Vec::new();
            stdout
                .take(MAX_OUTPUT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| PollError::AgyFailed)?;
            if bytes.len() as u64 > MAX_OUTPUT {
                return Err(PollError::AgyInvalidResponse);
            }
            Ok(bytes)
        })
        .map_err(|_| PollError::AgyFailed)?;

    // Bound both waits, even if another process inherited the write handle.
    while !reader.is_finished() {
        if start.elapsed() >= timeout {
            return Err(PollError::AgyTimeout);
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    let bytes = reader.join().map_err(|_| PollError::AgyFailed)??;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(bytes),
            Ok(None) if start.elapsed() >= timeout => return Err(PollError::AgyTimeout),
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            _ => return Err(PollError::AgyFailed),
        }
    }
}

#[derive(Deserialize)]
struct UsageResponse {
    status: String,
    command: Option<UsageCommand>,
}

#[derive(Deserialize)]
struct UsageCommand {
    name: String,
    data: Option<AntigravityQuotaSummaryResponse>,
}

pub(super) fn parse_usage(bytes: &[u8]) -> Result<UsageData, PollError> {
    let response: UsageResponse =
        serde_json::from_slice(bytes).map_err(|_| PollError::AgyInvalidResponse)?;
    if response.status != "SUCCESS" {
        return Err(PollError::AgyFailed);
    }
    let summary = response
        .command
        .filter(|command| command.name == "usage")
        .and_then(|command| command.data)
        .ok_or(PollError::AgyInvalidResponse)?;
    for group in summary.groups.iter().flatten() {
        for bucket in group.buckets.iter().flatten() {
            if bucket
                .remaining_fraction
                .is_some_and(|fraction| !(0.0..=1.0).contains(&fraction))
            {
                return Err(PollError::AgyInvalidResponse);
            }
        }
    }
    antigravity_usage_from_summary(summary)
        .filter(|data| {
            data.session.available || data.weekly.available || data.external_pool.is_some()
        })
        .ok_or(PollError::AgyInvalidResponse)
}

#[derive(Deserialize)]
pub(super) struct AntigravityQuotaSummaryResponse {
    groups: Option<Vec<AntigravityQuotaSummaryGroup>>,
}

#[derive(Deserialize)]
pub(super) struct AntigravityQuotaSummaryGroup {
    #[serde(rename = "displayName", alias = "name")]
    display_name: Option<String>,
    description: Option<String>,
    buckets: Option<Vec<AntigravityQuotaSummaryBucket>>,
}

#[derive(Clone, Deserialize)]
pub(super) struct AntigravityQuotaSummaryBucket {
    #[serde(rename = "bucketId", alias = "id")]
    bucket_id: Option<String>,
    #[serde(rename = "displayName", alias = "name")]
    display_name: Option<String>,
    window: Option<String>,
    #[serde(rename = "remainingFraction", alias = "remaining_fraction")]
    remaining_fraction: Option<f64>,
    #[serde(rename = "resetTime", alias = "reset_time")]
    reset_time: Option<String>,
}

pub(super) fn antigravity_section_from_summary_bucket(
    bucket: &AntigravityQuotaSummaryBucket,
) -> Option<UsageSection> {
    let remaining = bucket.remaining_fraction?.clamp(0.0, 1.0);
    Some(UsageSection {
        available: true,
        percentage: (1.0 - remaining) * 100.0,
        resets_at: parse_iso8601(bucket.reset_time.as_deref()),
    })
}

pub(super) fn antigravity_usage_from_summary(
    response: AntigravityQuotaSummaryResponse,
) -> Option<UsageData> {
    let mut gemini_usage = None;
    let mut external_usage = None;
    let mut has_named_pool = false;
    let mut other_groups = Vec::new();
    let mut merged_gemini = None;

    // Keep an empty summary distinct from missing groups. The CLI caller
    // additionally requires at least one usable quota before replacing cache.
    let answered = response.groups.is_some();
    let groups = response.groups.unwrap_or_default();
    let limits = antigravity_limits_from_summary_groups(&groups);
    for mut group in groups {
        if is_antigravity_separate_gemini_group(&group) {
            // A merged Gemini pool can mention Argon in its description.
            // Only generic buckets may stand in for a missing main pool.
            has_named_pool = true;
            if merged_gemini.is_none()
                && !group
                    .display_name
                    .as_deref()
                    .is_some_and(|name| name.to_ascii_lowercase().contains("argon"))
            {
                if let Some(buckets) = &mut group.buckets {
                    buckets.retain(|bucket| {
                        bucket.bucket_id.as_deref().is_some_and(|id| {
                            id.eq_ignore_ascii_case("gemini-5h")
                                || id.eq_ignore_ascii_case("gemini-weekly")
                        })
                    });
                }
                merged_gemini = antigravity_usage_from_summary_group(group);
            }
            continue;
        }
        let is_gemini = is_antigravity_gemini_summary_group(&group);
        let is_external = is_antigravity_external_summary_group(&group);
        has_named_pool |= is_gemini || is_external;
        let usage = antigravity_usage_from_summary_group(group);

        if is_gemini {
            if gemini_usage.is_none() {
                gemini_usage = usage;
            }
        } else if is_external {
            if external_usage.is_none() {
                external_usage = usage;
            }
        } else if let Some(usage) = usage {
            other_groups.push(usage);
        }
    }

    // An unrecognised group is assigned only when it is the sole group with
    // quota and no named pool exists; otherwise a position guess could show one
    // pool's usage under the other's label.
    if !has_named_pool && other_groups.len() == 1 {
        gemini_usage = other_groups.pop();
    }

    let mut usage = if let Some(mut gemini) = gemini_usage.or(merged_gemini) {
        if let Some(external) = external_usage {
            gemini.external_pool = Some(Box::new(external));
        }
        gemini
    } else if let Some(external) = external_usage {
        let mut gemini = UsageData::default();
        gemini.session.available = false;
        gemini.weekly.available = false;
        gemini.external_pool = Some(Box::new(external));
        gemini
    } else if answered {
        UsageData::default()
    } else {
        return None;
    };
    usage.limits = limits;
    Some(usage)
}

pub(super) fn is_antigravity_separate_gemini_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    let is_argon = |value: Option<&str>| {
        value.is_some_and(|value| value.to_ascii_lowercase().contains("argon"))
    };
    is_argon(group.display_name.as_deref())
        || is_argon(group.description.as_deref())
        || group.buckets.as_ref().is_some_and(|buckets| {
            buckets.iter().any(|bucket| {
                is_argon(bucket.bucket_id.as_deref()) || is_argon(bucket.display_name.as_deref())
            })
        })
}

// The main and external pools show two groups only; themes need every group
// (e.g. "Gemini 4 Argon") and every window to show per-group quota.
pub(super) fn antigravity_limits_from_summary_groups(
    groups: &[AntigravityQuotaSummaryGroup],
) -> Vec<UsageLimit> {
    let mut limits = Vec::new();
    for group in groups {
        let Some(name) = group
            .display_name
            .as_deref()
            .filter(|name| !name.trim().is_empty())
        else {
            continue;
        };
        for bucket in group.buckets.iter().flatten() {
            let kind = match bucket.window.as_deref() {
                Some(window) if window.eq_ignore_ascii_case("5h") => "session",
                Some(window) if window.eq_ignore_ascii_case("weekly") => "weekly",
                _ => continue,
            };
            let Some(usage) = antigravity_section_from_summary_bucket(bucket) else {
                continue;
            };
            limits.push(UsageLimit {
                stale: false,
                key: format!("{}_{kind}", limit_slug(name)),
                kind: kind.to_string(),
                label: name.to_string(),
                model: Some(name.to_string()),
                model_id: bucket.bucket_id.clone(),
                scope: None,
                is_active: false,
                usage,
            });
        }
    }
    limits
}

pub(super) fn is_antigravity_external_summary_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    group.display_name.as_deref().is_some_and(|name| {
        let n = name.to_ascii_lowercase();
        n.contains("claude") || n.contains("gpt") || n.contains("external")
    }) || group.description.as_deref().is_some_and(|description| {
        let d = description.to_ascii_lowercase();
        d.contains("claude") || d.contains("gpt") || d.contains("external")
    }) || group.buckets.as_ref().is_some_and(|buckets| {
        buckets.iter().any(|bucket| {
            bucket.bucket_id.as_deref().is_some_and(|id| {
                let id = id.to_ascii_lowercase();
                id.starts_with("claude-") || id.starts_with("gpt-") || id.starts_with("3p-")
            }) || bucket.display_name.as_deref().is_some_and(|name| {
                let n = name.to_ascii_lowercase();
                n.contains("claude") || n.contains("gpt")
            })
        })
    })
}

pub(super) fn antigravity_usage_from_summary_group(
    group: AntigravityQuotaSummaryGroup,
) -> Option<UsageData> {
    let mut data = UsageData::default();
    let mut has_quota = false;

    for bucket in group.buckets.unwrap_or_default() {
        let Some(section) = antigravity_section_from_summary_bucket(&bucket) else {
            continue;
        };

        match bucket.window.as_deref() {
            Some(window) if window.eq_ignore_ascii_case("5h") => {
                data.session = section;
                has_quota = true;
            }
            Some(window) if window.eq_ignore_ascii_case("weekly") => {
                data.weekly = section;
                has_quota = true;
            }
            _ => {}
        }
    }

    has_quota.then_some(data)
}

pub(super) fn is_antigravity_gemini_summary_group(group: &AntigravityQuotaSummaryGroup) -> bool {
    group
        .display_name
        .as_deref()
        .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"))
        || group
            .description
            .as_deref()
            .is_some_and(|description| description.to_ascii_lowercase().contains("gemini"))
        || group.buckets.as_ref().is_some_and(|buckets| {
            buckets.iter().any(|bucket| {
                bucket
                    .bucket_id
                    .as_deref()
                    .is_some_and(|id| id.to_ascii_lowercase().starts_with("gemini-"))
                    || bucket
                        .display_name
                        .as_deref()
                        .is_some_and(|name| name.to_ascii_lowercase().contains("gemini"))
            })
        })
}
