// SPDX-License-Identifier: GPL-3.0-only
// Copyright (C) 2026 Vyrolian
//! Who keeps a game from starting its next frame too early.

/// Exactly one of these holds a game. A second one would hold a frame whose
/// input has already been read. With none, frames queue up at a full GPU.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// The driver's limiter, in the game's Reflex sleep.
    Driver,
    /// The beat of a target rate, which ends the game's Reflex sleep.
    Beat,
    /// The layer, in a wait of the game's own, such as for a present ID.
    Wait,
    /// The layer, in the present. The game waits for nothing.
    Present,
}

impl Holder {
    /// `sleeps`: low latency mode is on and the game still sleeps in it.
    /// `beat`: a beat held the start of this frame.
    /// `waits`: the game starts its frames through waits that the layer holds.
    pub fn find(sleeps: bool, beat: bool, waits: bool) -> Self {
        match (sleeps, beat, waits) {
            (true, _, _) => Self::Driver,
            (_, true, _) => Self::Beat,
            (_, _, true) => Self::Wait,
            _ => Self::Present,
        }
    }

    /// The present must not wait for the cap's deadline.
    pub fn elsewhere(self) -> bool {
        self != Self::Present
    }

    /// The layer chooses when the game goes on, so its release controller runs.
    pub fn layer(self) -> bool {
        matches!(self, Self::Wait | Self::Present)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_and_only_one_holds_the_game() {
        for case in 0..8 {
            let [sleeps, beat, waits] = [case & 4 != 0, case & 2 != 0, case & 1 != 0];
            let holder = Holder::find(sleeps, beat, waits);
            // Reflex and the layer never both choose the start of a frame.
            assert_eq!(holder.layer(), !sleeps && !beat, "{case:03b}");
            // The present holds only a game that nothing else holds.
            assert_eq!(holder.elsewhere(), sleeps || beat || waits, "{case:03b}");
            assert!(holder.layer() || holder.elsewhere(), "{case:03b}");
        }
        // Reflex switched on alone holds nothing, as in Path of Exile 2
        // without focus. The driver keeps a game that also waits elsewhere.
        assert_eq!(Holder::find(false, false, false), Holder::Present);
        assert_eq!(Holder::find(true, false, true), Holder::Driver);
        assert_eq!(Holder::find(false, false, true), Holder::Wait);
    }
}
