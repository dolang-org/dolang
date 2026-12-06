//! The glob walk: [`crate::glob::walk`] driven by directory handles.

use web_sys::FileSystemDirectoryHandle;

use super::opfs;
use crate::{
    GlobOptions,
    error::{Error, ErrorKind, Result},
    glob::{
        self, Glob,
        walk::{Entry, Item, Next, Probe, Walk},
    },
    metadata::FileType,
    path,
};

/// Whether a directory that failed to open, or to be read, with `error`
/// simply isn't there.
fn missing(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// Opens the directory `item` names. `open` holds the directories the walk
/// is inside, the one it starts from first: the walk is depth-first, so
/// `item`'s parent is the last of them at its depth.
async fn open(
    base: &[String],
    open: &mut Vec<FileSystemDirectoryHandle>,
    item: &Item,
) -> Result<FileSystemDirectoryHandle> {
    open.truncate(item.depth);
    let dir = match (open.last(), item.path.rsplit('/').next()) {
        (Some(parent), Some(name)) => opfs::child_dir(parent, name, false).await?,
        _ => opfs::dir(base, false).await?,
    };
    open.push(dir.clone());
    Ok(dir)
}

/// Reads from `dir` what `probe` asks for.
async fn read(
    dir: &FileSystemDirectoryHandle,
    probe: Probe<'_>,
    ignore: bool,
) -> Result<Vec<Entry>> {
    let found = match probe {
        Probe::List => opfs::list(dir).await?,
        Probe::Lookup(names) => {
            let mut found = Vec::new();
            for name in names {
                match opfs::lookup(dir, name).await {
                    Ok(Some(file_type)) => found.push((name.to_owned(), file_type)),
                    Ok(None) => {}
                    Err(_) if ignore => {}
                    Err(error) => return Err(error),
                }
            }
            found
        }
    };
    Ok(found
        .into_iter()
        .map(|(name, file_type)| Entry {
            name,
            dir: file_type == FileType::Dir,
            // Only a name hides an entry here
            hidden: false,
        })
        .collect())
}

/// The paths under `root` that `pattern` matches, in order. There are no
/// links or mounts, so `stop` and `follow` have nothing to act on.
pub(super) async fn glob(
    pattern: &str,
    root: path::Path<'_>,
    options: GlobOptions,
) -> Result<Vec<path::PathBuf>> {
    let compiled = Glob::new(
        &[pattern],
        glob::Options {
            hidden: options.hidden,
        },
    )
    .map_err(|err| Error::new(ErrorKind::InvalidInput, err.to_string()))?;
    let (base, prefix) = if compiled.is_rooted() {
        (Vec::new(), "/")
    } else {
        (opfs::names(root), "")
    };
    let result = |path: &str| path::PathBuf::new(format!("{prefix}{path}"), path::Kind::native());

    let mut paths = Vec::new();
    if compiled.matches_root(&compiled.start()) && opfs::entry(&base).await.is_ok() {
        paths.push(result(""));
    }
    let mut walk = Walk::new(compiled, options.max_depth);
    let mut dirs = Vec::new();
    loop {
        let read = match walk.next() {
            Next::Done => break,
            Next::Match(path) => {
                paths.push(result(&path));
                continue;
            }
            Next::Read { item, probe } => match open(&base, &mut dirs, item).await {
                Ok(dir) => read(&dir, probe, options.ignore).await,
                Err(error) => Err(error),
            },
        };
        match read {
            Ok(entries) => {
                // Nothing identifies a directory, and nothing leads back to
                // one, so no cycle is reported
                let _ = walk.supply(None, entries);
            }
            // Not there, or removed since it was found
            Err(error) if options.ignore || missing(&error) => walk.skip(),
            Err(error) => return Err(error),
        }
    }
    Ok(paths)
}
