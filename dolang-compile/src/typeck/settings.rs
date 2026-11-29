//! What a unit's check demands of it.
//!
//! A preset, `strict` or `gradual`, fills every setting, and a unit's `@check`
//! may then [override](Override) some of them. The flags follow the preset alone.
//! One of them, [`sound_omissions`](Settings::sound_omissions), changes what the
//! unit's interface means, so a typelib records it; anything else that would
//! change a signature belongs under it. The rest only change how the unit's own
//! code is checked and diagnosed. They apply by the unit doing the check, not the
//! unit that declared what is checked, and a typelib doesn't record them.

use crate::diag::Severity;

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Flags: u8 {
        const SOUND_OMISSIONS = 1 << 0;
        const REQUIRE_ANNOTATIONS = 1 << 1;
        const SOUND_BODIES = 1 << 2;
    }
}

/// How an operation on a union, or a union where a type is expected, is judged
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unions {
    /// It must hold for every member
    All,
    /// It holds if it does for some member, and the others are dropped from what
    /// it gives
    Any,
}

/// How a kind of diagnostic is reported, if at all
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Level {
    Quiet,
    Lint,
    Warning,
    Error,
}

impl Level {
    /// The severity it is reported at, or `None` if it isn't
    pub(crate) fn severity(self) -> Option<Severity> {
        match self {
            Level::Quiet => None,
            Level::Lint => Some(Severity::Lint),
            Level::Warning => Some(Severity::Warning),
            Level::Error => Some(Severity::Error),
        }
    }
}

