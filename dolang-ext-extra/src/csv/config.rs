use dolang::runtime::{
    Slot, Strand, Value,
    error::{Error, Result},
};

use crate::csv::global::Global;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Dialect {
    Csv,
    Tsv,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Trim {
    None,
    Headers,
    Fields,
    All,
}

impl Trim {
    pub(crate) fn trim_headers(self) -> bool {
        matches!(self, Self::Headers | Self::All)
    }

    pub(crate) fn trim_fields(self) -> bool {
        matches!(self, Self::Fields | Self::All)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum QuoteStyle {
    Necessary,
    Always,
    Never,
    NonNumeric,
}

impl QuoteStyle {
    pub(crate) fn to_core(self) -> csv_core::QuoteStyle {
        match self {
            Self::Necessary => csv_core::QuoteStyle::Necessary,
            Self::Always => csv_core::QuoteStyle::Always,
            Self::Never => csv_core::QuoteStyle::Never,
            Self::NonNumeric => csv_core::QuoteStyle::NonNumeric,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LineTerminator {
    Lf,
    Crlf,
}

impl LineTerminator {
    pub(crate) fn to_core(self) -> csv_core::Terminator {
        match self {
            Self::Lf => csv_core::Terminator::Any(b'\n'),
            Self::Crlf => csv_core::Terminator::CRLF,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ReadConfig {
    pub(crate) delimiter: u8,
    pub(crate) quote: Option<u8>,
    pub(crate) escape: Option<u8>,
    pub(crate) comment: Option<u8>,
    pub(crate) headers: bool,
    pub(crate) flexible: bool,
    pub(crate) trim: Trim,
}

impl ReadConfig {
    pub(crate) fn build_reader(&self) -> csv_core::Reader {
        let mut builder = csv_core::ReaderBuilder::new();
        builder
            .delimiter(self.delimiter)
            .terminator(csv_core::Terminator::CRLF)
            .escape(self.escape)
            .double_quote(self.escape.is_none())
            .comment(self.comment);
        match self.quote {
            Some(q) => {
                builder.quoting(true).quote(q);
            }
            None => {
                builder.quoting(false);
            }
        }
        builder.build()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct WriteConfig {
    pub(crate) delimiter: u8,
    pub(crate) quote: Option<u8>,
    pub(crate) escape: Option<u8>,
    pub(crate) quote_style: QuoteStyle,
    pub(crate) terminator: LineTerminator,
}

impl WriteConfig {
    pub(crate) fn build_writer(&self) -> csv_core::Writer {
        let mut builder = csv_core::WriterBuilder::new();
        builder
            .delimiter(self.delimiter)
            .terminator(self.terminator.to_core());
        match self.quote {
            Some(q) => {
                builder.quote(q).quote_style(self.quote_style.to_core());
                if let Some(esc) = self.escape {
                    builder.escape(esc).double_quote(false);
                } else {
                    builder.double_quote(true);
                }
            }
            None => {
                builder.quote_style(csv_core::QuoteStyle::Never);
                if let Some(esc) = self.escape {
                    builder.escape(esc).double_quote(false);
                }
            }
        }
        builder.build()
    }
}

fn parse_ascii_byte<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    name: &str,
) -> Result<'v, 's, u8> {
    let Some(s) = value.as_str(strand.vm()) else {
        return Err(Error::type_error(strand, format!("{name}: expected `Str`")));
    };
    let bytes = strand.access(|access| s.as_str(access).as_bytes().to_vec());
    if bytes.len() != 1 || !bytes[0].is_ascii() {
        return Err(Error::value(
            strand,
            format!("{name}: expected a single ASCII character"),
        ));
    }
    Ok(bytes[0])
}

fn parse_bool<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    name: &str,
) -> Result<'v, 's, bool> {
    value
        .as_bool(strand)
        .ok_or_else(|| Error::type_error(strand, format!("{name}: expected `Bool`")))
}

fn parse_dialect<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Dialect> {
    let Some(value) = value else {
        return Ok(Dialect::Csv);
    };
    let Some(sym) = value.as_sym(strand.vm()) else {
        return Err(Error::type_error(
            strand,
            "dialect: expected `:CSV:` or `:TSV:`",
        ));
    };
    if sym == global.syms.csv {
        Ok(Dialect::Csv)
    } else if sym == global.syms.tsv {
        Ok(Dialect::Tsv)
    } else {
        Err(Error::value(strand, "dialect: expected `:CSV:` or `:TSV:`"))
    }
}

fn parse_trim<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, Trim> {
    let Some(value) = value else {
        return Ok(Trim::None);
    };
    let Some(sym) = value.as_sym(strand.vm()) else {
        return Err(Error::type_error(
            strand,
            "trim: expected `:NONE:`, `:HEADERS:`, `:FIELDS:`, or `:ALL:`",
        ));
    };
    if sym == global.syms.none {
        Ok(Trim::None)
    } else if sym == global.syms.trim_headers {
        Ok(Trim::Headers)
    } else if sym == global.syms.fields {
        Ok(Trim::Fields)
    } else if sym == global.syms.all {
        Ok(Trim::All)
    } else {
        Err(Error::value(
            strand,
            "trim: expected `:NONE:`, `:HEADERS:`, `:FIELDS:`, or `:ALL:`",
        ))
    }
}

fn parse_quote_style<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    value: Option<Slot<'v, '_>>,
    default: QuoteStyle,
) -> Result<'v, 's, QuoteStyle> {
    let Some(value) = value else {
        return Ok(default);
    };
    let Some(sym) = value.as_sym(strand.vm()) else {
        return Err(Error::type_error(
            strand,
            "quote_style: expected `:NECESSARY:`, `:ALWAYS:`, `:NEVER:`, or `:NON_NUMERIC:`",
        ));
    };
    if sym == global.syms.necessary {
        Ok(QuoteStyle::Necessary)
    } else if sym == global.syms.always {
        Ok(QuoteStyle::Always)
    } else if sym == global.syms.never {
        Ok(QuoteStyle::Never)
    } else if sym == global.syms.non_numeric {
        Ok(QuoteStyle::NonNumeric)
    } else {
        Err(Error::value(
            strand,
            "quote_style: expected `:NECESSARY:`, `:ALWAYS:`, `:NEVER:`, or `:NON_NUMERIC:`",
        ))
    }
}

fn parse_terminator<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<Slot<'v, '_>>,
) -> Result<'v, 's, LineTerminator> {
    let Some(value) = value else {
        return Ok(LineTerminator::Lf);
    };
    let Some(s) = value.as_str(strand.vm()) else {
        return Err(Error::type_error(strand, "terminator: expected `Str`"));
    };
    let bytes = strand.access(|access| s.as_str(access).as_bytes().to_vec());
    match bytes.as_slice() {
        b"\n" => Ok(LineTerminator::Lf),
        b"\r\n" => Ok(LineTerminator::Crlf),
        _ => Err(Error::value(
            strand,
            "terminator: expected `\"\\n\"` or `\"\\r\\n\"`",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_read_config<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    dialect: Option<Slot<'v, '_>>,
    delimiter: Option<Slot<'v, '_>>,
    quote: Option<Slot<'v, '_>>,
    escape: Option<Slot<'v, '_>>,
    comment: Option<Slot<'v, '_>>,
    headers: Option<Slot<'v, '_>>,
    flexible: Option<Slot<'v, '_>>,
    trim: Option<Slot<'v, '_>>,
    default_headers: bool,
) -> Result<'v, 's, ReadConfig> {
    let dialect = parse_dialect(strand, global, dialect)?;
    let delimiter = match delimiter {
        Some(v) => parse_ascii_byte(strand, &v, "delimiter")?,
        None => match dialect {
            Dialect::Csv => b',',
            Dialect::Tsv => b'\t',
        },
    };
    let quote = match quote {
        Some(v) if v.is_nil() => None,
        Some(v) => Some(parse_ascii_byte(strand, &v, "quote")?),
        None => match dialect {
            Dialect::Csv => Some(b'"'),
            Dialect::Tsv => None,
        },
    };
    let escape = match escape {
        Some(v) if v.is_nil() => None,
        Some(v) => Some(parse_ascii_byte(strand, &v, "escape")?),
        None => None,
    };
    let comment = match comment {
        Some(v) if v.is_nil() => None,
        Some(v) => Some(parse_ascii_byte(strand, &v, "comment")?),
        None => None,
    };
    let headers = match headers {
        Some(v) => parse_bool(strand, &v, "headers")?,
        None => default_headers,
    };
    let flexible = match flexible {
        Some(v) => parse_bool(strand, &v, "flexible")?,
        None => false,
    };
    let trim = parse_trim(strand, global, trim)?;
    Ok(ReadConfig {
        delimiter,
        quote,
        escape,
        comment,
        headers,
        flexible,
        trim,
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_write_config<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: &Global<'v>,
    dialect: Option<Slot<'v, '_>>,
    delimiter: Option<Slot<'v, '_>>,
    quote: Option<Slot<'v, '_>>,
    escape: Option<Slot<'v, '_>>,
    quote_style: Option<Slot<'v, '_>>,
    terminator: Option<Slot<'v, '_>>,
) -> Result<'v, 's, WriteConfig> {
    let dialect = parse_dialect(strand, global, dialect)?;
    let delimiter = match delimiter {
        Some(v) => parse_ascii_byte(strand, &v, "delimiter")?,
        None => match dialect {
            Dialect::Csv => b',',
            Dialect::Tsv => b'\t',
        },
    };
    let quote = match quote {
        Some(v) if v.is_nil() => None,
        Some(v) => Some(parse_ascii_byte(strand, &v, "quote")?),
        None => match dialect {
            Dialect::Csv => Some(b'"'),
            Dialect::Tsv => None,
        },
    };
    let escape = match escape {
        Some(v) if v.is_nil() => None,
        Some(v) => Some(parse_ascii_byte(strand, &v, "escape")?),
        None => None,
    };
    let default_style = if quote.is_some() {
        QuoteStyle::Necessary
    } else {
        QuoteStyle::Never
    };
    let quote_style = parse_quote_style(strand, global, quote_style, default_style)?;
    let terminator = parse_terminator(strand, terminator)?;
    Ok(WriteConfig {
        delimiter,
        quote,
        escape,
        quote_style,
        terminator,
    })
}
