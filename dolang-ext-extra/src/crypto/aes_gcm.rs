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
        module::as_bytes_vec,
    },
    crypto_backend::{aes_gcm as backend, random_bytes},
};

pub(crate) const NONCE_LEN: usize = 12;
pub(crate) const TAG_LEN: usize = 16;

pub(crate) struct AesGcmKey {
    key: Vec<u8>,
}

impl Drop for AesGcmKey {
    fn drop(&mut self) {
        self.key.zeroize();
    }
}

fn validate_key_len<'v, 's>(strand: &mut Strand<'v, 's>, len: usize) -> Result<'v, 's, ()> {
    if len != 16 && len != 32 {
        return Err(Error::data(
            strand,
            "AES-GCM key must be 16 bytes (AES-128) or 32 bytes (AES-256)",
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
    if let Some(inst) = global.types.aes_gcm_key.cast(value) {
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

fn optional_aad<'v, 's>(
    strand: &mut Strand<'v, 's>,
    aad: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, Vec<u8>> {
    match aad {
        Some(v) => as_bytes_vec(strand, v),
        None => Ok(Vec::new()),
    }
}

fn resolve_nonce<'v, 's>(
    strand: &mut Strand<'v, 's>,
    nonce: Option<&Slot<'v, '_>>,
) -> Result<'v, 's, [u8; NONCE_LEN]> {
    let Some(nonce) = nonce else {
        let mut arr = [0u8; NONCE_LEN];
        random_bytes(strand, &mut arr)?;
        return Ok(arr);
    };
    let bytes = match nonce.view(strand.vm()) {
        View::Bin(b) => b.to_vec(),
        _ => return Err(Error::type_error(strand, "nonce: expected Bin")),
    };
    bytes
        .try_into()
        .map_err(|_| Error::data(strand, "AES-GCM nonce must be exactly 12 bytes"))
}

/// NIST SP 800-38D §5.2.1.1 maximum AES-GCM plaintext/ciphertext length
/// (`2^39 - 256` bits = `68,719,476,704` bytes).
const MAX_GCM_DATA_LEN: u64 = (1u64 << 36) - 32;

fn validate_sealed<'v, 's>(
    strand: &mut Strand<'v, 's>,
    sealed: &Value<'v>,
) -> Result<'v, 's, Vec<u8>> {
    let bytes = match sealed.view(strand.vm()) {
        View::Bin(b) => b.to_vec(),
        _ => return Err(Error::type_error(strand, "expected Bin")),
    };
    if bytes.len() < NONCE_LEN + TAG_LEN {
        return Err(Error::data(
            strand,
            "AES-GCM sealed data must be at least 28 bytes (12-byte nonce + 16-byte tag)",
        ));
    }
    if (bytes.len() - NONCE_LEN - TAG_LEN) as u64 > MAX_GCM_DATA_LEN {
        return Err(Error::data(
            strand,
            "AES-GCM ciphertext exceeds NIST SP 800-38D maximum length",
        ));
    }
    Ok(bytes)
}

async fn encrypt_with_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    plaintext: Slot<'v, '_>,
    aad: Option<Slot<'v, '_>>,
    nonce: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let pt = Zeroizing::new(as_bytes_vec(strand, &plaintext)?);
    if pt.len() as u64 > MAX_GCM_DATA_LEN {
        return Err(Error::value(
            strand,
            "AES-GCM plaintext exceeds NIST SP 800-38D maximum length",
        ));
    }
    let aad_bytes = optional_aad(strand, aad.as_ref())?;
    let nonce_arr = resolve_nonce(strand, nonce.as_ref())?;
    let sealed = backend::encrypt(strand, key, &nonce_arr, &aad_bytes, &pt).await?;
    strand.store(out, sealed.as_slice());
    Ok(())
}

async fn decrypt_with_key<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: &[u8],
    sealed: Slot<'v, '_>,
    aad: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let sealed_bytes = validate_sealed(strand, &sealed)?;
    let aad_bytes = optional_aad(strand, aad.as_ref())?;
    let pt = backend::decrypt(strand, key, &aad_bytes, &sealed_bytes).await?;
    strand.store(out, pt.as_slice());
    Ok(())
}

pub(crate) async fn one_shot_encrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: Slot<'v, '_>,
    plaintext: Slot<'v, '_>,
    aad: Option<Slot<'v, '_>>,
    nonce: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let global = strand.state::<Tag>();
    let key_bytes = key_bytes_from_arg(strand, global, &key)?;
    encrypt_with_key(strand, &key_bytes, plaintext, aad, nonce, out).await
}

pub(crate) async fn one_shot_decrypt<'v, 's>(
    strand: &mut Strand<'v, 's>,
    key: Slot<'v, '_>,
    sealed: Slot<'v, '_>,
    aad: Option<Slot<'v, '_>>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let global = strand.state::<Tag>();
    let key_bytes = key_bytes_from_arg(strand, global, &key)?;
    decrypt_with_key(strand, &key_bytes, sealed, aad, out).await
}

impl<'v> Object<'v> for AesGcmKey {
    const NAME: &'v str = "Key";
    const MODULE: &'v str = "crypto.aes_gcm";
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
        fmt!(strand, w, "<crypto.aes_gcm.Key {bits}-bit>")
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
        // Do not expose raw key bytes to a non-cryptographic hasher.
        Err(Error::unsupported(strand, "hashing AES-GCM key"))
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
                let aad_sym = global.syms.aad;
                let nonce_sym = global.syms.nonce;
                unpack!(strand, args => plaintext, ?aad_sym: aad, ?nonce_sym: nonce);
                let key = Zeroizing::new(this.borrow(strand)?.key.clone());
                encrypt_with_key(strand, &key, plaintext, aad, nonce, out).await
            })
            .method("decrypt", async move |this, strand, args, out| {
                let global = strand.state::<Tag>();
                let aad_sym = global.syms.aad;
                unpack!(strand, args => sealed, ?aad_sym: aad);
                let key = Zeroizing::new(this.borrow(strand)?.key.clone());
                decrypt_with_key(strand, &key, sealed, aad, out).await
            })
    }
}
