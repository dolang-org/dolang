//! Extension registration and dispatch, which ride the RPC protocol and so
//! exist only off the web.

use std::{
    any::{Any, TypeId},
    collections::HashMap,
    fmt,
    future::Future,
    pin::Pin,
    result,
    sync::{Arc, OnceLock},
};

use dolang_rpc::session::{Cite, Gift, InvalidOpaque, OpaqueGuard, OpaqueResource};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::ExtensionSet;
use crate::{
    error::{Error, ErrorKind, Result},
    protocol::CallContext,
};

#[doc(hidden)]
pub mod __private {
    #[allow(unused_imports)]
    pub use linkme;
}

/// A named, versioned VFS extension and its request handler.
///
/// Implement this trait for a zero-sized extension descriptor, then register
/// it with the [`extension!`](crate::extension::extension!) macro. The extension
/// must be linked into both the caller and the server for remote dispatch.
pub trait Extension: Send + Sync + 'static {
    /// Extension request payload.
    type Request: Serialize + for<'de> Deserialize<'de> + Send + 'static;
    /// Extension response payload.
    type Response: Serialize + for<'de> Deserialize<'de> + Send + 'static;

    /// Extension name, used together with [`VERSION`](Self::VERSION) to route requests.
    const NAME: &'static str;
    /// Extension version, used together with [`NAME`](Self::NAME) to route requests.
    const VERSION: u16;
    /// Whether this process has a backend implementation for the extension.
    const AVAILABLE: bool = true;

    /// Handles a single request.
    fn handle(
        &self,
        ctx: &mut ExtContext<'_>,
        request: Self::Request,
    ) -> impl Future<Output = Self::Response> + Send;
}

/// Object-safe, type-erased view of a [`Extension`].
///
/// Generated automatically for every `T: Extension` by a blanket impl;
/// extension authors never implement this directly.
#[doc(hidden)]
pub trait ErasedExtension: Send + Sync + 'static {
    fn name(&self) -> &'static str;
    fn version(&self) -> u16;
    fn available(&self) -> bool;

    fn deserialize_request<'de>(
        &self,
        de: &mut dyn erased_serde::Deserializer<'de>,
    ) -> erased_serde::Result<Box<dyn Any + Send>>;

    fn deserialize_response<'de>(
        &self,
        de: &mut dyn erased_serde::Deserializer<'de>,
    ) -> erased_serde::Result<Box<dyn Any + Send>>;

    fn erase_request<'a>(&self, request: &'a (dyn Any + Send)) -> &'a dyn erased_serde::Serialize;

    fn erase_response<'a>(&self, response: &'a (dyn Any + Send))
    -> &'a dyn erased_serde::Serialize;

    fn dispatch<'a>(
        &'a self,
        ctx: &'a mut ExtContext<'_>,
        request: Box<dyn Any + Send>,
    ) -> Pin<Box<dyn Future<Output = Box<dyn Any + Send>> + Send + 'a>>;
}

impl<T: Extension> ErasedExtension for T {
    fn name(&self) -> &'static str {
        T::NAME
    }

    fn version(&self) -> u16 {
        T::VERSION
    }

    fn available(&self) -> bool {
        T::AVAILABLE
    }

    fn deserialize_request<'de>(
        &self,
        de: &mut dyn erased_serde::Deserializer<'de>,
    ) -> erased_serde::Result<Box<dyn Any + Send>> {
        Ok(Box::new(erased_serde::deserialize::<T::Request>(de)?))
    }

    fn deserialize_response<'de>(
        &self,
        de: &mut dyn erased_serde::Deserializer<'de>,
    ) -> erased_serde::Result<Box<dyn Any + Send>> {
        Ok(Box::new(erased_serde::deserialize::<T::Response>(de)?))
    }

    fn erase_request<'a>(&self, request: &'a (dyn Any + Send)) -> &'a dyn erased_serde::Serialize {
        request
            .downcast_ref::<T::Request>()
            .expect("request type matches the routed extension")
    }

    fn erase_response<'a>(
        &self,
        response: &'a (dyn Any + Send),
    ) -> &'a dyn erased_serde::Serialize {
        response
            .downcast_ref::<T::Response>()
            .expect("response type matches the routed extension")
    }

    fn dispatch<'a>(
        &'a self,
        ctx: &'a mut ExtContext<'_>,
        request: Box<dyn Any + Send>,
    ) -> Pin<Box<dyn Future<Output = Box<dyn Any + Send>> + Send + 'a>> {
        let request = *request
            .downcast::<T::Request>()
            .expect("request type matches the routed extension");
        Box::pin(async move {
            let response = self.handle(ctx, request).await;
            Box::new(response) as Box<dyn Any + Send>
        })
    }
}

