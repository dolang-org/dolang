use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::filetype::module::FileType;

pub(crate) struct Types<'v> {
    pub(crate) file_type: Type<'v, FileType>,
}

pub(crate) struct Syms<'v> {
    pub(crate) app: Sym<'v, 'v>,
    pub(crate) archive: Sym<'v, 'v>,
    pub(crate) audio: Sym<'v, 'v>,
    pub(crate) book: Sym<'v, 'v>,
    pub(crate) doc: Sym<'v, 'v>,
    pub(crate) font: Sym<'v, 'v>,
    pub(crate) image: Sym<'v, 'v>,
    pub(crate) text: Sym<'v, 'v>,
    pub(crate) video: Sym<'v, 'v>,
    pub(crate) custom: Sym<'v, 'v>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
    pub(crate) syms: Syms<'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            types: Types {
                file_type: builder.register_type(),
            },
            syms: Syms {
                app: builder.sym("APP"),
                archive: builder.sym("ARCHIVE"),
                audio: builder.sym("AUDIO"),
                book: builder.sym("BOOK"),
                doc: builder.sym("DOC"),
                font: builder.sym("FONT"),
                image: builder.sym("IMAGE"),
                text: builder.sym("TEXT"),
                video: builder.sym("VIDEO"),
                custom: builder.sym("CUSTOM"),
            },
        }
    }
}
