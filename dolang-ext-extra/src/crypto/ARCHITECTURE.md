# Crypto Extension Architecture

The `crypto` extension is split into two layers:

- `dolang-ext-extra/src/crypto/`: Do-facing types, argument validation, key
  serialization (`key_format`), HPKE framing (`x25519`), streaming state
  (`hmac`), and cross-platform pure-Rust primitives (`argon2`).
- `dolang-ext-extra/src/crypto_backend/`: Platform-specific cryptographic
  primitives selected at compile time (`openssl` on Unix, `cryptokit` on macOS,
  `cng` on Windows, `js` / `SubtleCrypto` on `wasm32-unknown-unknown`), plus
  shared offloading primitives in `crypto_backend::offload`.

## CPU-Bound Offloading Policy

All Do-facing crypto entry points are `async fn` so that `SubtleCrypto`
Promises on Wasm and Tokio blocking-pool dispatches on native targets share one
uniform API. On native targets, `crypto_backend::offload::offload` dispatches
work to `tokio::runtime::Handle::try_current().spawn_blocking(...)` and falls
back to inline execution when no Tokio runtime is active. On
`wasm32-unknown-unknown`, `offload` compiles down to direct synchronous
invocation for any code not already awaiting a JS Promise.

Operations are grouped into four tiers on native targets:

1. **Always offload**: Unconditionally expensive or unbounded work —
   `crypto.rsa.PrivateKey.generate`, RSA private key import
   (`from_components`, `from_openssh`), `crypto.rsa.PrivateKey.sign`,
   `crypto.argon2.{derive, hash, verify}`, and internal `bcrypt-pbkdf`
   encrypted OpenSSH private key import/export in `key_format`, regardless of
   parameters.
2. **Iteration-thresholded**: `crypto.pbkdf2` (including internal PBES2
   encrypted PKCS#8 import and export in `key_format`) offloads when
   `iterations * ceil(out_len / hash_len) >= PBKDF2_OFFLOAD_THRESHOLD` (1,000)
   or `password.len() + salt.len() >= BYTE_OFFLOAD_THRESHOLD` (64 KiB).
3. **Byte-size-thresholded (`>= BYTE_OFFLOAD_THRESHOLD`, 64 KiB)**: Bulk
   linear-time operations matching `BYTE_STREAM_CHUNK_SIZE` in `digest` —
   `crypto.aes_cbc`, `crypto.aes_ctr`, `crypto.aes_gcm` (and indirectly
   `crypto.x25519` `seal`/`open`), `crypto.hkdf`, `crypto.hmac` (one-shot and
   streaming `State`), and message hashing for `crypto.rsa.PublicKey.verify`,
   `crypto.p256.{sign, verify}`, and `crypto.ed25519.{sign, verify}`. Below 64
   KiB, these run inline and zero-copy via `Strand::access`.
4. **Always inline**: Fast fixed-size operations (~1–150 µs) where thread-pool
   dispatch overhead would dominate — `p256`/`ed25519`/`x25519` key generation,
   import, and `shared_secret`; `rsa` public key import, `bits`, unencrypted
   `export`, and `public_key`; `aes_cbc.Key.generate`, `aes_ctr.Key.generate`,
   and `aes_gcm.Key.generate`; `x509.Certificate` and `x509.Csr` parsing,
   metadata inspection, `export`, `fingerprint`, DER construction, signature
   verification, and Ed25519/P-256 signing (RSA certificate and CSR signing
   offload via `crypto.rsa`; all `x509` signing/hashing/verification entry
   points remain `async` for `SubtleCrypto` on Wasm); and `constant_time_eq`.

## Key Ownership, `Send` Invariants, and `ConflictError`

Platform key handles differ in thread-safety guarantees: OpenSSL `PKey` is
`Send + Sync`, whereas Windows CNG `BCRYPT_KEY_HANDLE` (`AsymKeyGuard`) is
only `Send` (not `Sync`) and Wasm `web_sys::CryptoKey` is `!Send`.

Asymmetric key objects that can offload (`rsa`, `p256`, `ed25519`) store their
backend handle in the GC object body wrapped in `KeySlot<T>` rather than in the
immutable `Annex`:

- On native targets, `KeySlot<T>` wraps `Arc<Mutex<T>>`, which only requires
  `T: Send + 'static` (never `Sync`).
- Inline and read-only operations hold a shared GC borrow (`this.borrow`),
  allowing concurrent readers and self-comparison (`key == key`, guarded by
  `KeySlot::ptr_eq` to avoid relocking the same mutex).
- Offloaded operations hold a mutable GC borrow (`this.borrow_mut`) across
  `KeySlot::offload(...).await`, so any concurrent operation on the same key
  from another strand automatically fails with `ConflictError` uniformly across
  all native backends.
- Because the handle stays inside `Arc<Mutex<T>>` instead of being taken out of
  an `Option`, interrupting or dropping the awaiting strand never loses the key:
  the detached blocking task finishes and releases its mutex guard, and
  `try_lock` raises `ConflictError` in the narrow window until it completes.
- On Wasm, `KeySlot<T>` is a zero-cost wrapper around `T` with no `Send` bound.

`crypto.hmac.State` is a streaming `Io` writer rather than a key handle, so it
uses `Shared<HmacWriter>` with double-buffered 64 KiB chunk offloading
(mirroring `digest::module::Hashing`), queuing concurrent writers instead of
throwing `ConflictError`.
