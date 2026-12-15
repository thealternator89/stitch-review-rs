use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use super::copilot::CopilotModelInfo;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct PrReviewerDiskConfig {
    pub groups: Vec<String>,
    pub critic_instruction: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PhaseMode {
    #[default]
    All,
    Auto,
    Manual,
}

impl PhaseMode {
    pub fn runs_in_auto(self) -> bool {
        matches!(self, Self::All | Self::Auto)
    }

    pub fn runs_in_manual(self) -> bool {
        matches!(self, Self::All | Self::Manual)
    }

    pub fn badge_label(self) -> Option<&'static str> {
        match self {
            Self::All => None,
            Self::Auto => Some("Auto"),
            Self::Manual => Some("Manual"),
        }
    }

    pub fn parse_frontmatter(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "all" => Some(Self::All),
            "auto" => Some(Self::Auto),
            "manual" => Some(Self::Manual),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewPhase {
    pub id: String,
    pub title: String,
    pub group: String,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub attach: Vec<String>,
    pub body: String,
    pub template: Option<String>,
    pub template_error: Option<String>,
    pub model: Option<String>,
    #[serde(default)]
    pub mode: PhaseMode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PhaseRunStatus {
    Pending,
    Running,
    Completed,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PhaseProgress {
    pub id: String,
    pub title: String,
    pub group: String,
    pub status: PhaseRunStatus,
    pub status_text: Option<String>,
    pub reason: Option<String>,
    pub comment_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedPhaseGroup {
    pub name: String,
    pub phase_indices: Vec<usize>,
    pub all_checked: bool,
    pub some_checked: bool,
    pub selectable_count: usize,
}

/// Returns true if the phase specifies a model override that is not in the available models list.
pub fn is_phase_model_missing(
    phase: &ReviewPhase,
    models: &[CopilotModelInfo],
    models_loading: bool,
) -> bool {
    let Some(pm) = phase
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    if models_loading || models.is_empty() {
        return false;
    }
    !models.iter().any(|m| m.id.eq_ignore_ascii_case(pm))
}

/// Groups phases in their existing display order for rendering a grouped checklist.
pub fn group_phases_for_render(
    phases: &[ReviewPhase],
    enabled_ids: &HashSet<String>,
    models: &[CopilotModelInfo],
    models_loading: bool,
) -> Vec<RenderedPhaseGroup> {
    let mut group_order: Vec<String> = Vec::new();
    let mut grouped: BTreeMap<String, Vec<usize>> = BTreeMap::new();

    for (idx, phase) in phases.iter().enumerate() {
        let group_name = if phase.group.trim().is_empty() {
            "Ungrouped".to_string()
        } else {
            phase.group.trim().to_string()
        };
        if !grouped.contains_key(&group_name) {
            group_order.push(group_name.clone());
        }
        grouped.entry(group_name).or_default().push(idx);
    }

    group_order
        .into_iter()
        .map(|name| {
            let phase_indices = grouped.remove(&name).unwrap_or_default();
            let mut selectable_count = 0usize;
            let mut checked_count = 0usize;

            for &idx in &phase_indices {
                let phase = &phases[idx];
                if !is_phase_model_missing(phase, models, models_loading) {
                    selectable_count += 1;
                    if enabled_ids.contains(&phase.id) {
                        checked_count += 1;
                    }
                }
            }

            let all_checked = selectable_count > 0 && checked_count == selectable_count;
            let some_checked = checked_count > 0 && checked_count < selectable_count;

            RenderedPhaseGroup {
                name,
                phase_indices,
                all_checked,
                some_checked,
                selectable_count,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_phases_and_detects_missing_models() {
        let models = vec![CopilotModelInfo {
            id: "claude-sonnet-4".to_string(),
            name: "Claude Sonnet 4".to_string(),
            billing_multiplier: Some(1.0),
        }];
        let phases = vec![
            ReviewPhase {
                id: "010.md".to_string(),
                title: "DoD".to_string(),
                group: "Ungrouped".to_string(),
                ..Default::default()
            },
            ReviewPhase {
                id: "020.md".to_string(),
                title: "Security".to_string(),
                group: "Security".to_string(),
                model: Some("claude-sonnet-4".to_string()),
                ..Default::default()
            },
            ReviewPhase {
                id: "030.md".to_string(),
                title: "Legacy".to_string(),
                group: "Security".to_string(),
                model: Some("missing-model".to_string()),
                ..Default::default()
            },
        ];

        assert!(!is_phase_model_missing(&phases[1], &models, false));
        assert!(is_phase_model_missing(&phases[2], &models, false));
        assert!(!is_phase_model_missing(&phases[2], &models, true));

        let enabled: HashSet<String> = ["010.md".to_string(), "020.md".to_string()].into();
        let groups = group_phases_for_render(&phases, &enabled, &models, false);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "Ungrouped");
        assert!(groups[0].all_checked);
        assert_eq!(groups[1].name, "Security");
        assert_eq!(groups[1].selectable_count, 1);
        assert!(groups[1].all_checked);
        assert!(!groups[1].some_checked);
    }

    #[test]
    fn phase_mode_helpers_and_frontmatter_parsing() {
        assert!(PhaseMode::All.runs_in_auto());
        assert!(PhaseMode::All.runs_in_manual());
        assert_eq!(PhaseMode::All.badge_label(), None);

        assert!(PhaseMode::Auto.runs_in_auto());
        assert!(!PhaseMode::Auto.runs_in_manual());
        assert_eq!(PhaseMode::Auto.badge_label(), Some("Auto"));

        assert!(!PhaseMode::Manual.runs_in_auto());
        assert!(PhaseMode::Manual.runs_in_manual());
        assert_eq!(PhaseMode::Manual.badge_label(), Some("Manual"));

        assert_eq!(PhaseMode::parse_frontmatter("all"), Some(PhaseMode::All));
        assert_eq!(PhaseMode::parse_frontmatter(" AUTO "), Some(PhaseMode::Auto));
        assert_eq!(PhaseMode::parse_frontmatter("Manual"), Some(PhaseMode::Manual));
        assert_eq!(PhaseMode::parse_frontmatter("unknown"), None);
    }
}
