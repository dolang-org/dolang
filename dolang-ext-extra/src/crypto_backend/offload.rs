//! CPU-bound offloading primitives, policy thresholds, and `KeySlot<T>`.
//!
//! On native targets, CPU-intensive cryptographic operations are dispatched to
//! Tokio's blocking thread pool via [`offload`] when a Tokio runtime is active,
//! falling back to inline execution otherwise. On `wasm32-unknown-unknown`,
//! [`offload`] compiles down to direct synchronous invocation (all
//! `SubtleCrypto` calls are already asynchronous JS Promises).

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use std::sync::{Arc, Mutex, TryLockError};

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use dolang::runtime::BYTE_STREAM_CHUNK_SIZE;
use dolang::runtime::{Error, Result, Strand};

use crate::crypto::error::auth_error;

/// Byte-length threshold at or above which bulk linear-time operations
/// (AES-GCM, HMAC, HKDF, and message hashing for RSA/P-256/Ed25519 sign/verify)
/// offload to the blocking pool on native targets.
///
/// Matches [`BYTE_STREAM_CHUNK_SIZE`] (64 KiB) used by `digest`.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) const BYTE_OFFLOAD_THRESHOLD: usize = BYTE_STREAM_CHUNK_SIZE;

/// Effective iteration threshold (`iterations * ceil(out_len / hash_len)`) at
/// or above which PBKDF2 offloads to the blocking pool on native targets.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) const PBKDF2_OFFLOAD_THRESHOLD: u64 = 1_000;

/// Returns `true` if a linear-time operation over `len` bytes should offload on
/// native targets.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[inline]
pub(crate) const fn should_offload_bytes(len: usize) -> bool {
    len >= BYTE_OFFLOAD_THRESHOLD
}

/// Returns `true` if a PBKDF2 derivation should offload on native targets.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
#[inline]
pub(crate) fn should_offload_pbkdf2(
    hash_output_len: usize,
    input_len: usize,
    iterations: u32,
    out_len: usize,
) -> bool {
    let blocks = out_len.div_ceil(hash_output_len) as u64;
    let effective_iters = u64::from(iterations).saturating_mul(blocks);
    effective_iters >= PBKDF2_OFFLOAD_THRESHOLD || should_offload_bytes(input_len)
}

/// Runs `f` on the Tokio blocking thread pool on native targets when a Tokio
/// Runs `f` on Tokio's blocking thread pool when a Tokio runtime is active, or
/// inline otherwise.
///
/// If `f` panics on the blocking pool, the panic is resumed on the calling
/// thread. If the blocking task is cancelled (e.g. during runtime shutdown),
/// returns a runtime [`BackendError`].
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) async fn offload<F, R>(f: F) -> BackendResult<R>
where
    F: FnOnce() -> BackendResult<R> + Send + 'static,
    R: Send + 'static,
{
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return f();
    };
    match runtime.spawn_blocking(f).await {
        Ok(res) => res,
        Err(err) if err.is_panic() => std::panic::resume_unwind(err.into_panic()),
        Err(_) => Err(BackendError::runtime("crypto blocking task cancelled")),
    }
}

/// Runs `f` synchronously inline on `wasm32-unknown-unknown`, where there is no
/// blocking thread pool and `SubtleCrypto` calls are already async JS Promises.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
#[allow(dead_code)]
pub(crate) async fn offload<F, R>(f: F) -> BackendResult<R>
where
    F: FnOnce() -> BackendResult<R>,
{
    f()
}

/// `Send + 'static` error returned by synchronous backend cores so they
/// can run inside [`offload`] without holding `&mut Strand`.
#[allow(dead_code)]
#[derive(Debug)]
pub(crate) enum BackendError {
    Runtime(String),
    Data(String),
    Value(String),
    Auth(String),
    #[cfg(target_os = "windows")]
    AuthNtStatus(String, i32),
    #[cfg(target_os = "windows")]
    NtStatus(String, i32),
    #[cfg(target_os = "windows")]
    DataNtStatus(String, i32),
    Unsupported(String),
}

