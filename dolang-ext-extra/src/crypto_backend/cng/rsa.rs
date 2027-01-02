use std::{ptr, sync::OnceLock};

use dolang::runtime::{Result, Strand, Value};
use windows_sys::Win32::{
    Foundation::STATUS_INVALID_SIGNATURE,
    Security::Cryptography::{
        BCRYPT_KEY_HANDLE, BCRYPT_PAD_PKCS1, BCRYPT_PAD_PSS, BCRYPT_PKCS1_PADDING_INFO,
        BCRYPT_PSS_PADDING_INFO, BCRYPT_RSA_ALGORITHM, BCRYPT_RSAFULLPRIVATE_BLOB,
        BCRYPT_RSAFULLPRIVATE_MAGIC, BCRYPT_RSAKEY_BLOB, BCRYPT_RSAPUBLIC_BLOB,
        BCRYPT_RSAPUBLIC_MAGIC, BCRYPT_SHA256_ALGORITHM, BCRYPT_SHA384_ALGORITHM,
        BCRYPT_SHA512_ALGORITHM, BCryptExportKey, BCryptFinalizeKeyPair, BCryptGenerateKeyPair,
        BCryptImportKeyPair, BCryptSignHash, BCryptVerifySignature,
    },
};
use windows_sys::core::PCWSTR;
use zeroize::Zeroizing;

use super::{
    AlgInfo, AsymAlg, AsymKeyGuard, bcrypt_data_err, bcrypt_err, bcrypt_message, hash_bytes_sync,
    hash_message, open_asym_provider, open_provider, sha256_provider,
};
use crate::{
    crypto::{
        key_format::{
            DecodedRsaOpenSshPrivate, RsaPrivateComponents, RsaPublicComponents, cmp_unsigned_be,
            compute_rsa_crt_exponent, encode_rsa_pkcs8, encode_rsa_spki, strip_leading_zeros,
            validate_rsa_private_math, validate_rsa_public,
        },
        rsa::{HashAlgorithm, SignatureScheme},
    },
    crypto_backend::offload::{BackendError, BackendResult, offload},
};

const RSA_BLOB_HEADER_LEN: usize = std::mem::size_of::<BCRYPT_RSAKEY_BLOB>();

fn rsa_provider() -> std::result::Result<&'static AsymAlg, i32> {
    static PROVIDER: OnceLock<std::result::Result<AsymAlg, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_asym_provider(BCRYPT_RSA_ALGORITHM))
        .as_ref()
        .map_err(|&s| s)
}

fn sha384_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_provider(BCRYPT_SHA384_ALGORITHM, 0))
        .as_ref()
        .map_err(|&s| s)
}

fn sha512_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_provider(BCRYPT_SHA512_ALGORITHM, 0))
        .as_ref()
        .map_err(|&s| s)
}

fn hash_alg_id(hash: HashAlgorithm) -> PCWSTR {
    match hash {
        HashAlgorithm::Sha256 => BCRYPT_SHA256_ALGORITHM,
        HashAlgorithm::Sha384 => BCRYPT_SHA384_ALGORITHM,
        HashAlgorithm::Sha512 => BCRYPT_SHA512_ALGORITHM,
    }
}

fn compute_digest_sync(message: &[u8], hash: HashAlgorithm) -> BackendResult<Vec<u8>> {
    let alg = match hash {
        HashAlgorithm::Sha256 => sha256_provider().map_err(|s| {
            BackendError::ntstatus(bcrypt_message(s, "failed to open CNG SHA-256"), s)
        })?,
        HashAlgorithm::Sha384 => sha384_provider().map_err(|s| {
            BackendError::ntstatus(bcrypt_message(s, "failed to open CNG SHA-384"), s)
        })?,
        HashAlgorithm::Sha512 => sha512_provider().map_err(|s| {
            BackendError::ntstatus(bcrypt_message(s, "failed to open CNG SHA-512"), s)
        })?,
    };
    let mut digest = vec![0u8; hash.digest_len()];
    hash_bytes_sync(alg, message, &mut digest)?;
    Ok(digest)
}