/// Registry of linked VFS extensions.
#[doc(hidden)]
#[linkme::distributed_slice]
pub static VFS_EXTENSIONS: [&'static dyn ErasedExtension];

struct Registry {
    capabilities: ExtensionSet,
    handlers: HashMap<(&'static str, u16), &'static dyn ErasedExtension>,
}

static REGISTERED: OnceLock<Result<Registry>> = OnceLock::new();

fn registry() -> Result<&'static Registry> {
    REGISTERED
        .get_or_init(|| {
            let mut handlers = HashMap::new();
            let extensions = VFS_EXTENSIONS.iter().copied();
            for extension in extensions.clone() {
                if handlers
                    .insert((extension.name(), extension.version()), extension)
                    .is_some()
                {
                    return Err(Error::new(
                        ErrorKind::AlreadyExists,
                        format!(
                            "duplicate VFS extension registration: {} version {}",
                            extension.name(),
                            extension.version()
                        ),
                    ));
                }
            }
            let capabilities = ExtensionSet::from_pairs(
                extensions
                    .filter(|extension| extension.available())
                    .map(|extension| (extension.name().to_owned(), extension.version())),
            )?;
            Ok(Registry {
                capabilities,
                handlers,
            })
        })
        .as_ref()
        .map_err(Clone::clone)
}

pub(crate) fn registered() -> Result<&'static ExtensionSet> {
    Ok(&registry()?.capabilities)
}

/// Links a [`Extension`]'s wire codec and, when
/// [`AVAILABLE`](Extension::AVAILABLE), its backend handler.
#[macro_export]
macro_rules! extension {
    ($expr:expr) => {
        #[$crate::extension::__private::linkme::distributed_slice(
            $crate::extension::VFS_EXTENSIONS
        )]
        #[linkme(crate = $crate::extension::__private::linkme)]
        static _VFS_EXTENSION: &'static dyn $crate::extension::ErasedExtension = &$expr;
    };
}

pub use crate::extension;

/// Looks up a registered extension by name and version.
pub(crate) fn lookup(name: &str, version: u16) -> Option<&'static dyn ErasedExtension> {
    registry().ok()?.handlers.get(&(name, version)).copied()
}

// State backing direct (in-process) extension dispatch. Direct dispatch has no
// wire boundary or cooperative cancellation channel; dropping the awaited
// future already cancels the handler, so `cancel_guard` is a passthrough.
#[derive(Default)]
pub(crate) struct DirectContext {
    _private: (),
}

/// Error returned when a request is cancelled inside [`ExtContext::cancel_guard`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("request cancelled")]
pub struct RequestCancelled;

impl From<dolang_rpc::server::RequestCancelled> for RequestCancelled {
    fn from(_: dolang_rpc::server::RequestCancelled) -> Self {
        Self
    }
}

/// Backend-agnostic context passed to [`Extension::handle`].
///
/// Provides the same handle-registration and cancellation-guard interface
/// whether the call runs in-process or over a remote RPC session.
pub struct ExtContext<'a> {
    inner: Inner<'a>,
}

