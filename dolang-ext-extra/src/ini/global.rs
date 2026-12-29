use dolang::runtime::{
    Error, Result, Strand, Sym, Type, Value,
    vm::{Register, StateTag},
};

use crate::ini::{
    comment::Comment,
    dialect::Dialect,
    document::Document,
    entry::Entry,
    module::{EmitError, ParseError},
    section::Section,
};

pub(crate) struct Global<'v> {
    pub(crate) comment_type: Type<'v, Comment>,
    pub(crate) entry_type: Type<'v, Entry>,
    pub(crate) section_type: Type<'v, Section>,
    pub(crate) document_type: Type<'v, Document>,
    pub(crate) parse_error_type: Type<'v, ParseError>,
    pub(crate) emit_error_type: Type<'v, EmitError>,
    pub(crate) syms: Syms<'v>,
}

pub(crate) struct Syms<'v> {
    pub(crate) windows: Sym<'v, 'v>,
    pub(crate) git: Sym<'v, 'v>,
    pub(crate) configparser: Sym<'v, 'v>,
    pub(crate) systemd: Sym<'v, 'v>,
    pub(crate) desktop: Sym<'v, 'v>,
    pub(crate) dialect: Sym<'v, 'v>,
    pub(crate) subsection: Sym<'v, 'v>,
    pub(crate) default: Sym<'v, 'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        Self {
            comment_type: builder.register_type::<Comment>(),
            entry_type: builder.register_type::<Entry>(),
            section_type: builder.register_type::<Section>(),
            document_type: builder.register_type::<Document>(),
            parse_error_type: builder.register_type::<ParseError>(),
            emit_error_type: builder.register_type::<EmitError>(),
            syms: Syms {
                windows: builder.sym("WINDOWS"),
                git: builder.sym("GIT"),
                configparser: builder.sym("CONFIGPARSER"),
                systemd: builder.sym("SYSTEMD"),
                desktop: builder.sym("DESKTOP"),
                dialect: builder.sym("dialect"),
                subsection: builder.sym("subsection"),
                default: builder.sym("default"),
            },
        }
    }

    pub(crate) fn dialect_sym(&self, dialect: Dialect) -> Sym<'v, 'v> {
        match dialect {
            Dialect::Windows => self.syms.windows,
            Dialect::Git => self.syms.git,
            Dialect::ConfigParser => self.syms.configparser,
            Dialect::Systemd => self.syms.systemd,
            Dialect::Desktop => self.syms.desktop,
        }
    }
}

pub(crate) fn parse_dialect<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Dialect> {
    let sym = value.as_sym(strand.vm()).ok_or_else(|| {
        Error::type_error(
            strand,
            "expected dialect Sym (e.g. :WINDOWS:, :GIT:, :CONFIGPARSER:, :SYSTEMD:, or :DESKTOP:)",
        )
    })?;
    let name = sym.as_str(strand.vm());
    Dialect::from_sym_name(name)
        .ok_or_else(|| Error::value(strand, format!("unsupported INI dialect :{name}:")))
}

pub(crate) fn required_str<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    what: &str,
) -> Result<'v, 's, String> {
    value
        .as_str(strand.vm())
        .map(|s| s.pin().to_string())
        .ok_or_else(|| Error::type_error(strand, format!("{what} must be a Str")))
}