fn compute_digest<'v, 's>(
    strand: &mut Strand<'v, 's>,
    message: &Value<'v>,
    hash: HashAlgorithm,
) -> Result<'v, 's, Vec<u8>> {
    let alg =
        match hash {
            HashAlgorithm::Sha256 => sha256_provider()
                .map_err(|s| bcrypt_err(strand, s, "failed to open CNG SHA-256"))?,
            HashAlgorithm::Sha384 => sha384_provider()
                .map_err(|s| bcrypt_err(strand, s, "failed to open CNG SHA-384"))?,
            HashAlgorithm::Sha512 => sha512_provider()
                .map_err(|s| bcrypt_err(strand, s, "failed to open CNG SHA-512"))?,
        };
    let mut digest = vec![0u8; hash.digest_len()];
    hash_message(strand, alg, message, &mut digest)?;
    Ok(digest)
}

fn write_rsa_header(buf: &mut [u8], header: BCRYPT_RSAKEY_BLOB) {
    // SAFETY: `BCRYPT_RSAKEY_BLOB` is a repr(C) struct of 6 `u32` fields with no padding.
    let bytes: [u8; RSA_BLOB_HEADER_LEN] = unsafe { std::mem::transmute(header) };
    buf[..RSA_BLOB_HEADER_LEN].copy_from_slice(&bytes);
}

fn read_rsa_header(buf: &[u8]) -> Option<BCRYPT_RSAKEY_BLOB> {
    let bytes: [u8; RSA_BLOB_HEADER_LEN] = buf.get(..RSA_BLOB_HEADER_LEN)?.try_into().ok()?;
    // SAFETY: `BCRYPT_RSAKEY_BLOB` is a repr(C) struct of 6 `u32` fields with no padding.
    Some(unsafe { std::mem::transmute::<[u8; RSA_BLOB_HEADER_LEN], BCRYPT_RSAKEY_BLOB>(bytes) })
}

fn push_padded_be_sync(out: &mut [u8], src: &[u8], label: &str) -> BackendResult<()> {
    let mag = strip_leading_zeros(src);
    if mag.len() > out.len() {
        return Err(BackendError::data(format!(
            "RSA {label} exceeds expected component length"
        )));
    }
    let start = out.len() - mag.len();
    out[..start].fill(0);
    out[start..].copy_from_slice(mag);
    Ok(())
}

fn build_public_blob(n: &[u8], e: &[u8], bits: u32) -> Vec<u8> {
    let e_mag = strip_leading_zeros(e);
    let n_mag = strip_leading_zeros(n);
    let header = BCRYPT_RSAKEY_BLOB {
        Magic: BCRYPT_RSAPUBLIC_MAGIC,
        BitLength: bits,
        cbPublicExp: e_mag.len() as u32,
        cbModulus: n_mag.len() as u32,
        cbPrime1: 0,
        cbPrime2: 0,
    };
    let mut blob = vec![0u8; RSA_BLOB_HEADER_LEN + e_mag.len() + n_mag.len()];
    write_rsa_header(&mut blob, header);
    let mut off = RSA_BLOB_HEADER_LEN;
    blob[off..off + e_mag.len()].copy_from_slice(e_mag);
    off += e_mag.len();
    blob[off..off + n_mag.len()].copy_from_slice(n_mag);
    blob
}

fn import_public_blob<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: &AsymAlg,
    blob: &[u8],
) -> Result<'v, 's, AsymKeyGuard> {
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptImportKeyPair(
            alg.0,
            ptr::null_mut(),
            BCRYPT_RSAPUBLIC_BLOB,
            &mut handle,
            blob.as_ptr(),
            blob.len() as u32,
            0,
        )
    };
    if status < 0 {
        return Err(bcrypt_data_err(strand, status, "invalid RSA public key"));
    }
    Ok(AsymKeyGuard(handle))
}

