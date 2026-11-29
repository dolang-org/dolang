//! What a unit's check demands of it.
//!
//! Each behavior strictness changes has its own flag. One flag,
//! [`sound_omissions`](Settings::sound_omissions), changes what the unit's
//! interface means, so a typelib records it; anything else that would change a
//! signature belongs under it. The rest only change how the unit's own code is
//! checked and diagnosed. They apply by the unit doing the check, not the unit
//! that declared what is checked, and a typelib doesn't record them.

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Flags: u8 {
        const SOUND_OMISSIONS = 1 << 0;
        const REQUIRE_ANNOTATIONS = 1 << 1;
        const SOUND_BODIES = 1 << 2;
        const REPORT_GAPS = 1 << 3;
        const IRREFUTABLE_PATTERNS = 1 << 4;
        const CLASSED_CATCH = 1 << 5;
        const ALL_ALTERNATIVES = 1 << 6;
    }
}

/// How a unit is checked
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    flags: Flags,
}

/// The settings of a strict unit
pub(crate) static STRICT: Settings = Settings::strict();
/// The settings of a gradual unit
#[cfg(test)]
pub(crate) static GRADUAL: Settings = Settings::gradual();

impl Settings {
    /// Every check a strict unit gets
    pub(crate) const fn strict() -> Self {
        Self {
            flags: Flags::all(),
        }
    }

    /// The checks of a gradual unit, which leaves what it can't type dynamic
    pub(crate) const fn gradual() -> Self {
        Self {
            flags: Flags::empty(),
        }
    }

    /// [`strict`](Self::strict) or [`gradual`](Self::gradual)
    pub(crate) const fn preset(strict: bool) -> Self {
        match strict {
            true => Self::strict(),
            false => Self::gradual(),
        }
    }

    /// The settings of a unit whose signatures were checked elsewhere, as its
    /// typelib records them. No body of it is checked, so the others don't
    /// matter.
    pub(crate) fn from_signature(sound_omissions: bool) -> Self {
        let mut flags = Flags::empty();
        flags.set(Flags::SOUND_OMISSIONS, sound_omissions);
        Self { flags }
    }

    /// Whether an omitted return is `nil`, and a `do` block's omitted rest admits
    /// any `Value`, rather than either being `Unknown`. The only setting that
    /// changes a signature.
    pub(crate) fn sound_omissions(&self) -> bool {
        self.flags.contains(Flags::SOUND_OMISSIONS)
    }

    /// Whether unannotated parameters, fields and exported variables are
    /// diagnosed
    pub(crate) fn require_annotations(&self) -> bool {
        self.flags.contains(Flags::REQUIRE_ANNOTATIONS)
    }

    /// Whether a body's code is checked without making up `Unknown`: an omitted
    /// channel or `do` block parameter is `Value`, and the solver takes a sound
    /// type or leaves a judgment unresolved
    pub(crate) fn sound_bodies(&self) -> bool {
        self.flags.contains(Flags::SOUND_BODIES)
    }

    /// Whether a check the checker can't decide is diagnosed as undecided
    pub(crate) fn report_gaps(&self) -> bool {
        self.flags.contains(Flags::REPORT_GAPS)
    }

    /// Whether an irrefutable pattern must match every value of its type
    pub(crate) fn irrefutable_patterns(&self) -> bool {
        self.flags.contains(Flags::IRREFUTABLE_PATTERNS)
    }

    /// Whether a `catch` clause whose class isn't known, or a catch-all, binds
    /// the exceptions left uncaught rather than a dynamic one
    pub(crate) fn classed_catch(&self) -> bool {
        self.flags.contains(Flags::CLASSED_CATCH)
    }

    /// Whether an operation on a union must hold for every alternative, and a
    /// union must fit where a type is expected with every member, rather than
    /// with one, the others dropped from what it gives
    pub(crate) fn all_alternatives(&self) -> bool {
        self.flags.contains(Flags::ALL_ALTERNATIVES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn all(settings: &Settings) -> [bool; 7] {
        [
            settings.sound_omissions(),
            settings.require_annotations(),
            settings.sound_bodies(),
            settings.report_gaps(),
            settings.irrefutable_patterns(),
            settings.classed_catch(),
            settings.all_alternatives(),
        ]
    }

    #[test]
    fn presets() {
        assert_eq!(all(&Settings::preset(true)), [true; 7]);
        assert_eq!(all(&Settings::preset(false)), [false; 7]);
        assert_eq!(STRICT, Settings::strict());
        assert_eq!(GRADUAL, Settings::gradual());
    }

    #[test]
    fn from_signature() {
        for sound in [false, true] {
            let settings = Settings::from_signature(sound);
            assert_eq!(settings.sound_omissions(), sound);
            assert_eq!(all(&settings)[1..], [false; 6]);
        }
    }
}
