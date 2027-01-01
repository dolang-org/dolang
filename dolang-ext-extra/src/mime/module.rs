use dolang::runtime::{
    AllocExt, Error, Instance, Object, Result, Slot, State, Strand, Value, object::ArrayLike,
    unpack, value::Nil, vm::Register, with_instance, with_slots,
};

use crate::mime::global::Global;

/// Internal owner object for [`Extensions`] lazy array views.
pub(crate) struct ExtList;

impl<'v> Object<'v> for ExtList {
    const NAME: &'v str = "ExtList";
    const MODULE: &'v str = "mime";
    type Annex = &'static [&'static str];
    type Type = ();
    type TypeAnnex = ();
}

/// Lazy immutable sequence view over a static slice of file extensions.
struct Extensions;

impl<'v> ArrayLike<'v> for Extensions {
    type Object = ExtList;
    const MODULE: &'v str = "mime";
    const NAME: &'v str = "Extensions";

    fn len(&self, this: Instance<'v, '_, ExtList>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, ExtList>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this.annex()[index]);
        Ok(())
    }
}

fn guess_from_path<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Option<mime_guess::MimeGuess>> {
    if let Some(path) = dolang_ext_shell::as_unix_path(strand, value)
        .or_else(|| dolang_ext_shell::as_windows_path(strand, value))
    {
        Ok(path.extension().map(mime_guess::from_ext))
    } else if let Some(s) = value.as_str(strand) {
        Ok(Some(strand.access(|x| mime_guess::from_path(s.as_str(x)))))
    } else {
        Err(Error::type_error(strand, "expected `Str` or `Path`"))
    }
}

fn guess_from_ext<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, mime_guess::MimeGuess> {
    let Some(s) = value.as_str(strand) else {
        return Err(Error::type_error(strand, "expected `Str`"));
    };
    Ok(strand.access(|x| {
        let ext = s.as_str(x);
        mime_guess::from_ext(ext.strip_prefix('.').unwrap_or(ext))
    }))
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("mime")
        .function("from_path", async move |strand, args, mut out| {
            unpack!(strand, args => path);
            let guess = guess_from_path(strand, &path)?;
            if let Some(mime) = guess.and_then(|g| g.first_raw()) {
                strand.store(&mut out, mime);
            } else {
                strand.store(&mut out, Nil);
            }
            Ok(())
        })
        .function("from_ext", async move |strand, args, mut out| {
            unpack!(strand, args => ext);
            let guess = guess_from_ext(strand, &ext)?;
            if let Some(mime) = guess.first_raw() {
                strand.store(&mut out, mime);
            } else {
                strand.store(&mut out, Nil);
            }
            Ok(())
        })
        .function("all_from_path", async move |strand, args, mut out| {
            unpack!(strand, args => path);
            let guess = guess_from_path(strand, &path)?;
            match guess {
                Some(guess) => strand.tuple(guess.iter_raw(), &mut out),
                None => strand.tuple(std::iter::empty::<&str>(), &mut out),
            }
            Ok(())
        })
        .function("all_from_ext", async move |strand, args, mut out| {
            unpack!(strand, args => ext);
            let guess = guess_from_ext(strand, &ext)?;
            strand.tuple(guess.iter_raw(), &mut out);
            Ok(())
        })
        .function("exts_for", async move |strand, args, mut out| {
            unpack!(strand, args => mime_type);
            let Some(s) = mime_type.as_str(strand) else {
                return Err(Error::type_error(strand, "expected `Str`"));
            };
            let exts: &'static [&'static str] = strand
                .access(|x| mime_guess::get_mime_extensions_str(s.as_str(x)))
                .unwrap_or(&[]);
            with_slots!(strand, |mut owner| {
                global
                    .types
                    .ext_list
                    .create_with_annex(strand, ExtList, exts, &mut owner);
                let cast = global
                    .types
                    .ext_list
                    .cast(&owner)
                    .expect("just created ExtList");
                with_instance!(strand, cast, |inst| {
                    strand.array_view(inst, Extensions, &mut out);
                });
            });
            Ok(())
        })
        .commit();
}
