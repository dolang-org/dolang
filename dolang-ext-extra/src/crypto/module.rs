use dolang::runtime::{
    AllocExt, Error, Result, State, Strand, Value, unpack, value::View, vm::Register,
};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use crate::crypto::{
    aes_cbc, aes_ctr,
    aes_gcm::{one_shot_decrypt, one_shot_encrypt},
    argon2::{
        Argon2Options, one_shot_derive as one_shot_argon2_derive,
        one_shot_hash as one_shot_argon2_hash, one_shot_verify as one_shot_argon2_verify,
    },
    global::Global,
    hkdf::{HkdfHash, one_shot_hkdf},
    hmac::{HmacHash, one_shot_hmac, one_shot_verify},
    pbkdf2::{Pbkdf2Hash, one_shot_pbkdf2},
};

pub(crate) fn message_len<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, usize> {
    match value.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|x| s.as_str(x).len())),
        View::Bin(b) => Ok(strand.access(|x| b.as_slice(x).len())),
        _ => Err(Error::type_error(strand, "expected Str or Bin")),
    }
}

pub(crate) fn as_bytes_vec<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Vec<u8>> {
    match value.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|x| s.as_str(x).as_bytes().to_vec())),
        View::Bin(b) => Ok(b.to_vec()),
        _ => Err(Error::type_error(strand, "expected Str or Bin")),
    }
}

