//! Why a ledger row paid or cost something. The text is the row's `reason`, unique per
//! player (`UNIQUE (player_id, reason)`), so a one-time reward can't be paid twice: the
//! texts of rows already in the database must never change, or an old claim sent again
//! would pay a second time (`tests::texts_never_change`). The form is
//! `<source>:<id>[:<instance>]`. A new kind of reward (an event milestone, a season tier)
//! adds a variant here with a new source word.

use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reason {
    /// The first win of a stage (0-based).
    Stage(usize),
    /// A replay of an already-beaten stage; the report id makes each one unique.
    Replay { stage: usize, report: String },
    /// Main quest n (0-based).
    Main(usize),
    /// Today's quest in a slot, on a UTC date "2026-12-05".
    Daily { date: String, slot: usize },
    /// The bonus for finishing all of a day's quests.
    DailyBonus { date: String },
    /// A mission tier (0-based) of the mission counting `stat`.
    Mission { stat: String, tier: usize },
    /// An item bought in the shop: "glacier@7", "midnight".
    Buy(String),
    /// The phone's local progress, uploaded once.
    Import,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::Stage(n) => write!(f, "stage:{n}"),
            Reason::Replay { stage, report } => write!(f, "replay:{stage}:{report}"),
            Reason::Main(n) => write!(f, "main:{n}"),
            Reason::Daily { date, slot } => write!(f, "daily:{date}:{slot}"),
            Reason::DailyBonus { date } => write!(f, "daily_bonus:{date}"),
            Reason::Mission { stat, tier } => write!(f, "mission:{stat}:{tier}"),
            Reason::Buy(item) => write!(f, "buy:{item}"),
            Reason::Import => write!(f, "import"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The texts in the database: changing one would let an old claim pay again.
    #[test]
    fn texts_never_change() {
        let cases = [
            (Reason::Stage(12), "stage:12"),
            (
                Reason::Replay { stage: 3, report: "0b6c4a1e-8f9d-4c2b-9a7e-1d2f3a4b5c6d".into() },
                "replay:3:0b6c4a1e-8f9d-4c2b-9a7e-1d2f3a4b5c6d",
            ),
            (Reason::Main(0), "main:0"),
            (Reason::Daily { date: "2026-12-06".into(), slot: 1 }, "daily:2026-12-06:1"),
            (Reason::DailyBonus { date: "2026-12-06".into() }, "daily_bonus:2026-12-06"),
            (Reason::Mission { stat: "lines".into(), tier: 2 }, "mission:lines:2"),
            (Reason::Buy("glacier@7".into()), "buy:glacier@7"),
            (Reason::Buy("midnight".into()), "buy:midnight"),
            (Reason::Import, "import"),
        ];
        for (r, text) in cases {
            assert_eq!(r.to_string(), text);
        }
    }
}