impl fmt::Debug for ExtContext<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.inner {
            Inner::Direct(_) => f
                .debug_struct("ExtContext")
                .field("mode", &"direct")
                .finish(),
            Inner::Remote { native_capable, .. } => f
                .debug_struct("ExtContext")
                .field("mode", &"remote")
                .field("native_capable", native_capable)
                .finish(),
        }
    }
}

enum Inner<'a> {
    Direct(&'a mut DirectContext),
    Remote {
        context: &'a mut CallContext,
        native_capable: bool,
    },
}

impl<'a> ExtContext<'a> {
    pub(crate) fn direct(state: &'a mut DirectContext) -> Self {
        Self {
            inner: Inner::Direct(state),
        }
    }

    pub(crate) fn remote(context: &'a mut CallContext, native_capable: bool) -> Self {
        Self {
            inner: Inner::Remote {
                context,
                native_capable,
            },
        }
    }

    /// Whether the peer's transport can carry native OS handles as
    /// out-of-band attachments (see [`ExtOsHandle`]).
    ///
    /// Always `false` for direct (in-process) dispatch — there is no wire
    /// boundary to cross, so [`register`](Self::register) already produces a
    /// zero-cost handle and there is nothing to gain from a native handle.
    pub fn native_capable(&self) -> bool {
        match &self.inner {
            Inner::Direct(_) => false,
            Inner::Remote { native_capable, .. } => *native_capable,
        }
    }

    /// Runs an operation that can observe request cancellation without
    /// dropping the handler.
    ///
    /// On a remote session this cooperatively signals cancellation requested
    /// by the peer. In direct (in-process) dispatch it is a passthrough;
    /// callers cancel by dropping the future.
    pub async fn cancel_guard<T, F>(&mut self, operation: F) -> result::Result<T, RequestCancelled>
    where
        F: for<'b> AsyncFnOnce(&'b mut ExtContext<'b>) -> T,
    {
        match &mut self.inner {
            Inner::Direct(state) => {
                let mut ctx = ExtContext::direct(state);
                Ok(operation(&mut ctx).await)
            }
            Inner::Remote {
                context,
                native_capable,
            } => {
                let native_capable = *native_capable;
                context
                    .cancel_guard(async move |context| {
                        let mut ctx = ExtContext::remote(context, native_capable);
                        operation(&mut ctx).await
                    })
                    .await
                    .map_err(RequestCancelled::from)
            }
        }
    }

    /// Registers a value in the session's opaque-object table, returning a
    /// handle that can cross the wire (when remote) and be redeemed with
    /// [`acquire`](Self::acquire)/[`unregister`](Self::unregister).
    ///
    /// The result is an [`ExtGift`], which belongs in a wire position that
    /// hands the peer a reference. The peer names it back with
    /// [`ExtGift::cite`], and only the resulting [`ExtCite`] can be acquired.
    ///
    /// # Panics
    ///
    /// In remote mode, if a different concrete type has already been
    /// registered under `T::Marker` on this session: a marker must name
    /// exactly one resource type, since it is the only type information that
    /// crosses the wire.
    pub fn register<T: ExtResource>(&self, value: T) -> ExtGift<T::Marker> {
        match &self.inner {
            Inner::Direct(_) => ExtGift(GiftRepr::Direct(Arc::new(value))),
            Inner::Remote { context, .. } => {
                ExtGift(GiftRepr::Remote(context.register(Wrap(value))))
            }
        }
    }

    /// Resolves a citation of a handle previously returned by
    /// [`register`](Self::register).
    pub fn acquire<T: ExtResource>(
        &self,
        handle: ExtCite<T::Marker>,
    ) -> result::Result<ExtGuard<T>, InvalidHandle> {
        match (&self.inner, handle.0) {
            (Inner::Direct(_), CiteRepr::Direct(value)) => {
                if (*value).type_id() != TypeId::of::<T>() {
                    return Err(InvalidHandle);
                }
                Ok(ExtGuard(GuardRepr::Direct(
                    value.downcast::<T>().map_err(|_| InvalidHandle)?,
                )))
            }
            (Inner::Remote { context, .. }, CiteRepr::Remote(cite)) => Ok(ExtGuard(
                GuardRepr::Remote(context.acquire::<Wrap<T>>(cite)?),
            )),
            _ => Err(InvalidHandle),
        }
    }