fn export_full_private_sync(key: &AsymKeyGuard) -> BackendResult<RsaPrivateComponents> {
    let mut needed: u32 = 0;
    let status = unsafe {
        BCryptExportKey(
            key.0,
            ptr::null_mut(),
            BCRYPT_RSAFULLPRIVATE_BLOB,
            ptr::null_mut(),
            0,
            &mut needed,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to query RSA private key blob size"),
            status,
        ));
    }
    if (needed as usize) < RSA_BLOB_HEADER_LEN {
        return Err(BackendError::runtime(
            "CNG returned truncated RSA private key blob size",
        ));
    }
    let mut blob = Zeroizing::new(vec![0u8; needed as usize]);
    let mut written: u32 = 0;
    let status = unsafe {
        BCryptExportKey(
            key.0,
            ptr::null_mut(),
            BCRYPT_RSAFULLPRIVATE_BLOB,
            blob.as_mut_ptr(),
            blob.len() as u32,
            &mut written,
            0,
        )
    };
    if status < 0 {
        return Err(BackendError::ntstatus(
            bcrypt_message(status, "failed to export RSA private key"),
            status,
        ));
    }
    if (written as usize) > blob.len() {
        return Err(BackendError::runtime(
            "CNG exported RSA private key exceeding buffer size",
        ));
    }
    let slice = &blob[..written as usize];
    let header = read_rsa_header(slice)
        .ok_or_else(|| BackendError::runtime("truncated CNG RSA private key blob"))?;
    if header.Magic != BCRYPT_RSAFULLPRIVATE_MAGIC {
        return Err(BackendError::runtime(
            "unexpected CNG RSA private key blob magic",
        ));
    }
    let cb_e = header.cbPublicExp as usize;
    let cb_n = header.cbModulus as usize;
    let cb_p = header.cbPrime1 as usize;
    let cb_q = header.cbPrime2 as usize;
    let expected = RSA_BLOB_HEADER_LEN
        .checked_add(cb_e)
        .and_then(|v| v.checked_add(cb_n))
        .and_then(|v| v.checked_add(cb_p))
        .and_then(|v| v.checked_add(cb_q))
        .and_then(|v| v.checked_add(cb_p))
        .and_then(|v| v.checked_add(cb_q))
        .and_then(|v| v.checked_add(cb_p))
        .and_then(|v| v.checked_add(cb_n))
        .ok_or_else(|| BackendError::runtime("invalid CNG RSA blob lengths"))?;
    if slice.len() != expected {
        return Err(BackendError::runtime(
            "CNG RSA private key blob has unexpected length",
        ));
    }
    let mut off = RSA_BLOB_HEADER_LEN;
    let mut take = |len: usize| -> &[u8] {
        let s = &slice[off..off + len];
        off += len;
        strip_leading_zeros(s)
    };
    let e = take(cb_e).to_vec();
    let n = Zeroizing::new(take(cb_n).to_vec());
    let p = Zeroizing::new(take(cb_p).to_vec());
    let q = Zeroizing::new(take(cb_q).to_vec());
    let dmp1 = Zeroizing::new(take(cb_p).to_vec());
    let dmq1 = Zeroizing::new(take(cb_q).to_vec());
    let iqmp = Zeroizing::new(take(cb_p).to_vec());
    let d = Zeroizing::new(take(cb_n).to_vec());
    Ok(RsaPrivateComponents {
        n,
        e,
        d,
        p,
        q,
        dmp1,
        dmq1,
        iqmp,
    })
}

pub(crate) struct InnerPublicKey {
    key: AsymKeyGuard,
    spki_der: Vec<u8>,
    n: Vec<u8>,
    bits: u32,
}

pub(crate) struct InnerPrivateKey {
    key: AsymKeyGuard,
    pkcs8_der: Zeroizing<Vec<u8>>,
    spki_der: Vec<u8>,
    n: Zeroizing<Vec<u8>>,
    e: Vec<u8>,
    bits: u32,
}

