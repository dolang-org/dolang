use std::{ptr, sync::OnceLock};

use dolang::runtime::{Error, Result, Strand, Value, value::View};
use subtle::ConstantTimeEq;
use windows_sys::Win32::{
    Foundation::STATUS_INVALID_SIGNATURE,
    Security::Cryptography::{
        BCRYPT_ALG_HANDLE, BCRYPT_ECCKEY_BLOB, BCRYPT_ECCPRIVATE_BLOB, BCRYPT_ECCPUBLIC_BLOB,
        BCRYPT_ECDH_P256_ALGORITHM, BCRYPT_ECDH_PRIVATE_P256_MAGIC, BCRYPT_ECDH_PUBLIC_P256_MAGIC,
        BCRYPT_ECDSA_P256_ALGORITHM, BCRYPT_ECDSA_PRIVATE_P256_MAGIC,
        BCRYPT_ECDSA_PUBLIC_P256_MAGIC, BCRYPT_HASH_HANDLE, BCRYPT_KDF_RAW_SECRET,
        BCRYPT_KEY_HANDLE, BCRYPT_SECRET_HANDLE, BCRYPT_SHA256_ALGORITHM, BCryptCreateHash,
        BCryptDeriveKey, BCryptDestroyHash, BCryptDestroyKey, BCryptExportKey,
        BCryptFinalizeKeyPair, BCryptFinishHash, BCryptGenerateKeyPair, BCryptHashData,
        BCryptImportKeyPair, BCryptOpenAlgorithmProvider, BCryptSecretAgreement, BCryptSignHash,
        BCryptVerifySignature,
    },
};
use windows_sys::core::PCWSTR;
use zeroize::{Zeroize, Zeroizing};

use super::{AlgInfo, SecretGuard, bcrypt_err, open_provider};
use crate::crypto::{
    key_format::{
        P256_COMPRESSED_POINT_LEN, P256_POINT_LEN, P256_SCALAR_LEN, P256_SIG_LEN,
        is_valid_p256_scalar,
    },
    p256_util,
};

const ECC_BLOB_HEADER_LEN: usize = std::mem::size_of::<BCRYPT_ECCKEY_BLOB>();
const ECC_PUB_BLOB_LEN: usize = ECC_BLOB_HEADER_LEN + 64;
const ECC_PRIV_BLOB_LEN: usize = ECC_BLOB_HEADER_LEN + 96;

/// Owns a CNG asymmetric `BCRYPT_KEY_HANDLE` (no caller-allocated key object buffer).
struct AsymKeyGuard(BCRYPT_KEY_HANDLE);

impl Drop for AsymKeyGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                BCryptDestroyKey(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct HashGuard {
    handle: BCRYPT_HASH_HANDLE,
    _object: Vec<u8>,
}

impl Drop for HashGuard {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe {
                BCryptDestroyHash(self.handle);
            }
            self.handle = ptr::null_mut();
        }
    }
}

struct AsymAlg(BCRYPT_ALG_HANDLE);

// CNG algorithm provider handles are safe to share across threads for the process lifetime.
unsafe impl Send for AsymAlg {}
unsafe impl Sync for AsymAlg {}

fn open_asym_provider(alg_id: PCWSTR) -> std::result::Result<AsymAlg, i32> {
    let mut handle: BCRYPT_ALG_HANDLE = ptr::null_mut();
    let status = unsafe { BCryptOpenAlgorithmProvider(&mut handle, alg_id, ptr::null(), 0) };
    if status < 0 {
        return Err(status);
    }
    Ok(AsymAlg(handle))
}

fn ecdsa_provider() -> std::result::Result<&'static AsymAlg, i32> {
    static PROVIDER: OnceLock<std::result::Result<AsymAlg, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_asym_provider(BCRYPT_ECDSA_P256_ALGORITHM))
        .as_ref()
        .map_err(|&s| s)
}

fn ecdh_provider() -> std::result::Result<&'static AsymAlg, i32> {
    static PROVIDER: OnceLock<std::result::Result<AsymAlg, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_asym_provider(BCRYPT_ECDH_P256_ALGORITHM))
        .as_ref()
        .map_err(|&s| s)
}

fn sha256_provider() -> std::result::Result<&'static AlgInfo, i32> {
    static PROVIDER: OnceLock<std::result::Result<AlgInfo, i32>> = OnceLock::new();
    PROVIDER
        .get_or_init(|| open_provider(BCRYPT_SHA256_ALGORITHM, 0))
        .as_ref()
        .map_err(|&s| s)
}