    /// Removes a handle previously returned by [`register`](Self::register),
    /// returning the stored value if this was the last reference to it.
    pub fn unregister<T: ExtResource>(
        &self,
        handle: ExtCite<T::Marker>,
    ) -> result::Result<Option<T>, InvalidHandle> {
        match (&self.inner, handle.0) {
            (Inner::Direct(_), CiteRepr::Direct(value)) => {
                if (*value).type_id() != TypeId::of::<T>() {
                    return Err(InvalidHandle);
                }
                let value = value.downcast::<T>().map_err(|_| InvalidHandle)?;
                Ok(Arc::try_unwrap(value).ok())
            }
            (Inner::Remote { context, .. }, CiteRepr::Remote(cite)) => {
                Ok(context.unregister::<Wrap<T>>(cite)?.map(|w| w.0))
            }
            _ => Err(InvalidHandle),
        }
    }
}

/// A value that can be registered in an extension's opaque-object table via
/// [`ExtContext::register`].
pub trait ExtResource: Send + Sync + 'static {
    /// A trivial type naming this resource on the wire. It must name only
    /// this one — see [`ExtContext::register`].
    type Marker: 'static;
}

// Adapter bridging `ExtResource` to `dolang_rpc::session::OpaqueResource`.
struct Wrap<T>(T);

impl<T: ExtResource> OpaqueResource for Wrap<T> {
    type Marker = T::Marker;
}

/// A handle to a value registered via [`ExtContext::register`], in a wire
/// position that grants the peer a reference to it.
pub struct ExtGift<M: 'static>(GiftRepr<M>);

/// A handle to a value registered via [`ExtContext::register`], in a wire
/// position that cites a reference the receiver has already granted.
/// Produced by [`ExtGift::cite`].
pub struct ExtCite<M: 'static>(CiteRepr<M>);

impl<M: 'static> fmt::Debug for ExtGift<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            GiftRepr::Direct(_) => f.debug_tuple("ExtGift::Direct").finish_non_exhaustive(),
            GiftRepr::Remote(gift) => f.debug_tuple("ExtGift::Remote").field(gift).finish(),
        }
    }
}

impl<M: 'static> fmt::Debug for ExtCite<M> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            CiteRepr::Direct(_) => f.debug_tuple("ExtCite::Direct").finish_non_exhaustive(),
            CiteRepr::Remote(cite) => f.debug_tuple("ExtCite::Remote").field(cite).finish(),
        }
    }
}

enum GiftRepr<M: 'static> {
    Direct(Arc<dyn Any + Send + Sync>),
    Remote(Gift<M>),
}

enum CiteRepr<M: 'static> {
    Direct(Arc<dyn Any + Send + Sync>),
    Remote(Cite<M>),
}

impl<M> ExtGift<M> {
    /// Names this resource back to the endpoint that owns it, for a wire
    /// position that must not transfer a reference.
    ///
    /// # Panics
    ///
    /// In remote mode, panics if this endpoint is itself the owner.
    pub fn cite(&self) -> ExtCite<M> {
        match &self.0 {
            GiftRepr::Direct(value) => ExtCite(CiteRepr::Direct(value.clone())),
            GiftRepr::Remote(gift) => ExtCite(CiteRepr::Remote(gift.cite())),
        }
    }
}