impl InnerPublicKey {
    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPublicComponents,
    ) -> Result<'v, 's, Self> {
        let bits = validate_rsa_public(&comp.n, &comp.e).map_err(|e| e.into_error(strand))?;
        let alg =
            rsa_provider().map_err(|s| bcrypt_err(strand, s, "failed to open CNG RSA provider"))?;
        let blob = build_public_blob(&comp.n, &comp.e, bits);
        let key = import_public_blob(strand, alg, &blob)?;
        let spki_der = encode_rsa_spki(&comp.n, &comp.e);
        Ok(Self {
            key,
            spki_der,
            n: comp.n,
            bits,
        })
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    pub(crate) fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    pub(crate) fn verify_inline<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> Result<'v, 's, bool> {
        // RFC 8017 §8.1.2 / §8.2.2: signature representative must satisfy s < n.
        // Wine's BCryptVerifySignature returns STATUS_INTERNAL_ERROR (0xc00000e5)
        // instead of STATUS_INVALID_SIGNATURE when s >= n.
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let digest = compute_digest(strand, message, hash)?;
        let alg_id = hash_alg_id(hash);
        let status = match scheme {
            SignatureScheme::Pkcs1V15 => {
                let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: alg_id };
                unsafe {
                    BCryptVerifySignature(
                        self.key.0,
                        (&raw const padding).cast(),
                        digest.as_ptr(),
                        digest.len() as u32,
                        signature.as_ptr(),
                        signature.len() as u32,
                        BCRYPT_PAD_PKCS1,
                    )
                }
            }
            SignatureScheme::Pss => {
                let padding = BCRYPT_PSS_PADDING_INFO {
                    pszAlgId: alg_id,
                    cbSalt: hash.digest_len() as u32,
                };
                unsafe {
                    BCryptVerifySignature(
                        self.key.0,
                        (&raw const padding).cast(),
                        digest.as_ptr(),
                        digest.len() as u32,
                        signature.as_ptr(),
                        signature.len() as u32,
                        BCRYPT_PAD_PSS,
                    )
                }
            }
        };
        if status == STATUS_INVALID_SIGNATURE {
            return Ok(false);
        }
        if status < 0 {
            return Err(bcrypt_err(strand, status, "failed to verify RSA signature"));
        }
        Ok(true)
    }

    pub(crate) fn verify_bytes(
        &self,
        message: &[u8],
        signature: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> BackendResult<bool> {
        if cmp_unsigned_be(signature, &self.n) != std::cmp::Ordering::Less {
            return Ok(false);
        }
        let digest = compute_digest_sync(message, hash)?;
        let alg_id = hash_alg_id(hash);
        let status = match scheme {
            SignatureScheme::Pkcs1V15 => {
                let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: alg_id };
                unsafe {
                    BCryptVerifySignature(
                        self.key.0,
                        (&raw const padding).cast(),
                        digest.as_ptr(),
                        digest.len() as u32,
                        signature.as_ptr(),
                        signature.len() as u32,
                        BCRYPT_PAD_PKCS1,
                    )
                }
            }
            SignatureScheme::Pss => {
                let padding = BCRYPT_PSS_PADDING_INFO {
                    pszAlgId: alg_id,
                    cbSalt: hash.digest_len() as u32,
                };
                unsafe {
                    BCryptVerifySignature(
                        self.key.0,
                        (&raw const padding).cast(),
                        digest.as_ptr(),
                        digest.len() as u32,
                        signature.as_ptr(),
                        signature.len() as u32,
                        BCRYPT_PAD_PSS,
                    )
                }
            }
        };
        if status == STATUS_INVALID_SIGNATURE {
            return Ok(false);
        }
        if status < 0 {
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to verify RSA signature"),
                status,
            ));
        }
        Ok(true)
    }
}

