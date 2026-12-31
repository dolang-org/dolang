use std::hash::Hasher;

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
    vm::Register,
    with_instance,
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    crypto::{global::Tag, module::as_secret_bytes},
    crypto_backend::hkdf as backend,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum HkdfHash {
    Sha256,
    Sha384,
    Sha512,
}

impl HkdfHash {
    pub(crate) const fn output_len(self) -> usize {
        match self {
            Self::Sha256 => 32,
            Self::Sha384 => 48,
            Self::Sha512 => 64,
        }
    }

    pub(crate) const fn max_output_len(self) -> usize {
        255 * self.output_len()
    }
}

pub(crate) struct HkdfSpec {
    name: &'static str,
    hash: HkdfHash,
}

pub(crate) struct HkdfPrk {
    prk: Vec<u8>,
}

impl Drop for HkdfPrk {
    fn drop(&mut self) {
        self.prk.zeroize();
    }
}

fn validate_len<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    len: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, usize> {
    let Some(len) = len else {
        return Ok(hash.output_len());
    };
    let n = match len.view(strand.vm()) {
        View::Int(n) => n,
        _ => return Err(Error::type_error(strand, "len: expected Int")),
    };
    let max = hash.max_output_len();
    let Ok(n) = usize::try_from(n) else {
        return Err(Error::value(
            strand,
            format!("len must be between 1 and {max}"),
        ));
    };
    if n == 0 || n > max {
        return Err(Error::value(
            strand,
            format!("len must be between 1 and {max}"),
        ));
    }
    Ok(n)
}

fn optional_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    match value {
        Some(v) => as_secret_bytes(strand, v),
        None => Ok(Zeroizing::new(Vec::new())),
    }
}

fn check_prk_len<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    len: usize,
) -> Result<'v, 's, ()> {
    let expected = hash.output_len();
    if len != expected {
        return Err(Error::data(
            strand,
            format!("HKDF PRK must be exactly {expected} bytes"),
        ));
    }
    Ok(())
}

impl<'v> Object<'v> for HkdfPrk {
    const NAME: &'v str = "Sha256";
    const MODULE: &'v str = "crypto.hkdf";
    type Annex = ();
    type Type = ();
    type TypeAnnex = HkdfSpec;

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => prk);
        let bytes = match prk.view(strand.vm()) {
            View::Bin(b) => Zeroizing::new(b.to_vec()),
            _ => return Err(Error::type_error(strand, "expected Bin")),
        };
        let hash = this.annex(strand).hash;
        check_prk_len(strand, hash, bytes.len())?;
        let mut owned = Vec::new();
        owned.extend_from_slice(&bytes);
        this.create(strand, Self { prk: owned }, out);
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let name = this.ty(strand.vm()).annex(strand).name;
        fmt!(strand, w, "<crypto.hkdf.{name}>")
    }

    fn debug<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::display(this, strand, w)
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let ty = this.ty(strand.vm());
        if let Some(other) = ty.cast(other) {
            let a = this.borrow(strand)?;
            Ok(with_instance!(strand, other, |other| {
                let b = other.borrow(strand)?;
                bool::from(a.prk.ct_eq(&b.prk))
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        _this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        _hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        // Do not expose raw PRK bytes to a non-cryptographic hasher.
        Err(Error::unsupported(strand, "hashing HKDF PRK"))
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let name = builder.type_annex().name;
        builder
            .name(name)
            .type_method("extract", async move |ty, strand, args, out| {
                let global = strand.state::<Tag>();
                let salt_sym = global.syms.salt;
                unpack!(strand, args => ikm, ?salt_sym: salt);
                let hash = ty.annex(strand).hash;
                let ikm_bytes = as_secret_bytes(strand, &ikm)?;
                let salt_bytes = optional_bytes(strand, salt.as_ref())?;
                let prk = backend::extract(strand, hash, &ikm_bytes, &salt_bytes).await?;
                ty.create(strand, Self { prk }, out);
                Ok(())
            })
            .method("expand", async move |this, strand, args, out| {
                let global = strand.state::<Tag>();
                let info_sym = global.syms.info;
                let len_sym = global.syms.len;
                unpack!(strand, args => ?info_sym: info, ?len_sym: len);
                let hash = this.ty(strand.vm()).annex(strand).hash;
                let info_bytes = optional_bytes(strand, info.as_ref())?;
                let out_len = validate_len(strand, hash, len.as_ref())?;
                let prk = Zeroizing::new(this.borrow(strand)?.prk.clone());
                let mut okm = backend::expand(strand, hash, &prk, &info_bytes, out_len).await?;
                strand.store(out, okm.as_slice());
                okm.zeroize();
                Ok(())
            })
            .method("to_bin", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let state = this.borrow(strand)?;
                strand.store(out, state.prk.as_slice());
                Ok(())
            })
    }
}

pub(crate) async fn one_shot_hkdf<'v, 's>(
    strand: &mut Strand<'v, 's>,
    hash: HkdfHash,
    ikm: Slot<'v, '_>,
    salt: Option<Slot<'v, '_>>,
    info: Option<Slot<'v, '_>>,
    len: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let ikm_bytes = as_secret_bytes(strand, &ikm)?;
    let salt_bytes = optional_bytes(strand, salt.as_ref())?;
    let info_bytes = optional_bytes(strand, info.as_ref())?;
    let out_len = validate_len(strand, hash, len.as_ref())?;
    let mut okm =
        backend::derive(strand, hash, &ikm_bytes, &salt_bytes, &info_bytes, out_len).await?;
    strand.store(out, okm.as_slice());
    okm.zeroize();
    Ok(())
}

pub(crate) fn build_type<'v>(
    builder: &mut Register<'v>,
    name: &'static str,
    hash: HkdfHash,
) -> Type<'v, HkdfPrk> {
    builder
        .build_type::<HkdfPrk>((), HkdfSpec { name, hash })
        .build()
}
