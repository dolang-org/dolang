use dolang::runtime::{
    AllocExt, Instance, Object, Strand,
    error::{Error, Result},
    object::{TypeBuilder, fmt},
    value::{Nil, TypeObject, fmt::Format},
};

use crate::csv::global::Tag;

/// `csv.DecodeError`: invalid CSV input or schema conversion failure.
pub(crate) struct DecodeError;

/// What went wrong while decoding CSV input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DecodeKind {
    /// Input bytes are not valid UTF-8.
    Utf8,
    /// A record has a different number of fields than expected.
    UnequalLengths,
    /// A required schema header is absent from the input.
    MissingHeader,
    /// Two input headers match the same schema column.
    DuplicateHeader,
    /// A schema column's `parse` function rejected a field.
    Parse,
}

/// Optional column identifier on a [`DecodeError`].
#[derive(Clone, Debug)]
pub(crate) enum ErrorColumn {
    None,
    Index(usize),
    Name(String),
}

pub(crate) struct DecodeAnnex {
    pub(crate) message: String,
    pub(crate) kind: DecodeKind,
    pub(crate) line: usize,
    pub(crate) record: usize,
    pub(crate) column: ErrorColumn,
}

pub(crate) fn decode_error<'v, 's>(
    strand: &mut Strand<'v, 's>,
    kind: DecodeKind,
    line: usize,
    record: usize,
    column: ErrorColumn,
    message: impl Into<String>,
) -> Error<'v, 's> {
    let global = strand.state::<Tag>();
    Error::object_with_annex(
        strand,
        global.types.decode_error,
        DecodeError,
        DecodeAnnex {
            message: message.into(),
            kind,
            line,
            record,
            column,
        },
    )
}

impl<'v> Object<'v> for DecodeError {
    const NAME: &'v str = "DecodeError";
    const MODULE: &'v str = "csv";
    type Annex = DecodeAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let utf8 = builder.sym("UTF8");
        let unequal_lengths = builder.sym("UNEQUAL_LENGTHS");
        let missing_header = builder.sym("MISSING_HEADER");
        let duplicate_header = builder.sym("DUPLICATE_HEADER");
        let parse = builder.sym("PARSE");
        builder
            .nominal_supertype(TypeObject::DataError)
            .get("kind", move |this, strand, out| {
                let kind = match this.annex().kind {
                    DecodeKind::Utf8 => utf8,
                    DecodeKind::UnequalLengths => unequal_lengths,
                    DecodeKind::MissingHeader => missing_header,
                    DecodeKind::DuplicateHeader => duplicate_header,
                    DecodeKind::Parse => parse,
                };
                strand.store(out, kind);
                Ok(())
            })
            .get("line", |this, strand, out| {
                strand.store(out, this.annex().line as i64);
                Ok(())
            })
            .get("record", |this, strand, out| {
                strand.store(out, this.annex().record as i64);
                Ok(())
            })
            .get("column", |this, strand, out| {
                match &this.annex().column {
                    ErrorColumn::None => strand.store(out, Nil),
                    ErrorColumn::Index(i) => strand.store(out, *i as i64),
                    ErrorColumn::Name(name) => strand.store(out, name.as_str()),
                }
                Ok(())
            })
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().message)
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "<csv.DecodeError ")?;
        Self::display(this, strand, w)?;
        fmt!(strand, w, ">")
    }
}