impl InnerPrivateKey {
    fn from_components_sync(comp: RsaPrivateComponents) -> BackendResult<Self> {
        let bits = validate_rsa_public(&comp.n, &comp.e)?;
        validate_rsa_private_math(&comp)?;
        let e_mag = strip_leading_zeros(&comp.e);
        let n_len = strip_leading_zeros(&comp.n).len();
        let p_len = strip_leading_zeros(&comp.p).len();
        let q_len = strip_leading_zeros(&comp.q).len();
        let total = RSA_BLOB_HEADER_LEN
            .checked_add(e_mag.len())
            .and_then(|v| v.checked_add(n_len))
            .and_then(|v| v.checked_add(p_len))
            .and_then(|v| v.checked_add(q_len))
            .and_then(|v| v.checked_add(p_len))
            .and_then(|v| v.checked_add(q_len))
            .and_then(|v| v.checked_add(p_len))
            .and_then(|v| v.checked_add(n_len))
            .ok_or_else(|| BackendError::data("RSA private key blob size overflow"))?;
        let cb_public_exp = u32::try_from(e_mag.len())
            .map_err(|_| BackendError::data("RSA public exponent too large"))?;
        let cb_modulus =
            u32::try_from(n_len).map_err(|_| BackendError::data("RSA modulus too large"))?;
        let cb_prime1 =
            u32::try_from(p_len).map_err(|_| BackendError::data("RSA prime p too large"))?;
        let cb_prime2 =
            u32::try_from(q_len).map_err(|_| BackendError::data("RSA prime q too large"))?;
        let total_u32 = u32::try_from(total)
            .map_err(|_| BackendError::data("RSA private key blob too large"))?;
        let mut blob = Zeroizing::new(vec![0u8; total]);
        let header = BCRYPT_RSAKEY_BLOB {
            Magic: BCRYPT_RSAFULLPRIVATE_MAGIC,
            BitLength: bits,
            cbPublicExp: cb_public_exp,
            cbModulus: cb_modulus,
            cbPrime1: cb_prime1,
            cbPrime2: cb_prime2,
        };
        write_rsa_header(&mut blob, header);
        let mut off = RSA_BLOB_HEADER_LEN;
        blob[off..off + e_mag.len()].copy_from_slice(e_mag);
        off += e_mag.len();
        push_padded_be_sync(&mut blob[off..off + n_len], &comp.n, "modulus")?;
        off += n_len;
        push_padded_be_sync(&mut blob[off..off + p_len], &comp.p, "prime p")?;
        off += p_len;
        push_padded_be_sync(&mut blob[off..off + q_len], &comp.q, "prime q")?;
        off += q_len;
        push_padded_be_sync(&mut blob[off..off + p_len], &comp.dmp1, "dmp1")?;
        off += p_len;
        push_padded_be_sync(&mut blob[off..off + q_len], &comp.dmq1, "dmq1")?;
        off += q_len;
        push_padded_be_sync(&mut blob[off..off + p_len], &comp.iqmp, "iqmp")?;
        off += p_len;
        push_padded_be_sync(&mut blob[off..off + n_len], &comp.d, "private exponent")?;

        let alg = rsa_provider().map_err(|s| {
            BackendError::ntstatus(bcrypt_message(s, "failed to open CNG RSA provider"), s)
        })?;
        let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
        let status = unsafe {
            BCryptImportKeyPair(
                alg.0,
                ptr::null_mut(),
                BCRYPT_RSAFULLPRIVATE_BLOB,
                &mut handle,
                blob.as_ptr(),
                total_u32,
                0,
            )
        };
        if status < 0 {
            return Err(BackendError::data_ntstatus(
                bcrypt_message(status, "invalid RSA private key"),
                status,
            ));
        }
        let key = AsymKeyGuard(handle);
        let spki_der = encode_rsa_spki(&comp.n, &comp.e);
        let pkcs8_der = encode_rsa_pkcs8(&comp);
        Ok(Self {
            key,
            pkcs8_der,
            spki_der,
            n: comp.n,
            e: comp.e,
            bits,
        })
    }