fn hash_sha256<'v, 's>(
    strand: &mut Strand<'v, 's>,
    message: &Value<'v>,
) -> Result<'v, 's, [u8; 32]> {
    let alg = sha256_provider().map_err(|s| bcrypt_err(strand, s, "failed to open CNG SHA-256"))?;
    let mut object = vec![0u8; alg.object_len];
    let mut handle: BCRYPT_HASH_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptCreateHash(
            alg.handle,
            &mut handle,
            object.as_mut_ptr(),
            object.len() as u32,
            ptr::null(),
            0,
            0,
        )
    };
    if status < 0 {
        return Err(bcrypt_err(strand, status, "failed to create SHA-256 hash"));
    }
    let guard = HashGuard {
        handle,
        _object: object,
    };
    let hash_bytes = |data: &[u8]| -> std::result::Result<(), i32> {
        for chunk in data.chunks(u32::MAX as usize) {
            let status =
                unsafe { BCryptHashData(guard.handle, chunk.as_ptr(), chunk.len() as u32, 0) };
            if status < 0 {
                return Err(status);
            }
        }
        Ok(())
    };
    let res = match message.view(strand.vm()) {
        View::Str(s) => strand.access(|x| hash_bytes(s.as_str(x).as_bytes())),
        View::Bin(b) => strand.access(|x| hash_bytes(b.as_slice(x))),
        _ => return Err(Error::type_error(strand, "expected Str or Bin")),
    };
    if let Err(status) = res {
        return Err(bcrypt_err(strand, status, "failed to hash message"));
    }
    let mut digest = [0u8; 32];
    let status = unsafe { BCryptFinishHash(guard.handle, digest.as_mut_ptr(), 32, 0) };
    if status < 0 {
        return Err(bcrypt_err(strand, status, "failed to finish SHA-256 hash"));
    }
    Ok(digest)
}

fn write_blob_header(buf: &mut [u8], magic: u32) {
    let header = BCRYPT_ECCKEY_BLOB {
        dwMagic: magic,
        cbKey: 32,
    };
    // SAFETY: `header` is a plain-old-data repr(C) struct of two `u32` fields.
    let bytes: [u8; ECC_BLOB_HEADER_LEN] = unsafe { std::mem::transmute(header) };
    buf[..ECC_BLOB_HEADER_LEN].copy_from_slice(&bytes);
}

fn import_public_blob<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: &AsymAlg,
    magic: u32,
    pub_bytes: &[u8; P256_POINT_LEN],
) -> Result<'v, 's, AsymKeyGuard> {
    let mut blob = [0u8; ECC_PUB_BLOB_LEN];
    write_blob_header(&mut blob, magic);
    blob[ECC_BLOB_HEADER_LEN..].copy_from_slice(&pub_bytes[1..]);
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptImportKeyPair(
            alg.0,
            ptr::null_mut(),
            BCRYPT_ECCPUBLIC_BLOB,
            &mut handle,
            blob.as_ptr(),
            blob.len() as u32,
            0,
        )
    };
    if status < 0 {
        return Err(Error::data(
            strand,
            format!("invalid P-256 public key: NTSTATUS {status:#010x}"),
        ));
    }
    Ok(AsymKeyGuard(handle))
}

fn import_private_blob<'v, 's>(
    strand: &mut Strand<'v, 's>,
    alg: &AsymAlg,
    magic: u32,
    pub_bytes: &[u8; P256_POINT_LEN],
    scalar: &[u8; P256_SCALAR_LEN],
) -> Result<'v, 's, AsymKeyGuard> {
    let mut blob = Zeroizing::new([0u8; ECC_PRIV_BLOB_LEN]);
    write_blob_header(&mut *blob, magic);
    blob[ECC_BLOB_HEADER_LEN..ECC_BLOB_HEADER_LEN + 64].copy_from_slice(&pub_bytes[1..]);
    blob[ECC_BLOB_HEADER_LEN + 64..].copy_from_slice(scalar);
    let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
    let status = unsafe {
        BCryptImportKeyPair(
            alg.0,
            ptr::null_mut(),
            BCRYPT_ECCPRIVATE_BLOB,
            &mut handle,
            blob.as_ptr(),
            blob.len() as u32,
            0,
        )
    };
    if status < 0 {
        return Err(Error::data(
            strand,
            format!("invalid P-256 private key: NTSTATUS {status:#010x}"),
        ));
    }
    Ok(AsymKeyGuard(handle))
}

fn normalize_public_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    bytes: &[u8],
) -> Result<'v, 's, [u8; P256_POINT_LEN]> {
    match (bytes.len(), bytes.first().copied()) {
        (P256_POINT_LEN, Some(0x04)) | (P256_COMPRESSED_POINT_LEN, Some(0x02 | 0x03)) => {
            // Validate both uncompressed and compressed points via `p256`:
            // Wine's BCryptImportKeyPair does not reject off-curve uncompressed points.
            p256_util::normalize_public_key(bytes)
                .ok_or_else(|| Error::data(strand, "invalid P-256 public key"))
        }
        _ => Err(Error::data(
            strand,
            "P-256 public key must be a 65-byte uncompressed (0x04) or 33-byte compressed (0x02/0x03) SEC1 point",
        )),
    }
}

