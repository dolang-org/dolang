use std::hash::{Hash, Hasher};

use dolang::runtime::{
    AllocExt, Error, Instance, Object, Result, State, Strand, Sym, Value,
    error::ErrorKind,
    io::{self, IoCaps, IoResultExt as _},
    object::{TypeBuilder, fmt},
    unpack,
    value::{Nil, fmt::Format},
    vm::Register,
    with_instance,
};
use futures::io::{AsyncRead, AsyncReadExt as _};

use crate::filetype::global::Global;

/// Maximum number of leading bytes read from a file or stream for detection.
///
/// Matches `infer`'s own default header buffer size, covering formats whose
/// magic bytes sit past the first few bytes (such as TAR at offset 257 and
/// ZIP-based Office documents).
const HEADER_SIZE: usize = 8192;

pub(crate) struct FileType;

pub(crate) struct FileTypeAnnex<'v> {
    inner: infer::Type,
    global: State<'v, Global<'v>>,
}

fn matcher_type_sym<'v>(kind: infer::MatcherType, global: State<'v, Global<'v>>) -> Sym<'v, 'v> {
    let syms = &global.syms;
    match kind {
        infer::MatcherType::App => syms.app,
        infer::MatcherType::Archive => syms.archive,
        infer::MatcherType::Audio => syms.audio,
        infer::MatcherType::Book => syms.book,
        infer::MatcherType::Doc => syms.doc,
        infer::MatcherType::Font => syms.font,
        infer::MatcherType::Image => syms.image,
        infer::MatcherType::Text => syms.text,
        infer::MatcherType::Video => syms.video,
        infer::MatcherType::Custom => syms.custom,
    }
}

impl<'v> Object<'v> for FileType {
    const NAME: &'v str = "Type";
    const MODULE: &'v str = "filetype";
    type Annex = FileTypeAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(
            strand,
            w,
            "<filetype.Type {:?}>",
            this.annex().inner.mime_type()
        )
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        fmt!(strand, w, "{}", this.annex().inner.mime_type())
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.file_type.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().inner == other.annex().inner
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        let inner = this.annex().inner;
        inner.mime_type().hash(hasher);
        inner.extension().hash(hasher);
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("mime", |this, strand, out| {
                strand.store(out, this.annex().inner.mime_type());
                Ok(())
            })
            .get("ext", |this, strand, out| {
                strand.store(out, this.annex().inner.extension());
                Ok(())
            })
            .get("kind", |this, strand, out| {
                let annex = this.annex();
                let sym = matcher_type_sym(annex.inner.matcher_type(), annex.global);
                strand.store(out, sym);
                Ok(())
            })
    }
}

/// Reads up to [`HEADER_SIZE`] bytes from `reader`, stopping early only at EOF.
async fn read_prefix<'v, 's>(
    strand: &mut Strand<'v, 's>,
    reader: &mut (impl AsyncRead + Unpin),
) -> Result<'v, 's, Vec<u8>> {
    let mut buf = vec![0u8; HEADER_SIZE];
    let mut filled = 0;
    while filled < buf.len() {
        let n = reader.read(&mut buf[filled..]).await.into_do_io(strand)?;
        if n == 0 {
            break;
        }
        filled += n;
    }
    buf.truncate(filled);
    Ok(buf)
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("filetype")
        .value("Type", global.types.file_type)
        .function("detect", async move |strand, args, out| {
            unpack!(strand, args => source);
            let detected = if let Some(bin) = source.as_bin(strand) {
                let bytes = bin.pin();
                infer::get(&bytes)
            } else if let Some(path) = dolang_ext_shell::as_path(strand, &source) {
                let mut file = dolang_ext_shell::open(strand, path.as_ref(), "r")
                    .await
                    .into_do_io(strand)?;
                let buf = read_prefix(strand, &mut file).await?;
                infer::get(&buf)
            } else {
                let handle = io::get(strand, &source, |strand, caps| {
                    if !caps.contains(IoCaps::READ) {
                        return Err(Error::value(strand, "source must be readable"));
                    }
                    Ok(())
                })
                .map_err(|err| {
                    if err.kind() == ErrorKind::Unsupported {
                        Error::type_error(
                            strand,
                            "expected `Str`, `Path`, `Bin`, or a readable `Io`",
                        )
                    } else {
                        err
                    }
                })?;
                let mut reader = handle.into_read().expect("source is readable");
                let buf = read_prefix(strand, &mut reader).await?;
                infer::get(&buf)
            };

            if let Some(inner) = detected {
                global.types.file_type.create_with_annex(
                    strand,
                    FileType,
                    FileTypeAnnex { inner, global },
                    out,
                );
            } else {
                strand.store(out, Nil);
            }
            Ok(())
        })
        .commit();
}