    pub(crate) async fn generate<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bits: u32,
    ) -> Result<'v, 's, Self> {
        offload(move || {
            let alg = rsa_provider().map_err(|s| {
                BackendError::ntstatus(bcrypt_message(s, "failed to open CNG RSA provider"), s)
            })?;
            let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
            let status = unsafe { BCryptGenerateKeyPair(alg.0, &mut handle, bits, 0) };
            if status < 0 {
                return Err(BackendError::ntstatus(
                    bcrypt_message(status, "failed to generate RSA key"),
                    status,
                ));
            }
            let key = AsymKeyGuard(handle);
            let status = unsafe { BCryptFinalizeKeyPair(key.0, 0) };
            if status < 0 {
                return Err(BackendError::ntstatus(
                    bcrypt_message(status, "failed to finalize RSA key"),
                    status,
                ));
            }
            let comp = export_full_private_sync(&key)?;
            let bits = validate_rsa_public(&comp.n, &comp.e)?;
            let spki_der = encode_rsa_spki(&comp.n, &comp.e);
            let pkcs8_der = encode_rsa_pkcs8(&comp);
            Ok(Self {
                key,
                pkcs8_der,
                spki_der,
                n: comp.n,
                e: comp.e,
                bits,
            })
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) async fn from_components<'v, 's>(
        strand: &mut Strand<'v, 's>,
        comp: RsaPrivateComponents,
    ) -> Result<'v, 's, Self> {
        offload(move || Self::from_components_sync(comp))
            .await
            .map_err(|e| e.into_error(strand))
    }

    pub(crate) async fn from_openssh<'v, 's>(
        strand: &mut Strand<'v, 's>,
        decoded: DecodedRsaOpenSshPrivate,
    ) -> Result<'v, 's, Self> {
        offload(move || {
            let precision_bytes = decoded.n.len();
            let dmp1 = compute_rsa_crt_exponent(&decoded.d, &decoded.p, precision_bytes)?;
            let dmq1 = compute_rsa_crt_exponent(&decoded.d, &decoded.q, precision_bytes)?;
            let comp = RsaPrivateComponents {
                n: decoded.n,
                e: decoded.e,
                d: decoded.d,
                p: decoded.p,
                q: decoded.q,
                dmp1,
                dmq1,
                iqmp: decoded.iqmp,
            };
            Self::from_components_sync(comp)
        })
        .await
        .map_err(|e| e.into_error(strand))
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits
    }

    pub(crate) fn pkcs8_der(&self) -> &[u8] {
        &self.pkcs8_der
    }

    pub(crate) fn spki_der(&self) -> &[u8] {
        &self.spki_der
    }

    pub(crate) fn public_key<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
    ) -> Result<'v, 's, InnerPublicKey> {
        let alg =
            rsa_provider().map_err(|s| bcrypt_err(strand, s, "failed to open CNG RSA provider"))?;
        let blob = build_public_blob(&self.n, &self.e, self.bits);
        let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
        let status = unsafe {
            BCryptImportKeyPair(
                alg.0,
                ptr::null_mut(),
                BCRYPT_RSAPUBLIC_BLOB,
                &mut handle,
                blob.as_ptr(),
                blob.len() as u32,
                0,
            )
        };
        if status < 0 {
            return Err(bcrypt_err(
                strand,
                status,
                "failed to import RSA public key",
            ));
        }
        Ok(InnerPublicKey {
            key: AsymKeyGuard(handle),
            spki_der: self.spki_der.clone(),
            n: self.n.to_vec(),
            bits: self.bits,
        })
    }

    pub(crate) fn sign_bytes(
        &self,
        message: &[u8],
        scheme: SignatureScheme,
        hash: HashAlgorithm,
    ) -> BackendResult<Vec<u8>> {
        let digest = compute_digest_sync(message, hash)?;
        let alg_id = hash_alg_id(hash);
        let sig_len = self.bits.div_ceil(8) as usize;
        let mut sig = vec![0u8; sig_len];
        let mut result_len: u32 = 0;
        let status = match scheme {
            SignatureScheme::Pkcs1V15 => {
                let padding = BCRYPT_PKCS1_PADDING_INFO { pszAlgId: alg_id };
                unsafe {
                    BCryptSignHash(
                        self.key.0,
                        (&raw const padding).cast(),
                        digest.as_ptr(),
                        digest.len() as u32,
                        sig.as_mut_ptr(),
                        sig.len() as u32,
                        &mut result_len,
                        BCRYPT_PAD_PKCS1,
                    )
                }
            }
            SignatureScheme::Pss => {
                let padding = BCRYPT_PSS_PADDING_INFO {
                    pszAlgId: alg_id,
                    cbSalt: hash.digest_len() as u32,
                };
                unsafe {
                    BCryptSignHash(
                        self.key.0,
                        (&raw const padding).cast(),
                        digest.as_ptr(),
                        digest.len() as u32,
                        sig.as_mut_ptr(),
                        sig.len() as u32,
                        &mut result_len,
                        BCRYPT_PAD_PSS,
                    )
                }
            }
        };
        if status < 0 {
            return Err(BackendError::ntstatus(
                bcrypt_message(status, "failed to sign RSA message"),
                status,
            ));
        }
        if result_len as usize != sig_len {
            return Err(BackendError::runtime(
                "CNG RSA signing returned unexpected signature length",
            ));
        }
        Ok(sig)
    }
}
