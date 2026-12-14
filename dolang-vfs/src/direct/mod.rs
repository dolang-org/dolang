use std::sync::Arc;

use crate::{
    error::{Error, ErrorKind, Result},
    extension::ExtensionSet,
    file::{OpenCaps, OpenExtra},
    metadata::Resolve,
    path,
    security::SecurityInfo,
    session::Query,
    target::TargetInfo,
};

#[cfg(not(web))]
use crate::extension::{self, DirectContext, ExtContext, VfsExtension};

#[cfg(not(web))]
mod native;
#[cfg(web)]
mod web;

#[cfg(not(web))]
pub(crate) use native::{
    Body, Child, ChildFile, Command, File, FileLock, GlobStream, Process, Processes, ReadDir,
    ReadOp, SizeOp, WriteOp,
};
#[cfg(web)]
pub(crate) use web::{
    Body, Child, Command, File, FileLock, GlobStream, Process, Processes, ReadDir, ReadOp, SizeOp,
    WriteOp,
};

/// A [`Vfs`](crate::Vfs) that operates in the local process environment.
#[derive(Debug, Clone)]
pub struct Direct {
    #[cfg(not(web))]
    path_cache: Arc<native::PathCache>,
    initial: Arc<Query>,
}

/// Local file-open options returned by [`Direct::open_options`](crate::Vfs::open_options).
#[derive(Debug, Default)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    create: bool,
    create_new: bool,
    truncate: bool,
    resolve: Resolve,
    extra: OpenExtra,
}

impl OpenOptions {
    pub(crate) fn read(&mut self, read: bool) -> &mut Self {
        self.read = read;
        self
    }

    pub(crate) fn write(&mut self, write: bool) -> &mut Self {
        self.write = write;
        self
    }

    pub(crate) fn append(&mut self, append: bool) -> &mut Self {
        self.append = append;
        self
    }

    pub(crate) fn create(&mut self, create: bool) -> &mut Self {
        self.create = create;
        self
    }

    pub(crate) fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.create_new = create_new;
        self
    }

    pub(crate) fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.truncate = truncate;
        self
    }

    pub(crate) fn resolve(&mut self, resolve: Resolve) -> &mut Self {
        self.resolve = resolve;
        self
    }

    pub(crate) fn extra(&mut self) -> &mut OpenExtra {
        &mut self.extra
    }

    pub(crate) fn caps(&self) -> OpenCaps {
        OpenCaps::new(self.read, self.write, self.append, self.extra.access)
    }

    /// Whether the open asks for no access at all, which yields a handle
    /// that only identifies the file. Windows needs no special case: it
    /// takes an empty access mask as it is.
    #[cfg(unix)]
    fn is_no_access(&self) -> bool {
        !self.read && !self.write && !self.append && self.extra.access.is_none()
    }

    /// Rejects settings that contradict each other, whatever the platform.
    fn validate(&self) -> Result<()> {
        let caps = self.caps();
        if self.truncate && (!caps.write || caps.append) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "truncating a file requires write access without append",
            ));
        }
        Ok(())
    }
}

impl Direct {
    /// Calls a registered VFS extension in-process, with no RPC session or
    /// serialization involved.
    #[cfg(not(web))]
    pub async fn call_extension<T: VfsExtension>(
        &self,
        request: T::Request,
    ) -> Result<T::Response> {
        let ext = extension::lookup(T::NAME, T::VERSION)
            .filter(|extension| extension.available())
            .ok_or_else(|| {
                Error::new(
                    ErrorKind::Unsupported,
                    format!("VFS extension {} v{} is not available", T::NAME, T::VERSION),
                )
            })?;
        let mut state = DirectContext::default();
        let mut ctx = ExtContext::direct(&mut state);
        let response = ext.dispatch(&mut ctx, Box::new(request)).await;
        Ok(*response
            .downcast::<T::Response>()
            .expect("response type matches the extension that produced it"))
    }
}

impl Direct {
    /// Returns whether `other` is a clone of this backend.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.initial, &other.initial)
    }

    pub(crate) fn cwd(&self) -> path::Path<'_> {
        self.initial.cwd.to_path()
    }

    pub(crate) fn current_exe(&self) -> path::Path<'_> {
        self.initial.current_exe.to_path()
    }

    pub(crate) fn target(&self) -> &TargetInfo {
        &self.initial.target
    }

    pub(crate) fn session(&self) -> uuid::Uuid {
        self.initial.session
    }

    pub(crate) fn pid(&self) -> u32 {
        self.initial.pid
    }

    pub(crate) fn umask(&self) -> Option<crate::metadata::Mode> {
        self.initial.umask
    }

    pub(crate) fn security(&self) -> &SecurityInfo {
        &self.initial.security
    }

    pub(crate) fn extensions(&self) -> &ExtensionSet {
        &self.initial.extensions
    }

    pub(crate) fn open_options(&self) -> OpenOptions {
        OpenOptions::default()
    }
}
