//! The origin private file system, as the browser exposes it to a worker.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Weak},
};

use js_sys::{Array, Promise, Reflect};
use wasm_bindgen::{JsCast, JsValue, prelude::wasm_bindgen};
use wasm_bindgen_futures::JsFuture;
use web_sys::{
    DomException, FileSystemDirectoryHandle, FileSystemFileHandle, FileSystemGetDirectoryOptions,
    FileSystemGetFileOptions, FileSystemHandle, FileSystemHandleKind, FileSystemRemoveOptions,
    FileSystemSyncAccessHandle, StorageEstimate, StorageManager, WorkerGlobalScope,
};

use super::local::Local;
use crate::{
    error::{Error, ErrorKind, Result},
    metadata::{FileType, FsMetadata, FsMetadataFamily},
    path,
};

#[wasm_bindgen]
extern "C" {
    /// A handle with `move()`, which `web-sys` lacks.
    #[wasm_bindgen(extends = FileSystemHandle, js_name = FileSystemHandle)]
    type MovableHandle;

    /// `FileSystemHandle.move(destination, name)`.
    #[wasm_bindgen(method, catch, js_name = move)]
    fn move_to(
        this: &MovableHandle,
        destination: &FileSystemDirectoryHandle,
        name: &str,
    ) -> std::result::Result<Promise, JsValue>;
}

thread_local! {
    /// The root directory, once found.
    static ROOT: RefCell<Option<FileSystemDirectoryHandle>> = const { RefCell::new(None) };

    /// The access handle open on each file, by path.
    ///
    /// A file takes one sync access handle at a time, so every open of a
    /// path shares the one here; the last to go closes it.
    static HANDLES: RefCell<HashMap<String, Weak<SyncHandle>>> = RefCell::new(HashMap::new());
}

/// Waits for a promise.
pub(super) async fn wait(promise: Promise) -> std::result::Result<JsValue, JsValue> {
    Local(JsFuture::from(promise)).await
}

/// Converts a rejection or exception to an error.
pub(super) fn js_error(value: JsValue) -> Error {
    if let Some(exception) = value.dyn_ref::<DomException>() {
        let kind = match exception.name().as_str() {
            "NotFoundError" => ErrorKind::NotFound,
            "TypeMismatchError" => ErrorKind::InvalidInput,
            "InvalidModificationError" => ErrorKind::DirectoryNotEmpty,
            "NoModificationAllowedError" => {
                return Error::new(
                    ErrorKind::ResourceBusy,
                    "the file is open in another tab or worker",
                );
            }
            "NotAllowedError" | "SecurityError" => ErrorKind::PermissionDenied,
            "QuotaExceededError" => ErrorKind::StorageFull,
            "InvalidStateError" => ErrorKind::Closed,
            _ => ErrorKind::Other,
        };
        return Error::new(kind, exception.message());
    }
    if value.is_instance_of::<js_sys::TypeError>() {
        // Names that aren't valid entry names, such as one with a `/`.
        let message: String = value.unchecked_ref::<js_sys::Error>().message().into();
        return Error::new(ErrorKind::InvalidFilename, message);
    }
    match value.dyn_ref::<js_sys::Error>() {
        Some(error) => Error::other(String::from(error.message())),
        None => Error::other(format!("{value:?}")),
    }
}

/// Like [`js_error`], but reports finding the other kind of entry as `kind`.
fn mismatch_error(value: JsValue, kind: ErrorKind, message: &str) -> Error {
    let error = js_error(value);
    if error.kind() == ErrorKind::InvalidInput {
        Error::new(kind, message)
    } else {
        error
    }
}

/// The names leading to `path` from the root, with `.` and `..` resolved
/// lexically: there are no links to follow. A relative path is taken from
/// the root, which is the working directory.
pub(super) fn names(path: path::Path<'_>) -> Vec<String> {
    let mut names = Vec::new();
    for component in path.components() {
        if component.is_normal() {
            names.push(component.as_str().to_owned());
        } else if component.is_parent() {
            names.pop();
        }
    }
    names
}

/// The absolute path the names lead to, which keys [`HANDLES`].
pub(super) fn key(names: &[String]) -> String {
    let mut key = String::new();
    for name in names {
        key.push('/');
        key.push_str(name);
    }
    if key.is_empty() {
        key.push('/');
    }
    key
}

/// The worker's storage manager.
fn storage() -> Result<StorageManager> {
    let unsupported = || {
        Error::new(
            ErrorKind::Unsupported,
            "the file system is only available in a worker with storage access",
        )
    };
    let scope = js_sys::global()
        .dyn_into::<WorkerGlobalScope>()
        .map_err(|_| unsupported())?;
    let navigator = scope.navigator();
    // Missing outside a secure context.
    let storage = Reflect::get(&navigator, &"storage".into()).map_err(js_error)?;
    if storage.is_undefined() {
        return Err(unsupported());
    }
    Ok(navigator.storage())
}

