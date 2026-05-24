use serde::Serialize;

use crate::{api_client, codex_rate, config};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum RateSource {
    Claude,
    Codex,
    Both,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub enum Freshness {
    Live,
    Stale { reason: String },
    Missing,
}

#[derive(Debug, Clone, Serialize)]
pub struct MenuBarSummary {
    pub percent: u32,
    pub source: &'static str,
    pub label: &'static str,
    pub freshness: Freshness,
}

#[derive(Debug, Clone)]
struct SourceSnapshot {
    source: RateSource,
    percent: Option<u32>,
    label: &'static str,
    freshness: Freshness,
}

impl SourceSnapshot {
    fn live_percent(&self) -> Option<u32> {
        matches!(self.freshness, Freshness::Live)
            .then_some(self.percent)
            .flatten()
    }
}

#[cfg(test)]
pub fn menu_bar_summary(
    api_data: &api_client::ApiRateLimitData,
    codex_data: Option<&codex_rate::CodexRateLimitData>,
) -> MenuBarSummary {
    let claude = claude_snapshot(api_data);
    let codex = codex_snapshot(codex_data);

    match (claude.live_percent(), codex.live_percent()) {
        (Some(claude_pct), Some(codex_pct)) if claude_pct == codex_pct => {
            summary(claude_pct, RateSource::Both, "Both", Freshness::Live)
        }
        (Some(claude_pct), Some(codex_pct)) if codex_pct > claude_pct => {
            summary_from(&codex, codex_pct)
        }
        (Some(claude_pct), Some(_)) => summary_from(&claude, claude_pct),
        (Some(claude_pct), None) => summary_from(&claude, claude_pct),
        (None, Some(codex_pct)) => summary_from(&codex, codex_pct),
        (None, None) => stale_or_missing_summary(&claude, &codex),
    }
}

pub fn menu_bar_summary_for_visible(
    api_data: &api_client::ApiRateLimitData,
    codex_data: Option<&codex_rate::CodexRateLimitData>,
    visible: config::VisibleWindows,
) -> MenuBarSummary {
    let snapshots = visible_snapshots(api_data, codex_data, visible);

    if let Some(summary) = best_live_summary(&snapshots) {
        return summary;
    }

    stale_or_missing_summary_from_snapshots(&snapshots)
}

fn visible_snapshots(
    api_data: &api_client::ApiRateLimitData,
    codex_data: Option<&codex_rate::CodexRateLimitData>,
    visible: config::VisibleWindows,
) -> Vec<SourceSnapshot> {
    let mut snapshots = Vec::new();

    if visible.claude_5h {
        snapshots.push(claude_window_snapshot(
            api_data,
            api_data.five_hour_percent,
            "Claude 5h",
        ));
    }
    if visible.claude_week {
        snapshots.push(claude_window_snapshot(
            api_data,
            api_data.seven_day_percent,
            "Claude Wk",
        ));
    }
    if visible.codex_5h {
        snapshots.push(codex_window_snapshot(
            codex_data,
            codex_data.and_then(|data| data.five_hour_percent),
            "Codex 5h",
        ));
    }
    if visible.codex_week {
        snapshots.push(codex_window_snapshot(
            codex_data,
            codex_data.and_then(|data| data.seven_day_percent),
            "Codex Wk",
        ));
    }

    snapshots
}

fn claude_window_snapshot(
    api_data: &api_client::ApiRateLimitData,
    percent: Option<u32>,
    label: &'static str,
) -> SourceSnapshot {
    let freshness = if api_data.auth_missing || percent.is_none() {
        Freshness::Missing
    } else if api_data.is_live {
        Freshness::Live
    } else {
        Freshness::Stale {
            reason: api_data
                .error_message
                .clone()
                .unwrap_or_else(|| "Claude data is stale".to_string()),
        }
    };

    SourceSnapshot {
        source: RateSource::Claude,
        percent,
        label,
        freshness,
    }
}

fn codex_window_snapshot(
    codex_data: Option<&codex_rate::CodexRateLimitData>,
    percent: Option<u32>,
    label: &'static str,
) -> SourceSnapshot {
    match codex_data {
        Some(data) if percent.is_some() && data.is_live => SourceSnapshot {
            source: RateSource::Codex,
            percent,
            label,
            freshness: Freshness::Live,
        },
        Some(_) if percent.is_some() => SourceSnapshot {
            source: RateSource::Codex,
            percent,
            label,
            freshness: Freshness::Stale {
                reason: "Codex snapshot is older than the freshness threshold".to_string(),
            },
        },
        _ => SourceSnapshot {
            source: RateSource::Codex,
            percent: None,
            label,
            freshness: Freshness::Missing,
        },
    }
}

fn best_live_summary(snapshots: &[SourceSnapshot]) -> Option<MenuBarSummary> {
    let max_percent = snapshots
        .iter()
        .filter_map(SourceSnapshot::live_percent)
        .max()?;
    let winners = snapshots
        .iter()
        .filter(|snapshot| snapshot.live_percent() == Some(max_percent))
        .collect::<Vec<_>>();

    if winners
        .iter()
        .any(|snapshot| snapshot.source == RateSource::Claude)
        && winners
            .iter()
            .any(|snapshot| snapshot.source == RateSource::Codex)
    {
        Some(summary(
            max_percent,
            RateSource::Both,
            "Both",
            Freshness::Live,
        ))
    } else {
        winners
            .first()
            .map(|snapshot| summary_from(snapshot, max_percent))
    }
}

#[cfg(test)]
fn claude_snapshot(api_data: &api_client::ApiRateLimitData) -> SourceSnapshot {
    let freshness = if api_data.auth_missing || api_data.five_hour_percent.is_none() {
        Freshness::Missing
    } else if api_data.is_live {
        Freshness::Live
    } else {
        Freshness::Stale {
            reason: api_data
                .error_message
                .clone()
                .unwrap_or_else(|| "Claude data is stale".to_string()),
        }
    };

    SourceSnapshot {
        source: RateSource::Claude,
        percent: api_data.five_hour_percent,
        label: "Claude Code",
        freshness,
    }
}

#[cfg(test)]
fn codex_snapshot(codex_data: Option<&codex_rate::CodexRateLimitData>) -> SourceSnapshot {
    match codex_data {
        Some(data) if data.five_hour_percent.is_some() && data.is_live => SourceSnapshot {
            source: RateSource::Codex,
            percent: data.five_hour_percent,
            label: "Codex",
            freshness: Freshness::Live,
        },
        Some(data) if data.five_hour_percent.is_some() => SourceSnapshot {
            source: RateSource::Codex,
            percent: data.five_hour_percent,
            label: "Codex",
            freshness: Freshness::Stale {
                reason: "Codex snapshot is older than the freshness threshold".to_string(),
            },
        },
        _ => SourceSnapshot {
            source: RateSource::Codex,
            percent: None,
            label: "Codex",
            freshness: Freshness::Missing,
        },
    }
}

#[cfg(test)]
fn stale_or_missing_summary(claude: &SourceSnapshot, codex: &SourceSnapshot) -> MenuBarSummary {
    stale_or_missing_summary_from_snapshots(&[claude.clone(), codex.clone()])
}

fn stale_or_missing_summary_from_snapshots(snapshots: &[SourceSnapshot]) -> MenuBarSummary {
    let stale_candidates = snapshots
        .iter()
        .filter_map(|snapshot| match snapshot.freshness {
            Freshness::Stale { .. } => snapshot.percent.map(|pct| (snapshot, pct)),
            _ => None,
        });

    if let Some((snapshot, pct)) = stale_candidates
        .into_iter()
        .max_by_key(|(_, percent)| *percent)
    {
        summary_from(snapshot, pct)
    } else {
        summary(0, RateSource::None, "No data", Freshness::Missing)
    }
}

fn summary_from(snapshot: &SourceSnapshot, percent: u32) -> MenuBarSummary {
    summary(
        percent,
        snapshot.source,
        snapshot.label,
        snapshot.freshness.clone(),
    )
}

fn summary(
    percent: u32,
    source: RateSource,
    label: &'static str,
    freshness: Freshness,
) -> MenuBarSummary {
    MenuBarSummary {
        percent,
        source: match source {
            RateSource::Claude => "claude",
            RateSource::Codex => "codex",
            RateSource::Both => "both",
            RateSource::None => "none",
        },
        label,
        freshness,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_codex_when_codex_is_higher() {
        let api_data = api_data(Some(20), true, false, None);
        let codex_data = codex_data(Some(42), true);

        let summary = menu_bar_summary(&api_data, Some(&codex_data));

        assert_eq!(summary.percent, 42);
        assert_eq!(summary.source, "codex");
        assert_eq!(summary.label, "Codex");
        assert_eq!(summary.freshness, Freshness::Live);
    }

    #[test]
    fn prefers_claude_when_claude_is_higher() {
        let api_data = api_data(Some(70), true, false, None);
        let codex_data = codex_data(Some(12), true);

        let summary = menu_bar_summary(&api_data, Some(&codex_data));

        assert_eq!(summary.percent, 70);
        assert_eq!(summary.source, "claude");
        assert_eq!(summary.label, "Claude Code");
    }

    #[test]
    fn marks_tied_sources_as_both() {
        let api_data = api_data(Some(33), true, false, None);
        let codex_data = codex_data(Some(33), true);

        let summary = menu_bar_summary(&api_data, Some(&codex_data));

        assert_eq!(summary.percent, 33);
        assert_eq!(summary.source, "both");
        assert_eq!(summary.label, "Both");
    }

    #[test]
    fn live_source_beats_stale_higher_source() {
        let api_data = api_data(Some(20), true, false, None);
        let codex_data = codex_data(Some(99), false);

        let summary = menu_bar_summary(&api_data, Some(&codex_data));

        assert_eq!(summary.percent, 20);
        assert_eq!(summary.source, "claude");
    }

    #[test]
    fn falls_back_to_stale_when_no_live_source_exists() {
        let api_data = api_data(Some(44), false, false, Some("Network error"));

        let summary = menu_bar_summary(&api_data, None);

        assert_eq!(summary.percent, 44);
        assert_eq!(summary.source, "claude");
        assert!(matches!(summary.freshness, Freshness::Stale { .. }));
    }

    #[test]
    fn reports_no_data_when_sources_are_missing() {
        let api_data = api_data(None, false, true, None);

        let summary = menu_bar_summary(&api_data, None);

        assert_eq!(summary.percent, 0);
        assert_eq!(summary.source, "none");
        assert_eq!(summary.label, "No data");
        assert_eq!(summary.freshness, Freshness::Missing);
    }

    #[test]
    fn visible_summary_skips_deselected_windows() {
        let api_data = api_data(Some(30), true, false, None);
        let codex_data = codex_data_full(Some(90), Some(10), true);
        let visible = config::VisibleWindows {
            claude_5h: true,
            claude_week: false,
            codex_5h: false,
            codex_week: false,
        };

        let summary = menu_bar_summary_for_visible(&api_data, Some(&codex_data), visible);

        assert_eq!(summary.percent, 30);
        assert_eq!(summary.source, "claude");
        assert_eq!(summary.label, "Claude 5h");
        assert_eq!(summary.freshness, Freshness::Live);
    }

    #[test]
    fn visible_summary_can_select_weekly_window_only() {
        let api_data = api_data(Some(80), true, false, None);
        let codex_data = codex_data_full(Some(10), Some(55), true);
        let visible = config::VisibleWindows {
            claude_5h: false,
            claude_week: false,
            codex_5h: false,
            codex_week: true,
        };

        let summary = menu_bar_summary_for_visible(&api_data, Some(&codex_data), visible);

        assert_eq!(summary.percent, 55);
        assert_eq!(summary.source, "codex");
        assert_eq!(summary.label, "Codex Wk");
        assert_eq!(summary.freshness, Freshness::Live);
    }

    #[test]
    fn visible_summary_reports_missing_when_all_windows_are_hidden() {
        let api_data = api_data(Some(80), true, false, None);
        let codex_data = codex_data_full(Some(10), Some(55), true);
        let visible = config::VisibleWindows {
            claude_5h: false,
            claude_week: false,
            codex_5h: false,
            codex_week: false,
        };

        let summary = menu_bar_summary_for_visible(&api_data, Some(&codex_data), visible);

        assert_eq!(summary.percent, 0);
        assert_eq!(summary.source, "none");
        assert_eq!(summary.label, "No data");
        assert_eq!(summary.freshness, Freshness::Missing);
    }

    fn api_data(
        five_hour_percent: Option<u32>,
        is_live: bool,
        auth_missing: bool,
        error_message: Option<&str>,
    ) -> api_client::ApiRateLimitData {
        api_client::ApiRateLimitData {
            five_hour_percent,
            is_live,
            auth_missing,
            error_message: error_message.map(str::to_string),
            ..Default::default()
        }
    }

    fn codex_data(five_hour_percent: Option<u32>, is_live: bool) -> codex_rate::CodexRateLimitData {
        codex_data_full(five_hour_percent, None, is_live)
    }

    fn codex_data_full(
        five_hour_percent: Option<u32>,
        seven_day_percent: Option<u32>,
        is_live: bool,
    ) -> codex_rate::CodexRateLimitData {
        codex_rate::CodexRateLimitData {
            five_hour_percent,
            seven_day_percent,
            five_hour_resets_at: None,
            seven_day_resets_at: None,
            plan_label: None,
            is_live,
            last_updated_at: None,
        }
    }
}
