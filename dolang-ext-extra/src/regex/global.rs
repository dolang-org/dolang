use dolang::runtime::{
    Type,
    vm::{Register, StateTag},
};

use crate::regex::module::{Captures, CapturesRest, Find, Match, PatternError, Regex, RegexSplit};

pub(crate) struct Types<'v> {
    pub(crate) regex: Type<'v, Regex>,
    pub(crate) pattern_error: Type<'v, PatternError>,
    pub(crate) captures: Type<'v, Captures<'v>>,
    pub(crate) captures_rest: Type<'v, CapturesRest>,
    pub(crate) find: Type<'v, Find<'v>>,
    pub(crate) match_: Type<'v, Match<'v>>,
    pub(crate) split: Type<'v, RegexSplit<'v>>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        let types = Types {
            regex: builder.register_type(),
            pattern_error: builder.register_type(),
            captures: builder.register_type(),
            captures_rest: builder.register_type(),
            find: builder.register_type(),
            match_: builder.register_type(),
            split: builder.register_type(),
        };

        Self { types }
    }
}