pub(crate) fn as_secret_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, Zeroizing<Vec<u8>>> {
    as_bytes_vec(strand, value).map(Zeroizing::new)
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("crypto")
        .value("AuthError", global.types.auth_error)
        .function("constant_time_eq", async move |strand, args, out| {
            unpack!(strand, args => a, b);
            let eq = match (a.view(strand.vm()), b.view(strand.vm())) {
                (View::Str(a), View::Str(b)) => strand
                    .access(|x| bool::from(a.as_str(x).as_bytes().ct_eq(b.as_str(x).as_bytes()))),
                (View::Bin(a), View::Bin(b)) => {
                    strand.access(|x| bool::from(a.as_slice(x).ct_eq(b.as_slice(x))))
                }
                (View::Str(a), View::Bin(b)) => {
                    strand.access(|x| bool::from(a.as_str(x).as_bytes().ct_eq(b.as_slice(x))))
                }
                (View::Bin(a), View::Str(b)) => {
                    strand.access(|x| bool::from(a.as_slice(x).ct_eq(b.as_str(x).as_bytes())))
                }
                _ => {
                    // Validate without copying potentially secret Str/Bin values.
                    if !matches!(a.view(strand.vm()), View::Str(_) | View::Bin(_))
                        || !matches!(b.view(strand.vm()), View::Str(_) | View::Bin(_))
                    {
                        return Err(Error::type_error(strand, "expected Str or Bin"));
                    }
                    unreachable!()
                }
            };
            strand.store(out, eq);
            Ok(())
        })
        .commit();

    builder
        .module("crypto.aes_cbc")
        .value("Key", global.types.aes_cbc_key)
        .function("encrypt", async move |strand, args, out| {
            let iv_sym = global.syms.iv;
            unpack!(strand, args => key, plaintext, iv_sym: iv);
            aes_cbc::one_shot_encrypt(strand, key, plaintext, iv, out).await
        })
        .function("decrypt", async move |strand, args, out| {
            let iv_sym = global.syms.iv;
            unpack!(strand, args => key, ciphertext, iv_sym: iv);
            aes_cbc::one_shot_decrypt(strand, key, ciphertext, iv, out).await
        })
        .commit();

    builder
        .module("crypto.aes_ctr")
        .value("Key", global.types.aes_ctr_key)
        .function("encrypt", async move |strand, args, out| {
            let iv_sym = global.syms.iv;
            unpack!(strand, args => key, plaintext, iv_sym: iv);
            aes_ctr::one_shot_encrypt(strand, key, plaintext, iv, out).await
        })
        .function("decrypt", async move |strand, args, out| {
            let iv_sym = global.syms.iv;
            unpack!(strand, args => key, ciphertext, iv_sym: iv);
            aes_ctr::one_shot_decrypt(strand, key, ciphertext, iv, out).await
        })
        .commit();

    builder
        .module("crypto.aes_gcm")
        .value("Key", global.types.aes_gcm_key)
        .function("encrypt", async move |strand, args, out| {
            let aad_sym = global.syms.aad;
            let nonce_sym = global.syms.nonce;
            unpack!(strand, args => key, plaintext, ?aad_sym: aad, ?nonce_sym: nonce);
            one_shot_encrypt(strand, key, plaintext, aad, nonce, out).await
        })
        .function("decrypt", async move |strand, args, out| {
            let aad_sym = global.syms.aad;
            unpack!(strand, args => key, sealed, ?aad_sym: aad);
            one_shot_decrypt(strand, key, sealed, aad, out).await
        })
        .commit();

    builder
        .module("crypto.argon2")
        .function("derive", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let memory_kib_sym = global.syms.memory_kib;
            let iterations_sym = global.syms.iterations;
            let parallelism_sym = global.syms.parallelism;
            let len_sym = global.syms.len;
            unpack!(
                strand,
                args => password,
                salt_sym: salt,
                ?memory_kib_sym: memory_kib,
                ?iterations_sym: iterations,
                ?parallelism_sym: parallelism,
                ?len_sym: len
            );
            one_shot_argon2_derive(
                strand,
                password,
                salt,
                Argon2Options {
                    memory_kib,
                    iterations,
                    parallelism,
                    len,
                },
                out,
            )
            .await
        })
        .function("hash", async move |strand, args, out| {
            let memory_kib_sym = global.syms.memory_kib;
            let iterations_sym = global.syms.iterations;
            let parallelism_sym = global.syms.parallelism;
            let len_sym = global.syms.len;
            unpack!(
                strand,
                args => password,
                ?memory_kib_sym: memory_kib,
                ?iterations_sym: iterations,
                ?parallelism_sym: parallelism,
                ?len_sym: len
            );
            one_shot_argon2_hash(
                strand,
                password,
                Argon2Options {
                    memory_kib,
                    iterations,
                    parallelism,
                    len,
                },
                out,
            )
            .await
        })
        .function("verify", async move |strand, args, out| {
            unpack!(strand, args => password, hash);
            one_shot_argon2_verify(strand, password, hash, out).await
        })
        .commit();

    builder
        .module("crypto.ed25519")
        .value("PublicKey", global.types.ed25519_public_key)
        .value("PrivateKey", global.types.ed25519_private_key)
        .commit();

    builder
        .module("crypto.p256")
        .value("PublicKey", global.types.p256_public_key)
        .value("PrivateKey", global.types.p256_private_key)
        .commit();

    builder
        .module("crypto.rsa")
        .value("PublicKey", global.types.rsa_public_key)
        .value("PrivateKey", global.types.rsa_private_key)
        .commit();

    builder
        .module("crypto.x25519")
        .value("PublicKey", global.types.x25519_public_key)
        .value("PrivateKey", global.types.x25519_private_key)
        .commit();

    builder
        .module("crypto.x509")
        .value("Certificate", global.types.x509_certificate)
        .value("Csr", global.types.x509_csr)
        .value("Name", global.types.x509_name)
        .value("SubjectAltNames", global.types.x509_sans)
        .value("KeyUsage", global.types.x509_key_usage)
        .commit();

    builder
        .module("crypto.hmac")
        .value("State", global.types.hmac_state)
        .value("Sha1", global.types.hmac_sha1)
        .value("Sha256", global.types.hmac_sha256)
        .value("Sha384", global.types.hmac_sha384)
        .value("Sha512", global.types.hmac_sha512)
        .function("sha1", async move |strand, args, out| {
            unpack!(strand, args => key, data);
            one_shot_hmac(strand, HmacHash::Sha1, key, data, out).await
        })
        .function("sha256", async move |strand, args, out| {
            unpack!(strand, args => key, data);
            one_shot_hmac(strand, HmacHash::Sha256, key, data, out).await
        })
        .function("sha384", async move |strand, args, out| {
            unpack!(strand, args => key, data);
            one_shot_hmac(strand, HmacHash::Sha384, key, data, out).await
        })
        .function("sha512", async move |strand, args, out| {
            unpack!(strand, args => key, data);
            one_shot_hmac(strand, HmacHash::Sha512, key, data, out).await
        })
        .function("verify_sha1", async move |strand, args, out| {
            unpack!(strand, args => key, data, expected);
            one_shot_verify(strand, HmacHash::Sha1, key, data, expected, out).await
        })
        .function("verify_sha256", async move |strand, args, out| {
            unpack!(strand, args => key, data, expected);
            one_shot_verify(strand, HmacHash::Sha256, key, data, expected, out).await
        })
        .function("verify_sha384", async move |strand, args, out| {
            unpack!(strand, args => key, data, expected);
            one_shot_verify(strand, HmacHash::Sha384, key, data, expected, out).await
        })
        .function("verify_sha512", async move |strand, args, out| {
            unpack!(strand, args => key, data, expected);
            one_shot_verify(strand, HmacHash::Sha512, key, data, expected, out).await
        })
        .commit();

    builder
        .module("crypto.hkdf")
        .value("Sha256", global.types.hkdf_sha256)
        .value("Sha384", global.types.hkdf_sha384)
        .value("Sha512", global.types.hkdf_sha512)
        .function("sha256", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let info_sym = global.syms.info;
            let len_sym = global.syms.len;
            unpack!(strand, args => ikm, ?salt_sym: salt, ?info_sym: info, ?len_sym: len);
            one_shot_hkdf(strand, HkdfHash::Sha256, ikm, salt, info, len, out).await
        })
        .function("sha384", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let info_sym = global.syms.info;
            let len_sym = global.syms.len;
            unpack!(strand, args => ikm, ?salt_sym: salt, ?info_sym: info, ?len_sym: len);
            one_shot_hkdf(strand, HkdfHash::Sha384, ikm, salt, info, len, out).await
        })
        .function("sha512", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let info_sym = global.syms.info;
            let len_sym = global.syms.len;
            unpack!(strand, args => ikm, ?salt_sym: salt, ?info_sym: info, ?len_sym: len);
            one_shot_hkdf(strand, HkdfHash::Sha512, ikm, salt, info, len, out).await
        })
        .commit();

    builder
        .module("crypto.pbkdf2")
        .function("sha1", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let iterations_sym = global.syms.iterations;
            let len_sym = global.syms.len;
            unpack!(strand, args => password, salt_sym: salt, iterations_sym: iterations, ?len_sym: len);
            one_shot_pbkdf2(
                strand,
                Pbkdf2Hash::Sha1,
                password,
                salt,
                iterations,
                len,
                out,
            )
            .await
        })
        .function("sha256", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let iterations_sym = global.syms.iterations;
            let len_sym = global.syms.len;
            unpack!(strand, args => password, salt_sym: salt, iterations_sym: iterations, ?len_sym: len);
            one_shot_pbkdf2(
                strand,
                Pbkdf2Hash::Sha256,
                password,
                salt,
                iterations,
                len,
                out,
            )
            .await
        })
        .function("sha384", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let iterations_sym = global.syms.iterations;
            let len_sym = global.syms.len;
            unpack!(strand, args => password, salt_sym: salt, iterations_sym: iterations, ?len_sym: len);
            one_shot_pbkdf2(
                strand,
                Pbkdf2Hash::Sha384,
                password,
                salt,
                iterations,
                len,
                out,
            )
            .await
        })
        .function("sha512", async move |strand, args, out| {
            let salt_sym = global.syms.salt;
            let iterations_sym = global.syms.iterations;
            let len_sym = global.syms.len;
            unpack!(strand, args => password, salt_sym: salt, iterations_sym: iterations, ?len_sym: len);
            one_shot_pbkdf2(
                strand,
                Pbkdf2Hash::Sha512,
                password,
                salt,
                iterations,
                len,
                out,
            )
            .await
        })
        .commit();
}