pub(crate) struct InnerPublicKey {
    key: AsymKeyGuard,
    bytes: [u8; P256_POINT_LEN],
}

pub(crate) struct InnerPrivateKey {
    key: AsymKeyGuard,
    scalar: [u8; P256_SCALAR_LEN],
    public_bytes: [u8; P256_POINT_LEN],
}

impl Drop for InnerPrivateKey {
    fn drop(&mut self) {
        self.scalar.zeroize();
    }
}

impl InnerPublicKey {
    pub(crate) async fn from_bytes<'v, 's>(
        strand: &mut Strand<'v, 's>,
        bytes: &[u8],
    ) -> Result<'v, 's, Self> {
        let canonical = normalize_public_bytes(strand, bytes)?;
        let alg = ecdsa_provider()
            .map_err(|s| bcrypt_err(strand, s, "failed to open CNG ECDSA_P256 provider"))?;
        let key = import_public_blob(strand, alg, BCRYPT_ECDSA_PUBLIC_P256_MAGIC, &canonical)?;
        Ok(Self {
            key,
            bytes: canonical,
        })
    }

    pub(crate) fn as_bytes(&self) -> &[u8; P256_POINT_LEN] {
        &self.bytes
    }

    pub(crate) async fn verify<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
        signature: [u8; P256_SIG_LEN],
    ) -> Result<'v, 's, bool> {
        let digest = hash_sha256(strand, message)?;
        let status = unsafe {
            BCryptVerifySignature(
                self.key.0,
                ptr::null(),
                digest.as_ptr(),
                digest.len() as u32,
                signature.as_ptr(),
                signature.len() as u32,
                0,
            )
        };
        if status == STATUS_INVALID_SIGNATURE {
            return Ok(false);
        }
        if status < 0 {
            return Err(bcrypt_err(
                strand,
                status,
                "failed to verify P-256 signature",
            ));
        }
        Ok(true)
    }
}

impl InnerPrivateKey {
    pub(crate) async fn from_scalar<'v, 's>(
        strand: &mut Strand<'v, 's>,
        scalar: &mut [u8; P256_SCALAR_LEN],
        expected_pub: Option<[u8; P256_POINT_LEN]>,
    ) -> Result<'v, 's, Self> {
        if !is_valid_p256_scalar(scalar) {
            scalar.zeroize();
            return Err(Error::data(
                strand,
                "P-256 private scalar is out of range (must satisfy 1 <= d < n)",
            ));
        }
        let public_bytes = match p256_util::public_key_from_scalar(scalar) {
            Some(pub_key) => pub_key,
            None => {
                scalar.zeroize();
                return Err(Error::data(strand, "invalid P-256 private scalar"));
            }
        };
        if let Some(expected) = expected_pub
            && !bool::from(public_bytes.ct_eq(&expected))
        {
            scalar.zeroize();
            return Err(Error::data(
                strand,
                "public key in encoded private key does not match private scalar",
            ));
        }
        let alg = ecdsa_provider()
            .map_err(|s| bcrypt_err(strand, s, "failed to open CNG ECDSA_P256 provider"))?;
        let key = import_private_blob(
            strand,
            alg,
            BCRYPT_ECDSA_PRIVATE_P256_MAGIC,
            &public_bytes,
            scalar,
        )
        .inspect_err(|_| scalar.zeroize())?;
        let own_scalar = *scalar;
        scalar.zeroize();
        Ok(Self {
            key,
            scalar: own_scalar,
            public_bytes,
        })
    }

    pub(crate) async fn generate<'v, 's>(strand: &mut Strand<'v, 's>) -> Result<'v, 's, Self> {
        let alg = ecdsa_provider()
            .map_err(|s| bcrypt_err(strand, s, "failed to open CNG ECDSA_P256 provider"))?;
        let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
        let status = unsafe { BCryptGenerateKeyPair(alg.0, &mut handle, 256, 0) };
        if status < 0 {
            return Err(bcrypt_err(strand, status, "failed to generate P-256 key"));
        }
        let key = AsymKeyGuard(handle);
        let status = unsafe { BCryptFinalizeKeyPair(key.0, 0) };
        if status < 0 {
            return Err(bcrypt_err(strand, status, "failed to finalize P-256 key"));
        }
        let mut blob = Zeroizing::new([0u8; ECC_PRIV_BLOB_LEN]);
        let mut exported_len: u32 = 0;
        let status = unsafe {
            BCryptExportKey(
                key.0,
                ptr::null_mut(),
                BCRYPT_ECCPRIVATE_BLOB,
                blob.as_mut_ptr(),
                blob.len() as u32,
                &mut exported_len,
                0,
            )
        };
        if status < 0 || exported_len as usize != ECC_PRIV_BLOB_LEN {
            return Err(bcrypt_err(strand, status, "failed to export P-256 key"));
        }
        let mut public_bytes = [0u8; P256_POINT_LEN];
        public_bytes[0] = 0x04;
        public_bytes[1..].copy_from_slice(&blob[ECC_BLOB_HEADER_LEN..ECC_BLOB_HEADER_LEN + 64]);
        let mut scalar = [0u8; P256_SCALAR_LEN];
        scalar.copy_from_slice(&blob[ECC_BLOB_HEADER_LEN + 64..]);
        Ok(Self {
            key,
            scalar,
            public_bytes,
        })
    }

