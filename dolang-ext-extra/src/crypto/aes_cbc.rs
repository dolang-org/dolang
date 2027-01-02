use std::hash::Hasher;

use dolang::runtime::{
    AllocExt, Args, Error, Instance, Object, Result, Slot, Strand, Type, Value,
    object::{TypeBuilder, fmt},
    unpack,
    value::{View, fmt::Format},
    with_instance,
};
use subtle::ConstantTimeEq;
use zeroize::{Zeroize, Zeroizing};

use crate::{
    crypto::{
        global::{Global, Tag},
        module::as_secret_bytes,
    },
    crypto_backend::{aes_cbc as backend, random_bytes},
};

const IV_LEN: usize = 16;

pub(crate) struct AesCbcKey {
    key: Vec<u8>,
}

impl Drop for AesCbcKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

fn validate_key_len<'v, 's>(strand: &mut Strand<'v, 's>, len: usize) -> Result<'v, 's, ()> {
    if len != 16 && len != 32 {
        return Err(Error::data(
            strand,
            "AES-CBC key must be 16 bytes (AES-128) or 32 bytes (AES-256)",
        ));
    }
    Ok(())
}

fn parse_bits<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bits: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, usize> {
    let Some(bits) = bits else {
        return Ok(32);
    };
    let n = match bits.view(strand.vm()) {
        View::Int(n) => n,
        _ => return Err(Error::type_error(strand, "bits: expected Int")),
    };
    match n {
        128 => Ok(16),
        256 => Ok(32),
        _ => Err(Error::value(strand, "bits must be 128 or 256")),
    }
}

fn key_bytes_from_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    global: dolang::runtime::State<'v, Global<'v>>,
    value: &Value<'v>,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    if let Some(inst) = global.types.aes_cbc_key.cast(value) {
        return Ok(with_instance!(strand, inst, |k| {
            let borrowed = k.borrow(strand)?;
            Zeroizing::new(borrowed.key.clone())
        }));
    }
    match value.view(strand.vm()) {
        View::Bin(b) => {
            let bytes = Zeroizing::new(b.to_vec());
            validate_key_len(strand, bytes.len())?;
            Ok(bytes)
        }
        _ => Err(Error::type_error(strand, "expected Key or Bin")),
    }
}

fn parse_iv<'v, 's>(strand: &mut Strand<'v, 's>, iv: &Value<'v>) -> Result<'v, 's, [u8; IV_LEN]> {
    let bytes = match iv.view(strand.vm()) {
        View::Bin(b) => b.to_vec(),
        _ => return Err(Error::type_error(strand, "iv: expected Bin")),
    };
    bytes
        .try_into()
        .map_err(|_| Error::data(strand, "AES-CBC IV must be exactly 16 bytes"))
}

async fn encrypt_with_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    plaintext: Slot<'v, '_>,
    iv: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let pt = as_secret_bytes(strand, &plaintext)?;
    let iv_arr = parse_iv(strand, &iv)?;
    let ct = backend::encrypt(strand, key, &iv_arr, &pt).await?;
    strand.store(out, ct.as_slice());
    Ok(())
}

async fn decrypt_with_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    ciphertext: Slot<'v, '_>,
    iv: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let ct = match ciphertext.view(strand.vm()) {
        View::Bin(b) => b.to_vec(),
        _ => return Err(Error::type_error(strand, "expected Bin")),
    };
    let iv_arr = parse_iv(strand, &iv)?;
    if ct.is_empty() || !ct.len().is_multiple_of(IV_LEN) {
        return Err(Error::data(
            strand,
            "AES-CBC ciphertext must be a non-empty multiple of 16 bytes",
        ));
    }
    match backend::decrypt(strand, key, &iv_arr, &ct).await? {
        Some(pt) => {
            strand.store(out, pt.as_slice());
            Ok(())
        }
        None => Err(Error::data(
            strand,
            "invalid AES-CBC ciphertext or PKCS#7 padding",
        )),
    }
}

pub(crate) async fn one_shot_encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: Slot<'v, '_>,
    plaintext: Slot<'v, '_>,
    iv: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let global = strand.state::<Tag>();
    let key_bytes = key_bytes_from_arg(strand, global, &key)?;
    encrypt_with_key(strand, &key_bytes, plaintext, iv, out).await
}

pub(crate) async fn one_shot_decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: Slot<'v, '_>,
    ciphertext: Slot<'v, '_>,
    iv: Slot<'v, '_>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let global = strand.state::<Tag>();
    let key_bytes = key_bytes_from_arg(strand, global, &key)?;
    decrypt_with_key(strand, &key_bytes, ciphertext, iv, out).await
}

impl<'v> Object<'v> for AesCbcKey {
    const NAME: &'v str = "Key";
    const MODULE: &'v str = "crypto.aes_cbc";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => raw);
        let bytes = match raw.view(strand.vm()) {
            View::Bin(b) => Zeroizing::new(b.to_vec()),
            _ => return Err(Error::type_error(strand, "expected Bin")),
        };
        validate_key_len(strand, bytes.len())?;
        let mut owned = Vec::with_capacity(bytes.len());
        owned.extend_from_slice(&bytes);
        this.create(strand, Self { key: owned }, out);
        Ok(())
    }

    fn display<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn Format<'v>,
    ) -> Result<'v, 's, ()> {
        let bits = this.borrow(strand)?.key.len() * 8;
        fmt!(strand, w, "<crypto.aes_cbc.Key {bits}-bit>")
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
                bool::from(a.key.ct_eq(&b.key))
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
        Err(Error::unsupported(strand, "hashing AES-CBC key"))
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .type_method("generate", async move |ty, strand, args, out| {
                let global = strand.state::<Tag>();
                let bits_sym = global.syms.bits;
                unpack!(strand, args => ?bits_sym: bits);
                let len = parse_bits(strand, bits.as_ref())?;
                let mut key = vec![0u8; len];
                if let Err(err) = random_bytes(strand, &mut key) {
                    key.zeroize();
                    return Err(err);
                }
                ty.create(strand, Self { key }, out);
                Ok(())
            })
            .get("bin", |this, strand, out| {
                let state = this.borrow(strand)?;
                strand.store(out, state.key.as_slice());
                Ok(())
            })
            .get("bits", |this, strand, out| {
                let state = this.borrow(strand)?;
                strand.store(out, (state.key.len() * 8) as i64);
                Ok(())
            })
            .method("encrypt", async move |this, strand, args, out| {
                let global = strand.state::<Tag>();
                let iv_sym = global.syms.iv;
                unpack!(strand, args => plaintext, iv_sym: iv);
                let key = Zeroizing::new(this.borrow(strand)?.key.clone());
                encrypt_with_key(strand, &key, plaintext, iv, out).await
            })
            .method("decrypt", async move |this, strand, args, out| {
                let global = strand.state::<Tag>();
                let iv_sym = global.syms.iv;
                unpack!(strand, args => ciphertext, iv_sym: iv);
                let key = Zeroizing::new(this.borrow(strand)?.key.clone());
                decrypt_with_key(strand, &key, ciphertext, iv, out).await
            })
    }
}
