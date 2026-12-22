//! Known workspace registry states as a closed enum.
//!
//! [`Record::state`] stays a `String` on the wire so older binaries do not fail
//! to parse a state name introduced later, while display and health tables
//! match [`RecordState`] exhaustively so a new state added here cannot silently
//! fall through.

use super::{
    STATE_CREATING, STATE_DAMAGED, STATE_HELD, STATE_PRESERVED, STATE_QUARANTINED, STATE_READY,
    STATE_RECLAIMED, STATE_RECLAIMING, STATE_RECYCLED, STATE_RECYCLING, STATE_REMOVED,
    STATE_RESTORING,
};

/// Every workspace registry state defined by this version.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordState {
    Ready,
    Reclaiming,
    Reclaimed,
    Preserved,
    Quarantined,
    Held,
    Damaged,
    Restoring,
    Creating,
    Recycling,
    Recycled,
    Removed,
}

impl RecordState {
    /// Every variant, for tests that verify tables stay complete.
    pub const ALL: [RecordState; 12] = [
        Self::Ready,
        Self::Reclaiming,
        Self::Reclaimed,
        Self::Preserved,
        Self::Quarantined,
        Self::Held,
        Self::Damaged,
        Self::Restoring,
        Self::Creating,
        Self::Recycling,
        Self::Recycled,
        Self::Removed,
    ];

    /// Parse a wire `Record::state` string into a known variant.
    pub fn parse(state: &str) -> Option<Self> {
        match state {
            STATE_READY => Some(Self::Ready),
            STATE_RECLAIMING => Some(Self::Reclaiming),
            STATE_RECLAIMED => Some(Self::Reclaimed),
            STATE_PRESERVED => Some(Self::Preserved),
            STATE_QUARANTINED => Some(Self::Quarantined),
            STATE_HELD => Some(Self::Held),
            STATE_DAMAGED => Some(Self::Damaged),
            STATE_RESTORING => Some(Self::Restoring),
            STATE_CREATING => Some(Self::Creating),
            STATE_RECYCLING => Some(Self::Recycling),
            STATE_RECYCLED => Some(Self::Recycled),
            STATE_REMOVED => Some(Self::Removed),
            _ => None,
        }
    }

    /// The wire string constant for this state.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ready => STATE_READY,
            Self::Reclaiming => STATE_RECLAIMING,
            Self::Reclaimed => STATE_RECLAIMED,
            Self::Preserved => STATE_PRESERVED,
            Self::Quarantined => STATE_QUARANTINED,
            Self::Held => STATE_HELD,
            Self::Damaged => STATE_DAMAGED,
            Self::Restoring => STATE_RESTORING,
            Self::Creating => STATE_CREATING,
            Self::Recycling => STATE_RECYCLING,
            Self::Recycled => STATE_RECYCLED,
            Self::Removed => STATE_REMOVED,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_known_state_round_trips_and_unknown_returns_none() {
        for state in RecordState::ALL {
            assert_eq!(RecordState::parse(state.as_str()), Some(state));
        }
        assert_eq!(RecordState::parse("future-state"), None);
        assert_eq!(RecordState::parse(""), None);
    }
}