/// Both handles are the same value in different wire positions, so everything
/// that does not touch the wire is identical between them.
macro_rules! ext_handle {
    ($name:ident, $repr:ident) => {
        impl<M> Clone for $name<M> {
            fn clone(&self) -> Self {
                match &self.0 {
                    $repr::Direct(value) => Self($repr::Direct(value.clone())),
                    $repr::Remote(handle) => Self($repr::Remote(handle.clone())),
                }
            }
        }

        impl<M: 'static> Serialize for $name<M> {
            fn serialize<S: Serializer>(&self, serializer: S) -> result::Result<S::Ok, S::Error> {
                match &self.0 {
                    $repr::Remote(handle) => handle.serialize(serializer),
                    $repr::Direct(_) => Err(serde::ser::Error::custom(
                        "cannot serialize a direct-mode extension handle",
                    )),
                }
            }
        }
    };
}

ext_handle!(ExtGift, GiftRepr);
ext_handle!(ExtCite, CiteRepr);

impl<'de, M: 'static> Deserialize<'de> for ExtGift<M> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> result::Result<Self, D::Error> {
        Gift::<M>::deserialize(deserializer).map(|gift| Self(GiftRepr::Remote(gift)))
    }
}

impl<'de, M: 'static> Deserialize<'de> for ExtCite<M> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> result::Result<Self, D::Error> {
        Cite::<M>::deserialize(deserializer).map(|cite| Self(CiteRepr::Remote(cite)))
    }
}

/// A retained, typed handle acquired via [`ExtContext::acquire`].
pub struct ExtGuard<T>(GuardRepr<T>);

impl<T> fmt::Debug for ExtGuard<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            GuardRepr::Direct(_) => f.debug_tuple("ExtGuard::Direct").finish_non_exhaustive(),
            GuardRepr::Remote(_) => f.debug_tuple("ExtGuard::Remote").finish_non_exhaustive(),
        }
    }
}

enum GuardRepr<T> {
    Direct(Arc<T>),
    Remote(OpaqueGuard<Wrap<T>>),
}

impl<T> std::ops::Deref for ExtGuard<T> {
    type Target = T;
    fn deref(&self) -> &T {
        match &self.0 {
            GuardRepr::Direct(value) => value,
            GuardRepr::Remote(guard) => &guard.deref().0,
        }
    }
}

/// Error returned when an [`ExtGift`]/[`ExtCite`] does not refer to a live,
/// correctly-typed value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, thiserror::Error)]
#[error("invalid extension handle")]
pub struct InvalidHandle;

impl From<InvalidOpaque> for InvalidHandle {
    fn from(_: InvalidOpaque) -> Self {
        InvalidHandle
    }
}

/// A native OS handle carried as an out-of-band attachment on the wire.
///
/// Constructing or consuming one never requires an [`ExtContext`]; encoding
/// one should be gated by [`ExtContext::native_capable`] first.
pub struct ExtOsHandle(dolang_rpc::handle::OsHandle);

impl fmt::Debug for ExtOsHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ExtOsHandle(..)")
    }
}

impl ExtOsHandle {
    /// Wraps a native handle for an extension request or response.
    #[cfg(unix)]
    pub fn new(handle: std::os::fd::OwnedFd) -> Self {
        Self(dolang_rpc::handle::OsHandle::new(handle))
    }

    /// Wraps a native handle for an extension request or response.
    #[cfg(windows)]
    pub fn new(handle: std::os::windows::io::OwnedHandle) -> Self {
        Self(dolang_rpc::handle::OsHandle::new(handle))
    }

    /// Returns the wrapped native handle.
    #[cfg(unix)]
    pub fn into_inner(self) -> std::os::fd::OwnedFd {
        self.0.into_inner()
    }

    /// Returns the wrapped native handle.
    #[cfg(windows)]
    pub fn into_inner(self) -> std::os::windows::io::OwnedHandle {
        self.0.into_inner()
    }
}

impl Serialize for ExtOsHandle {
    fn serialize<S: Serializer>(&self, serializer: S) -> result::Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ExtOsHandle {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> result::Result<Self, D::Error> {
        dolang_rpc::handle::OsHandle::deserialize(deserializer).map(Self)
    }
}
