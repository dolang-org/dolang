//! Declarations in the modules a check saw, found by module and name.
//!
//! A check keeps the units of the modules it read from source, and the sources
//! of the interfaces it read that have one, so what's found is what the
//! check's analysis was computed against.  A member's typelib has the unit it
//! was written of.  An installed export has the source in its bundle, parsed
//! when a lookup first reaches it, for lookups alone, and so has a bundled
//! module, whose source the server embeds.  A module read from its last good
//! typelib has no source here.

use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{Arc, OnceLock},
};

use dolang_compile::{Kind, NodeId, Unit};
use tower_lsp_server::ls_types::Uri;

use crate::{interface::Parsed, settings, typelib_index};

/// A module a check read from source or as an interface with a source, or a
/// script it read from source
#[derive(Clone)]
pub(crate) struct Module {
    /// The document its source is.  A bundled module's and an installed
    /// export's are of the server's own scheme, [`SOURCE_SCHEME`].
    pub(crate) uri: Option<Uri>,
    /// Its source, parsed when a lookup first reaches it
    pub(crate) source: Arc<Parsed>,
}

impl Module {
    /// Its unit.  A member's is parsed by the check that keeps it, with its
    /// workspace's prelude; an interface's is parsed here, with the shell's.
    pub(crate) fn unit(&self) -> &Arc<Unit<'static>> {
        self.source.unit(|| settings::default_prelude().into())
    }
}

/// The scheme of the URI of a source that is no file: `/std/<module>.dol` is a
/// bundled module's, and `/pkg/<bundle>/<member>` an installed export's.  The
/// server gives a client that shows such documents their text.
pub(crate) const SOURCE_SCHEME: &str = "dolang-source";

/// Whether `uri` is of a source that is no file
pub(crate) fn is_source(uri: &Uri) -> bool {
    uri.scheme().as_str() == SOURCE_SCHEME
}

/// The modules a check has the units of, by name
pub(crate) type Modules = HashMap<String, Module>;

/// The bundled modules, each with its embedded source, parsed when a lookup
/// first reaches it.  A bundled module's interface shares its source here.
pub(crate) fn bundled() -> &'static Modules {
    static BUNDLED: OnceLock<Modules> = OnceLock::new();
    BUNDLED.get_or_init(|| {
        typelib_index::sources()
            .map(|(name, text)| {
                let relative = format!("{}.dol", name.replace('.', "/"));
                let uri = format!("{SOURCE_SCHEME}:/std/{relative}").parse().ok();
                let path = PathBuf::from(format!("<bundled>/{relative}"));
                let source = Arc::new(Parsed::new(path, Some(name.to_owned()), text));
                (name.to_owned(), Module { uri, source })
            })
            .collect()
    })
}

/// Where a lookup among a check's modules ended
pub(crate) type Target<'m> = dolang_ide::Target<'m, &'m Module>;

/// Finds a module's unit among `modules`, or for `None`, the script `own`, as
/// the shared lookups take it
pub(crate) fn resolver<'m>(
    modules: &'m Modules,
    own: Option<&'m Module>,
) -> impl Fn(Option<&str>) -> Option<(&'m Unit<'m>, &'m Module)> + 'm {
    move |name| {
        let module = match name {
            Some(name) => modules.get(name)?,
            None => own?,
        };
        Some((&**module.unit(), module))
    }
}

/// A declaration other modules may name, by its module's name: an item the
/// module declares, or a member of a class it declares.  It's found by name
/// rather than by node, since checks may hold different revisions of its
/// module.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Name {
    pub(crate) module: String,
    /// The item, or the class declaring the member
    pub(crate) item: String,
    pub(crate) member: Option<String>,
}

impl Name {
    /// What other modules name the declaration `id` of `unit`, the source of
    /// `module`, if they may name it.  An `@def` overload is named as its
    /// implementation is.
    pub(crate) fn of(unit: &Unit<'_>, module: &str, id: NodeId) -> Option<Self> {
        let node = unit.node(id)?;
        let name = unit.text(node.definition()?).to_owned();
        let parent = node.parent()?;
        let top = Some(parent) == unit.root();
        let (item, member) = match node.kind() {
            Kind::Class { .. }
            | Kind::Bind { .. }
            | Kind::Alias { .. }
            | Kind::Family { .. }
            | Kind::Function { .. }
                if top =>
            {
                (name, None)
            }
            Kind::Method { .. } | Kind::SpecialMethod { .. } | Kind::Field { .. } => {
                let class = unit.node(parent)?;
                if !matches!(class.kind(), Kind::Class { .. }) || class.parent() != unit.root() {
                    return None;
                }
                (unit.text(class.definition()?).to_owned(), Some(name))
            }
            _ => return None,
        };
        Some(Self {
            module: module.to_owned(),
            item,
            member,
        })
    }

    /// What other modules name the declaration a lookup found.  A script's
    /// own declarations have no name other modules use.
    pub(crate) fn of_target<M>(target: &dolang_ide::Target<'_, M>) -> Option<Self> {
        match target {
            dolang_ide::Target::Source { unit, name, id, .. } => {
                Self::of(unit, name.as_deref()?, *id)
            }
            dolang_ide::Target::Bundled { module, item } => {
                let (item, member) = match item.split_once('.') {
                    Some((class, member)) => (class.to_owned(), Some(member.to_owned())),
                    None => (item.clone(), None),
                };
                Some(Name {
                    module: module.clone(),
                    item,
                    member,
                })
            }
        }
    }

    /// Where the declaration is among `modules`.
    pub(crate) fn find<'m>(&self, modules: &'m Modules) -> Option<Target<'m>> {
        let resolve = resolver(modules, None);
        let module = Some(&self.module[..]);
        match &self.member {
            None => dolang_ide::item(resolve, module, &self.item),
            Some(name) => dolang_ide::member(resolve, module, &self.item, name),
        }
    }
}