    pub(crate) fn public_key(&self) -> InnerPublicKey {
        // Re-import the validated uncompressed point since CNG handles cannot be cloned directly.
        let alg = ecdsa_provider().expect("ECDSA_P256 provider already opened");
        let mut blob = [0u8; ECC_PUB_BLOB_LEN];
        write_blob_header(&mut blob, BCRYPT_ECDSA_PUBLIC_P256_MAGIC);
        blob[ECC_BLOB_HEADER_LEN..].copy_from_slice(&self.public_bytes[1..]);
        let mut handle: BCRYPT_KEY_HANDLE = ptr::null_mut();
        let status = unsafe {
            BCryptImportKeyPair(
                alg.0,
                ptr::null_mut(),
                BCRYPT_ECCPUBLIC_BLOB,
                &mut handle,
                blob.as_ptr(),
                blob.len() as u32,
                0,
            )
        };
        assert!(
            status >= 0,
            "re-importing validated P-256 public key failed: {status:#010x}"
        );
        InnerPublicKey {
            key: AsymKeyGuard(handle),
            bytes: self.public_bytes,
        }
    }

    pub(crate) fn public_key_bytes(&self) -> [u8; P256_POINT_LEN] {
        self.public_bytes
    }

    pub(crate) fn as_bytes(&self) -> &[u8; P256_SCALAR_LEN] {
        &self.scalar
    }

    pub(crate) async fn sign<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        message: &Value<'v>,
    ) -> Result<'v, 's, [u8; P256_SIG_LEN]> {
        let digest = hash_sha256(strand, message)?;
        let mut sig = [0u8; P256_SIG_LEN];
        let mut result_len: u32 = 0;
        let status = unsafe {
            BCryptSignHash(
                self.key.0,
                ptr::null(),
                digest.as_ptr(),
                digest.len() as u32,
                sig.as_mut_ptr(),
                sig.len() as u32,
                &mut result_len,
                0,
            )
        };
        if status < 0 {
            return Err(bcrypt_err(strand, status, "failed to sign message"));
        }
        if result_len as usize != P256_SIG_LEN {
            return Err(Error::runtime(
                strand,
                "P-256 signature has unexpected length",
            ));
        }
        Ok(sig)
    }

    pub(crate) async fn shared_secret<'v, 's>(
        &self,
        strand: &mut Strand<'v, 's>,
        peer: &InnerPublicKey,
    ) -> Result<'v, 's, Zeroizing<[u8; P256_SCALAR_LEN]>> {
        let alg = ecdh_provider()
            .map_err(|s| bcrypt_err(strand, s, "failed to open CNG ECDH_P256 provider"))?;
        let priv_key = import_private_blob(
            strand,
            alg,
            BCRYPT_ECDH_PRIVATE_P256_MAGIC,
            &self.public_bytes,
            &self.scalar,
        )?;
        let peer_key = import_public_blob(strand, alg, BCRYPT_ECDH_PUBLIC_P256_MAGIC, &peer.bytes)?;
        let mut secret_handle: BCRYPT_SECRET_HANDLE = ptr::null_mut();
        let status =
            unsafe { BCryptSecretAgreement(priv_key.0, peer_key.0, &mut secret_handle, 0) };
        if status < 0 {
            return Err(bcrypt_err(
                strand,
                status,
                "failed to perform P-256 ECDH key agreement",
            ));
        }
        let secret = SecretGuard(secret_handle);
        let mut raw = Zeroizing::new([0u8; P256_SCALAR_LEN]);
        let mut result_len: u32 = 0;
        let status = unsafe {
            BCryptDeriveKey(
                secret.0,
                BCRYPT_KDF_RAW_SECRET,
                ptr::null(),
                raw.as_mut_ptr(),
                raw.len() as u32,
                &mut result_len,
                0,
            )
        };
        if status < 0 || result_len as usize != P256_SCALAR_LEN {
            return Err(bcrypt_err(
                strand,
                status,
                "failed to derive P-256 shared secret",
            ));
        }
        // CNG's BCRYPT_KDF_RAW_SECRET returns the x-coordinate in little-endian order.
        raw.reverse();
        Ok(raw)
    }
}
