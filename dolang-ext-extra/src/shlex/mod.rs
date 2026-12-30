//! Shell quoting and string splitting utilities.
//!
//! This module provides functions for quoting strings for shell safety,
//! joining arguments with proper quoting, splitting shell command lines, and
//! expanding braces.

mod brace;
mod extension;

pub use extension::ShlexExt;

use dolang::runtime::{AllocExt, with_instance};
use std::mem;

use dolang::{
    compile::Config,
    runtime::{
        Error, Instance, Object, Result, Slot, Strand,
        error::ResultExt,
        object::{Mut, TypeBuilder},
        unpack,
        value::{PinStr, TypeObject},
        vm::Register,
    },
};
use shlex::Shlex;

// Transmuted to `'static` lifetime, with the string kept alive and in place by the pin,
// which drops after `shlex`
pub(crate) struct Iter<'v> {
    shlex: Shlex<'static>,
    _pin: PinStr<'v>,
}

impl<'v> Object<'v> for Iter<'v> {
    const NAME: &'v str = "Iter";
    const MODULE: &'v str = "shlex";
    // Slot 0: string being iterated
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iter)
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let mut borrow = this.borrow_mut(strand)?;

        // Get the next token
        match borrow.shlex.next() {
            Some(token) => {
                strand.store(out, token.as_str());
                Ok(true)
            }
            None => {
                // Check if there was an error
                if borrow.shlex.had_error {
                    return Err(Error::data(strand, "parse error"));
                }
                Ok(false)
            }
        }
    }
}

/// The words of a brace expansion.
pub(crate) struct Expansion {
    words: brace::Words,
}

impl<'v> Object<'v> for Expansion {
    const NAME: &'v str = "Expansion";
    const MODULE: &'v str = "shlex";
    const SLOTS: usize = 0;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iter)
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }

    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let word = this.borrow_mut(strand)?.words.next();
        match word {
            Some(word) => {
                strand.store(out, word.as_str());
                Ok(true)
            }
            None => Ok(false),
        }
    }
}

pub(crate) fn configure_compiler<'a>(_config: &mut Config<'a>) {
    // Not added to prelude
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>) {
    let iter = builder.register_type::<Iter>();
    let expansion = builder.register_type::<Expansion>();

    builder
        .module("shlex")
        .function("quote", async move |strand, args, out| {
            unpack!(strand, args => arg);
            let s = arg.to_verbatim(strand)?;
            let quoted = shlex::try_quote(&s).into_do_value(strand)?;
            strand.store(out, quoted.as_ref());
            Ok(())
        })
        .function("split", async move |strand, args, mut out| {
            unpack!(strand, args => arg);

            // Input must be a string
            let s = arg
                .as_str(strand)
                .ok_or_else(|| Error::type_error(strand, "expected `Str`"))?;

            // SAFETY: the pin keeps the string alive and in place as long as this iterator
            // object exists.
            let pin = s.pin();
            let shlex = Shlex::new(unsafe { mem::transmute::<&str, &'static str>(&*pin) });
            iter.create(strand, Iter { shlex, _pin: pin }, &mut out);
            with_instance!(strand, iter.cast(&out).unwrap(), |inst| {
                strand.store(Mut::slot_mut::<0>(&mut inst.borrow_mut_unwrap()), arg);
            });
            Ok(())
        })
        .function("expand", async move |strand, args, out| {
            unpack!(strand, args => arg);
            let s = arg
                .as_str(strand)
                .ok_or_else(|| Error::type_error(strand, "expected `Str`"))?;
            let words = brace::expand(&s.pin());
            expansion.create(strand, Expansion { words }, out);
            Ok(())
        })
        .function_with_slots(
            "join",
            async move |strand, args, out, [mut iter, mut item]| {
                unpack!(strand, args => iterable);

                // Collect all items from iterable
                let mut items = Vec::new();
                iterable.iter(strand, &mut iter).await?;
                while iter.next(strand, &mut item).await? {
                    let s = item.to_verbatim(strand)?;
                    items.push(s);
                }

                // Join with quoting
                let joined =
                    shlex::try_join(items.iter().map(|s| s.as_str())).into_do_value(strand)?;
                strand.store(out, joined.as_str());
                Ok(())
            },
        )
        .commit();
}
