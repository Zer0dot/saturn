//! Drawer section identity, open state and collapsed summaries.

use super::{AttachedItem, EffortSelection, LoadoutModel};
use crate::surfaces::EditorKind;
use dioxus::prelude::*;
use std::collections::BTreeSet;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum SectionId {
    Work,
    Agent,
    Model,
    Instructions,
    Skills,
    Integrations,
    Schedules,
    Advanced,
}

impl SectionId {
    pub fn title(self) -> &'static str {
        match self {
            Self::Work => "Work",
            Self::Agent => "Agent",
            Self::Model => "Model & effort",
            Self::Instructions => "Instructions",
            Self::Skills => "Skills",
            Self::Integrations => "Integrations",
            Self::Schedules => "Schedules",
            Self::Advanced => "Advanced",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Work => "work",
            Self::Agent => "agent",
            Self::Model => "model",
            Self::Instructions => "instructions",
            Self::Skills => "skills",
            Self::Integrations => "integrations",
            Self::Schedules => "schedules",
            Self::Advanced => "advanced",
        }
    }
}

/// Unapplied staged fields per section. Attachments commit immediately, so
/// only field-backed sections can be changed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ChangedSections {
    pub agent: bool,
    pub model: bool,
    pub advanced: bool,
}

/// Which sections are open; shared by every Loadout for the page session so
/// switching agents keeps the user's disclosure choices.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenSections(BTreeSet<SectionId>);

impl Default for OpenSections {
    fn default() -> Self {
        Self([SectionId::Work, SectionId::Model].into())
    }
}

impl OpenSections {
    pub fn is_open(&self, id: SectionId) -> bool {
        self.0.contains(&id)
    }

    pub fn toggle(&mut self, id: SectionId) {
        if !self.0.remove(&id) {
            self.0.insert(id);
        }
    }
}

pub(super) static OPEN_SECTIONS: GlobalSignal<OpenSections> = Signal::global(OpenSections::default);

/// Collapsed header value: main text plus an optional dimmed suffix; `None`
/// main text renders the dimmed `None` placeholder.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub text: Option<String>,
    pub dim: Option<String>,
}

impl Summary {
    fn text(text: impl Into<String>) -> Self {
        Self {
            text: Some(text.into()),
            dim: None,
        }
    }

    pub fn count(count: usize) -> Self {
        Self {
            text: (count > 0).then(|| count.to_string()),
            dim: None,
        }
    }
}

pub fn is_schedule(item: &AttachedItem) -> bool {
    item.kind == EditorKind::Schedule
}

/// `None` for sections without a collapsed value (Advanced; Work is supplied
/// by its owner).
pub fn section_summary(model: &LoadoutModel, id: SectionId) -> Option<Summary> {
    Some(match id {
        SectionId::Work | SectionId::Advanced => return None,
        SectionId::Agent => Summary::text(model.name.trim()),
        SectionId::Model => {
            let effort = match &model.model.effort {
                EffortSelection::Explicit(id) => model
                    .model
                    .efforts
                    .iter()
                    .find(|choice| &choice.id == id)
                    .map_or_else(|| id.clone(), |choice| choice.label.clone()),
                EffortSelection::Inherit => model.model.inherited_effort.clone(),
            };
            Summary {
                text: Some(model.model.effective.clone()),
                dim: Some(effort).filter(|effort| !effort.trim().is_empty()),
            }
        }
        SectionId::Instructions => Summary {
            text: model
                .instructions
                .lines()
                .map(str::trim)
                .find(|line| !line.is_empty())
                .map(str::to_owned),
            dim: None,
        },
        SectionId::Skills => Summary::count(model.skills.len()),
        SectionId::Integrations => Summary::count(
            model
                .integrations
                .iter()
                .filter(|i| !is_schedule(i))
                .count(),
        ),
        SectionId::Schedules => Summary::count(
            model
                .integrations
                .iter()
                .filter(|i| is_schedule(i) && !i.paused)
                .count(),
        ),
    })
}

pub fn section_changed(model: &LoadoutModel, id: SectionId) -> bool {
    match id {
        SectionId::Agent => model.changed.agent,
        SectionId::Model => model.changed.model,
        SectionId::Instructions => model.instructions != model.saved_instructions,
        SectionId::Advanced => model.changed.advanced,
        _ => false,
    }
}