/// The root directory.
async fn root() -> Result<FileSystemDirectoryHandle> {
    if let Some(root) = ROOT.with_borrow(Clone::clone) {
        return Ok(root);
    }
    let promise = storage()?.get_directory();
    let root: FileSystemDirectoryHandle = wait(promise).await.map_err(js_error)?.unchecked_into();
    ROOT.set(Some(root.clone()));
    Ok(root)
}

/// The origin's quota, which every path shares, and how much of it is free.
/// The browser estimates both, and may leave either out.
pub(super) async fn estimate() -> Result<FsMetadata> {
    let promise = storage()?.estimate().map_err(js_error)?;
    let estimate: StorageEstimate = wait(promise).await.map_err(js_error)?.unchecked_into();
    let quota = estimate.get_quota().unwrap_or(0.0) as u64;
    let usage = estimate.get_usage().unwrap_or(0.0) as u64;
    let free = quota.saturating_sub(usage);
    Ok(FsMetadata {
        capacity: quota,
        free,
        available: free,
        block_size: None,
        fs_type: Some("opfs".to_owned()),
        family: FsMetadataFamily::Web,
    })
}

/// The directory `name` in `parent`.
pub(super) async fn child_dir(
    parent: &FileSystemDirectoryHandle,
    name: &str,
    create: bool,
) -> Result<FileSystemDirectoryHandle> {
    let options = FileSystemGetDirectoryOptions::new();
    options.set_create(create);
    let promise = parent.get_directory_handle_with_options(name, &options);
    let handle = wait(promise)
        .await
        .map_err(|e| mismatch_error(e, ErrorKind::NotADirectory, "not a directory"))?;
    Ok(handle.unchecked_into())
}

/// The file `name` in `parent`.
async fn child_file(
    parent: &FileSystemDirectoryHandle,
    name: &str,
    create: bool,
) -> Result<FileSystemFileHandle> {
    let options = FileSystemGetFileOptions::new();
    options.set_create(create);
    let promise = parent.get_file_handle_with_options(name, &options);
    let handle = wait(promise)
        .await
        .map_err(|e| mismatch_error(e, ErrorKind::IsADirectory, "is a directory"))?;
    Ok(handle.unchecked_into())
}

/// The directory the names lead to, created along the way when `create`.
pub(super) async fn dir(names: &[String], create: bool) -> Result<FileSystemDirectoryHandle> {
    let mut dir = root().await?;
    for name in names {
        dir = child_dir(&dir, name, create).await?;
    }
    Ok(dir)
}

/// Splits the names into the parent's and the last, which the root lacks.
pub(super) fn split(names: &[String]) -> Result<(&[String], &str)> {
    match names.split_last() {
        Some((name, parent)) => Ok((parent, name)),
        None => Err(Error::new(
            ErrorKind::InvalidInput,
            "the root has no parent",
        )),
    }
}

/// An entry of either kind.
pub(super) enum Entry {
    Dir(FileSystemDirectoryHandle),
    File(FileSystemFileHandle),
}

/// The entry the names lead to.
pub(super) async fn entry(names: &[String]) -> Result<Entry> {
    let Some((name, parent)) = names.split_last() else {
        return Ok(Entry::Dir(root().await?));
    };
    let parent = dir(parent, false).await?;
    match child_file(&parent, name, false).await {
        Ok(file) => Ok(Entry::File(file)),
        Err(error) if error.kind() == ErrorKind::IsADirectory => {
            Ok(Entry::Dir(child_dir(&parent, name, false).await?))
        }
        Err(error) => Err(error),
    }
}

/// The file the names lead to, created when `create`.
pub(super) async fn file(names: &[String], create: bool) -> Result<FileSystemFileHandle> {
    let (parent, name) = split(names)?;
    let parent = dir(parent, false).await?;
    child_file(&parent, name, create).await
}

/// Removes the entry `name` from the directory the parent names lead to.
pub(super) async fn remove(names: &[String], recursive: bool) -> Result<()> {
    let (parent, name) = split(names)?;
    let parent = dir(parent, false).await?;
    let options = FileSystemRemoveOptions::new();
    options.set_recursive(recursive);
    wait(parent.remove_entry_with_options(name, &options))
        .await
        .map_err(js_error)?;
    Ok(())
}

/// Lists a directory's entries.
pub(super) async fn list(dir: &FileSystemDirectoryHandle) -> Result<Vec<(String, FileType)>> {
    let entries = dir.entries();
    let mut listed = Vec::new();
    loop {
        let next = wait(entries.next().map_err(js_error)?)
            .await
            .map_err(js_error)?;
        let done = Reflect::get(&next, &"done".into()).map_err(js_error)?;
        if done.is_truthy() {
            break;
        }
        let pair: Array = Reflect::get(&next, &"value".into())
            .map_err(js_error)?
            .unchecked_into();
        let name = pair.get(0).as_string().unwrap_or_default();
        let handle: FileSystemHandle = pair.get(1).unchecked_into();
        let file_type = match handle.kind() {
            FileSystemHandleKind::Directory => FileType::Dir,
            _ => FileType::File,
        };
        listed.push((name, file_type));
    }
    Ok(listed)
}

