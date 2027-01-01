use dolang::runtime::{
    Sym, Type,
    vm::{Register, StateTag},
};

use crate::csv::{
    error::DecodeError,
    module::{Reader, Writer},
    schema::{NullableFn, Schema, SchemaReader, SchemaWriter},
};

pub(crate) struct Types<'v> {
    pub(crate) decode_error: Type<'v, DecodeError>,
    pub(crate) reader: Type<'v, Reader>,
    pub(crate) writer: Type<'v, Writer>,
    pub(crate) schema: Type<'v, Schema>,
    pub(crate) schema_reader: Type<'v, SchemaReader>,
    pub(crate) schema_writer: Type<'v, SchemaWriter>,
    pub(crate) nullable_fn: Type<'v, NullableFn>,
}

pub(crate) struct Syms<'v> {
    // Keyword options
    pub(crate) dialect: Sym<'v, 'v>,
    pub(crate) delimiter: Sym<'v, 'v>,
    pub(crate) quote: Sym<'v, 'v>,
    pub(crate) escape: Sym<'v, 'v>,
    pub(crate) comment: Sym<'v, 'v>,
    pub(crate) headers: Sym<'v, 'v>,
    pub(crate) flexible: Sym<'v, 'v>,
    pub(crate) trim: Sym<'v, 'v>,
    pub(crate) quote_style: Sym<'v, 'v>,
    pub(crate) terminator: Sym<'v, 'v>,

    // Schema column spec keys
    pub(crate) parse: Sym<'v, 'v>,
    pub(crate) format: Sym<'v, 'v>,
    pub(crate) header: Sym<'v, 'v>,

    // Dialect variants
    pub(crate) csv: Sym<'v, 'v>,
    pub(crate) tsv: Sym<'v, 'v>,

    // Trim variants
    pub(crate) none: Sym<'v, 'v>,
    pub(crate) trim_headers: Sym<'v, 'v>,
    pub(crate) fields: Sym<'v, 'v>,
    pub(crate) all: Sym<'v, 'v>,

    // QuoteStyle variants
    pub(crate) necessary: Sym<'v, 'v>,
    pub(crate) always: Sym<'v, 'v>,
    pub(crate) never: Sym<'v, 'v>,
    pub(crate) non_numeric: Sym<'v, 'v>,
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
        let syms = Syms {
            dialect: builder.sym("dialect"),
            delimiter: builder.sym("delimiter"),
            quote: builder.sym("quote"),
            escape: builder.sym("escape"),
            comment: builder.sym("comment"),
            headers: builder.sym("headers"),
            flexible: builder.sym("flexible"),
            trim: builder.sym("trim"),
            quote_style: builder.sym("quote_style"),
            terminator: builder.sym("terminator"),
            parse: builder.sym("parse"),
            format: builder.sym("format"),
            header: builder.sym("header"),
            csv: builder.sym("CSV"),
            tsv: builder.sym("TSV"),
            none: builder.sym("NONE"),
            trim_headers: builder.sym("HEADERS"),
            fields: builder.sym("FIELDS"),
            all: builder.sym("ALL"),
            necessary: builder.sym("NECESSARY"),
            always: builder.sym("ALWAYS"),
            never: builder.sym("NEVER"),
            non_numeric: builder.sym("NON_NUMERIC"),
        };
        let types = Types {
            decode_error: builder.register_type(),
            reader: builder.register_type(),
            writer: builder.register_type(),
            schema: builder.register_type(),
            schema_reader: builder.register_type(),
            schema_writer: builder.register_type(),
            nullable_fn: builder.register_type(),
        };
        Self { types, syms }
    }
}