impl From<crate::crypto::key_format::KeyDecodeError> for BackendError {
    fn from(err: crate::crypto::key_format::KeyDecodeError) -> Self {
        match err {
            crate::crypto::key_format::KeyDecodeError::Data(msg) => Self::Data(msg),
            crate::crypto::key_format::KeyDecodeError::Unsupported(msg) => Self::Unsupported(msg),
        }
    }
}

#[allow(dead_code)]
impl BackendError {
    pub(crate) fn runtime(msg: impl Into<String>) -> Self {
        Self::Runtime(msg.into())
    }

    pub(crate) fn data(msg: impl Into<String>) -> Self {
        Self::Data(msg.into())
    }

    pub(crate) fn value(msg: impl Into<String>) -> Self {
        Self::Value(msg.into())
    }

    pub(crate) fn auth(msg: impl Into<String>) -> Self {
        Self::Auth(msg.into())
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn auth_ntstatus(msg: impl Into<String>, status: i32) -> Self {
        Self::AuthNtStatus(msg.into(), status)
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn ntstatus(msg: impl Into<String>, status: i32) -> Self {
        Self::NtStatus(msg.into(), status)
    }

    #[cfg(target_os = "windows")]
    pub(crate) fn data_ntstatus(msg: impl Into<String>, status: i32) -> Self {
        Self::DataNtStatus(msg.into(), status)
    }

    pub(crate) fn into_error<'v, 's>(self, strand: &mut Strand<'v, 's>) -> Error<'v, 's> {
        #[cfg(target_os = "windows")]
        use dolang_ext_shell::ErrorExt as _;
        #[cfg(target_os = "windows")]
        use dolang_vfs::error::{Error as VfsError, ErrorKind, SystemCode};

        match self {
            Self::Runtime(msg) => Error::runtime(strand, msg),
            Self::Data(msg) => Error::data(strand, msg),
            Self::Value(msg) => Error::value(strand, msg),
            Self::Auth(msg) => auth_error(strand, msg),
            #[cfg(target_os = "windows")]
            Self::AuthNtStatus(msg, status) => {
                crate::crypto::error::auth_error_with_ntstatus(strand, msg, status)
            }
            #[cfg(target_os = "windows")]
            Self::NtStatus(msg, status) => {
                VfsError::from_system_code_with_message(SystemCode::NtStatus(status as u32), msg)
                    .into_sys(strand)
            }
            #[cfg(target_os = "windows")]
            Self::DataNtStatus(msg, status) => VfsError::new(ErrorKind::InvalidData, msg)
                .with_system_code(SystemCode::NtStatus(status as u32))
                .into_sys(strand),
            Self::Unsupported(msg) => Error::unsupported(strand, msg),
        }
    }

    /// Converts this backend error into an [`std::io::Error`], preserving
    /// native `NTSTATUS` codes on Windows so `AsyncWrite` callers (such as
    /// `io.copy` into `crypto.hmac.State`) surface them as `sys.Error`.
    pub(crate) fn into_io_error(self) -> std::io::Error {
        #[cfg(target_os = "windows")]
        use dolang_vfs::error::{Error as VfsError, ErrorKind, SystemCode};

        match self {
            Self::Runtime(msg) => std::io::Error::other(msg),
            Self::Data(msg) | Self::Auth(msg) => {
                std::io::Error::new(std::io::ErrorKind::InvalidData, msg)
            }
            Self::Value(msg) => std::io::Error::new(std::io::ErrorKind::InvalidInput, msg),
            #[cfg(target_os = "windows")]
            Self::AuthNtStatus(msg, status) | Self::DataNtStatus(msg, status) => {
                VfsError::new(ErrorKind::InvalidData, msg)
                    .with_system_code(SystemCode::NtStatus(status as u32))
                    .into_io_error()
            }
            #[cfg(target_os = "windows")]
            Self::NtStatus(msg, status) => {
                VfsError::from_system_code_with_message(SystemCode::NtStatus(status as u32), msg)
                    .into_io_error()
            }
            Self::Unsupported(msg) => std::io::Error::new(std::io::ErrorKind::Unsupported, msg),
        }
    }
}

/// Convenience alias for synchronous backend results.
pub(crate) type BackendResult<T> = std::result::Result<T, BackendError>;

/// Cancellation-safe container for an asymmetric backend key handle stored
/// inside a GC object.
///
/// On native targets, wraps `T` in `Arc<Mutex<T>>`, which only requires
/// `T: Send + 'static` (never `Sync`). Callers hold a GC `borrow_mut` across
/// [`KeySlot::offload`] so concurrent operations on the same key automatically
/// fail with `ConflictError`; if the awaiting strand is interrupted, the
/// detached blocking task still drops its `MutexGuard` cleanly without losing
/// the key, and `try_lock` returns `ConflictError` in the narrow window until
/// it finishes.
///
/// On `wasm32-unknown-unknown`, compiles down to a zero-cost wrapper around
/// `T` with no `Send` bound.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
pub(crate) struct KeySlot<T: Send + 'static>(Arc<Mutex<T>>);

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
impl<T: Send + 'static> KeySlot<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Arc::new(Mutex::new(value)))
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }

    /// Runs `f` inline with `&T`. Returns `ConflictError` if a detached
    /// blocking task from a cancelled strand is still holding the lock.
    pub(crate) fn try_with<'v, 's, R>(
        &self,
        strand: &mut Strand<'v, 's>,
        f: impl FnOnce(&T) -> R,
    ) -> Result<'v, 's, R> {
        match self.0.try_lock() {
            Ok(guard) => Ok(f(&guard)),
            Err(TryLockError::WouldBlock) => Err(Error::conflict_msg(
                strand,
                "crypto key is currently in use",
            )),
            Err(TryLockError::Poisoned(_)) => {
                Err(Error::runtime(strand, "crypto key lock poisoned"))
            }
        }
    }

    /// Runs `f` inline with `strand` and `&T`.
    pub(crate) fn try_with_strand<'v, 's, R>(
        &self,
        strand: &mut Strand<'v, 's>,
        f: impl FnOnce(&mut Strand<'v, 's>, &T) -> Result<'v, 's, R>,
    ) -> Result<'v, 's, R> {
        match self.0.try_lock() {
            Ok(guard) => f(strand, &guard),
            Err(TryLockError::WouldBlock) => Err(Error::conflict_msg(
                strand,
                "crypto key is currently in use",
            )),
            Err(TryLockError::Poisoned(_)) => {
                Err(Error::runtime(strand, "crypto key lock poisoned"))
            }
        }
    }

    /// Runs `f` on the blocking pool with `&T`.
    ///
    /// Taking `&mut self` requires callers to hold `this.borrow_mut(strand)?`
    /// across the `.await`, so concurrent accesses from other strands fail
    /// immediately with `ConflictError`.
    pub(crate) async fn offload<'v, 's, F, R>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        f: F,
    ) -> Result<'v, 's, R>
    where
        F: FnOnce(&T) -> BackendResult<R> + Send + 'static,
        R: Send + 'static,
    {
        // Fast check before spawning in case a detached task from a prior
        // interrupted strand is still finishing.
        match self.0.try_lock() {
            Ok(_guard) => {}
            Err(TryLockError::WouldBlock) => {
                return Err(Error::conflict_msg(
                    strand,
                    "crypto key is currently in use",
                ));
            }
            Err(TryLockError::Poisoned(_)) => {
                return Err(Error::runtime(strand, "crypto key lock poisoned"));
            }
        }
        let arc = Arc::clone(&self.0);
        offload(move || {
            let guard = arc
                .lock()
                .map_err(|_| BackendError::runtime("crypto key lock poisoned"))?;
            f(&guard)
        })
        .await
        .map_err(|e| e.into_error(strand))
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub(crate) struct KeySlot<T>(T);

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
impl<T> KeySlot<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(value)
    }

    pub(crate) fn ptr_eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }

    pub(crate) fn get(&self) -> &T {
        &self.0
    }

    pub(crate) fn try_with<'v, 's, R>(
        &self,
        _strand: &mut Strand<'v, 's>,
        f: impl FnOnce(&T) -> R,
    ) -> Result<'v, 's, R> {
        Ok(f(&self.0))
    }

    pub(crate) fn try_with_strand<'v, 's, R>(
        &self,
        strand: &mut Strand<'v, 's>,
        f: impl FnOnce(&mut Strand<'v, 's>, &T) -> Result<'v, 's, R>,
    ) -> Result<'v, 's, R> {
        f(strand, &self.0)
    }
}