/// How a unit is checked
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Settings {
    flags: Flags,
    unions: Unions,
    undecided: Level,
    irrefutable: Level,
    unmatchable: Level,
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
            unions: Unions::All,
            undecided: Level::Error,
            irrefutable: Level::Error,
            unmatchable: Level::Warning,
        }
    }

    /// The checks of a gradual unit, which leaves what it can't type dynamic
    pub(crate) const fn gradual() -> Self {
        Self {
            flags: Flags::empty(),
            unions: Unions::Any,
            undecided: Level::Quiet,
            irrefutable: Level::Quiet,
            unmatchable: Level::Lint,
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
        let mut settings = Self::gradual();
        settings.flags.set(Flags::SOUND_OMISSIONS, sound_omissions);
        settings
    }

    /// Adjust the setting `setting` names
    pub(crate) fn apply(&mut self, setting: Override) {
        match setting {
            Override::Unions(unions) => self.unions = unions,
            Override::Undecided(level) => self.undecided = level,
            Override::Irrefutable(level) => self.irrefutable = level,
            Override::Unmatchable(level) => self.unmatchable = level,
        }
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
    /// channel or `do` block parameter is `Value`, a catch-all or a `catch`
    /// clause whose class isn't known binds the exceptions left uncaught, and the
    /// solver takes a sound type or leaves a judgment unresolved
    pub(crate) fn sound_bodies(&self) -> bool {
        self.flags.contains(Flags::SOUND_BODIES)
    }

    /// How an operation on a union, and a union where a type is expected, is
    /// judged
    pub(crate) fn unions(&self) -> Unions {
        self.unions
    }

    /// How a check the checker can't decide is reported
    pub(crate) fn undecided(&self) -> Level {
        self.undecided
    }

    /// How an irrefutable pattern whose value may lack what it requires, or have
    /// what it doesn't take, is reported
    pub(crate) fn irrefutable(&self) -> Level {
        self.irrefutable
    }

    /// How a member of a refutable pattern's value that never unpacks is
    /// reported
    pub(crate) fn unmatchable(&self) -> Level {
        self.unmatchable
    }
}

/// A setting a `@check` gives after its preset
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Override {
    Unions(Unions),
    Undecided(Level),
    Irrefutable(Level),
    Unmatchable(Level),
}

/// Why a setting a `@check` gives can't apply
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum OverrideError {
    /// No setting has the name
    UnknownName,
    /// The setting doesn't take the value; `expected` lists the ones it does
    BadValue { expected: &'static str },
}

/// The settings a `@check` may give, as a message lists them
pub(crate) const OVERRIDABLE: &str = "`unions`, `undecided`, `irrefutable` or `unmatchable`";

const LEVELS: &str = "`quiet`, `lint`, `warning` or `error`";

impl Override {
    /// The setting `name` with `value`
    pub(crate) fn parse(name: &str, value: &str) -> Result<Self, OverrideError> {
        let level = || match value {
            "quiet" => Ok(Level::Quiet),
            "lint" => Ok(Level::Lint),
            "warning" => Ok(Level::Warning),
            "error" => Ok(Level::Error),
            _ => Err(OverrideError::BadValue { expected: LEVELS }),
        };
        match name {
            "unions" => match value {
                "all" => Ok(Override::Unions(Unions::All)),
                "any" => Ok(Override::Unions(Unions::Any)),
                _ => Err(OverrideError::BadValue {
                    expected: "`all` or `any`",
                }),
            },
            "undecided" => level().map(Override::Undecided),
            "irrefutable" => level().map(Override::Irrefutable),
            "unmatchable" => level().map(Override::Unmatchable),
            _ => Err(OverrideError::UnknownName),
        }
    }

    /// The setting's name
    pub(crate) fn name(self) -> &'static str {
        match self {
            Override::Unions(_) => "unions",
            Override::Undecided(_) => "undecided",
            Override::Irrefutable(_) => "irrefutable",
            Override::Unmatchable(_) => "unmatchable",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flags(settings: &Settings) -> [bool; 3] {
        [
            settings.sound_omissions(),
            settings.require_annotations(),
            settings.sound_bodies(),
        ]
    }

    #[test]
    fn presets() {
        let strict = Settings::preset(true);
        assert_eq!(flags(&strict), [true; 3]);
        assert_eq!(strict.unions(), Unions::All);
        assert_eq!(strict.undecided(), Level::Error);
        assert_eq!(strict.irrefutable(), Level::Error);
        assert_eq!(strict.unmatchable(), Level::Warning);
        let gradual = Settings::preset(false);
        assert_eq!(flags(&gradual), [false; 3]);
        assert_eq!(gradual.unions(), Unions::Any);
        assert_eq!(gradual.undecided(), Level::Quiet);
        assert_eq!(gradual.irrefutable(), Level::Quiet);
        assert_eq!(gradual.unmatchable(), Level::Lint);
        assert_eq!(STRICT, Settings::strict());
        assert_eq!(GRADUAL, Settings::gradual());
    }

    #[test]
    fn from_signature() {
        for sound in [false, true] {
            let settings = Settings::from_signature(sound);
            assert_eq!(flags(&settings), [sound, false, false]);
        }
    }

    #[test]
    fn overrides_parse() {
        assert_eq!(
            Override::parse("unions", "all"),
            Ok(Override::Unions(Unions::All))
        );
        assert_eq!(
            Override::parse("unions", "any"),
            Ok(Override::Unions(Unions::Any))
        );
        let levels = [
            ("quiet", Level::Quiet),
            ("lint", Level::Lint),
            ("warning", Level::Warning),
            ("error", Level::Error),
        ];
        for (value, level) in levels {
            assert_eq!(
                Override::parse("undecided", value),
                Ok(Override::Undecided(level))
            );
            assert_eq!(
                Override::parse("irrefutable", value),
                Ok(Override::Irrefutable(level))
            );
            assert_eq!(
                Override::parse("unmatchable", value),
                Ok(Override::Unmatchable(level))
            );
        }
        for setting in ["unions", "undecided", "irrefutable", "unmatchable"] {
            let value = if setting == "unions" { "all" } else { "lint" };
            assert_eq!(Override::parse(setting, value).unwrap().name(), setting);
        }
    }

    #[test]
    fn overrides_reject() {
        assert_eq!(
            Override::parse("sound_bodies", "all"),
            Err(OverrideError::UnknownName)
        );
        assert!(matches!(
            Override::parse("unions", "lint"),
            Err(OverrideError::BadValue { .. })
        ));
        assert!(matches!(
            Override::parse("undecided", "any"),
            Err(OverrideError::BadValue { .. })
        ));
    }

    #[test]
    fn overrides_apply() {
        let mut settings = Settings::strict();
        settings.apply(Override::Unions(Unions::Any));
        settings.apply(Override::Undecided(Level::Quiet));
        assert_eq!(settings.unions(), Unions::Any);
        assert_eq!(settings.undecided(), Level::Quiet);
        assert_eq!(settings.irrefutable(), Level::Error);
        assert_eq!(flags(&settings), [true; 3]);
    }
}