/// The kind of the entry `name` in `dir`, if there is one.
pub(super) async fn lookup(
    dir: &FileSystemDirectoryHandle,
    name: &str,
) -> Result<Option<FileType>> {
    match child_dir(dir, name, false).await {
        Ok(_) => Ok(Some(FileType::Dir)),
        Err(error) if error.kind() == ErrorKind::NotADirectory => Ok(Some(FileType::File)),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every entry under the names, with its path relative to them. The start
/// itself comes first, with an empty path. A directory removed while the
/// walk is under way is skipped, with what it held.
pub(super) async fn walk(names: &[String]) -> Result<Vec<(std::path::PathBuf, FileType)>> {
    let start = match entry(names).await? {
        Entry::File(_) => return Ok(vec![(std::path::PathBuf::new(), FileType::File)]),
        Entry::Dir(dir) => dir,
    };
    let mut found = vec![(std::path::PathBuf::new(), FileType::Dir)];
    let mut pending = vec![(start, std::path::PathBuf::new())];
    while let Some((dir, relative)) = pending.pop() {
        let listed = match list(&dir).await {
            Err(error) if error.kind() == ErrorKind::NotFound => continue,
            listed => listed?,
        };
        for (name, file_type) in listed {
            let path = relative.join(&name);
            if file_type == FileType::Dir {
                match child_dir(&dir, &name, false).await {
                    Ok(child) => pending.push((child, path.clone())),
                    Err(error) if error.kind() == ErrorKind::NotFound => continue,
                    Err(error) => return Err(error),
                }
            }
            found.push((path, file_type));
        }
    }
    Ok(found)
}

/// Whether the browser can move the file, with `move()`.
pub(super) fn can_move(file: &FileSystemFileHandle) -> bool {
    Reflect::has(file, &"move".into()).unwrap_or(false)
}

/// Moves a file into `destination` as `name`, where [`can_move`] says the
/// browser can.
pub(super) async fn move_file(
    file: &FileSystemFileHandle,
    destination: &FileSystemDirectoryHandle,
    name: &str,
) -> Result<()> {
    let handle: &MovableHandle = file.unchecked_ref();
    let promise = handle.move_to(destination, name).map_err(js_error)?;
    wait(promise).await.map_err(js_error)?;
    Ok(())
}

/// A file's sync access handle, shared by every open of its path and closed
/// with the last.
#[derive(Debug)]
pub(super) struct SyncHandle {
    key: String,
    pub(super) access: Local<FileSystemSyncAccessHandle>,
    pub(super) file: Local<FileSystemFileHandle>,
}

impl Drop for SyncHandle {
    fn drop(&mut self) {
        self.access.close();
        HANDLES.with_borrow_mut(|handles| {
            if handles
                .get(&self.key)
                .is_some_and(|handle| handle.strong_count() == 0)
            {
                handles.remove(&self.key);
            }
        });
    }
}

/// The handle open on the path `key`, if any.
pub(super) fn open_handle(key: &str) -> Option<Arc<SyncHandle>> {
    HANDLES.with_borrow(|handles| handles.get(key).and_then(Weak::upgrade))
}

/// Whether a file at the path `key`, or anywhere below it, is open.
pub(super) fn open_within(key: &str) -> bool {
    let prefix = format!("{}/", key.trim_end_matches('/'));
    HANDLES.with_borrow(|handles| {
        handles.iter().any(|(path, handle)| {
            (path == key || path.starts_with(&prefix)) && handle.strong_count() > 0
        })
    })
}

/// Opens the file's sync access handle, or shares the one already open.
pub(super) async fn sync_handle(
    key: String,
    file: FileSystemFileHandle,
) -> Result<Arc<SyncHandle>> {
    if let Some(handle) = open_handle(&key) {
        return Ok(handle);
    }
    let result = wait(file.create_sync_access_handle()).await;
    // Another open of the path may have finished while this one waited.
    if let Some(handle) = open_handle(&key) {
        if let Ok(access) = result {
            access
                .unchecked_into::<FileSystemSyncAccessHandle>()
                .close();
        }
        return Ok(handle);
    }
    let access = result.map_err(js_error)?.unchecked_into();
    let handle = Arc::new(SyncHandle {
        key: key.clone(),
        access: Local(access),
        file: Local(file),
    });
    HANDLES.with_borrow_mut(|handles| handles.insert(key, Arc::downgrade(&handle)));
    Ok(handle)
}
