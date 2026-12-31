//! The language server: request handlers, the compile-and-check worker, and
//! the applier that publishes results.
//!
//! # Ordering
//!
//! Opening, editing, saving and closing a document update its handle and its
//! workspace before the handler's first `await`, so they apply in the order
//! the client sent them. Edits can still arrive out of order, so a revision of
//! an open document replaces another only if its version isn't older; a
//! reopen starts over, and a save is a revision at the current version.
//!
//! A request awaits the projection of the document's current revision, since
//! its positions refer to the text the client last sent; ordering requests
//! after edits is the client's business. If the worker passes over a
//! revision, superseded or failing to compile, the request answers from the
//! last published projection.
//!
//! # The worker
//!
//! [`Worker`] runs on a thread of its own. It projects each revision into a
//! [`Document`]: the unit, semantic tokens, references, declarations, symbols
//! and quick fixes. A revision with the same text as the one it replaces
//! keeps its unit, and its check if the client had it open. Compile
//! diagnostics are published at once.
//!
//! Every change to a workspace's table, from a handler or a file on disk,
//! puts its check off by [`CHECK_DELAY`] (overridable via
//! `initializationOptions.checkDelayMs`); the worker waits on its channel
//! with `recv_timeout` until the earliest check is due. When the delay is
//! `0`, compiling a document checks its workspace before emitting
//! `Event::Projected`, merging the checker's diagnostics and analysis into
//! that event instead of emitting a deferred `Event::Checked` for it. A check
//! covers the members whose checks aren't valid, not the open ones; opening a
//! document only decides whether its check is published. Each member gets the
//! checker's diagnostics located in it and the run's analysis. An open one
//! republishes its compile diagnostics merged with the checker's.
//!
//! With nothing else to do, the worker indexes each workspace's module path,
//! [`INDEX_BATCH`] modules at a time.
//!
//! The applier task publishes a projection's diagnostics, and stores it on the
//! handle, only if its revision is still current. Once it has attached the
//! checks it has, it asks a client that supports it to refresh inlay hints.
//!
//! # Requests answered from checks
//!
//! Hover and inlay hints read the analysis of the document's check. Before a
//! document has a check, hover and go to definition find what an import or
//! the prelude names in the bundled sources alone. Declarations in other
//! modules are found through [`lookup`], from the units the check kept, so
//! they agree with its analysis.
//!
//! Find references for a declaration other modules may name goes to the
//! worker. It finishes indexing, checks the members importing the
//! declaration's module whose checks aren't valid ([`REFERENCES_BATCH`] at a
//! time), then scans each importer's analysis for uses the forward lookups
//! resolve to the declaration, identified by [`Name`] rather than by node,
//! since checks may hold different revisions of the module. Local
//! declarations, and those in scripts, answer from the document's own
//! syntactic uses.
//!
//! Workspace symbols also go to the worker, which finishes indexing every live
//! workspace and searches their members: top-level items and members of
//! top-level classes, matched as a case-insensitive subsequence and ranked
//! exact, prefix, then shorter, up to [`MAX_SYMBOLS`].
//!
//! # Source documents
//!
//! A bundled module's source is embedded in the server and an installed
//! export's is in its bundle, so neither is a file the client can open. Each
//! has a `dolang-source:` URI (`/std/<module>.dol`, or
//! `/pkg/<bundle>/<member path>`), whose text the custom request
//! `dolang/source` returns. Go to definition targets one only for a client
//! that sets `sourceDocuments` in its initialization options. An open source
//! document is in no workspace: it has no check and no diagnostics, and keeps
//! its text across a reinstall until it is opened again.
//!
//! # Watchers
//!
//! When the client allows it, the server watches `.dol` sources and
//! configuration files. A source event puts every live workspace's check off,
//! and the check finds what changed on disk; a module held by an open
//! document ignores its file. A configuration event retires the workspaces
//! whose roots contain it and moves their open documents to the workspaces
//! they now find. Wildcard roots expand only when a configuration loads.
//!
//! `dolang/modulePath` reports a document's root and the existing directories
//! of its module path, so an editor can run scripts the way the server checks
//! them.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet, hash_map::Entry},
    iter, mem, ops,
    panic::{self, AssertUnwindSafe},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, RwLock, Weak,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use futures::future::{FutureExt, Shared};
use tokio::sync::{
    Mutex as AsyncMutex,
    mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
    oneshot,
};
use tower_lsp_server::{
    Client, ClientSocket, LanguageServer, LspService,
    jsonrpc::{self, Result},
    ls_types::*,
};

use dolang_compile::{
    Config as CompileConfig, Context, ErrorKind, Kind, Mode, NodeId, Token, Unit, UnitId, diag,
    typeck::{self, Role},
};

use dolang_ide::{Declaration, Highlight, Reference, Shape};

use crate::{
    doc_markdown,
    interface::{self, Parsed},
    lookup::{self, Module, Modules, Name, Target},
    module_path::default_doze_manifests_dir,
    settings::{self, CONFIG_FILE_NAME, Import, PROJECT_FILE_NAME},
    signature, site,
    workspace::{Check, Key, Member, Round, Typelibs, Workspace, Workspaces},
};

const TOKEN_MODIFIERS: &[SemanticTokenModifier] = &[
    SemanticTokenModifier::DEFAULT_LIBRARY,
    SemanticTokenModifier::DECLARATION,
    SemanticTokenModifier::DEFINITION,
    SemanticTokenModifier::STATIC,
];
/// How long a document's edits must settle before it is type checked
const CHECK_DELAY: Duration = Duration::from_millis(300);
/// The most module sources one check compiles from the module path
const LEGEND_TYPES: &[SemanticTokenType] = &[
    SemanticTokenType::ENUM_MEMBER,
    SemanticTokenType::OPERATOR,
    SemanticTokenType::STRING,
    SemanticTokenType::PROPERTY,
    SemanticTokenType::FUNCTION,
    SemanticTokenType::KEYWORD,
    SemanticTokenType::NUMBER,
    SemanticTokenType::PARAMETER,
    SemanticTokenType::VARIABLE,
    SemanticTokenType::NAMESPACE,
    SemanticTokenType::COMMENT,
    SemanticTokenType::CLASS,
    SemanticTokenType::TYPE,
    SemanticTokenType::TYPE_PARAMETER,
];

const TT_CONSTANT: u32 = 0;
const TT_OPERATOR: u32 = 1;
const TT_STRING: u32 = 2;
const TT_PROPERTY: u32 = 3;
const TT_FUNCTION: u32 = 4;
const TT_KEYWORD: u32 = 5;
const TT_NUMBER: u32 = 6;
const TT_PARAMETER: u32 = 7;
const TT_VARIABLE: u32 = 8;
const TT_NAMESPACE: u32 = 9;
const TT_COMMENT: u32 = 10;
const TT_CLASS: u32 = 11;
const TT_TYPE: u32 = 12;
const TT_TYPE_PARAMETER: u32 = 13;

const MOD_PRELUDE: u32 = 1 << 0;
const MOD_DECLARATION: u32 = 1 << 1;
const MOD_DEFINITION: u32 = 1 << 2;
const MOD_STATIC: u32 = 1 << 3;

/// The legend index of a highlight
fn token_type(highlight: Highlight) -> u32 {
    match highlight {
        Highlight::Annotation | Highlight::Punctuation | Highlight::Sigil | Highlight::Operator => {
            TT_OPERATOR
        }
        Highlight::TypeParameter => TT_TYPE_PARAMETER,
        Highlight::Comment => TT_COMMENT,
        Highlight::Constant => TT_CONSTANT,
        Highlight::String => TT_STRING,
        Highlight::Function => TT_FUNCTION,
        Highlight::Property => TT_PROPERTY,
        Highlight::Namespace => TT_NAMESPACE,
        Highlight::Keyword => TT_KEYWORD,
        Highlight::Number => TT_NUMBER,
        Highlight::Type => TT_TYPE,
        Highlight::Class => TT_CLASS,
        Highlight::Parameter => TT_PARAMETER,
        Highlight::Variable => TT_VARIABLE,
    }
}

/// Modifier bits a token earns from the declaration it names.
///
/// A declaration is its own definition in Do, so a token standing where the
/// name was declared claims both; `statics` holds the fields a `#[class]` or
/// `#[static]` decorator scoped to the class.
fn declaration_modifiers(
    span: diag::Span,
    def: diag::Span,
    id: NodeId,
    statics: &HashSet<NodeId>,
) -> u32 {
    let mut modifiers = 0;
    if span == def {
        modifiers |= MOD_DECLARATION | MOD_DEFINITION;
    }
    if statics.contains(&id) {
        modifiers |= MOD_STATIC;
    }
    modifiers
}

/// The fields a `#[class]` or `#[static]` decorator gives class scope.
///
/// This is the test the elaborator itself applies: the decorator must resolve
/// to the prelude binding rather than to anything else spelled `class`, so the
/// server agrees with the compiler by identity instead of by source text.
fn static_fields(unit: &Unit<'_>) -> HashSet<NodeId> {
    unit.nodes()
        .filter_map(|(_, node)| match node.kind() {
            Kind::Decorator {
                target: Some(target),
                ..
            } => Some((node.parent()?, target)),
            _ => None,
        })
        .filter(|(_, target)| {
            matches!(
                unit.node(*target).map(|node| node.kind()),
                Some(Kind::PreludeItem {
                    module: "std",
                    item: "class" | "static",
                    ..
                })
            )
        })
        .map(|(field, _)| field)
        .collect()
}

/// The outline entry a node becomes, or `None` if it is not one.
///
/// The structural kinds are containment, not names: an `if` has nothing to put
/// in an outline, so it is skipped and whatever it holds reparents onto the
/// nearest declaration around it.  Prelude bindings are skipped for the
/// opposite reason — they are real declarations, but they have no source text
/// in this document to point at.  A binding spelled `_` is skipped because it
/// is how a result is discarded: it declares nothing anyone navigates to.
fn symbol_kind(kind: &Kind<'_>, unit: &Unit<'_>) -> Option<SymbolKind> {
    Some(match kind {
        Kind::Class { .. } => SymbolKind::CLASS,
        Kind::Function { .. } => SymbolKind::FUNCTION,
        Kind::Method { .. } => SymbolKind::METHOD,
        Kind::SpecialMethod { name, .. } => {
            if unit.text(*name) == "(init)" {
                SymbolKind::CONSTRUCTOR
            } else {
                SymbolKind::METHOD
            }
        }
        Kind::Field { .. } => SymbolKind::FIELD,
        Kind::Alias { .. } | Kind::Family { .. } => SymbolKind::TYPE_PARAMETER,
        Kind::Bind { name, .. } if unit.text(*name) == "_" => return None,
        Kind::Bind { .. } => SymbolKind::VARIABLE,
        Kind::ImportModule { .. } | Kind::ImportItem { .. } => SymbolKind::NAMESPACE,
        _ => return None,
    })
}

/// Hover text for an item no check has located, which an import or the
/// prelude names by module: the item in the bundled module's source, or its
/// overload `chosen`.  A module that isn't bundled has none.
fn bundled_hover(module: &str, item: &str, chosen: Option<u32>) -> Vec<Described> {
    let Some(target) = bundled_target(module, item) else {
        return Vec::new();
    };
    (dolang_ide::describe(&target, chosen, None).into_iter())
        .flat_map(Described::of)
        .collect()
}

/// The declaration in a bundled module's source of `item`, as an import or
/// the prelude names it: an item, a class's member, or with no name the
/// module itself.  A module that isn't bundled has none.
fn bundled_target(module: &str, item: &str) -> Option<Target<'static>> {
    let modules = lookup::bundled();
    let target = match item.split_once('.') {
        // The module itself, documented by the comment opening its source
        None if item.is_empty() => modules.get(module).and_then(|found| {
            let unit = &**found.unit();
            Some(Target::Source {
                unit,
                module: found,
                name: Some(module.to_owned()),
                id: unit.root()?,
            })
        }),
        None => dolang_ide::item(lookup::resolver(modules, None), Some(module), item),
        Some((class, member)) => {
            let resolve = lookup::resolver(modules, None);
            dolang_ide::member(resolve, Some(module), class, member)
        }
    };
    // One that isn't in a bundled source would only be described as bundled
    target.filter(|target| matches!(target, Target::Source { .. }))
}

/// One declaration's docs, as hover shows them
#[derive(Debug, Clone)]
struct Described {
    /// Its signature, fenced, in its classes and noted with its module
    label: String,
    /// Its doc comment
    prose: String,
    shape: Shape,
}

impl Described {
    /// How hover shows a declaration: one in a unit by its signature, a
    /// module by its import, and an item named only by module as its
    /// declaration in the bundled module's source
    fn of(declaration: Declaration) -> Vec<Self> {
        match declaration {
            Declaration::Local {
                shape,
                class,
                module,
                doc,
                signature,
            } => {
                let label = signature::render(&signature);
                vec![Described {
                    label: signature::member(module.as_deref(), class.as_deref(), &label),
                    prose: doc_markdown::for_hover(&doc),
                    shape,
                }]
            }
            Declaration::Module { name, doc } => vec![Described {
                label: format!("import {name}"),
                prose: doc_markdown::for_hover(&doc),
                shape: Shape::Other,
            }],
            Declaration::Bundled {
                module,
                item,
                overload,
            } => bundled_hover(&module, &item, overload),
        }
    }

    /// The docs as markdown: a fenced label, then its doc comment. Below a
    /// `typed` block, a value's label repeats it, so only its doc comment is
    /// left, and nothing when it has none.
    fn render(&self, typed: bool) -> Option<String> {
        if typed && matches!(self.shape, Shape::Value) {
            return (!self.prose.is_empty()).then(|| self.prose.clone());
        }
        let label = &self.label;
        let fence = if label.contains("```") { "````" } else { "```" };
        let mut markdown = format!("{fence}dolang\n{label}\n{fence}");
        if !self.prose.is_empty() {
            markdown.push_str("\n\n");
            markdown.push_str(&self.prose);
        }
        Some(markdown)
    }
}

/// Assemble the document outline from the node table.
///
/// Parentage comes from the table, so this walks no syntax: an entry finds its
/// outline parent by following node parents until one of them is an entry too.
fn build_symbols(unit: &Unit<'_>, index: &DocumentIndex<'_>) -> Vec<DocumentSymbol> {
    let mut ids = Vec::new();
    let mut symbols = Vec::new();
    let mut of_node = HashMap::new();

    for (id, node) in unit.nodes() {
        let kind = node.kind();
        let Some(symbol_kind) = symbol_kind(&kind, unit) else {
            continue;
        };
        let (Some(name), Some(span)) = (node.definition(), node.span()) else {
            continue;
        };
        let selection_range = index.range_from_span(&name);
        // A client rejects an outline whose selection range escapes its range,
        // so take the union rather than trust the two to nest.
        let mut range = index.range_from_span(&span);
        range.start = range.start.min(selection_range.start);
        range.end = range.end.max(selection_range.end);
        of_node.insert(id, ids.len());
        ids.push(id);
        symbols.push(Some(DocumentSymbol {
            name: unit.text(name).to_owned(),
            detail: None,
            kind: symbol_kind,
            tags: None,
            #[allow(deprecated)]
            deprecated: None,
            range,
            selection_range,
            children: None,
        }));
    }

    // The outline parent is the nearest ancestor that is an entry too, so an
    // `if` or a `for` in between simply disappears.
    let parents: Vec<Option<usize>> = ids
        .iter()
        .map(|id| {
            let mut cur = unit.node(*id).and_then(|node| node.parent());
            while let Some(parent) = cur {
                if let Some(entry) = of_node.get(&parent) {
                    return Some(*entry);
                }
                cur = unit.node(parent).and_then(|node| node.parent());
            }
            None
        })
        .collect();

    // Fold children into parents from the back: a node is always allocated
    // after the node that contains it, so every child is finished first.
    let mut children: Vec<Vec<DocumentSymbol>> = vec![Vec::new(); symbols.len()];
    let mut roots = Vec::new();
    for entry in (0..symbols.len()).rev() {
        debug_assert!(
            parents[entry].is_none_or(|parent| parent < entry),
            "a node precedes the node that contains it"
        );
        let mut symbol = symbols[entry].take().expect("entry visited once");
        let mut kids = mem::take(&mut children[entry]);
        kids.sort_by_key(|child| child.range.start);
        symbol.children = (!kids.is_empty()).then_some(kids);
        match parents[entry] {
            Some(parent) => children[parent].push(symbol),
            None => roots.push(symbol),
        }
    }
    roots.sort_by_key(|symbol| symbol.range.start);
    roots
}

#[derive(Debug, Clone)]
struct Patch {
    diagnostic_range: Range,
    diagnostic_severity: DiagnosticSeverity,
    diagnostic_message: String,
    patch_range: Range,
    replacement: String,
    title: String,
}

/// A declaration, and every token in this document that names it.
///
/// The declaration's own name is one of the tokens the elaborator resolves to
/// it, so it is already in `uses`: `includeDeclaration` takes it out rather
/// than putting it in.
#[derive(Debug, Default)]
struct Decl {
    name_range: Range,
    uses: Vec<Range>,
}

/// What the worker made of one revision of a document.
///
/// A newer projection replaces the whole document, so handlers hold an `Arc`
/// of one rather than a lock.
struct Document {
    /// The revision it projects, or none for a source that is no file
    member: Option<Arc<Member>>,
    /// The revision's unit, which holds the document's source
    unit: Arc<Unit<'static>>,
    /// The unit's compile diagnostics
    diagnostics: Vec<Diagnostic>,
    tokens: Vec<SemanticToken>,
    /// The tokens naming declarations, sorted by start
    references: Vec<Reference>,
    /// Token range to the declaration it names, sorted by range start
    refs: Vec<(Range, NodeId)>,
    decls: HashMap<NodeId, Decl>,
    symbols: Vec<DocumentSymbol>,
    patches: Vec<Patch>,
    /// What the latest check of its revision concluded. A check after an
    /// import's change replaces it.
    analyzed: Mutex<Option<Arc<Analyzed>>>,
}

/// What a check concluded about a document
struct Analyzed {
    /// The document's unit in the check
    unit: UnitId,
    /// The document's module name in the check, absent for a script
    name: Option<String>,
    /// What the check concluded about all its units
    analysis: Arc<typeck::Analysis>,
    /// The modules the check has the units of
    modules: Arc<Modules>,
    /// The document's own unit, for a script, which `modules` can't name
    own: Option<Module>,
    /// The fixes the check's diagnostics of the document offer
    patches: Vec<Patch>,
}

/// A document's check
#[derive(Clone, Default)]
pub(crate) struct Checked {
    diagnostics: Vec<Diagnostic>,
    /// `None` for a unit the checker can't take
    analyzed: Option<Arc<Analyzed>>,
}

impl Document {
    /// The token under `pos` naming a declaration, and the declaration
    /// Whether it projects the revision `member`
    fn projects(&self, member: &Arc<Member>) -> bool {
        (self.member.as_ref()).is_some_and(|own| Arc::ptr_eq(own, member))
    }

    fn reference_at(&self, pos: &Position) -> Option<(Range, NodeId, &Decl)> {
        let end = self.refs.partition_point(|(range, _)| &range.start <= pos);
        let (range, id) = self.refs.get(end.checked_sub(1)?)?;
        if &range.end <= pos {
            return None;
        }
        Some((*range, *id, self.decls.get(id)?))
    }

    /// What the latest check concluded, if it has been checked
    fn analyzed(&self) -> Option<Arc<Analyzed>> {
        self.analyzed
            .lock()
            .expect("analysis lock poisoned")
            .clone()
    }

    /// The position of the byte `offset` of the source
    fn pos(&self, offset: usize) -> Option<diag::Pos> {
        let source = self.unit.source();
        source
            .is_char_boundary(offset)
            .then(|| self.unit.locate(offset..offset).start())
    }

    /// The declaration named by the token under `pos`, if any.
    ///
    /// `refs` is sorted by where each token starts, so the only candidate is
    /// the last one starting at or before the position.
    fn decl_at(&self, pos: &Position) -> Option<&Decl> {
        self.reference_at(pos).map(|(_, _, decl)| decl)
    }

    /// The declarations the name at `offset` stands for in the modules the
    /// check has the units of, and the overload a call of it chose, as
    /// [`dolang_ide::targets`] finds them for the reference `id`
    fn targets<'a>(
        &self,
        analyzed: &'a Analyzed,
        offset: usize,
        reference: Option<NodeId>,
    ) -> (Vec<Target<'a>>, Option<u32>) {
        let checked = analyzed.checked();
        let node = self
            .pos(offset)
            .and_then(|pos| analyzed.analysis.at(analyzed.unit, pos));
        dolang_ide::targets(&self.unit, &checked, node, reference)
    }
}

impl Analyzed {
    /// What the check concluded, as the shared queries take it
    fn checked<'a>(
        &'a self,
    ) -> dolang_ide::Checked<'a, impl Fn(Option<&str>) -> Option<(&'a Unit<'a>, &'a Module)> + 'a>
    {
        dolang_ide::Checked {
            analysis: &self.analysis,
            unit: self.unit,
            name: self.name.as_deref(),
            resolve: self.resolver(),
        }
    }

    /// Finds a module's unit among the check's, or the document's own for
    /// `None`
    fn resolver<'a>(&'a self) -> impl Fn(Option<&str>) -> Option<(&'a Unit<'a>, &'a Module)> + 'a {
        lookup::resolver(&self.modules, self.own.as_ref())
    }
}

/// The declaration a target names, or for an overloaded function or method,
/// the overload `chosen`
fn chosen_node<'m>(
    target: &Target<'m>,
    chosen: Option<u32>,
) -> Option<(&'m lookup::Module, NodeId)> {
    let Target::Source { module, id, .. } = *target else {
        return None;
    };
    let id = match chosen {
        Some(index) => dolang_ide::overload(module.unit(), id, index),
        None => id,
    };
    Some((module, id))
}

/// Where a declaration found in a module's source is, as `encoding` counts.
/// One in a source that is no file is located only if the client shows such
/// `sources`.
fn location(
    target: &Target<'_>,
    chosen: Option<u32>,
    encoding: PositionEncodingKind,
    sources: bool,
) -> Option<Location> {
    let (module, id) = chosen_node(target, chosen)?;
    let uri = module.uri.clone()?;
    if lookup::is_source(&uri) && !sources {
        return None;
    }
    let unit = module.unit();
    let span = unit.node(id)?.definition()?;
    let index = DocumentIndex::new(unit.source(), encoding);
    Some(Location::new(uri, index.range_from_span(&span)))
}

#[derive(Debug, Default)]
struct Config {
    root: Option<PathBuf>,
    workspaces: Vec<PathBuf>,
    /// Whether the client lets the server register file watchers
    watch: bool,
    /// Whether those watchers may be relative to a directory outside the
    /// client's folders
    watch_relative: bool,
}

/// The documents the client has open, and the workspaces they keep alive.
struct Documents {
    handles: HashMap<Uri, Handle>,
    /// The sources that are no files the client has open, each projected
    /// without a check
    sources: HashMap<Uri, Arc<Document>>,
    workspaces: Workspaces,
}

/// A document the client has open.
struct Handle {
    workspace: Arc<Workspace>,
    key: Key,
    encoding: PositionEncodingKind,
    /// Its current revision, the one its workspace holds
    member: Arc<Member>,
    /// The projection of `member`, once the worker has made it
    revision: Revision,
    /// The last projection published, for requests to fall back on
    projected: Option<Arc<Document>>,
}

/// A document's projection of one revision of its text, once the worker has
/// made it, or an error if the worker passed over the revision.
type Revision = Shared<oneshot::Receiver<Arc<Document>>>;

impl Documents {
    /// Stores the projection of a document's current revision, returning
    /// whether it is that.
    fn project(&mut self, uri: &Uri, document: &Arc<Document>) -> bool {
        match self.handles.get_mut(uri) {
            Some(handle) if document.projects(&handle.member) => {
                handle.projected = Some(document.clone());
                true
            }
            _ => false,
        }
    }

    /// The stored projection a check of `member` belongs to, unless a newer
    /// revision has replaced it.
    fn checked(&self, uri: &Uri, member: &Arc<Member>) -> Option<Arc<Document>> {
        let handle = self.handles.get(uri)?;
        let document = handle.projected.as_ref()?;
        (Arc::ptr_eq(&handle.member, member) && document.projects(member)).then(|| document.clone())
    }
}

pub(crate) struct Backend {
    documents: Arc<Mutex<Documents>>,
    worker: mpsc::Sender<Request>,
    client: Client,
    config: AsyncMutex<Config>,
    position_encoding: RwLock<PositionEncodingKind>,
    /// Whether the client asks for inlay hints again when the server says
    /// they've changed, which a finished check does
    refresh_hints: Arc<AtomicBool>,
    /// Whether the client shows sources that are no files, asking the server
    /// for their text
    source_documents: AtomicBool,
    /// The site directory whose installed programs' exports files outside a
    /// project see
    site: Option<PathBuf>,
    /// The user-private directory holding resolved `doze` project manifests
    manifests_dir: Option<PathBuf>,
}

/// A revision of an open document to compile and project.
struct Job {
    uri: Uri,
    workspace: Arc<Workspace>,
    member: Arc<Member>,
    encoding: PositionEncodingKind,
    /// Given the projection once it is published, and dropped if the worker
    /// passes over the revision
    done: oneshot::Sender<Arc<Document>>,
}

enum Request {
    Compile(Job),
    /// A workspace whose table changed, to check once it settles
    Due(Arc<Workspace>),
    /// Overrides the worker's type-check debounce delay
    SetCheckDelay(Duration),
    References(Refs),
    Symbols(Symbols),
}

/// A request for the references to a declaration other modules may name, in
/// a workspace.
struct Refs {
    workspace: Arc<Workspace>,
    name: Name,
    encoding: PositionEncodingKind,
    /// Given where the declaration is named, and where it is declared
    reply: oneshot::Sender<Found>,
}

/// Where a declaration is named, and where it is declared, if that is in the
/// workspace.
#[derive(Default)]
struct Found {
    uses: Vec<Location>,
    declaration: Option<Location>,
}

/// A request for the declarations across the live workspaces whose names
/// match a query.
struct Symbols {
    query: String,
    encoding: PositionEncodingKind,
    reply: oneshot::Sender<Vec<WorkspaceSymbol>>,
}

/// The most symbols a search for them gives, the best matches first
const MAX_SYMBOLS: usize = 256;
/// The most modules one step of indexing loads, between requests
const INDEX_BATCH: usize = 32;
/// The most members a check for references checks from source at once
const REFERENCES_BATCH: usize = 64;
/// The most checks a search for references makes, which ends one that the
/// table keeps changing under
const REFERENCES_ROUNDS: usize = 256;
/// The most retries a synchronous check makes when files keep changing on disk
const SYNC_CHECK_ROUNDS: usize = 8;

enum Event {
    Projected {
        uri: Uri,
        document: Box<Document>,
        diagnostics: Vec<Diagnostic>,
        /// Whether a synchronous check just settled this projection's member
        checked: bool,
        done: oneshot::Sender<Arc<Document>>,
    },
    /// A check of a revision
    Checked {
        uri: Uri,
        member: Arc<Member>,
        checked: Checked,
    },
}

/// Compiles documents off the event loop, on a thread of its own, and type
/// checks their workspaces once their tables settle.
///
/// Projections and checks go to the applier task, which publishes those of
/// current revisions in the order the worker made them.
struct Worker {
    events: UnboundedSender<Event>,
    documents: Arc<Mutex<Documents>>,
    /// How long a workspace's table must settle before a check, or `None` not
    /// to check
    check_delay: Option<Duration>,
    /// When each workspace whose table changed is due to be checked
    pending: Vec<(Weak<Workspace>, Instant)>,
    /// The workspaces whose module paths are still to index, when nothing
    /// else is to do
    indexing: Vec<Weak<Workspace>>,
}

impl Worker {
    fn run(mut self, requests: mpsc::Receiver<Request>) {
        loop {
            // Few workspaces are live, so a scan finds the next check soon enough
            let due = self
                .pending
                .iter()
                .enumerate()
                .min_by_key(|(_, (_, deadline))| *deadline)
                .map(|(at, (_, deadline))| (at, *deadline));
            let idle = due.is_none_or(|(_, deadline)| deadline > Instant::now());
            let first = match due {
                _ if idle && !self.indexing.is_empty() => match requests.try_recv() {
                    Ok(first) => first,
                    Err(mpsc::TryRecvError::Empty) => {
                        self.index();
                        continue;
                    }
                    Err(mpsc::TryRecvError::Disconnected) => break,
                },
                None => match requests.recv() {
                    Ok(first) => first,
                    Err(mpsc::RecvError) => break,
                },
                Some((at, deadline)) => {
                    match requests.recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    {
                        Ok(first) => first,
                        Err(mpsc::RecvTimeoutError::Timeout) => {
                            let (workspace, _) = self.pending.swap_remove(at);
                            if let Some(workspace) = workspace.upgrade() {
                                self.check(&workspace);
                            }
                            continue;
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            };
            let batch: Vec<_> = iter::once(first).chain(requests.try_iter()).collect();
            // Only the newest revision of each document is worth compiling
            let superseded: Vec<bool> = (0..batch.len())
                .map(|i| match &batch[i] {
                    Request::Compile(job) => batch[i + 1..].iter().any(|later| match later {
                        Request::Compile(later) => later.uri == job.uri,
                        Request::Due(_)
                        | Request::SetCheckDelay(_)
                        | Request::References(_)
                        | Request::Symbols(_) => false,
                    }),
                    Request::Due(_)
                    | Request::SetCheckDelay(_)
                    | Request::References(_)
                    | Request::Symbols(_) => false,
                })
                .collect();
            for (request, superseded) in batch.into_iter().zip(superseded) {
                match request {
                    Request::Compile(job) if superseded => self.due(&job.workspace),
                    Request::Compile(job) => self.compile(job),
                    Request::Due(workspace) => self.due(&workspace),
                    Request::SetCheckDelay(delay) => self.check_delay = Some(delay),
                    Request::References(refs) => self.references(refs),
                    Request::Symbols(symbols) => self.symbols(symbols),
                }
            }
        }
    }

    /// Marks `workspace`'s module path for reindexing.
    fn mark_indexing(&mut self, workspace: &Arc<Workspace>) {
        workspace.reindex();
        if !(self.indexing.iter()).any(|indexing| indexing.as_ptr() == Arc::as_ptr(workspace)) {
            self.indexing.push(Arc::downgrade(workspace));
        }
    }

    /// Puts a workspace's check off until its table settles again.
    /// A change may have added or removed a module, so the workspace's module
    /// path is indexed again too.
    fn due(&mut self, workspace: &Arc<Workspace>) {
        let Some(delay) = self.check_delay else {
            return;
        };
        self.mark_indexing(workspace);
        let Some(deadline) = Instant::now().checked_add(delay) else {
            return;
        };
        let pending = self
            .pending
            .iter_mut()
            .find(|(pending, _)| pending.as_ptr() == Arc::as_ptr(workspace));
        match pending {
            Some((_, pending)) => *pending = deadline,
            None => self.pending.push((Arc::downgrade(workspace), deadline)),
        }
    }

    fn compile(&mut self, job: Job) {
        let Job {
            uri,
            workspace,
            member,
            encoding,
            done,
        } = job;
        let sync_check = self.check_delay == Some(Duration::ZERO);
        if sync_check {
            self.mark_indexing(&workspace);
        } else {
            self.due(&workspace);
        }
        if !workspace.current(&member) {
            return;
        }
        let projected = panic::catch_unwind(AssertUnwindSafe(|| {
            let unit = workspace.unit(&member);
            project(&uri, Some(member.clone()), unit, &encoding)
        }));
        // The panic hook has logged the panic itself
        let Ok(mut document) = projected else {
            log::error!("failed to compile {}", uri.as_str());
            if sync_check {
                self.due(&workspace);
            }
            return;
        };
        let checked = if sync_check {
            self.check_now(&workspace, Some(&member))
        } else {
            false
        };
        // The same text keeps its check until the workspace's is done
        let diagnostics = match member.checked() {
            Some(checked) => {
                *document.analyzed.get_mut().expect("analysis lock poisoned") =
                    checked.analyzed.clone();
                [&document.diagnostics[..], &checked.diagnostics].concat()
            }
            None => document.diagnostics.clone(),
        };
        _ = self.events.send(Event::Projected {
            uri,
            document: Box::new(document),
            diagnostics,
            checked,
            done,
        });
    }

    /// Checks a workspace immediately, skipping `Event::Checked` for `skip`
    /// (whose caller merges its check into `Event::Projected`), and returning
    /// whether `skip` was settled with an analysis.
    fn check_now(&mut self, workspace: &Arc<Workspace>, skip: Option<&Arc<Member>>) -> bool {
        self.pending
            .retain(|(pending, _)| pending.as_ptr() != Arc::as_ptr(workspace));
        let start = Instant::now();
        for _ in 0..SYNC_CHECK_ROUNDS {
            let round = panic::catch_unwind(AssertUnwindSafe(|| workspace.prepare()));
            match round {
                Ok(Round::Checks(checks)) => {
                    let settled = self.run_checks(workspace, checks, skip);
                    log::debug!("checked a workspace in {:?}", start.elapsed());
                    return settled;
                }
                Ok(Round::Changed) => continue,
                Err(_) => {
                    log::error!("failed to prepare a check");
                    return false;
                }
            }
        }
        // The table kept changing on disk; retry on the worker loop
        self.due(workspace);
        false
    }

    /// Checks a workspace whose table has settled.
    fn check(&mut self, workspace: &Arc<Workspace>) {
        let start = Instant::now();
        let round = panic::catch_unwind(AssertUnwindSafe(|| workspace.prepare()));
        let checks = match round {
            Ok(Round::Checks(checks)) => checks,
            // Its table changed, which puts the check off again
            Ok(Round::Changed) => return self.due(workspace),
            Err(_) => {
                log::error!("failed to prepare a check");
                return;
            }
        };
        self.run_checks(workspace, checks, None);
        log::debug!("checked a workspace in {:?}", start.elapsed());
    }

    /// Makes `checks` of a workspace, storing what each made of its members
    /// and publishing it for those the client has open. Skips `Event::Checked`
    /// for `skip` and returns whether `skip` was settled with an analysis.
    fn run_checks(
        &mut self,
        workspace: &Workspace,
        checks: Vec<Check>,
        skip: Option<&Arc<Member>>,
    ) -> bool {
        if checks.is_empty() {
            return false;
        }
        let encodings: HashMap<Uri, PositionEncodingKind> = {
            let documents = self.documents.lock().expect("documents lock poisoned");
            documents
                .handles
                .iter()
                .map(|(uri, handle)| (uri.clone(), handle.encoding.clone()))
                .collect()
        };
        let mut skipped_analyzed = false;
        for check in checks {
            let checked = panic::catch_unwind(AssertUnwindSafe(|| {
                check_units(workspace, &check, &encodings)
            }));
            let Ok((checked, typelibs)) = checked else {
                log::error!("failed to check");
                continue;
            };
            for member in workspace.settle(check, checked, typelibs) {
                // The compile diagnostics already published are all there is
                // to say about a unit the checker can't take
                if let Some(uri) = member.uri()
                    && let Some(checked) = member.checked()
                    && checked.analyzed.is_some()
                {
                    if skip.is_some_and(|skip| Arc::ptr_eq(&member, skip)) {
                        skipped_analyzed = true;
                        continue;
                    }
                    let uri = uri.clone();
                    _ = self.events.send(Event::Checked {
                        uri,
                        member,
                        checked,
                    });
                }
            }
        }
        skipped_analyzed
    }

    /// Takes a step of indexing the first workspace still to index.
    fn index(&mut self) {
        let Some(workspace) = self.indexing[0].upgrade() else {
            self.indexing.swap_remove(0);
            return;
        };
        let more = panic::catch_unwind(AssertUnwindSafe(|| workspace.index_step(INDEX_BATCH)));
        if !more.unwrap_or_else(|_| {
            log::error!("failed to index {}", workspace.root().display());
            false
        }) {
            self.indexing.swap_remove(0);
        }
    }

    /// Answers a request for references, checking the members that import
    /// the declaration's module, directly or transitively, whose checks
    /// aren't valid.
    fn references(&mut self, refs: Refs) {
        let Refs {
            workspace,
            name,
            encoding,
            reply,
        } = refs;
        let found = panic::catch_unwind(AssertUnwindSafe(|| {
            self.find_references(&workspace, &name, &encoding)
        }));
        let found = found.unwrap_or_else(|_| {
            log::error!("failed to find references");
            Found::default()
        });
        _ = reply.send(found);
    }

    fn find_references(
        &mut self,
        workspace: &Arc<Workspace>,
        name: &Name,
        encoding: &PositionEncodingKind,
    ) -> Found {
        while workspace.index_step(usize::MAX) {}
        let mut importers = workspace.importers(&name.module);
        for _ in 0..REFERENCES_ROUNDS {
            match workspace.prepare_for(&importers, REFERENCES_BATCH) {
                Round::Changed => {
                    self.due(workspace);
                    importers = workspace.importers(&name.module);
                }
                Round::Checks(checks) if checks.is_empty() => break,
                Round::Checks(checks) => {
                    self.run_checks(workspace, checks, None);
                }
            }
        }
        let mut found = Found::default();
        for member in &importers {
            let unit = workspace.unit(member);
            let Some(uri) = (member.uri().cloned()).or_else(|| Uri::from_file_path(member.path()))
            else {
                continue;
            };
            let index = DocumentIndex::new(unit.source(), encoding.clone());
            let mut ranges = Vec::new();
            if let Some(analyzed) = member.checked().and_then(|checked| checked.analyzed) {
                ranges.extend(references_in(&analyzed, &unit, name));
            }
            // Its own module names it as it names its other declarations
            if member.module() == Some(&*name.module) {
                let own = Modules::from([(
                    name.module.clone(),
                    Module {
                        uri: Some(uri.clone()),
                        source: member.source().clone(),
                    },
                )]);
                if let Some(Target::Source { id, .. }) = name.find(&own) {
                    let uses = uses_of(&unit, |node| node == id);
                    ranges.extend(uses.into_iter().map(|span| unit.byte_range(span)));
                    let declared = unit.node(id).and_then(|node| node.definition());
                    if let Some(span) = declared
                        && found.declaration.is_none()
                    {
                        let range = index.range_from_span(&span);
                        found.declaration = Some(Location::new(uri.clone(), range));
                    }
                }
            }
            for bytes in ranges {
                let range = index.range_from_offsets(bytes.start, bytes.end);
                let location = Location::new(uri.clone(), range);
                if !found.uses.contains(&location) {
                    found.uses.push(location);
                }
            }
        }
        found
    }

    /// Answers a request for workspace symbols, once every live workspace's
    /// module path is indexed.
    fn symbols(&mut self, symbols: Symbols) {
        let Symbols {
            query,
            encoding,
            reply,
        } = symbols;
        let found = panic::catch_unwind(AssertUnwindSafe(|| self.find_symbols(&query, &encoding)));
        let found = found.unwrap_or_else(|_| {
            log::error!("failed to find symbols");
            Vec::new()
        });
        _ = reply.send(found);
    }

    fn find_symbols(&self, query: &str, encoding: &PositionEncodingKind) -> Vec<WorkspaceSymbol> {
        let workspaces: Vec<_> = {
            let documents = self.documents.lock().expect("documents lock poisoned");
            documents.workspaces.live().collect()
        };
        // A file under a nested root may be a member of both workspaces, and
        // the client's buffer of it stands for it
        let mut sources = HashMap::<Key, (Arc<Member>, Arc<Unit<'static>>)>::new();
        for workspace in &workspaces {
            while workspace.index_step(usize::MAX) {}
            for (key, member, unit) in workspace.sources() {
                match sources.entry(key) {
                    Entry::Occupied(mut held)
                        if held.get().0.version().is_none() && member.version().is_some() =>
                    {
                        held.insert((member, unit));
                    }
                    Entry::Occupied(_) => {}
                    Entry::Vacant(slot) => {
                        slot.insert((member, unit));
                    }
                }
            }
        }
        let mut found = Vec::new();
        for (member, unit) in sources.values() {
            for declared in declarations_in(unit, member.module()) {
                if let Some(tier) = rank(&declared.name, query) {
                    found.push((tier, declared, member, unit));
                }
            }
        }
        found.sort_by(|(a_tier, a, a_member, _), (b_tier, b, b_member, _)| {
            let key = |tier, declared: &Declared, member: &Member| {
                let name = &declared.name;
                (
                    tier,
                    name.len(),
                    name.clone(),
                    member.path().to_owned(),
                    declared.span.start(),
                )
            };
            key(*a_tier, a, a_member).cmp(&key(*b_tier, b, b_member))
        });
        found.truncate(MAX_SYMBOLS);
        let mut indexes = HashMap::<*const Member, DocumentIndex<'_>>::new();
        found
            .into_iter()
            .filter_map(|(_, declared, member, unit)| {
                let uri = (member.uri().cloned()).or_else(|| Uri::from_file_path(member.path()))?;
                let index = indexes
                    .entry(Arc::as_ptr(member))
                    .or_insert_with(|| DocumentIndex::new(unit.source(), encoding.clone()));
                let range = index.range_from_span(&declared.span);
                Some(WorkspaceSymbol {
                    name: declared.name,
                    kind: declared.kind,
                    tags: None,
                    container_name: declared.container,
                    location: OneOf::Left(Location::new(uri, range)),
                    data: None,
                })
            })
            .collect()
    }
}

/// A declaration as the workspace symbols list it.
struct Declared {
    name: String,
    kind: SymbolKind,
    /// Its class, qualified by its module, or its module alone
    container: Option<String>,
    /// Its name
    span: diag::Span,
}

/// The declarations of `unit`, the source of `module` or of a script, that
/// other documents may name: those at its top level and the members of its
/// classes there.  Of the declarations of one name in one place, an
/// overload's implementation stands for its signatures.
fn declarations_in(unit: &Unit<'_>, module: Option<&str>) -> Vec<Declared> {
    let mut declared: Vec<Declared> = Vec::new();
    // Each entry's index, and whether it is only a signature
    let mut at = HashMap::<(Option<String>, String), (usize, bool)>::new();
    for (id, node) in unit.nodes() {
        let node_kind = node.kind();
        let (Some(kind), Some(span)) = (symbol_kind(&node_kind, unit), node.definition()) else {
            continue;
        };
        let Some(name) = Name::of(unit, module.unwrap_or_default(), id) else {
            continue;
        };
        let signature = matches!(
            node_kind,
            Kind::Function {
                type_only: true,
                ..
            } | Kind::Method {
                type_only: true,
                ..
            } | Kind::SpecialMethod {
                type_only: true,
                ..
            }
        );
        let (class, name) = match name.member {
            Some(member) => (Some(name.item), member),
            None => (None, name.item),
        };
        let container = match (module, class) {
            (Some(module), Some(class)) => Some(format!("{module}.{class}")),
            (Some(module), None) => Some(module.to_owned()),
            (None, class) => class,
        };
        let entry = Declared {
            name,
            kind,
            container,
            span,
        };
        match at.entry((entry.container.clone(), entry.name.clone())) {
            Entry::Occupied(mut held) if held.get().1 && !signature => {
                declared[held.get().0] = entry;
                held.insert((held.get().0, false));
            }
            Entry::Occupied(_) => {}
            Entry::Vacant(slot) => {
                slot.insert((declared.len(), signature));
                declared.push(entry);
            }
        }
    }
    declared
}

/// How well `name` matches a workspace symbol `query`, ignoring case, best
/// first: exactly, as a prefix, or as a subsequence; or `None`.
fn rank(name: &str, query: &str) -> Option<u8> {
    let name = name.to_lowercase();
    let query = query.to_lowercase();
    if name == query {
        return Some(0);
    }
    if name.starts_with(&query) {
        return Some(1);
    }
    let mut chars = name.chars();
    query.chars().all(|q| chars.any(|c| c == q)).then_some(2)
}

/// Where `unit`, as `analyzed` checked it, names the declaration `name`, as
/// byte ranges of its source: a member use reaching it, a path through a
/// module to it, a type naming it, and an import of it by name with each use
/// of the name it binds.
///
/// A member use and a path are judged as a whole, so each is narrowed to the
/// name it uses: a member's after its receiver, and a path's at its end.
fn references_in(analyzed: &Analyzed, unit: &Unit<'_>, name: &Name) -> Vec<ops::Range<usize>> {
    let names = |target: &Target<'_>| Name::of_target(target).as_ref() == Some(name);
    let ident = name.member.as_deref().unwrap_or(&name.item);
    let source = unit.source();
    let nodes: Vec<_> = analyzed.analysis.nodes(analyzed.unit).collect();
    let mut ranges = Vec::new();
    for (at, node) in nodes.iter().enumerate() {
        let typed = node.judgments().any(|judged| {
            let declaration = judged
                .declaration()
                .filter(|_| judged.role() == Role::Reference);
            declaration.is_some_and(|declaration| {
                name.member.is_none()
                    && declaration.module() == Some(&*name.module)
                    && declaration.name() == name.item
            })
        });
        let targets = dolang_ide::node_targets(analyzed.resolver(), *node);
        if !typed && !targets.iter().any(names) {
            continue;
        }
        let mut bytes = unit.byte_range(node.span());
        let text = source.get(bytes.clone()).unwrap_or_default();
        let member = node.judgments().any(|judged| judged.role() == Role::Member);
        // Nodes are in source order, outer before inner, so the receiver is
        // the next to start where the use does
        let receiver = nodes.get(at + 1).map(|next| next.span());
        let receiver = receiver.filter(|next| next.start() == node.span().start());
        match receiver.map(|receiver| unit.byte_range(receiver).end) {
            Some(end) if member => {
                let after = source.get(end..bytes.end).unwrap_or_default();
                if let Some(offset) = after.find(ident) {
                    bytes = end + offset..end + offset + ident.len();
                }
            }
            _ if text.len() > ident.len() && text.ends_with(ident) => {
                bytes.start = bytes.end - ident.len();
            }
            _ => {}
        }
        ranges.push(bytes);
    }
    let imports: HashSet<NodeId> = unit
        .nodes()
        .filter_map(|(id, node)| {
            let target = match node.kind() {
                Kind::ImportItem { module, item, .. } => dolang_ide::item(
                    analyzed.resolver(),
                    Some(unit.text(module)),
                    unit.text(item),
                ),
                Kind::PreludeItem { module, item, .. } => {
                    dolang_ide::item(analyzed.resolver(), Some(module), item)
                }
                _ => None,
            };
            target.as_ref().is_some_and(names).then_some(id)
        })
        .collect();
    let uses = uses_of(unit, |id| imports.contains(&id));
    ranges.extend(uses.into_iter().map(|span| unit.byte_range(span)));
    ranges
}

/// The spans of the tokens of `unit` that name a declaration `named` picks.
fn uses_of(unit: &Unit<'_>, named: impl Fn(NodeId) -> bool) -> Vec<diag::Span> {
    let mut spans = Vec::new();
    unit.tokens(&mut |_, span: diag::Span, node: Option<NodeId>, _| {
        if let Some(id) = node
            && !span.is_empty()
            && named(id)
        {
            spans.push(span);
        }
    });
    spans
}

/// Publishes what the worker made of current revisions, in order. Once the
/// checks it has are applied, it asks a client that `refresh_hints` for
/// inlay hints again.
async fn publish(
    client: Client,
    documents: Arc<Mutex<Documents>>,
    mut events: UnboundedReceiver<Event>,
    refresh_hints: Arc<AtomicBool>,
) {
    let lock = || documents.lock().expect("documents lock poisoned");
    let mut checked_any = false;
    while let Some(event) = events.recv().await {
        match event {
            Event::Projected {
                uri,
                document,
                diagnostics,
                checked,
                done,
            } => {
                let document = Arc::<Document>::from(document);
                let version = document.member.as_ref().and_then(|member| member.version());
                if lock().project(&uri, &document) {
                    client.publish_diagnostics(uri, diagnostics, version).await;
                    checked_any |= checked;
                }
                _ = done.send(document);
            }
            Event::Checked {
                uri,
                member,
                checked,
            } => {
                let document = lock().checked(&uri, &member);
                if let Some(document) = document {
                    *document.analyzed.lock().expect("analysis lock poisoned") = checked.analyzed;
                    let diagnostics = [&document.diagnostics[..], &checked.diagnostics].concat();
                    client
                        .publish_diagnostics(uri, diagnostics, member.version())
                        .await;
                    checked_any = true;
                }
            }
        }
        if mem::take(&mut checked_any) && refresh_hints.load(Ordering::Relaxed) {
            if events.is_empty() {
                // The client answers when it likes, so the events don't wait
                let client = client.clone();
                tokio::spawn(async move { client.inlay_hint_refresh().await });
            } else {
                checked_any = true;
            }
        }
    }
}

/// Compiles a document as the server projects it, as `module` if it is one,
/// with the configured prelude `imports`. The shell compiles a module under its
/// prelude as it does a script.
pub(crate) fn compile_document(
    path: &Path,
    text: String,
    imports: &[Import],
    module: Option<&str>,
) -> Unit<'static> {
    let mut config = CompileConfig::new();
    config.recover(true).document(true).typecheck(true);
    if let Some(module) = module {
        config.mode(Mode::Module {
            name: module.to_owned().into(),
        });
    }
    let mut prelude = config.prelude();
    for import in imports {
        match import {
            Import::Module(module) => {
                prelude = prelude.import_module(module.clone());
            }
            Import::TypeItem(module, item) => {
                prelude = prelude
                    .import_items(module.clone())
                    .type_item(item.clone())
                    .commit();
            }
            Import::TypeItemAs(module, item, bind) => {
                prelude = prelude
                    .import_items(module.clone())
                    .type_item_with_name(item.clone(), bind.clone())
                    .commit();
            }
            Import::Item(module, item) => {
                let items = prelude.import_items(module.clone());
                prelude = items.item(item.clone()).commit();
            }
            Import::ModuleAs(module, bind) => {
                prelude = prelude.import_module_with_name(module.clone(), bind.clone());
            }
            Import::ItemAs(module, item, bind) => {
                let items = prelude.import_items(module.clone());
                prelude = items.item_with_name(item.clone(), bind.clone()).commit();
            }
        }
    }
    config.unit(path, text)
}

/// Type checks a workspace's members together, against the typelibs of the
/// rest of what they import.
///
/// Gives each member the checker's diagnostics located in it, if the client
/// has it open, and the check's analysis, or no analysis when its unit failed
/// to compile and can't be checked; and the typelib the check wrote of it, if
/// it is a module whose imports all resolved.  A module with neither a source
/// that compiles nor a typelib is reported as not found.
pub(crate) fn check_units(
    workspace: &Workspace,
    check: &Check,
    encodings: &HashMap<Uri, PositionEncodingKind>,
) -> (Vec<Checked>, Typelibs) {
    let units: Vec<_> = check
        .members()
        .iter()
        .map(|member| workspace.unit(member))
        .collect();
    let mut builder = interface::check();
    builder.analysis(true).typelibs(true);
    let ids: Vec<_> = check
        .members()
        .iter()
        .zip(&units)
        .map(|(member, unit)| match builder.unit(unit) {
            Ok(id) => Some(id),
            // A source that failed to compile is left out, and imports of its
            // module are reported as not found
            Err(err) if matches!(err.kind(), ErrorKind::Fail) => None,
            Err(err) => {
                log::error!("cannot check {}: {err}", member.path().display());
                None
            }
        })
        .collect();
    // Each was read once, when a check wrote it or it was first found
    for interface in check.interfaces() {
        if let Err(err) = builder.typelib(interface.typelib()) {
            log::error!("cannot check against {}: {err}", interface.module());
        }
    }
    let checked = builder.run();
    // A module the check can't write a typelib of has none
    let typelibs = ids
        .iter()
        .map(|id| checked.typelib_owned((*id)?).ok())
        .collect();
    let at: HashMap<UnitId, usize> = ids
        .iter()
        .enumerate()
        .filter_map(|(at, id)| Some(((*id)?, at)))
        .collect();
    // Where each member's diagnostics are located, if the client has it open
    let documents: Vec<_> = check
        .members()
        .iter()
        .zip(&units)
        .map(|(member, unit)| {
            let uri = member.uri()?;
            let encoding = encodings.get(uri).cloned();
            let encoding = encoding.unwrap_or(PositionEncodingKind::UTF16);
            let index = DocumentIndex::new(unit.source(), encoding);
            Some((uri, index))
        })
        .collect();
    let mut diagnostics = vec![Vec::new(); units.len()];
    let mut patches = vec![Vec::new(); units.len()];
    for diag in checked.diagnostics() {
        let Some((id, &at)) = diag.span().unit().and_then(|id| Some((id, at.get(&id)?))) else {
            continue;
        };
        if let Some((uri, index)) = &documents[at] {
            let relate = |range, span: &diag::SourceSpan, message: String| {
                relate_checked(uri, index, &checked, id, range, span, message)
            };
            convert_diag(index, diag, relate, &mut diagnostics[at]);
            // A fix in another unit can't be applied to the document
            let own = |span: &diag::SourceSpan| span.unit() == Some(id);
            collect_patches(index, diag, own, &mut patches[at]);
        }
    }
    let names: Vec<_> = (ids.iter())
        .map(|id| id.map(|id| checked.name(id).map(str::to_owned)))
        .collect();
    let located: Vec<_> = (check.members().iter())
        .zip(&ids)
        .map(|(member, id)| {
            let id = (*id)?;
            let uri = match member.uri() {
                Some(uri) => uri.clone(),
                None => Uri::from_file_path(checked.path(id))?,
            };
            Some(Module {
                uri: Some(uri),
                source: member.source().clone(),
            })
        })
        .collect();
    // A script has no name to find it by; only its own document reaches it
    let modules: Modules = (names.iter().zip(&located))
        .filter_map(|(name, module)| Some((name.clone()??, module.clone()?)))
        .chain(
            // An interface with a source locates its declarations there: a
            // member's typelib in the unit it was written of, and an
            // installed export in a unit only lookups read
            check.interfaces().iter().filter_map(|interface| {
                let module = Module {
                    uri: interface.uri().cloned(),
                    source: interface.source()?.clone(),
                };
                Some((interface.module().to_owned(), module))
            }),
        )
        .collect();
    let modules = Arc::new(modules);
    let analysis = checked.into_analysis().map(Arc::new);
    let checked = ids
        .into_iter()
        .zip(names)
        .zip(located)
        .zip(diagnostics)
        .zip(patches)
        .map(|((((id, name), located), diagnostics), patches)| {
            let analyzed = id
                .zip(name)
                .zip(analysis.as_ref())
                .map(|((unit, name), analysis)| {
                    let own = located.filter(|_| name.is_none());
                    Arc::new(Analyzed {
                        unit,
                        name,
                        analysis: analysis.clone(),
                        modules: modules.clone(),
                        own,
                        patches,
                    })
                });
            Checked {
                diagnostics,
                analyzed,
            }
        })
        .collect();
    (checked, typelibs)
}

/// Related information for a span a checker diagnostic in the document `id`
/// annotates, which may lie in another unit.
///
/// A typelib's unit has no source here; its spans are located by line and byte
/// column at the path its typelib was written from.  A bundled typelib's path
/// is relative to the source tree it was built in, so its spans are named in
/// the message, on the diagnostic's own range.
fn relate_checked(
    uri: &Uri,
    index: &DocumentIndex<'_>,
    check: &typeck::Checked,
    id: UnitId,
    range: Range,
    span: &diag::SourceSpan,
    message: String,
) -> DiagnosticRelatedInformation {
    let unit = match span.unit() {
        Some(unit) if unit != id => unit,
        _ => {
            return DiagnosticRelatedInformation {
                location: Location::new(uri.clone(), index.range_from_span(&span.span())),
                message,
            };
        }
    };
    let path = check.path(unit);
    // Without the unit's text, the end is only known on the start's line
    let (start, len) = (span.span().start(), span.span().len());
    match path
        .is_absolute()
        .then(|| Uri::from_file_path(path))
        .flatten()
    {
        Some(uri) => DiagnosticRelatedInformation {
            location: Location::new(
                uri,
                Range::new(
                    Position::new(start.line_offset(), start.column_offset()),
                    Position::new(start.line_offset(), start.column_offset() + len),
                ),
            ),
            message,
        },
        None => DiagnosticRelatedInformation {
            location: Location::new(uri.clone(), range),
            message: format!(
                "{}:{}:{}: {message}",
                path.display(),
                start.line_number(),
                start.column_number()
            ),
        },
    }
}

fn severity(severity: diag::Severity) -> DiagnosticSeverity {
    match severity {
        diag::Severity::Error => DiagnosticSeverity::ERROR,
        diag::Severity::Warning => DiagnosticSeverity::WARNING,
        _ => DiagnosticSeverity::INFORMATION,
    }
}

/// Converts a diagnostic located in the document, appending it and its notes
/// to `out`.
///
/// `relate` makes related information for an annotation from the
/// diagnostic's range, the annotation's span and its message.
fn convert_diag(
    index: &DocumentIndex<'_>,
    diag: &diag::Diag,
    relate: impl Fn(Range, &diag::SourceSpan, String) -> DiagnosticRelatedInformation,
    out: &mut Vec<Diagnostic>,
) {
    let range = index.range_from_span(&diag.span().span());
    let mut converted = Diagnostic::new_simple(range, diag.message().to_string());
    converted.severity = Some(severity(diag.severity()));
    converted.related_information = Some(
        diag.annotations()
            .map(|ann| relate(range, &ann.span(), ann.message().to_string()))
            .collect(),
    );
    out.push(converted);
    for note in diag.notes() {
        let mut converted = Diagnostic::new_simple(range, note.message().to_string());
        converted.severity = Some(match note.kind() {
            diag::NoteKind::Help => DiagnosticSeverity::HINT,
            _ => DiagnosticSeverity::INFORMATION,
        });
        out.push(converted);
    }
}

/// Adds the fixes `diag` offers whose spans are `own` to `out`
fn collect_patches(
    index: &DocumentIndex<'_>,
    diag: &diag::Diag,
    own: impl Fn(&diag::SourceSpan) -> bool,
    out: &mut Vec<Patch>,
) {
    let diagnostic_range = index.range_from_span(&diag.span().span());
    let diagnostic_message = diag.message().to_string();
    let diagnostic_severity = severity(diag.severity());
    for patch in diag.patches().filter(|patch| own(&patch.span())) {
        out.push(Patch {
            diagnostic_range,
            diagnostic_severity,
            diagnostic_message: diagnostic_message.clone(),
            patch_range: index.range_from_span(&patch.span().span()),
            replacement: patch.sub().to_string(),
            title: patch.message().to_string(),
        });
    }
}

#[derive(Debug)]
struct DocumentIndex<'a> {
    content: &'a str,
    line_starts: Vec<usize>,
    position_encoding: PositionEncodingKind,
}

impl<'a> DocumentIndex<'a> {
    fn new(content: &'a str, position_encoding: PositionEncodingKind) -> Self {
        let mut line_starts = vec![0];
        for (offset, ch) in content.char_indices() {
            if ch == '\n' {
                line_starts.push(offset + 1);
            }
        }
        Self {
            content,
            line_starts,
            position_encoding,
        }
    }

    fn line_start(&self, offset: usize) -> (u32, usize) {
        debug_assert!(offset <= self.content.len());
        debug_assert!(self.content.is_char_boundary(offset));
        let line = self.line_starts.partition_point(|&start| start <= offset) - 1;
        (line as u32, self.line_starts[line])
    }

    fn position_from_offset(&self, offset: usize) -> Position {
        let (line, line_start) = self.line_start(offset);
        let character = if self.position_encoding == PositionEncodingKind::UTF8 {
            (offset - line_start) as u32
        } else if self.position_encoding == PositionEncodingKind::UTF16 {
            self.content[line_start..offset].encode_utf16().count() as u32
        } else {
            unreachable!("unsupported position encoding")
        };
        Position::new(line, character)
    }

    /// The byte offset of `position`, or `None` past the end of its line or
    /// the document.
    fn offset_from_position(&self, position: &Position) -> Option<usize> {
        let line_start = *self.line_starts.get(position.line as usize)?;
        let line_end = self
            .line_starts
            .get(position.line as usize + 1)
            .map_or(self.content.len(), |&next| next - 1);
        let line = &self.content[line_start..line_end];
        let character = position.character as usize;
        let within = if self.position_encoding == PositionEncodingKind::UTF8 {
            line.is_char_boundary(character).then_some(character)
        } else if self.position_encoding == PositionEncodingKind::UTF16 {
            let mut units = 0;
            line.char_indices()
                .map(|(offset, ch)| {
                    let at = units;
                    units += ch.len_utf16();
                    (at, offset)
                })
                .chain(iter::once((line.encode_utf16().count(), line.len())))
                .find(|&(at, _)| at == character)
                .map(|(_, offset)| offset)
        } else {
            unreachable!("unsupported position encoding")
        };
        Some(line_start + within?)
    }

    fn range_from_offsets(&self, start: usize, end: usize) -> Range {
        Range::new(
            self.position_from_offset(start),
            self.position_from_offset(end),
        )
    }

    /// Where `span` lies in the content, in bytes. A clamped span stops short.
    fn byte_range(&self, span: diag::Span) -> ops::Range<usize> {
        let start = span.start();
        let line = (self.line_starts.get(start.line_offset() as usize))
            .map_or(self.content.len(), |&line| line);
        let advance = |from: usize, count: u32| {
            (self.content[from..].char_indices())
                .nth(count as usize)
                .map_or(self.content.len(), |(offset, _)| from + offset)
        };
        let begin = advance(line, start.column_offset());
        begin..advance(begin, span.len())
    }

    fn range_from_span(&self, span: &diag::Span) -> Range {
        let range = self.byte_range(*span);
        self.range_from_offsets(range.start, range.end)
    }

    fn token_length_from_offsets(&self, start: usize, end: usize) -> u32 {
        debug_assert!(self.content.is_char_boundary(start));
        debug_assert!(self.content.is_char_boundary(end));
        if self.position_encoding == PositionEncodingKind::UTF8 {
            (end - start) as u32
        } else if self.position_encoding == PositionEncodingKind::UTF16 {
            self.content[start..end].encode_utf16().count() as u32
        } else {
            unreachable!("unsupported position encoding")
        }
    }

    fn token_length(&self, span: &diag::Span) -> u32 {
        let range = self.byte_range(*span);
        self.token_length_from_offsets(range.start, range.end)
    }
}

impl Backend {
    pub(crate) fn new(client: Client) -> Self {
        Self::with_check_delay(
            client,
            Some(CHECK_DELAY),
            site::default_dir(),
            default_doze_manifests_dir(),
        )
    }

    /// A backend that type checks documents once their edits have settled for
    /// `check_delay`, or never, resolves the exports of the programs installed
    /// in `site`, and loads resolved `doze` manifests from `manifests_dir`.
    fn with_check_delay(
        client: Client,
        check_delay: Option<Duration>,
        site: Option<PathBuf>,
        manifests_dir: Option<PathBuf>,
    ) -> Self {
        let documents = Arc::new(Mutex::new(Documents {
            handles: HashMap::new(),
            sources: HashMap::new(),
            workspaces: Workspaces::new(site.clone(), manifests_dir.clone()),
        }));
        let (worker, requests) = mpsc::channel();
        let (events, applied) = unbounded_channel();
        let worker_state = Worker {
            events,
            documents: documents.clone(),
            check_delay,
            pending: Vec::new(),
            indexing: Vec::new(),
        };
        // The thread exits once the backend drops its sender, and the applier
        // once the thread drops its own
        thread::Builder::new()
            .name("dolang-lsp-compile".to_owned())
            .stack_size(8 << 20)
            .spawn(move || worker_state.run(requests))
            .expect("failed to spawn the compile worker");
        let refresh_hints = Arc::<AtomicBool>::default();
        tokio::spawn(publish(
            client.clone(),
            documents.clone(),
            applied,
            refresh_hints.clone(),
        ));
        Self {
            documents,
            worker,
            client,
            config: Default::default(),
            position_encoding: RwLock::new(PositionEncodingKind::UTF16),
            refresh_hints,
            source_documents: AtomicBool::new(false),
            site,
            manifests_dir,
        }
    }

    /// The projection of the newest revision of a document the client has
    /// sent, once the worker has made it.
    ///
    /// A request's positions refer to the text the client last sent, so
    /// answering from an older projection would misplace them.
    /// What other modules name the declaration at `pos`: the one a use there
    /// names, else one declared there, if other modules may name it.
    fn name_at(&self, document: &Document, pos: &Position) -> Option<Name> {
        let reference = document.reference_at(pos);
        let index = DocumentIndex::new(document.unit.source(), self.position_encoding());
        if let (Some(analyzed), Some(offset)) =
            (document.analyzed(), index.offset_from_position(pos))
        {
            let (targets, _) = document.targets(&analyzed, offset, reference.map(|(_, id, _)| id));
            if let Some(name) = targets.iter().find_map(Name::of_target) {
                return Some(name);
            }
        }
        let (_, id, _) = reference?;
        Name::of(&document.unit, document.member.as_ref()?.module()?, id)
    }

    async fn document(&self, uri: &Uri) -> Option<Arc<Document>> {
        if let Some(source) = self.documents().sources.get(uri) {
            return Some(source.clone());
        }
        let revision = self.documents().handles.get(uri)?.revision.clone();
        if let Ok(document) = revision.await {
            return Some(document);
        }
        // The worker passed over the revision, superseded or failing to
        // compile it, so the last projection published is the best there is
        self.documents().handles.get(uri)?.projected.clone()
    }

    /// Answers `dolang/modulePath`: the workspace root of a document or
    /// directory, and the directories of its module path that exist, for
    /// running it the way the server checks it.
    async fn module_path(&self, params: TextDocumentIdentifier) -> Result<serde_json::Value> {
        let path = uri_to_file_path(&params.uri)
            .ok_or_else(|| jsonrpc::Error::invalid_params("expected a file: URI"))?;
        let dir = match path.is_dir() {
            true => &path,
            false => path.parent().unwrap_or(&path),
        };
        let workspace = self.documents().workspaces.open_dir(dir);
        Ok(serde_json::json!({
            "root": workspace.root(),
            "modulePath": workspace.module_dirs(),
        }))
    }

    /// The source at a URI of the server's own scheme: a bundled module's,
    /// or an installed export's.
    fn source(&self, uri: &Uri) -> Option<Arc<Parsed>> {
        let mut bundled = lookup::bundled().values();
        match bundled.find(|module| module.uri.as_ref() == Some(uri)) {
            Some(module) => Some(module.source.clone()),
            None => self.documents().workspaces.source(uri),
        }
    }

    /// Answers `dolang/source`: the text of a source that is no file, for a
    /// client to show.
    async fn source_text(&self, params: TextDocumentIdentifier) -> Result<serde_json::Value> {
        let source = self.source(&params.uri);
        let text = source.as_ref().and_then(|source| source.text());
        match text {
            Some(text) => Ok(serde_json::json!({ "text": text })),
            None => Err(jsonrpc::Error::invalid_params("no such source")),
        }
    }

    fn documents(&self) -> MutexGuard<'_, Documents> {
        self.documents.lock().expect("documents lock poisoned")
    }

    /// Sends a document's new revision to the worker, returning its future
    /// projection.
    fn submit(
        &self,
        uri: &Uri,
        workspace: &Arc<Workspace>,
        member: &Arc<Member>,
        encoding: &PositionEncodingKind,
    ) -> Revision {
        let (done, revision) = oneshot::channel();
        self.send(Request::Compile(Job {
            uri: uri.clone(),
            workspace: workspace.clone(),
            member: member.clone(),
            encoding: encoding.clone(),
            done,
        }));
        revision.shared()
    }

    /// Makes `text` the current revision of an open document as `version`,
    /// unless the client has sent a newer one, returning its future
    /// projection.
    fn revise(&self, uri: &Uri, version: i32, text: String) -> Option<Revision> {
        let mut documents = self.documents();
        if let Some(root) = documents
            .handles
            .get(uri)
            .filter(|handle| handle.workspace.manifest_stale())
            .map(|handle| handle.workspace.root().to_owned())
        {
            self.retire_workspaces(&mut documents, &[root]);
        }
        let handle = documents.handles.get_mut(uri)?;
        let key = handle.key.clone();
        let member = handle.workspace.revise(uri.clone(), key, version, text)?;
        handle.revision = self.submit(uri, &handle.workspace, &member, &handle.encoding);
        handle.member = member;
        Some(handle.revision.clone())
    }

    /// Retires the workspaces affected by configuration or manifest changes in
    /// `dirs`, moving their open documents to the workspaces they belong to
    /// now and re-submitting them for checking.
    fn retire_workspaces(&self, documents: &mut Documents, dirs: &[PathBuf]) {
        if dirs.is_empty() {
            return;
        }
        let Documents {
            handles,
            workspaces,
            ..
        } = documents;
        for dir in dirs {
            workspaces.retire(dir);
        }
        for (uri, handle) in handles {
            if workspaces.current(&handle.workspace) {
                continue;
            }
            handle.workspace.close(&handle.key);
            let workspace = workspaces.of(&handle.key);
            let (key, member) = (handle.key.clone(), &handle.member);
            let (Some(version), Some(text)) = (member.version(), member.text()) else {
                continue;
            };
            let text = text.to_owned();
            let Some(member) = workspace.revise(uri.clone(), key, version, text) else {
                continue;
            };
            handle.revision = self.submit(uri, &workspace, &member, &handle.encoding);
            handle.workspace = workspace;
            handle.member = member;
        }
    }

    fn send(&self, request: Request) {
        if self.worker.send(request).is_err() {
            log::error!("the compile worker has exited");
        }
    }

    fn choose_position_encoding(params: &InitializeParams) -> PositionEncodingKind {
        let offered = params
            .capabilities
            .general
            .as_ref()
            .and_then(|general| general.position_encodings.as_ref());
        if offered.is_some_and(|encodings| encodings.contains(&PositionEncodingKind::UTF8)) {
            PositionEncodingKind::UTF8
        } else {
            PositionEncodingKind::UTF16
        }
    }

    fn position_encoding(&self) -> PositionEncodingKind {
        self.position_encoding
            .read()
            .expect("position encoding lock poisoned")
            .clone()
    }
}

/// Projects a compiled document into what requests answer from.
fn project(
    uri: &Uri,
    member: Option<Arc<Member>>,
    unit: Arc<Unit<'static>>,
    encoding: &PositionEncodingKind,
) -> Document {
    let mut diags = Vec::new();
    let mut tokens = Vec::new();
    let mut refs = Vec::new();
    let mut decls: HashMap<NodeId, Decl> = HashMap::new();
    let mut patches = Vec::new();

    let content = unit.source();
    let index = DocumentIndex::new(content, encoding.clone());
    for diag in unit.diagnostics() {
        let relate = |_, span: &diag::SourceSpan, message: String| DiagnosticRelatedInformation {
            location: Location::new(uri.clone(), index.range_from_span(&span.span())),
            message,
        };
        convert_diag(&index, &diag, relate, &mut diags);
        collect_patches(&index, &diag, |_| true, &mut patches);
    }
    let statics = static_fields(&unit);
    unit.tokens(
        &mut |leaf, span: diag::Span, node: Option<NodeId>, context: Context| {
            // Punctuation and sigils have no semantic token type, so
            // they are left to the client's own syntax highlighting.
            if span.is_empty() || matches!(leaf, Token::Delim | Token::Sigil) {
                return;
            }
            let doc_node = node.and_then(|id| unit.node(id));
            let kind = doc_node.map(|node| node.kind());
            let (highlight, prelude) = dolang_ide::classify(leaf, kind.as_ref(), context);
            let mut modifiers = if prelude { MOD_PRELUDE } else { 0 };
            if let (Some(id), Some(def)) = (node, doc_node.and_then(|node| node.definition())) {
                modifiers |= declaration_modifiers(span, def, id, &statics);
            }
            tokens.push((token_type(highlight), modifiers, span));
        },
    );
    // A prelude binding has no source text, so there is nowhere in this file
    // to jump to, but it names an item of a bundled module. Its own span
    // stands in for its declaration, which also gets it references and
    // highlights.
    let references = dolang_ide::references(&unit);
    for reference in &references {
        let range = index.range_from_span(&reference.span);
        let def = unit.node(reference.id).and_then(|node| node.definition());
        refs.push((range, reference.id));
        decls
            .entry(reference.id)
            .or_insert_with(|| Decl {
                name_range: def.map_or(range, |def| index.range_from_span(&def)),
                uses: Vec::new(),
            })
            .uses
            .push(range);
    }

    let mut pre_line = 0;
    let mut pre_start = 0;

    tokens.sort_by_key(|(_, _, span)| span.start());
    refs.sort_by_key(|(range, _)| range.start);
    for decl in decls.values_mut() {
        decl.uses.sort_by_key(|range| range.start);
    }
    let symbols = build_symbols(&unit, &index);

    let tokens = tokens
        .into_iter()
        .map(|(token_type, modifiers, range)| {
            let start = index.position_from_offset(index.byte_range(range).start);
            let delta_line = start.line - pre_line;
            let token = SemanticToken {
                delta_line,
                delta_start: if delta_line == 0 {
                    start.character - pre_start
                } else {
                    start.character
                },
                length: index.token_length(&range),
                token_type,
                token_modifiers_bitset: modifiers,
            };
            pre_line = start.line;
            pre_start = start.character;
            token
        })
        .collect();

    Document {
        member,
        unit,
        diagnostics: diags,
        tokens,
        references,
        refs,
        decls,
        symbols,
        patches,
        analyzed: Mutex::new(None),
    }
}

/// Reads `initializationOptions.checkDelayMs`, returning `None` when unset or
/// invalid so the backend keeps its existing delay.
fn parse_check_delay(options: Option<&serde_json::Value>) -> Option<Duration> {
    let value = options?.get("checkDelayMs")?;
    if value.is_null() {
        return None;
    }
    match value.as_u64() {
        Some(ms) => Some(Duration::from_millis(ms)),
        None => {
            log::warn!("ignoring invalid initializationOptions.checkDelayMs: {value}");
            None
        }
    }
}

impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        let position_encoding = Self::choose_position_encoding(&params);
        {
            let mut guard = self.config.lock().await;
            guard.root = params
                .workspace_folders
                .as_ref()
                .and_then(|folders| folders.first())
                .and_then(|workspace| uri_to_file_path(&workspace.uri))
                .map(Cow::into_owned);
            if let Some(root) = guard.root.as_deref() {
                log::info!("project root: {}", root.display())
            } else {
                log::info!("project root: <not specified>")
            }
            guard.workspaces = params
                .workspace_folders
                .as_ref()
                .unwrap_or(&vec![])
                .iter()
                .filter_map(|w| uri_to_file_path(&w.uri).map(Cow::into_owned))
                .collect();
            for workspace in guard.workspaces.iter() {
                log::info!("workspace: {}", workspace.display())
            }
            self.documents()
                .workspaces
                .set_folder(guard.workspaces.first().cloned());
            let watched = (params.capabilities.workspace.as_ref())
                .and_then(|workspace| workspace.did_change_watched_files.as_ref());
            guard.watch = watched
                .and_then(|watched| watched.dynamic_registration)
                .unwrap_or(false);
            guard.watch_relative = watched
                .and_then(|watched| watched.relative_pattern_support)
                .unwrap_or(false);
            let refresh = (params.capabilities.workspace.as_ref())
                .and_then(|workspace| workspace.inlay_hint.as_ref())
                .and_then(|hints| hints.refresh_support)
                .unwrap_or(false);
            self.refresh_hints.store(refresh, Ordering::Relaxed);
            let sources = (params.initialization_options.as_ref())
                .and_then(|options| options.get("sourceDocuments"))
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false);
            self.source_documents.store(sources, Ordering::Relaxed);
            if let Some(delay) = parse_check_delay(params.initialization_options.as_ref()) {
                self.send(Request::SetCheckDelay(delay));
            }
        }
        *self
            .position_encoding
            .write()
            .expect("position encoding lock poisoned") = position_encoding.clone();
        Ok(InitializeResult {
            // Clients compare the version with their own to spot mismatches
            server_info: Some(ServerInfo {
                name: env!("CARGO_PKG_NAME").to_owned(),
                version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            }),
            offset_encoding: (position_encoding == PositionEncodingKind::UTF8)
                .then(|| "utf-8".to_owned()),
            capabilities: ServerCapabilities {
                position_encoding: Some(position_encoding),
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(true),
                        })),
                        ..Default::default()
                    },
                )),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    ..Default::default()
                }),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensRegistrationOptions(
                        SemanticTokensRegistrationOptions {
                            text_document_registration_options: TextDocumentRegistrationOptions {
                                document_selector: Some(
                                    ["file", "untitled", lookup::SOURCE_SCHEME]
                                        .map(|scheme| DocumentFilter {
                                            language: Some("dolang".to_string()),
                                            scheme: Some(scheme.to_string()),
                                            pattern: None,
                                        })
                                        .into(),
                                ),
                            },
                            semantic_tokens_options: SemanticTokensOptions {
                                work_done_progress_options: WorkDoneProgressOptions::default(),
                                legend: SemanticTokensLegend {
                                    token_types: LEGEND_TYPES.to_vec(),
                                    token_modifiers: TOKEN_MODIFIERS.to_vec(),
                                },
                                range: Some(false),
                                full: Some(SemanticTokensFullOptions::Bool(true)),
                            },
                            static_registration_options: StaticRegistrationOptions::default(),
                        },
                    ),
                ),
                code_action_provider: Some(CodeActionProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                inlay_hint_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                ..Default::default()
            },
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let config = self.config.lock().await;
        if !config.watch {
            return;
        }
        let mut watchers: Vec<_> = ["**/*.dol", "**/.dolang-lsp.toml", "**/doze.toml"]
            .map(|pattern| GlobPattern::String(pattern.to_owned()))
            .into();
        // A reinstall replaces a bundle or link file in the site directory,
        // whose exports a check reads again; without a watcher, the next
        // check does
        let site = (self.site.as_ref())
            .filter(|_| config.watch_relative)
            .and_then(|site| Uri::from_file_path(site.join("pkg")));
        if let Some(base_uri) = site {
            watchers.extend(["*.dolz", "*.json"].map(|pattern| {
                GlobPattern::Relative(RelativePattern {
                    base_uri: OneOf::Right(base_uri.clone()),
                    pattern: pattern.to_owned(),
                })
            }));
        }
        // `doze fetch` / `doze update` writes resolved project manifests into
        // the user-private cache directory
        let manifests = (self.manifests_dir.as_ref())
            .filter(|_| config.watch_relative)
            .and_then(Uri::from_file_path);
        if let Some(base_uri) = manifests {
            watchers.push(GlobPattern::Relative(RelativePattern {
                base_uri: OneOf::Right(base_uri),
                pattern: "*.json".to_owned(),
            }));
        }
        drop(config);
        let watchers = (watchers.into_iter())
            .map(|glob_pattern| FileSystemWatcher {
                glob_pattern,
                kind: None,
            })
            .collect();
        let options = DidChangeWatchedFilesRegistrationOptions { watchers };
        let registration = Registration {
            id: "watched-files".to_owned(),
            method: "workspace/didChangeWatchedFiles".to_owned(),
            register_options: Some(serde_json::to_value(options).expect("options serialize")),
        };
        if let Err(err) = self.client.register_capability(vec![registration]).await {
            log::error!("failed to watch files: {err}");
        }
    }

    // Opening, changing and closing a document update the tables before
    // their first `await`, so they apply in the order the client sent them
    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let TextDocumentItem {
            uri, text, version, ..
        } = params.text_document;
        // A source that is no file is read as it is: it's in no workspace, so
        // nothing checks it, and it has no diagnostics to show
        if lookup::is_source(&uri) {
            let Some(source) = self.source(&uri) else {
                return;
            };
            let unit = source.unit(|| settings::default_prelude().into()).clone();
            let mut document = project(&uri, None, unit, &self.position_encoding());
            document.diagnostics.clear();
            document.patches.clear();
            self.documents().sources.insert(uri, Arc::new(document));
            return;
        }
        // Whatever the client opens is a document, whether or not its name
        // says so
        let Some(key) = document_key(&uri) else {
            return;
        };
        let encoding = self.position_encoding();
        let mut documents = self.documents();
        // Opened again without a close, it starts over
        if let Some(old) = documents.handles.remove(&uri) {
            old.workspace.close(&old.key);
            self.send(Request::Due(old.workspace));
        }
        let workspace = documents.workspaces.of(&key);
        // Unless another URI has a newer version of the same file open
        if let Some(member) = workspace.revise(uri.clone(), key.clone(), version, text) {
            let revision = self.submit(&uri, &workspace, &member, &encoding);
            let handle = Handle {
                workspace,
                key,
                encoding,
                member,
                revision,
                projected: None,
            };
            documents.handles.insert(uri, handle);
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let VersionedTextDocumentIdentifier { uri, version } = params.text_document;
        let Some(change) = params.content_changes.into_iter().last() else {
            return;
        };
        self.revise(&uri, version, change.text);
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        let uri = params.text_document.uri;
        let Some(text) = params.text else {
            return;
        };
        // The saved text, as the version the document is at
        let version = self
            .documents()
            .handles
            .get(&uri)
            .and_then(|handle| handle.member.version());
        let Some(saved) = version.and_then(|version| self.revise(&uri, version, text)) else {
            return;
        };
        // Refresh once the saved text's tokens are published, or the worker
        // has passed over it
        _ = saved.await;
        _ = self.client.semantic_tokens_refresh().await;
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let Some(document) = self.document(&params.text_document.uri).await else {
            return Ok(None);
        };
        Ok(Some(SemanticTokensResult::Tokens(SemanticTokens {
            data: document.tokens.clone(),
            ..Default::default()
        })))
    }

    async fn code_action(
        &self,
        params: CodeActionParams,
    ) -> Result<Option<Vec<CodeActionOrCommand>>> {
        let Some(document) = self.document(&params.text_document.uri).await else {
            return Ok(None);
        };

        // The check's fixes are of the text it checked, which is the
        // document's while it keeps the check
        let analyzed = document.analyzed();
        let checked = analyzed.iter().flat_map(|analyzed| &analyzed.patches);
        let mut actions = Vec::new();

        for patch in document.patches.iter().chain(checked) {
            let cursor_in_diagnostic =
                range_contains_position(patch.diagnostic_range, params.range.start);
            let cursor_in_patch = range_contains_position(patch.patch_range, params.range.start);

            if cursor_in_diagnostic || cursor_in_patch {
                actions.push(CodeActionOrCommand::CodeAction(CodeAction {
                    title: patch.title.clone(),
                    kind: Some(CodeActionKind::QUICKFIX),
                    edit: Some(WorkspaceEdit {
                        changes: Some({
                            let mut changes = std::collections::HashMap::new();
                            changes.insert(
                                params.text_document.uri.clone(),
                                vec![TextEdit {
                                    range: patch.patch_range,
                                    new_text: patch.replacement.clone(),
                                }],
                            );
                            changes
                        }),
                        ..Default::default()
                    }),
                    diagnostics: Some(vec![Diagnostic {
                        range: patch.diagnostic_range,
                        severity: Some(patch.diagnostic_severity),
                        message: patch.diagnostic_message.clone(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }));
            }
        }

        Ok(Some(actions))
    }

    async fn shutdown(&self) -> Result<()> {
        log::debug!("shutting down");
        Ok(())
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let mut documents = self.documents();
        documents.sources.remove(&params.text_document.uri);
        let handle = documents.handles.remove(&params.text_document.uri);
        drop(documents);
        if let Some(handle) = handle {
            handle.workspace.close(&handle.key);
            self.send(Request::Due(handle.workspace));
        }
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        log::debug!("change config: {params:?}")
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        log::debug!("change workspace: {params:?}")
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let mut configs = Vec::new();
        let mut manifest_changed = false;
        for event in params.changes {
            let Some(path) = uri_to_file_path(&event.uri).map(Cow::into_owned) else {
                continue;
            };
            // A project file moves a root, and a configuration or resolved
            // manifest changes a workspace's settings
            if path
                .file_name()
                .is_some_and(|name| name == CONFIG_FILE_NAME || name == PROJECT_FILE_NAME)
            {
                configs.extend(path.parent().map(Path::to_owned));
            } else if self
                .manifests_dir
                .as_ref()
                .is_some_and(|dir| path.parent() == Some(dir.as_path()))
                && path.extension().is_some_and(|ext| ext == "json")
            {
                manifest_changed = true;
            }
        }
        let mut documents = self.documents();
        // A check looks at the files its workspace loaded or looked for
        for workspace in documents.workspaces.live() {
            if manifest_changed && workspace.manifest_stale() {
                configs.push(workspace.root().to_owned());
            }
            self.send(Request::Due(workspace));
        }
        // A changed configuration or manifest moves the documents of the
        // workspaces it affects to the workspaces they have now
        self.retire_workspaces(&mut documents, &configs);
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let Some(document) = self
            .document(&params.text_document_position_params.text_document.uri)
            .await
        else {
            return Ok(None);
        };
        let pos = &params.text_document_position_params.position;
        let encoding = self.position_encoding();
        let sources = self.source_documents.load(Ordering::Relaxed);
        let reference = document.reference_at(pos);
        let index = DocumentIndex::new(document.unit.source(), encoding.clone());
        let analyzed = document.analyzed();
        let mut found: Vec<Location> = Vec::new();
        if let (Some(analyzed), Some(offset)) =
            (analyzed.as_deref(), index.offset_from_position(pos))
        {
            let (targets, chosen) =
                document.targets(analyzed, offset, reference.map(|(_, id, _)| id));
            for target in &targets {
                let Some(location) = location(target, chosen, encoding.clone(), sources) else {
                    continue;
                };
                if !found.contains(&location) {
                    found.push(location);
                }
            }
        }
        match found.len() {
            0 => {}
            1 => return Ok(found.pop().map(GotoDefinitionResponse::Scalar)),
            _ => return Ok(Some(GotoDefinitionResponse::Array(found))),
        }
        let Some((_, id, decl)) = reference else {
            return Ok(None);
        };
        // With no check to locate it, an import or the prelude still names an
        // item of a bundled module
        let bundled = (dolang_ide::declared(&document.unit, id).into_iter())
            .find_map(|declared| match declared {
                Declaration::Bundled { module, item, .. } => bundled_target(&module, &item),
                _ => None,
            })
            .and_then(|target| location(&target, None, encoding, sources));
        if let Some(location) = bundled {
            return Ok(Some(GotoDefinitionResponse::Scalar(location)));
        }
        // A name declared here, or in a module with no source
        Ok(Some(GotoDefinitionResponse::Scalar(Location {
            uri: params
                .text_document_position_params
                .text_document
                .uri
                .clone(),
            range: decl.name_range,
        })))
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let Some(document) = self
            .document(&params.text_document_position_params.text_document.uri)
            .await
        else {
            return Ok(None);
        };
        let pos = &params.text_document_position_params.position;
        let index = DocumentIndex::new(document.unit.source(), self.position_encoding());
        let source = document.unit.source();
        let Some(offset) =
            (index.offset_from_position(pos)).filter(|&offset| source.is_char_boundary(offset))
        else {
            return Ok(None);
        };
        let at = document.unit.locate(offset..offset);
        let analyzed = document.analyzed();
        let checked = analyzed.as_deref().map(Analyzed::checked);
        let Some(hover) = dolang_ide::hover(
            &document.unit,
            &document.references,
            checked.as_ref(),
            at,
            Described::of,
        ) else {
            return Ok(None);
        };
        let docs = &hover.declarations;
        // Signatures say what the checked type would
        let signatures = hover.complete
            && !docs.is_empty()
            && docs.iter().all(|doc| matches!(doc.shape, Shape::Signature));
        let render = |typed| {
            let docs: Vec<_> = docs.iter().filter_map(|doc| doc.render(typed)).collect();
            (!docs.is_empty()).then(|| docs.join("\n\n---\n\n"))
        };
        let value = match &hover.types[..] {
            [] => match render(false) {
                Some(markdown) => markdown,
                None => return Ok(None),
            },
            lines => {
                let lines: Vec<_> = (lines.iter())
                    .map(|line| signature::typed(line.name.as_deref(), &line.ty, line.overload))
                    .collect();
                let typed = format!("```dolang\n{}\n```", lines.join("\n"));
                match render(!signatures) {
                    Some(markdown) if signatures => markdown,
                    Some(markdown) => format!("{typed}\n\n---\n\n{markdown}"),
                    None => typed,
                }
            }
        };
        Ok(Some(Hover {
            contents: HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value,
            }),
            range: Some(index.range_from_span(&hover.span)),
        }))
    }

    /// The checked types of the range's unannotated bindings. A document
    /// edited since its last check has none until the next one finishes.
    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let Some(document) = self.document(&params.text_document.uri).await else {
            return Ok(None);
        };
        let Some(analyzed) = document.analyzed() else {
            return Ok(Some(vec![]));
        };
        let index = DocumentIndex::new(document.unit.source(), self.position_encoding());
        let range = params.range;
        let hints = dolang_ide::hints(&document.unit, &analyzed.checked())
            .into_iter()
            .filter_map(|hint| {
                let end = index.byte_range(hint.name).end;
                let position = index.position_from_offset(end);
                (range.start <= position && position <= range.end).then(|| InlayHint {
                    position,
                    label: InlayHintLabel::String(hint.label),
                    kind: Some(InlayHintKind::TYPE),
                    text_edits: hint.edit.map(|new_text| {
                        let range = Range::new(position, position);
                        vec![TextEdit { range, new_text }]
                    }),
                    tooltip: hint.tooltip.map(InlayHintTooltip::String),
                    padding_left: None,
                    padding_right: None,
                    data: None,
                })
            })
            .collect();
        Ok(Some(hints))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        let Some(document) = self.document(&params.text_document.uri).await else {
            return Ok(None);
        };
        let symbols = document.symbols.clone();
        Ok(Some(DocumentSymbolResponse::Nested(symbols)))
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<WorkspaceSymbolResponse>> {
        if params.query.is_empty() {
            return Ok(Some(WorkspaceSymbolResponse::Nested(Vec::new())));
        }
        let (reply, found) = oneshot::channel();
        self.send(Request::Symbols(Symbols {
            query: params.query,
            encoding: self.position_encoding(),
            reply,
        }));
        Ok(found.await.ok().map(WorkspaceSymbolResponse::Nested))
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let Some(document) = self.document(uri).await else {
            return Ok(None);
        };
        let pos = &params.text_document_position.position;
        let include_declaration = params.context.include_declaration;
        let reference = document.reference_at(pos);
        let local = reference.map(|(_, _, decl)| {
            (decl.uses.iter())
                .filter(|range| include_declaration || **range != decl.name_range)
                .map(|range| Location::new(uri.clone(), *range))
                .collect::<Vec<_>>()
        });
        let workspace = self
            .documents()
            .handles
            .get(uri)
            .map(|handle| handle.workspace.clone());
        let (Some(name), Some(workspace)) = (self.name_at(&document, pos), workspace) else {
            return Ok(local);
        };
        let (reply, found) = oneshot::channel();
        self.send(Request::References(Refs {
            workspace,
            name,
            encoding: self.position_encoding(),
            reply,
        }));
        let Ok(found) = found.await else {
            return Ok(local);
        };
        let mut uses = found.uses;
        if !include_declaration && let Some(declaration) = &found.declaration {
            uses.retain(|location| location != declaration);
        }
        for location in local.into_iter().flatten() {
            if !uses.contains(&location) {
                uses.push(location);
            }
        }
        uses.sort_by(|a, b| (a.uri.as_str(), a.range.start).cmp(&(b.uri.as_str(), b.range.start)));
        Ok(Some(uses))
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let Some(document) = self.document(uri).await else {
            return Ok(None);
        };
        let Some(decl) = document.decl_at(&params.text_document_position_params.position) else {
            return Ok(None);
        };
        Ok(Some(
            decl.uses
                .iter()
                .map(|range| DocumentHighlight {
                    range: *range,
                    // The only write a single file can be sure of is the one
                    // that introduced the name.
                    kind: Some(if *range == decl.name_range {
                        DocumentHighlightKind::WRITE
                    } else {
                        DocumentHighlightKind::TEXT
                    }),
                })
                .collect(),
        ))
    }
}

pub(crate) fn build_service() -> (LspService<Backend>, ClientSocket) {
    service(Backend::new)
}

/// The service for backends `init` makes, with the server's custom requests.
fn service(init: impl FnOnce(Client) -> Backend) -> (LspService<Backend>, ClientSocket) {
    LspService::build(init)
        .custom_method("dolang/modulePath", Backend::module_path)
        .custom_method("dolang/source", Backend::source_text)
        .finish()
}

fn uri_to_file_path(uri: &Uri) -> Option<Cow<'_, Path>> {
    (uri.scheme().as_str() == "file")
        .then_some(())
        .and_then(|()| uri.to_file_path())
}

/// What a workspace knows a document the client opens by: a file, or a
/// buffer with none.
fn document_key(uri: &Uri) -> Option<Key> {
    match uri.scheme().as_str() {
        "untitled" => Some(Key::Untitled(uri.clone())),
        _ => Some(Key::File(uri_to_file_path(uri)?.into_owned())),
    }
}

fn range_contains_position(range: Range, position: Position) -> bool {
    (range.start.line < position.line
        || (range.start.line == position.line && range.start.character <= position.character))
        && (range.end.line > position.line
            || (range.end.line == position.line && range.end.character >= position.character))
}

#[cfg(test)]
mod tests {
    use std::{fs, time::Duration};

    use futures::{SinkExt, StreamExt};
    use serde::{Serialize, de::DeserializeOwned};
    use serde_json::{Value, json};
    use tower::{Service, ServiceExt};
    use tower_lsp_server::jsonrpc::{Request, Response};
    use tower_lsp_server::ls_types::{notification, request};
    use tower_lsp_server::ls_types::{notification::Notification as _, request::Request as _};

    use super::*;
    use crate::{module_path::tests::Directory, site::tests::write_bundle, typelib_index};

    struct Harness {
        service: LspService<Backend>,
        socket: ClientSocket,
        next_id: i64,
        /// Whether it initializes as a client that refreshes inlay hints
        refreshes_hints: bool,
        /// Whether the client shows sources that are no files
        shows_sources: bool,
        /// Optional `checkDelayMs` initialization option to send
        check_delay_ms: Option<Value>,
    }

    impl Harness {
        /// A server that doesn't type check, so each change publishes once.
        fn new() -> Self {
            Self::with_check_delay(None)
        }

        /// A server that type checks documents once edits settle for `delay`.
        fn checking(delay: Duration) -> Self {
            Self::with_check_delay(Some(delay))
        }

        fn with_check_delay(delay: Option<Duration>) -> Self {
            Self::with_site(delay, None)
        }

        /// A server that resolves the exports of the programs installed in
        /// the site directory `site`, if given.
        fn with_site(delay: Option<Duration>, site: Option<PathBuf>) -> Self {
            Self::with_dirs(delay, site, None)
        }

        fn with_dirs(
            delay: Option<Duration>,
            site: Option<PathBuf>,
            manifests_dir: Option<PathBuf>,
        ) -> Self {
            let (service, socket) = service(move |client| {
                Backend::with_check_delay(client, delay, site, manifests_dir)
            });
            Self {
                service,
                socket,
                next_id: 1,
                refreshes_hints: false,
                shows_sources: false,
                check_delay_ms: None,
            }
        }

        async fn send_request<R>(&mut self, params: R::Params) -> R::Result
        where
            R: request::Request,
            R::Params: Serialize,
            R::Result: DeserializeOwned,
        {
            let id = self.next_id;
            self.next_id += 1;
            let response = self
                .service
                .ready()
                .await
                .unwrap()
                .call(
                    Request::build(R::METHOD)
                        .params(serde_json::to_value(params).unwrap())
                        .id(id)
                        .finish(),
                )
                .await
                .unwrap()
                .unwrap();
            let (_, body) = response.into_parts();
            serde_json::from_value(body.unwrap()).unwrap()
        }

        /// The workspace root and module path the server reports for `path`.
        async fn module_path(&mut self, path: &Path) -> (PathBuf, Vec<PathBuf>) {
            let id = self.next_id;
            self.next_id += 1;
            let uri = Uri::from_file_path(path).unwrap();
            let response = self
                .service
                .ready()
                .await
                .unwrap()
                .call(
                    Request::build("dolang/modulePath")
                        .params(json!({ "uri": uri }))
                        .id(id)
                        .finish(),
                )
                .await
                .unwrap()
                .unwrap();
            let (_, body) = response.into_parts();
            let body = body.unwrap();
            (
                serde_json::from_value(body["root"].clone()).unwrap(),
                serde_json::from_value(body["modulePath"].clone()).unwrap(),
            )
        }

        /// The text the server gives for the source at `uri`, if it has it.
        async fn source_text(&mut self, uri: &Uri) -> Option<String> {
            let id = self.next_id;
            self.next_id += 1;
            let request = Request::build("dolang/source")
                .params(json!({ "uri": uri }))
                .id(id)
                .finish();
            let response = self.service.ready().await.unwrap().call(request).await;
            let (_, body) = response.unwrap().unwrap().into_parts();
            serde_json::from_value(body.ok()?["text"].clone()).unwrap()
        }

        /// Opens a document the server publishes nothing for.
        async fn open_source(&mut self, uri: Uri, text: &str) {
            self.send_notification::<notification::DidOpenTextDocument>(
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri,
                        language_id: "dolang".to_owned(),
                        version: 1,
                        text: text.to_owned(),
                    },
                },
            )
            .await;
        }

        async fn send_notification<N>(&mut self, params: N::Params)
        where
            N: notification::Notification,
            N::Params: Serialize,
        {
            let response = self
                .service
                .ready()
                .await
                .unwrap()
                .call(
                    Request::build(N::METHOD)
                        .params(serde_json::to_value(params).unwrap())
                        .finish(),
                )
                .await
                .unwrap();
            assert!(response.is_none());
        }

        async fn next_client_request(&mut self) -> Request {
            tokio::time::timeout(Duration::from_secs(1), self.socket.next())
                .await
                .unwrap()
                .unwrap()
        }

        async fn next_client_notification<N>(&mut self) -> N::Params
        where
            N: notification::Notification,
            N::Params: DeserializeOwned,
        {
            let request = self.next_client_request().await;
            assert_eq!(request.method(), N::METHOD);
            assert!(request.id().is_none());
            serde_json::from_value(request.params().cloned().unwrap_or(Value::Null)).unwrap()
        }

        async fn initialize(&mut self, offered: Vec<PositionEncodingKind>) -> InitializeResult {
            self.initialize_in(offered, &[]).await
        }

        /// Initializes the server with the client's `folders` open.
        async fn initialize_in(
            &mut self,
            offered: Vec<PositionEncodingKind>,
            folders: &[&Path],
        ) -> InitializeResult {
            let folders = folders
                .iter()
                .map(|folder| WorkspaceFolder {
                    uri: Uri::from_file_path(folder).unwrap(),
                    name: folder.display().to_string(),
                })
                .collect::<Vec<_>>();
            let mut init_options = serde_json::Map::new();
            if self.shows_sources {
                init_options.insert("sourceDocuments".to_owned(), json!(true));
            }
            if let Some(delay) = &self.check_delay_ms {
                init_options.insert("checkDelayMs".to_owned(), delay.clone());
            }
            let initialization_options =
                (!init_options.is_empty()).then_some(Value::Object(init_options));
            let result = self
                .send_request::<request::Initialize>(InitializeParams {
                    capabilities: ClientCapabilities {
                        general: Some(GeneralClientCapabilities {
                            position_encodings: Some(offered),
                            ..Default::default()
                        }),
                        workspace: self.refreshes_hints.then(|| WorkspaceClientCapabilities {
                            inlay_hint: Some(InlayHintWorkspaceClientCapabilities {
                                refresh_support: Some(true),
                            }),
                            ..Default::default()
                        }),
                        ..Default::default()
                    },
                    workspace_folders: (!folders.is_empty()).then_some(folders),
                    initialization_options,
                    ..Default::default()
                })
                .await;
            self.send_notification::<notification::Initialized>(InitializedParams {})
                .await;
            result
        }

        async fn open(&mut self, uri: Uri, text: &str, version: i32) -> PublishDiagnosticsParams {
            self.send_notification::<notification::DidOpenTextDocument>(
                DidOpenTextDocumentParams {
                    text_document: TextDocumentItem {
                        uri,
                        language_id: "dolang".to_owned(),
                        version,
                        text: text.to_owned(),
                    },
                },
            )
            .await;
            self.next_client_notification::<notification::PublishDiagnostics>()
                .await
        }

        async fn change(&mut self, uri: Uri, text: &str, version: i32) {
            self.send_notification::<notification::DidChangeTextDocument>(
                DidChangeTextDocumentParams {
                    text_document: VersionedTextDocumentIdentifier { uri, version },
                    content_changes: vec![TextDocumentContentChangeEvent {
                        range: None,
                        range_length: None,
                        text: text.to_owned(),
                    }],
                },
            )
            .await;
        }

        async fn close(&mut self, uri: Uri) {
            self.send_notification::<notification::DidCloseTextDocument>(
                DidCloseTextDocumentParams {
                    text_document: TextDocumentIdentifier { uri },
                },
            )
            .await;
        }

        async fn watched(&mut self, changes: &[(&Path, FileChangeType)]) {
            let changes = changes
                .iter()
                .map(|&(path, typ)| FileEvent::new(Uri::from_file_path(path).unwrap(), typ))
                .collect();
            self.send_notification::<notification::DidChangeWatchedFiles>(
                DidChangeWatchedFilesParams { changes },
            )
            .await;
        }

        /// The next diagnostics the server publishes for `uri`, passing over
        /// those of other documents.
        async fn next_publish_for(&mut self, uri: &Uri) -> PublishDiagnosticsParams {
            loop {
                let published = self.next_publish().await;
                if published.uri == *uri {
                    return published;
                }
            }
        }

        /// Asserts the server sends the client nothing more for a while.
        async fn quiet(&mut self) {
            let next = tokio::time::timeout(Duration::from_millis(250), self.socket.next()).await;
            assert!(next.is_err(), "unexpected message: {next:?}");
        }

        /// The next diagnostics the server publishes, waiting long enough for a
        /// debug build's check on a loaded machine.
        async fn next_publish(&mut self) -> PublishDiagnosticsParams {
            let request = tokio::time::timeout(Duration::from_secs(30), self.socket.next())
                .await
                .expect("no diagnostics published")
                .unwrap();
            assert_eq!(request.method(), notification::PublishDiagnostics::METHOD);
            serde_json::from_value(request.params().cloned().unwrap()).unwrap()
        }
    }

    /// Undo the delta encoding so a token can be named by where it starts.
    fn absolute_tokens(data: &[SemanticToken]) -> Vec<((u32, u32), u32, u32)> {
        let mut absolute = Vec::new();
        let (mut line, mut start) = (0, 0);
        for token in data {
            if token.delta_line != 0 {
                line += token.delta_line;
                start = 0;
            }
            start += token.delta_start;
            absolute.push((
                (line, start),
                token.token_type,
                token.token_modifiers_bitset,
            ));
        }
        absolute
    }

    fn token_at(absolute: &[((u32, u32), u32, u32)], line: u32, col: u32) -> (u32, u32) {
        absolute
            .iter()
            .find(|((l, c), _, _)| (*l, *c) == (line, col))
            .map(|(_, ty, modifiers)| (*ty, *modifiers))
            .unwrap_or_else(|| panic!("no token at {line}:{col} in {absolute:?}"))
    }

    async fn semantic_tokens(harness: &mut Harness, uri: Uri) -> Vec<((u32, u32), u32, u32)> {
        let tokens = harness
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier { uri },
            })
            .await
            .unwrap();
        match tokens {
            SemanticTokensResult::Tokens(tokens) => absolute_tokens(&tokens.data),
            SemanticTokensResult::Partial(_) => panic!("unexpected partial tokens"),
        }
    }

    async fn hover_at(harness: &mut Harness, uri: Uri, line: u32, character: u32) -> Option<Hover> {
        harness
            .send_request::<request::HoverRequest>(HoverParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position: Position::new(line, character),
                },
                work_done_progress_params: Default::default(),
            })
            .await
    }

    /// A symbol reduced to what a test cares about: name, kind, and children.
    type Outline = Vec<(String, SymbolKind, Vec<(String, SymbolKind)>)>;

    fn outline(symbols: &[DocumentSymbol]) -> Outline {
        symbols
            .iter()
            .map(|symbol| {
                (
                    symbol.name.clone(),
                    symbol.kind,
                    symbol
                        .children
                        .iter()
                        .flatten()
                        .map(|child| (child.name.clone(), child.kind))
                        .collect(),
                )
            })
            .collect()
    }

    #[test]
    fn utf8_positions_use_byte_offsets_within_line() {
        let content = "a😀b\nx";
        let index = DocumentIndex::new(content, PositionEncodingKind::UTF8);
        let offset = content.find('b').unwrap();

        assert_eq!(index.position_from_offset(offset), Position::new(0, 5));
    }

    #[test]
    fn utf16_positions_count_code_units_within_line() {
        let content = "a😀b\nx";
        let index = DocumentIndex::new(content, PositionEncodingKind::UTF16);
        let offset = content.find('b').unwrap();

        assert_eq!(index.position_from_offset(offset), Position::new(0, 3));
    }

    #[test]
    fn utf16_token_length_counts_code_units() {
        let content = "😀x";
        let index = DocumentIndex::new(content, PositionEncodingKind::UTF16);

        assert_eq!(index.token_length_from_offsets(0, "😀".len()), 2);
    }

    #[test]
    fn utf16_range_handles_mixed_content_lines() {
        let content = "pre😀fix\nsecond";
        let start = content.find("fix").unwrap();
        let end = start + "fix".len();
        let index = DocumentIndex::new(content, PositionEncodingKind::UTF16);

        assert_eq!(
            index.range_from_offsets(start, end),
            Range::new(Position::new(0, 5), Position::new(0, 8))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_negotiates_position_encoding() {
        let mut harness = Harness::new();
        let result = harness
            .initialize(vec![
                PositionEncodingKind::UTF16,
                PositionEncodingKind::UTF8,
            ])
            .await;

        assert_eq!(
            result.capabilities.position_encoding,
            Some(PositionEncodingKind::UTF8)
        );

        let mut harness = Harness::new();
        let result = harness.initialize(vec![PositionEncodingKind::UTF16]).await;

        assert_eq!(
            result.capabilities.position_encoding,
            Some(PositionEncodingKind::UTF16)
        );
        assert_eq!(
            result.capabilities.hover_provider,
            Some(HoverProviderCapability::Simple(true))
        );
        assert_eq!(
            result.capabilities.inlay_hint_provider,
            Some(OneOf::Left(true))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn initialize_reports_server_version() {
        let mut harness = Harness::new();
        let result = harness.initialize(vec![PositionEncodingKind::UTF16]).await;

        let info = result.server_info.expect("server info");
        assert_eq!(info.name, "dolang-lsp");
        assert_eq!(info.version.as_deref(), Some(env!("CARGO_PKG_VERSION")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_local_declarations_types_and_docs() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///hover-test.dol".parse().unwrap();
        let source = concat!(
            "\n",
            "# A widget.\n",
            "class Widget[T]\n",
            "  # The count.\n",
            "  pub field count @ Int = 0\n",
            "\n",
            "  # Gets the count.\n",
            "  pub def get[U] self -> Int\n",
            "    self.count\n",
            "\n",
            "# Builds one.\n",
            "pub def build[T, :K, ...R]\n",
            "  # Number of widgets.\n",
            "  value @ Int\n",
            "  :mode = fast\n",
            "  ...rest\n",
            "do -> Widget\n",
            "  let local @ Int = value\n",
            "  local\n",
            "\n",
            "let widget = Widget\n",
            "echo $widget.get()\n",
            "echo $ build 1\n",
            "\n",
            "#[final]\n",
            "pub class Leaf\n",
            "pub class Shape\n",
            "  #[getter]\n",
            "  pub def area _self -> Int\n",
            "    1\n",
            "  #[class]\n",
            "  pub def origin cls\n",
            "    1\n",
            "  #[static]\n",
            "  pub def unit()\n",
            "    1\n",
            "#[unsealed \"a\"\n",
            "  \"b\"]\n",
            "pub class Plugin\n",
            "#[abstract]\n",
            "pub class Base\n",
            "  #[abstract]\n",
            "  pub def run self\n",
            "    ...\n",
            "  #[abstract]\n",
            "  pub def (iter) self\n",
            "    ...\n",
            "#[final,\n",
            "  unsealed \"m\"]\n",
            "pub class Sealed\n",
        );
        harness.open(uri.clone(), source, 1).await;

        let markdown = |value: &str| {
            assert_fences_parse(value);
            HoverContents::Markup(MarkupContent {
                kind: MarkupKind::Markdown,
                value: value.to_owned(),
            })
        };

        let class_hover = hover_at(&mut harness, uri.clone(), 20, 14).await.unwrap();
        assert_eq!(
            class_hover.contents,
            markdown("```dolang\nclass Widget[T]\n```\n\nA widget.")
        );

        let final_hover = hover_at(&mut harness, uri.clone(), 25, 11).await.unwrap();
        assert_eq!(
            final_hover.contents,
            markdown("```dolang\n#[final]\npub class Leaf\n```")
        );

        let getter_hover = hover_at(&mut harness, uri.clone(), 28, 11).await.unwrap();
        assert_eq!(
            getter_hover.contents,
            markdown(
                "```dolang\nclass Shape\n  #[getter]\n  pub def area _self -> Int\n    ...\n```"
            )
        );

        // A class or static method says it lives on the type object, and one
        // without parameters keeps its `()`
        let class_method = hover_at(&mut harness, uri.clone(), 31, 11).await.unwrap();
        assert_eq!(
            class_method.contents,
            markdown("```dolang\nclass Shape\n  #[class]\n  pub def origin cls\n    ...\n```")
        );
        let static_method = hover_at(&mut harness, uri.clone(), 34, 11).await.unwrap();
        assert_eq!(
            static_method.contents,
            markdown("```dolang\nclass Shape\n  #[static]\n  pub def unit()\n    ...\n```")
        );

        // An abstract method says so, special or not
        let abstract_method = hover_at(&mut harness, uri.clone(), 42, 11).await.unwrap();
        assert_eq!(
            abstract_method.contents,
            markdown("```dolang\nclass Base\n  #[abstract]\n  pub def run self\n    ...\n```")
        );
        let abstract_special = hover_at(&mut harness, uri.clone(), 45, 12).await.unwrap();
        assert_eq!(
            abstract_special.contents,
            markdown("```dolang\nclass Base\n  #[abstract]\n  def (iter) self\n    ...\n```")
        );

        let field_hover = hover_at(&mut harness, uri.clone(), 4, 13).await.unwrap();
        assert_eq!(
            field_hover.contents,
            markdown("```dolang\nclass Widget[T]\n  pub field count @ Int\n```\n\nThe count.")
        );

        let method_hover = hover_at(&mut harness, uri.clone(), 7, 11).await.unwrap();
        assert_eq!(
            method_hover.contents,
            markdown(concat!(
                "```dolang\nclass Widget[T]\n  pub def get[U] self -> Int\n    ...\n```\n\n",
                "Gets the count."
            ))
        );

        let function_hover = hover_at(&mut harness, uri.clone(), 22, 8).await.unwrap();
        assert_eq!(
            function_hover.contents,
            markdown(concat!(
                "```dolang\n",
                "pub def build[T, :K, ...R] value@Int :mode = ... ...rest -> Widget\n  ...\n",
                "```\n\n",
                "Builds one."
            ))
        );

        let parameter_hover = hover_at(&mut harness, uri.clone(), 17, 20).await.unwrap();
        assert_eq!(
            parameter_hover.contents,
            markdown("```dolang\nlet value @ Int = ...\n```\n\nNumber of widgets.")
        );

        let local_hover = hover_at(&mut harness, uri.clone(), 18, 3).await.unwrap();
        assert_eq!(
            local_hover.contents,
            markdown("```dolang\nlet local @ Int = ...\n```")
        );

        let unsealed_hover = hover_at(&mut harness, uri.clone(), 38, 11).await.unwrap();
        assert_eq!(
            unsealed_hover.contents,
            markdown("```dolang\n#[unsealed \"a\" \"b\"]\npub class Plugin\n```")
        );

        // Decorators sharing brackets, or not, render as one list
        let list_hover = hover_at(&mut harness, uri.clone(), 49, 11).await.unwrap();
        assert_eq!(
            list_hover.contents,
            markdown("```dolang\n#[final, unsealed \"m\"]\npub class Sealed\n```")
        );

        assert!(hover_at(&mut harness, uri, 0, 3).await.is_none());
    }

    /// A prelude or import binding has no `definition()` span (see
    /// `Kind::definition`), but is still a reference hover describes, from
    /// its module's bundled source until a check locates it.
    #[tokio::test(flavor = "current_thread")]
    async fn hover_resolves_prelude_items_in_bundled_sources() {
        if typelib_index::lookup("term").is_none() {
            return;
        }
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///prelude-hover.dol".parse().unwrap();
        harness.open(uri.clone(), "echo hello\n", 1).await;

        let hover = hover_at(&mut harness, uri, 0, 2).await.unwrap();
        let HoverContents::Markup(content) = hover.contents else {
            panic!("expected markup")
        };
        let label = "```dolang\n# module term\npub def echo ...args @ Value\n  ...\n```\n\n";
        let rest = content.value.strip_prefix(label).expect(&content.value);
        assert!(rest.starts_with("Prints arguments separated by spaces"));
        // The docs site's markup is stripped
        assert!(!rest.contains("```playground"), "{rest}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_resolves_type_only_prelude_items() {
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///type-prelude-hover.dol".parse().unwrap();
        harness
            .open(
                uri.clone(),
                "def fail() -> Never\n  throw std.ValueError \"failed\"\n",
                1,
            )
            .await;
        let tokens = semantic_tokens(&mut harness, uri.clone()).await;
        assert_eq!(token_at(&tokens, 0, 14), (TT_TYPE, MOD_PRELUDE));
        let hover = hover_at(&mut harness, uri, 0, 14).await.unwrap();
        let HoverContents::Markup(content) = hover.contents else {
            panic!("expected markup")
        };
        assert!(content.value.contains("@let Never = Union[]"));
        assert!(content.value.contains("no values"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_signatures_show_inputs_and_outputs() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///implicit-hover.dol".parse().unwrap();
        let text = "def parse_log x <Iter[Str] >Sink[(Str, Str)]\n  nil\nparse_log 1\n";
        harness.open(uri.clone(), text, 1).await;
        let hover = hover_text(&mut harness, uri, 2, 2).await.unwrap();
        assert_eq!(
            hover,
            "```dolang\ndef parse_log x <Iter[Str] >Sink[(Str, Str)]\n  ...\n```"
        );
    }

    #[test]
    fn bundled_items_are_described_from_their_sources() {
        if typelib_index::lookup("proc").is_none() {
            return;
        }
        let described = |module, item, chosen| {
            let found = bundled_hover(module, item, chosen);
            (found.into_iter())
                .map(|described| (described.label, described.prose))
                .collect::<Vec<_>>()
        };
        // An overloaded item is each of its overloads, without the
        // implementation, until a call chooses one
        let open = described("proc", "open", None);
        let [(handle, _), (scoped, prose)] = &open[..] else {
            panic!("expected two overloads: {open:?}");
        };
        assert!(handle.starts_with("# module proc\n@def open"), "{handle}");
        assert!(
            scoped.starts_with("# module proc\n@def open[R]"),
            "{scoped}"
        );
        assert!(prose.starts_with("Opens a handle to a process and runs a block with it."));
        assert_eq!(described("proc", "open", Some(1)), open[1..]);
        // A class member is found in its class
        let kind = described("json", "DecodeError.kind", None);
        let [(_, prose)] = &kind[..] else {
            panic!("expected one member: {kind:?}");
        };
        assert_eq!(prose, "What is wrong with the document.");
        // A module is documented by the comment opening its source
        let module = (
            "import json".to_owned(),
            "JSON serialization and deserialization.".to_owned(),
        );
        assert_eq!(described("json", "", None), [module]);
        // What no bundled source declares has nothing to show
        assert_eq!(described("json", "nothing", None), []);
        assert_eq!(described("nowhere", "f", None), []);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn local_overloads_stand_for_their_implementation() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///overload-hover.dol".parse().unwrap();
        // A comment opening the source documents the module instead
        let text = "\
let n = 1
# Twice a number
@def twice x @ Int -> Int
@def twice x @ Str -> Str
# Twice anything
def twice x
  (x + x)
let f = twice
";
        harness.open(uri.clone(), text, 1).await;
        let hover = hover_text(&mut harness, uri, 7, 9).await.unwrap();
        assert_eq!(
            hover,
            concat!(
                "```dolang\n@def twice x @ Int -> Int\n```\n\nTwice a number",
                "\n\n---\n\n",
                "```dolang\n@def twice x @ Str -> Str\n```\n\nTwice anything",
            )
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_returns_the_utf16_range_of_the_reference() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///hover-range-test.dol".parse().unwrap();
        let source = "let value = 1\necho 😀$value\n";
        harness.open(uri.clone(), source, 1).await;

        let hover = hover_at(&mut harness, uri, 1, 9).await.unwrap();
        assert_eq!(
            hover.range,
            Some(Range::new(Position::new(1, 8), Position::new(1, 13)))
        );

        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF8]).await;
        let uri: Uri = "file:///hover-range-utf8-test.dol".parse().unwrap();
        harness.open(uri.clone(), source, 1).await;

        let hover = hover_at(&mut harness, uri, 1, 11).await.unwrap();
        assert_eq!(
            hover.range,
            Some(Range::new(Position::new(1, 10), Position::new(1, 15)))
        );
    }

    /// Fails unless every `dolang` fence in `markdown` parses
    fn assert_fences_parse(markdown: &str) {
        for (index, block) in markdown.split("```").enumerate() {
            if index % 2 == 1
                && let Some(code) = block.strip_prefix("dolang\n")
            {
                signature::assert_parses(code);
            }
        }
    }

    /// The markdown of a hover, or `None` without one. Its `dolang` fences
    /// parse.
    async fn hover_text(
        harness: &mut Harness,
        uri: Uri,
        line: u32,
        character: u32,
    ) -> Option<String> {
        let hover = hover_at(harness, uri, line, character).await?;
        let HoverContents::Markup(content) = hover.contents else {
            panic!("expected markup: {:?}", hover.contents);
        };
        assert_fences_parse(&content.value);
        Some(content.value)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_strips_site_markup_from_source_docs() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///playground-hover.dol".parse().unwrap();
        let text = "\
let w = 0
# Doubles it.
#
# ## Example {: #double-example }
#
# ```playground
# #> import math
# double 2
# ```
pub def double x
  (x * 2)
";
        harness.open(uri.clone(), text, 1).await;
        let hover = hover_text(&mut harness, uri, 9, 9).await;
        assert_eq!(
            hover.as_deref(),
            Some(concat!(
                "```dolang\npub def double x\n  ...\n```\n\n",
                "Doubles it.\n\n## Example\n\n```\ndouble 2\n```",
            ))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_a_local_alias_where_a_type_names_it() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///alias-hover.dol".parse().unwrap();
        // A comment opening the source documents the module instead
        let text = "\
let w = 0
# Two of a kind.
pub @let Pair[T] = (T, T)
@let Hidden = ...
def swap p@(Pair[Hidden])
  (p[1], p[0])
@let Service = Dict $
  \"name\": Str
  ?\"replicas\": Int
def name service @ Service
  service[\"name\"]
";
        harness.open(uri.clone(), text, 1).await;
        let pair = "```dolang\npub @let Pair[T] = (T, T)\n```\n\nTwo of a kind.";
        // Its declaration, and its use in an annotation
        for (line, character) in [(2, 10), (4, 13)] {
            let hover = hover_text(&mut harness, uri.clone(), line, character).await;
            assert_eq!(hover.as_deref(), Some(pair), "line {line}");
        }
        // An opaque alias has no type to write
        let hidden = hover_text(&mut harness, uri.clone(), 4, 20).await;
        assert_eq!(hidden.as_deref(), Some("```dolang\n@let Hidden = ...\n```"));
        // A vertical type keeps its lines
        let service = hover_text(&mut harness, uri, 9, 20).await;
        let lines = "@let Service = Dict $\n  \"name\": Str\n  ?\"replicas\": Int";
        assert_eq!(service, Some(format!("```dolang\n{lines}\n```")));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_a_local_family_with_its_cases() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///family-hover.dol".parse().unwrap();
        let text = "\
let w = 0
# What a spec gives.
pub @match Spec[T]
  # A flag.
  | kind: :FLAG:
  => Spec[Bool]
  | @[P]
    # Converts the text.
    parse: (Str -> P)
  | @[P]
    convert: (Str -> P)
  => Spec[P]
  {} => Spec[nil]
def take[T] spec @ BaseDict[Spec[T]] -> T
  ...
";
        harness.open(uri.clone(), text, 1).await;
        let lines = "\
pub @match Spec[T]
  | kind: :FLAG:
  => Spec[Bool]
  | @[P]
    # Converts the text.
    parse: (Str -> P)
  | @[P]
    convert: (Str -> P)
  => Spec[P]
  {} => Spec[nil]";
        let family = format!("```dolang\n{lines}\n```\n\nWhat a spec gives.");
        crate::signature::assert_parses(lines);
        // Its declaration, a case's result, and its use in an annotation
        for (line, character) in [(2, 12), (5, 6), (13, 28)] {
            let hover = hover_text(&mut harness, uri.clone(), line, character).await;
            assert_eq!(hover.as_deref(), Some(&family[..]), "line {line}");
        }
    }

    /// The inlay hints of a whole document
    async fn inlay_hints(harness: &mut Harness, uri: Uri) -> Vec<InlayHint> {
        let range = Range::new(Position::new(0, 0), Position::new(u32::MAX, 0));
        harness
            .send_request::<request::InlayHintRequest>(InlayHintParams {
                work_done_progress_params: Default::default(),
                text_document: TextDocumentIdentifier { uri },
                range,
            })
            .await
            .unwrap()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn inlay_hints_show_checked_types_until_an_edit() {
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.refreshes_hints = true;
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///inlay-hints.dol".parse().unwrap();
        let text = "let s = 1\nlet n = (s + 1)\nlet a b = [n, n]\n";
        harness.open(uri.clone(), text, 1).await;
        assert!(inlay_hints(&mut harness, uri.clone()).await.is_empty());
        harness.next_publish().await;
        // A finished check asks for hints again
        let refresh = harness.next_client_request().await;
        assert_eq!(refresh.method(), request::InlayHintRefreshRequest::METHOD);
        let (_, id, _) = refresh.into_parts();
        (harness
            .socket
            .send(Response::from_ok(id.unwrap(), Value::Null)))
        .await
        .unwrap();

        let hints = inlay_hints(&mut harness, uri.clone()).await;
        let found: Vec<_> = (hints.iter())
            .map(|hint| {
                let InlayHintLabel::String(label) = &hint.label else {
                    panic!("expected a plain label");
                };
                let edits = hint.text_edits.as_deref().unwrap_or_default();
                let edits: Vec<_> = (edits.iter())
                    .map(|edit| (edit.range.start, edit.new_text.as_str()))
                    .collect();
                (hint.position, label.as_str(), edits)
            })
            .collect();
        let at = |line, character| Position::new(line, character);
        assert_eq!(
            found,
            [
                (at(1, 5), " @ Int", vec![(at(1, 5), " @ Int")]),
                (at(2, 5), "@Int", vec![(at(2, 5), "@Int")]),
                (at(2, 7), "@Int", vec![(at(2, 7), "@Int")]),
            ]
        );

        // An edit leaves no hints until the next check
        harness
            .change(uri.clone(), &format!("{text}let c = n\n"), 2)
            .await;
        harness.next_publish().await;
        assert!(inlay_hints(&mut harness, uri.clone()).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_the_checked_type_of_a_variable() {
        // Literals have the types `std` declares, which only `dodo lsp-test`
        // bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///checked-hover.dol".parse().unwrap();
        let text = "let w = 0\n# The x\nlet x = 1\nlet y = (x + 1)\n";
        harness.open(uri.clone(), text, 1).await;
        let unchecked = hover_text(&mut harness, uri.clone(), 2, 4).await.unwrap();
        assert_eq!(unchecked, "```dolang\nlet x = ...\n```\n\nThe x");
        harness.next_publish().await;

        // The type says what `let x` would, so only the doc comment follows
        let typed = "```dolang\nlet x @ 1 = ...\n```\n\n---\n\nThe x";
        // The binding and the use
        let bound = hover_text(&mut harness, uri.clone(), 2, 4).await.unwrap();
        assert_eq!(bound, typed);
        let read = hover_text(&mut harness, uri.clone(), 3, 9).await.unwrap();
        assert_eq!(read, typed);
        // Without a doc comment, the type is all there is
        let y = hover_text(&mut harness, uri.clone(), 3, 4).await.unwrap();
        assert_eq!(y, "```dolang\nlet y @ Int = ...\n```");
        // A keyword has no node
        assert_eq!(hover_text(&mut harness, uri, 3, 1).await, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_resolves_an_item_a_type_names_through_a_module() {
        // Only `dodo lsp-test` builds with the bundled typelibs
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///type-item-hover.dol".parse().unwrap();
        let text = "\
import std: s
def fail() -> std.Never
  throw std.ValueError \"failed\"
def g x@(s.Never | nil)
  x
def h x @ Int
  (x !@ s.Never)
";
        harness.open(uri.clone(), text, 1).await;
        harness.next_publish().await;
        // Through the prelude's module, through an import inside a group, and
        // in a cast
        for (line, start) in [(1, 18), (3, 11), (6, 10)] {
            let hover = hover_at(&mut harness, uri.clone(), line, start + 2).await;
            let hover = hover.unwrap_or_else(|| panic!("no hover on line {line}"));
            let HoverContents::Markup(content) = hover.contents else {
                panic!("expected markup")
            };
            assert!(
                content.value.starts_with("```dolang\n# module std\n"),
                "{}",
                content.value
            );
            assert!(content.value.contains("no values"), "{}", content.value);
            let range = Range::new(Position::new(line, start), Position::new(line, start + 5));
            assert_eq!(hover.range, Some(range));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_a_narrowed_type_in_a_branch() {
        // Only `dodo lsp-test` builds with the bundled typelibs
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///narrowed-hover.dol".parse().unwrap();
        let text = "def f v @ (Int | Str)\n  if (type(v, Int))\n    echo $v\n";
        harness.open(uri.clone(), text, 1).await;
        harness.next_publish().await;

        let typed = |hover: Option<String>| {
            let hover = hover.unwrap();
            hover.lines().nth(1).unwrap().to_owned()
        };
        let param = hover_text(&mut harness, uri.clone(), 0, 6).await;
        assert_eq!(typed(param), "let v @ (Int | Str) = ...");
        let narrowed = hover_text(&mut harness, uri, 2, 10).await;
        assert_eq!(typed(narrowed), "let v @ Int = ...");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_the_overload_a_pipeline_call_chooses() {
        // Only `dodo lsp-test` builds with the bundled typelibs
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///pipeline-hover.dol".parse().unwrap();
        let text = "\
import strand:
  - collect
let failures = pipeline input: [\"disk full\"]
  - $collect
";
        harness.open(uri.clone(), text, 1).await;
        harness.next_publish().await;

        // The space of the call: the overload that takes `:input`
        let hover = hover_text(&mut harness, uri, 2, 23).await.unwrap();
        assert!(hover.contains("input: BaseIterable[Str]"), "{hover}");
        assert!(hover.contains("# overload 2"), "{hover}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_members_calls_and_values() {
        // Only `dodo lsp-test` builds with the bundled typelibs
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///member-hover.dol".parse().unwrap();
        let text = "\
class Box
  pub field item @ Int = 0
  pub def doubled self -> Int
    (self.item * 2)
@def twice x @ Int -> Int
@def twice x @ Str -> Str
def twice x
  x
def pick[T] x @ T -> T
  x
def uses b @ Box n @ Int
  let got = b.item
  let method = b.doubled()
  let overloaded = twice(\"s\")
  let generic = pick $n
  let sum = (n + 1)
  [got, method, overloaded, generic, sum]
";
        harness.open(uri.clone(), text, 1).await;
        harness.next_publish().await;

        let typed = async |harness: &mut Harness, line, character| {
            let hover = hover_text(harness, uri.clone(), line, character).await;
            let hover = hover.unwrap();
            let block = hover.split("```").nth(1).unwrap();
            block
                .strip_prefix("dolang\n")
                .unwrap()
                .trim_end()
                .to_owned()
        };
        // A class's signature says what its type would
        let class = hover_text(&mut harness, uri.clone(), 0, 7).await;
        assert_eq!(class.unwrap(), "```dolang\nclass Box\n```");
        // An annotated field's declaration says what its type at the use would
        assert_eq!(
            typed(&mut harness, 11, 14).await,
            "class Box\n  pub field item @ Int"
        );
        // A method found by the check is its declared signature
        assert_eq!(
            typed(&mut harness, 12, 17).await,
            "class Box\n  pub def doubled self -> Int\n    ..."
        );
        // The paren of a call to an overloaded function
        assert_eq!(
            typed(&mut harness, 13, 24).await,
            "let _ @ (Str -> Str) = ...  # overload 2"
        );
        // The space of a juxtaposed call
        assert_eq!(
            typed(&mut harness, 14, 20).await,
            "let _ @ (Int -> Int) = ..."
        );
        // An operator's value
        assert_eq!(typed(&mut harness, 15, 15).await, "let _ @ Int = ...");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn did_open_publishes_diagnostics() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///diagnostic-test.dol".parse().unwrap();
        let diagnostics = harness.open(uri, "\"\\q\"", 1).await;

        assert_eq!(diagnostics.diagnostics.len(), 1);
        assert_eq!(
            diagnostics.diagnostics[0].message,
            "unexpected escape sequence"
        );
        assert_eq!(
            diagnostics.diagnostics[0].range,
            Range::new(Position::new(0, 1), Position::new(0, 3))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn did_open_checks_any_file_the_client_opens() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///script.sh".parse().unwrap();
        let diagnostics = harness.open(uri, "\"\\q\"", 1).await;
        let messages: Vec<_> = diagnostics.diagnostics.iter().map(|d| &d.message).collect();
        assert_eq!(messages, ["unexpected escape sequence"]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn untitled_documents_are_checked_without_a_folder() {
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "untitled:Untitled-1".parse().unwrap();
        let text = "import not_bundled\nnot_bundled.f 1\n";
        harness.open(uri.clone(), text, 1).await;

        // Only the bundled modules resolve
        let checked = harness.next_publish_for(&uri).await;
        let reported: Vec<_> = checked
            .diagnostics
            .iter()
            .map(|diag| diag.message.as_str())
            .collect();
        assert_eq!(reported, ["module `not_bundled` not found"]);
        let hover = hover_at(&mut harness, uri, 1, 14).await;
        assert!(hover.is_some());
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn untitled_documents_import_from_the_first_folder() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write("lib/a.dol", "pub def f x@Int\n  x\n");
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness
            .initialize_in(vec![PositionEncodingKind::UTF16], &[&tree.0])
            .await;
        let uri: Uri = "untitled:Untitled-1".parse().unwrap();
        harness.open(uri.clone(), "import a\na.f \"s\"\n", 1).await;
        let checked = harness.next_publish_for(&uri).await;
        let [diag] = &checked.diagnostics[..] else {
            panic!("expected one diagnostic: {:#?}", checked.diagnostics);
        };
        assert_eq!(
            diag.range,
            Range::new(Position::new(1, 4), Position::new(1, 7))
        );
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn semantic_tokens_use_utf8_and_utf16_lengths() {
        let source = "# 😀\n";
        let uri: Uri = "file:///semantic-token-test.dol".parse().unwrap();

        let mut utf8 = Harness::new();
        utf8.initialize(vec![PositionEncodingKind::UTF8]).await;
        utf8.open(uri.clone(), source, 1).await;
        let utf8_tokens = utf8
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier { uri: uri.clone() },
            })
            .await
            .unwrap();

        let mut utf16 = Harness::new();
        utf16.initialize(vec![PositionEncodingKind::UTF16]).await;
        utf16.open(uri, source, 1).await;
        let utf16_tokens = utf16
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier {
                    uri: "file:///semantic-token-test.dol".parse().unwrap(),
                },
            })
            .await
            .unwrap();

        let utf8_data = match utf8_tokens {
            SemanticTokensResult::Tokens(tokens) => tokens.data,
            SemanticTokensResult::Partial(_) => panic!("unexpected partial tokens"),
        };
        let utf16_data = match utf16_tokens {
            SemanticTokensResult::Tokens(tokens) => tokens.data,
            SemanticTokensResult::Partial(_) => panic!("unexpected partial tokens"),
        };

        assert_eq!(utf8_data.len(), 1);
        assert_eq!(utf16_data.len(), 1);
        assert_eq!(utf8_data[0].length, 6);
        assert_eq!(utf16_data[0].length, 4);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn binding_else_definitions_and_tokens() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///binding-else-test.dol".parse().unwrap();
        let source = concat!(
            "let name = 1\n",
            "let Int(name) = nil\n",
            "else throw std.ValueError (str name)\n",
            "echo $name\n",
        );
        harness.open(uri.clone(), source, 1).await;
        for (line, col, expected) in [
            (2, 31, Range::new(Position::new(0, 4), Position::new(0, 8))),
            (3, 6, Range::new(Position::new(1, 8), Position::new(1, 12))),
        ] {
            let response = harness
                .send_request::<request::GotoDefinition>(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, col),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await
                .unwrap();
            match response {
                GotoDefinitionResponse::Scalar(location) => assert_eq!(location.range, expected),
                other => panic!("unexpected definition response: {other:?}"),
            }
        }
        let tokens = harness
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier { uri },
            })
            .await
            .unwrap();
        let SemanticTokensResult::Tokens(tokens) = tokens else {
            panic!("partial tokens")
        };
        let absolute = absolute_tokens(&tokens.data);
        assert_eq!(token_at(&absolute, 2, 0), (TT_KEYWORD, 0));
    }

    /// Go-to-definition for the kinds of name a document node can describe.
    ///
    /// The old origin annotations distinguished these variants too, but only the
    /// `let` case was covered; each arm here is a separate `Kind` the server
    /// must map back to a declaration span.
    #[tokio::test(flavor = "current_thread")]
    async fn goto_definition_covers_every_kind_of_declaration() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///definition-kinds-test.dol".parse().unwrap();
        let source = concat!(
            "import std:\n",
            "  - str\n",
            "\n",
            "def double n\n",
            "  (n * 2)\n",
            "\n",
            "class Box\n",
            "  pub field v = 0\n",
            "\n",
            "  pub def get self\n",
            "    self.v\n",
            "\n",
            "echo $ str $ double 2\n",
            "let b = Box\n",
            "echo $b.get()\n",
        );
        harness.open(uri.clone(), source, 1).await;

        let mut definition_at = async |line: u32, col: u32| -> Range {
            let response = harness
                .send_request::<request::GotoDefinition>(GotoDefinitionParams {
                    text_document_position_params: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, col),
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await
                .unwrap();
            match response {
                GotoDefinitionResponse::Scalar(location) => location.range,
                other => panic!("unexpected definition response shape: {other:?}"),
            }
        };

        // A parameter, from its use in the body.
        assert_eq!(
            definition_at(4, 3).await,
            Range::new(Position::new(3, 11), Position::new(3, 12))
        );
        // A function, from a call.
        assert_eq!(
            definition_at(12, 14).await,
            Range::new(Position::new(3, 4), Position::new(3, 10))
        );
        // An imported item, from a call.
        assert_eq!(
            definition_at(12, 8).await,
            Range::new(Position::new(1, 4), Position::new(1, 7))
        );
        // A class, from the name that constructs it.
        assert_eq!(
            definition_at(13, 9).await,
            Range::new(Position::new(6, 6), Position::new(6, 9))
        );
        // `self`, from its use in a method body.
        assert_eq!(
            definition_at(10, 5).await,
            Range::new(Position::new(9, 14), Position::new(9, 18))
        );
    }

    /// Semantic tokens carry the type and modifiers a client colors by.
    ///
    /// The token type for a name depends on the declaration it refers to, so
    /// this is what proves the node stream reaches the client.
    #[tokio::test(flavor = "current_thread")]
    async fn semantic_tokens_classify_names_by_what_they_refer_to() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///semantic-token-kind-test.dol".parse().unwrap();
        let source = concat!("def double n\n", "  (n * 2)\n", "\n", "echo $ double 2\n");
        harness.open(uri.clone(), source, 1).await;

        let tokens = harness
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier { uri },
            })
            .await
            .unwrap();
        let data = match tokens {
            SemanticTokensResult::Tokens(tokens) => tokens.data,
            SemanticTokensResult::Partial(_) => panic!("unexpected partial tokens"),
        };

        let absolute = absolute_tokens(&data);
        let at = |line: u32, col: u32| token_at(&absolute, line, col);

        assert_eq!(at(0, 0), (TT_KEYWORD, 0));
        // The declared name and its use both classify as a function; only the
        // declaration carries the declaration bits.
        assert_eq!(at(0, 4), (TT_FUNCTION, MOD_DECLARATION | MOD_DEFINITION));
        assert_eq!(at(3, 7), (TT_FUNCTION, 0));
        // The parameter, at its declaration and in the body.
        assert_eq!(at(0, 11), (TT_PARAMETER, MOD_DECLARATION | MOD_DEFINITION));
        assert_eq!(at(1, 3), (TT_PARAMETER, 0));
        // `echo` is a prelude binding, which the client can style differently.
        assert_eq!(at(3, 0), (TT_FUNCTION, MOD_PRELUDE));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn semantic_tokens_classify_type_syntax() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///semantic-token-type-test.dol".parse().unwrap();
        let source = concat!(
            "def first[T] value@T -> Array[T]\n",
            "  value\n",
            "let f = do @[U] |x @ U| x\n",
        );
        harness.open(uri.clone(), source, 1).await;

        let tokens = harness
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier { uri },
            })
            .await
            .unwrap();
        let data = match tokens {
            SemanticTokensResult::Tokens(tokens) => tokens.data,
            SemanticTokensResult::Partial(_) => panic!("unexpected partial tokens"),
        };
        let absolute = absolute_tokens(&data);
        let at = |col: u32| token_at(&absolute, 0, col);

        assert_eq!(
            at(10),
            (TT_TYPE_PARAMETER, MOD_DECLARATION | MOD_DEFINITION)
        );
        assert_eq!(at(18), (TT_OPERATOR, 0));
        assert_eq!(at(19), (TT_TYPE_PARAMETER, 0));
        assert_eq!(at(24), (TT_TYPE, 0));
        assert_eq!(at(30), (TT_TYPE_PARAMETER, 0));
        // A `do` block's binder, where it's declared and where a parameter names it
        assert_eq!(
            token_at(&absolute, 2, 13),
            (TT_TYPE_PARAMETER, MOD_DECLARATION | MOD_DEFINITION)
        );
        assert_eq!(token_at(&absolute, 2, 21), (TT_TYPE_PARAMETER, 0));
    }

    /// The outline follows the node table's parentage, not the source nesting.
    ///
    /// `if`, `for` and the rest are containment rather than names, so a `let`
    /// written inside one is reported under the declaration that encloses it —
    /// which is the level an outline pane can navigate to.
    #[tokio::test(flavor = "current_thread")]
    async fn document_symbol_nests_declarations_under_what_declares_them() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///document-symbol-test.dol".parse().unwrap();
        let source = concat!(
            "import std:\n",
            "  - str\n",
            "\n",
            "def describe n\n",
            "  if (n > 0)\n",
            "    let sign = positive\n",
            "    echo $sign\n",
            "  str $n\n",
            "\n",
            "class Box\n",
            "  pub field v = 0\n",
            "\n",
            "  pub def (init) self v\n",
            "    self.v = v\n",
            "\n",
            "  pub def get self\n",
            "    self.v\n",
            "\n",
            "let b = Box 1\n",
        );
        harness.open(uri.clone(), source, 1).await;

        let response = harness
            .send_request::<request::DocumentSymbolRequest>(DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();
        let symbols = match response {
            DocumentSymbolResponse::Nested(symbols) => symbols,
            DocumentSymbolResponse::Flat(_) => panic!("expected a nested symbol response"),
        };

        assert_eq!(
            outline(&symbols),
            vec![
                ("str".to_owned(), SymbolKind::NAMESPACE, vec![]),
                (
                    "describe".to_owned(),
                    SymbolKind::FUNCTION,
                    // `sign` is written inside the `if`, which is not a symbol.
                    vec![("sign".to_owned(), SymbolKind::VARIABLE)],
                ),
                (
                    "Box".to_owned(),
                    SymbolKind::CLASS,
                    vec![
                        ("v".to_owned(), SymbolKind::FIELD),
                        ("(init)".to_owned(), SymbolKind::CONSTRUCTOR),
                        ("get".to_owned(), SymbolKind::METHOD),
                    ],
                ),
                ("b".to_owned(), SymbolKind::VARIABLE, vec![]),
            ]
        );

        // The name a client selects must lie within the range it reveals.
        let describe = &symbols[1];
        assert!(describe.range.start <= describe.selection_range.start);
        assert!(describe.selection_range.end <= describe.range.end);
    }

    /// A special method is named the way it is written, and `_` is not named.
    ///
    /// The node's name span covers the identifier alone, so the outline has to
    /// put the parentheses back to say the method implements a protocol.  A
    /// binding spelled `_` goes the other way: it is how a result is thrown
    /// away, so an outline pane has nothing to offer for it.
    #[tokio::test(flavor = "current_thread")]
    async fn document_symbol_parenthesizes_special_methods_and_omits_discards() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///document-symbol-names-test.dol".parse().unwrap();
        let source = concat!(
            "class Box\n",
            "  pub def (init) self\n",
            "    self\n",
            "\n",
            "  pub def (str) self\n",
            "    empty\n",
            "\n",
            "let _ = Box()\n",
            "let _kept = 1\n",
        );
        harness.open(uri.clone(), source, 1).await;

        let response = harness
            .send_request::<request::DocumentSymbolRequest>(DocumentSymbolParams {
                text_document: TextDocumentIdentifier { uri },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();
        let symbols = match response {
            DocumentSymbolResponse::Nested(symbols) => symbols,
            DocumentSymbolResponse::Flat(_) => panic!("expected a nested symbol response"),
        };

        assert_eq!(
            outline(&symbols),
            vec![
                (
                    "Box".to_owned(),
                    SymbolKind::CLASS,
                    vec![
                        ("(init)".to_owned(), SymbolKind::CONSTRUCTOR),
                        ("(str)".to_owned(), SymbolKind::METHOD),
                    ],
                ),
                // `_` is discarded; only a name that starts with it survives.
                ("_kept".to_owned(), SymbolKind::VARIABLE, vec![]),
            ]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn references_list_every_use_of_a_declaration() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///references-test.dol".parse().unwrap();
        let source = concat!("def square n\n", "  (n * n)\n", "\n", "echo $ square 3\n");
        harness.open(uri.clone(), source, 1).await;

        let mut references_at = async |line: u32, col: u32, declaration: bool| -> Vec<Range> {
            harness
                .send_request::<request::References>(ReferenceParams {
                    text_document_position: TextDocumentPositionParams {
                        text_document: TextDocumentIdentifier { uri: uri.clone() },
                        position: Position::new(line, col),
                    },
                    context: ReferenceContext {
                        include_declaration: declaration,
                    },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await
                .unwrap()
                .into_iter()
                .map(|location| location.range)
                .collect()
        };

        let uses = vec![
            Range::new(Position::new(1, 3), Position::new(1, 4)),
            Range::new(Position::new(1, 7), Position::new(1, 8)),
        ];
        let declaration = Range::new(Position::new(0, 11), Position::new(0, 12));

        // From a use of the parameter, and from its declaration: both name the
        // same node, so both answer with the same list.
        assert_eq!(references_at(1, 3, false).await, uses);
        assert_eq!(references_at(0, 11, false).await, uses);
        assert_eq!(
            references_at(1, 7, true).await,
            vec![declaration, uses[0], uses[1]]
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn document_highlight_marks_the_declaration_as_a_write() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///document-highlight-test.dol".parse().unwrap();
        let source = concat!("def square n\n", "  (n * n)\n", "\n", "echo $ square 3\n");
        harness.open(uri.clone(), source, 1).await;

        let highlights = harness
            .send_request::<request::DocumentHighlightRequest>(DocumentHighlightParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri },
                    position: Position::new(1, 3),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();

        assert_eq!(
            highlights
                .into_iter()
                .map(|highlight| (highlight.range, highlight.kind))
                .collect::<Vec<_>>(),
            vec![
                (
                    Range::new(Position::new(0, 11), Position::new(0, 12)),
                    Some(DocumentHighlightKind::WRITE),
                ),
                (
                    Range::new(Position::new(1, 3), Position::new(1, 4)),
                    Some(DocumentHighlightKind::TEXT),
                ),
                (
                    Range::new(Position::new(1, 7), Position::new(1, 8)),
                    Some(DocumentHighlightKind::TEXT),
                ),
            ]
        );
    }

    /// A field's scope decorator colors its declaration.
    ///
    /// The decorator resolves to the prelude `class`, which is the same test
    /// the elaborator applies, so this cannot drift from the language.  Field
    /// *access* is dynamic — `self.total` names no declaration the compiler
    /// resolved — so only the declaring token carries anything.
    #[tokio::test(flavor = "current_thread")]
    async fn semantic_token_modifiers_mark_class_scoped_fields() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///token-modifier-test.dol".parse().unwrap();
        let source = concat!(
            "class Counter\n",
            "  #[class]\n",
            "  pub field total = 0\n",
            "\n",
            "  pub field n = 0\n",
            "\n",
            "  pub def bump self\n",
            "    self.total = (self.total + 1)\n",
            "    self.n = (self.n + 1)\n",
        );
        harness.open(uri.clone(), source, 1).await;

        let absolute = semantic_tokens(&mut harness, uri).await;
        let at = |line: u32, col: u32| token_at(&absolute, line, col);

        assert_eq!(
            at(2, 12),
            (TT_PROPERTY, MOD_DECLARATION | MOD_DEFINITION | MOD_STATIC)
        );
        // The instance field beside it is a declaration but not class-scoped.
        assert_eq!(at(4, 12), (TT_PROPERTY, MOD_DECLARATION | MOD_DEFINITION));
        // Accessing either resolves to nothing, so neither claims a modifier.
        assert_eq!(at(7, 9), (TT_PROPERTY, 0));
        assert_eq!(at(8, 9), (TT_PROPERTY, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn goto_definition_and_code_action_round_trip() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///definition-code-action-test.dol".parse().unwrap();
        let source = "let x = 5\nx\necho $x\n";
        let diagnostics = harness.open(uri.clone(), source, 1).await;

        assert!(!diagnostics.diagnostics.is_empty());
        assert_eq!(
            diagnostics.diagnostics[0].message,
            "statement with no effect"
        );

        let definition = harness
            .send_request::<request::GotoDefinition>(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(2, 6),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();

        let location = match definition {
            GotoDefinitionResponse::Scalar(location) => location,
            _ => panic!("unexpected definition response shape"),
        };
        assert_eq!(
            location.range,
            Range::new(Position::new(0, 4), Position::new(0, 5))
        );

        let actions = harness
            .send_request::<request::CodeActionRequest>(CodeActionParams {
                text_document: TextDocumentIdentifier { uri },
                range: Range::new(Position::new(1, 0), Position::new(1, 0)),
                context: CodeActionContext {
                    diagnostics: diagnostics.diagnostics,
                    only: None,
                    trigger_kind: None,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap();

        let action = match &actions[0] {
            CodeActionOrCommand::CodeAction(action) => action,
            CodeActionOrCommand::Command(_) => panic!("unexpected command"),
        };
        assert_eq!(action.title, "add () to make this a call");
        let edit = action.edit.as_ref().unwrap();
        let changes = edit.changes.as_ref().unwrap();
        let edits = changes.values().next().unwrap();
        assert_eq!(
            edits[0].range,
            Range::new(Position::new(1, 0), Position::new(1, 1))
        );
        assert_eq!(edits[0].new_text, "x()");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn requests_after_an_edit_see_it() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///edit-tokens-test.dol".parse().unwrap();
        harness.open(uri.clone(), "let a = 1\n", 1).await;

        // Asked before the edit's projection has been published
        harness
            .change(uri.clone(), "# moved\nlet a = 1\necho $a\n", 2)
            .await;
        let tokens = semantic_tokens(&mut harness, uri.clone()).await;
        assert_eq!(harness.next_publish().await.version, Some(2));
        assert_eq!(tokens, semantic_tokens(&mut harness, uri.clone()).await);
        token_at(&tokens, 2, 6);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn did_save_requests_semantic_token_refresh() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///save-refresh-test.dol".parse().unwrap();
        harness.open(uri.clone(), "def foo = 42\n", 1).await;

        let request = Request::build(notification::DidSaveTextDocument::METHOD)
            .params(json!(DidSaveTextDocumentParams {
                text: Some("def foo = 42\n".to_owned()),
                text_document: TextDocumentIdentifier { uri },
            }))
            .finish();
        let service = &mut harness.service;
        let socket = &mut harness.socket;

        let save = async move { service.ready().await.unwrap().call(request).await.unwrap() };
        let observe = async move {
            let published = tokio::time::timeout(Duration::from_secs(1), socket.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(published.method(), notification::PublishDiagnostics::METHOD);

            let refresh = tokio::time::timeout(Duration::from_secs(1), socket.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(refresh.method(), request::SemanticTokensRefresh::METHOD);

            let (_, id, _) = refresh.into_parts();
            socket
                .send(Response::from_ok(id.unwrap(), Value::Null))
                .await
                .unwrap();
        };

        let (save, ()) = tokio::join!(save, observe);
        assert_eq!(save, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn did_save_ignores_unopened_documents() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let request = Request::build(notification::DidSaveTextDocument::METHOD)
            .params(json!(DidSaveTextDocumentParams {
                text: Some("# heading\n".to_owned()),
                text_document: TextDocumentIdentifier {
                    uri: "file:///note.md".parse().unwrap(),
                },
            }))
            .finish();

        let service = &mut harness.service;
        let socket = &mut harness.socket;
        let save = async move { service.ready().await.unwrap().call(request).await.unwrap() };
        let observe = async move {
            assert!(
                tokio::time::timeout(Duration::from_millis(250), socket.next())
                    .await
                    .is_err()
            );
        };

        let (save, ()) = tokio::join!(save, observe);
        assert_eq!(save, None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_projection_is_discarded() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///stale-test.dol".parse().unwrap();
        let older = "# older\nlet older = 1\n";
        let newer = "let newer = 1\n";
        harness.open(uri.clone(), older, 1).await;
        let stale = harness.service.inner().document(&uri).await.unwrap();
        harness.change(uri.clone(), newer, 2).await;
        harness.next_publish().await;

        // A projection of the revision the edit replaced isn't stored
        let backend = harness.service.inner();
        let stored = backend.document(&uri).await.unwrap();
        let unit = stale.unit.clone();
        let document = project(
            &uri,
            stale.member.clone(),
            unit,
            &PositionEncodingKind::UTF16,
        );
        assert!(!backend.documents().project(&uri, &Arc::new(document)));
        let document = backend.document(&uri).await.unwrap();
        assert_eq!(document.unit.source(), newer);
        assert_eq!(document.tokens, stored.tokens);

        // Reopening starts over, whatever versions came before
        let reopened = harness.open(uri.clone(), older, 1).await;
        assert_eq!(reopened.version, Some(1));
        let document = harness.service.inner().document(&uri).await.unwrap();
        assert_eq!(document.unit.source(), older);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn out_of_order_changes_publish_the_newest() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///order-test.dol".parse().unwrap();
        harness.open(uri.clone(), "let a = 1\n", 1).await;

        harness.change(uri.clone(), "let c = 3\n", 3).await;
        harness.change(uri.clone(), "let b = 2\n", 2).await;
        let published = harness
            .next_client_notification::<notification::PublishDiagnostics>()
            .await;
        assert_eq!(published.version, Some(3));
        harness.quiet().await;
        let document = harness.service.inner().document(&uri).await.unwrap();
        assert_eq!(document.unit.source(), "let c = 3\n");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn did_close_forgets_the_document() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let closed: Uri = "file:///closed-test.dol".parse().unwrap();
        harness.open(closed.clone(), "let a = 1\n", 1).await;
        harness
            .send_notification::<notification::DidCloseTextDocument>(DidCloseTextDocumentParams {
                text_document: TextDocumentIdentifier {
                    uri: closed.clone(),
                },
            })
            .await;
        // Applied before the handler returns
        let tokens = harness
            .send_request::<request::SemanticTokensFullRequest>(SemanticTokensParams {
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
                text_document: TextDocumentIdentifier { uri: closed },
            })
            .await;
        assert!(tokens.is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_finds_checked_bundled_items_in_their_sources() {
        if typelib_index::lookup("math").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///bundled-hover.dol".parse().unwrap();
        harness
            .open(uri.clone(), "import math\nmath.sqrt 4.0\n", 1)
            .await;
        let checked = harness.next_publish().await;
        assert_eq!(checked.diagnostics, []);
        // The check read `math` as its typelib, and its source locates `sqrt`
        let hover = hover_text(&mut harness, uri, 1, 6).await.unwrap();
        assert!(
            hover.starts_with("```dolang\n# module math\npub def sqrt "),
            "{hover}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn check_publishes_after_compile_and_survives_save() {
        // Only `dodo lsp-test` builds with the bundled typelibs
        if typelib_index::lookup("math").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///check-test.dol".parse().unwrap();
        let text = "import math\nmath.sqrt \"a\"\n";
        let compiled = harness.open(uri.clone(), text, 1).await;
        assert_eq!(compiled.diagnostics, []);

        let checked = harness.next_publish().await;
        assert_eq!(checked.version, Some(1));
        let [diagnostic] = &checked.diagnostics[..] else {
            panic!("expected one diagnostic: {:#?}", checked.diagnostics);
        };
        assert_eq!(diagnostic.severity, Some(DiagnosticSeverity::ERROR));
        assert_eq!(
            diagnostic.range,
            Range::new(Position::new(1, 10), Position::new(1, 13))
        );

        // Saving the checked text reuses the unit and keeps its check
        let request = Request::build(notification::DidSaveTextDocument::METHOD)
            .params(json!(DidSaveTextDocumentParams {
                text: Some(text.to_owned()),
                text_document: TextDocumentIdentifier { uri },
            }))
            .finish();
        let service = &mut harness.service;
        let socket = &mut harness.socket;
        let save = async move { service.ready().await.unwrap().call(request).await.unwrap() };
        let observe = async move {
            let published = socket.next().await.unwrap();
            let params: PublishDiagnosticsParams =
                serde_json::from_value(published.params().cloned().unwrap()).unwrap();
            let refresh = socket.next().await.unwrap();
            let (_, id, _) = refresh.into_parts();
            socket
                .send(Response::from_ok(id.unwrap(), Value::Null))
                .await
                .unwrap();
            params
        };
        let (save, saved) = tokio::join!(save, observe);
        assert_eq!(save, None);
        assert_eq!(saved.diagnostics, checked.diagnostics);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn rapid_edits_check_only_the_last() {
        let mut harness = Harness::checking(Duration::from_millis(200));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///rapid-test.dol".parse().unwrap();
        harness.open(uri.clone(), "let a = 1\n", 1).await;
        harness.change(uri.clone(), "let b = 2\n", 2).await;
        harness.change(uri.clone(), "let c = 3\n", 3).await;

        // Until v3's check, after its projection
        let mut versions = Vec::new();
        while versions.iter().filter(|&&v| v == 3).count() < 2 {
            versions.push(harness.next_publish().await.version.unwrap());
        }
        harness.quiet().await;
        let count = |version| versions.iter().filter(|&&v| v == version).count();
        assert_eq!(count(1), 0, "{versions:?}");
        // Its projection, unless the worker coalesced it with the next
        assert!(count(2) <= 1, "{versions:?}");
        // Its projection and its check
        assert_eq!(count(3), 2, "{versions:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn stale_check_is_discarded() {
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///stale-check-test.dol".parse().unwrap();
        harness.open(uri.clone(), "let a = 1\n", 2).await;

        let backend = harness.service.inner();
        let member = backend
            .document(&uri)
            .await
            .unwrap()
            .member
            .clone()
            .unwrap();
        assert!(backend.documents().checked(&uri, &member).is_some());

        // Superseded by an edit
        harness.change(uri.clone(), "let b = 2\n", 3).await;
        harness.next_publish().await;
        let backend = harness.service.inner();
        assert!(backend.documents().checked(&uri, &member).is_none());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unbundled_import_is_reported() {
        let mut harness = Harness::checking(Duration::from_millis(50));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///unbundled-test.dol".parse().unwrap();
        let text = "import not_bundled\nnot_bundled.f 1\n";
        harness.open(uri, text, 1).await;

        // Once, at the import; the use recovers
        let checked = harness.next_publish().await;
        let reported: Vec<_> = checked
            .diagnostics
            .iter()
            .map(|diag| (diag.range, diag.message.as_str()))
            .collect();
        let import = Range::new(Position::new(0, 7), Position::new(0, 18));
        assert_eq!(reported, [(import, "module `not_bundled` not found")]);
        harness.quiet().await;
    }

    /// The diagnostics of a document's check, as range and message.
    async fn checked(harness: &mut Harness, path: &Path, text: &str) -> Vec<(Range, String)> {
        let uri = Uri::from_file_path(path).unwrap();
        harness.open(uri, text, 1).await;
        let checked = harness.next_publish().await;
        checked
            .diagnostics
            .into_iter()
            .map(|diag| (diag.range, diag.message))
            .collect()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn imports_resolve_on_the_module_path() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        // By convention, `lib/` is the module path, followed by the
        // checker-only `stub/`
        let tree = Directory::repo();
        tree.write("lib/a.dol", "pub def f x@Int\n  x\n");
        tree.write("stub/s.dol", "pub def g x@Int -> Int\n  ...\n");
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let reported = checked(
            &mut harness,
            &tree.0.join("main.dol"),
            "import a s\na.f \"s\"\ns.g 1\n",
        )
        .await;
        let [(range, _)] = &reported[..] else {
            panic!("expected one diagnostic: {reported:#?}");
        };
        assert_eq!(*range, Range::new(Position::new(1, 4), Position::new(1, 7)));

        // Without it the module is unknown
        let other = Directory::repo();
        other.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = []\n");
        let reported = checked(&mut harness, &other.0.join("main.dol"), "import a\na.f 1\n").await;
        let import = Range::new(Position::new(0, 7), Position::new(0, 8));
        assert_eq!(reported, [(import, "module `a` not found".to_owned())]);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn importers_check_against_open_buffers() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        tree.write("lib/a.dol", "import b\npub def g x@b.T\n  x\n");
        let b = Uri::from_file_path(tree.write("lib/b.dol", "pub @let T = Int\n")).unwrap();
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "import a\na.g \"s\"\n", 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);

        // Through `a`, which is only on disk, to `b`'s buffer
        harness.open(b.clone(), "pub @let T = Str\n", 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);
        harness.change(b.clone(), "pub @let T = Int\n", 2).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);
        harness.change(b.clone(), "pub @let T = Str\n", 3).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        // Back to the file
        harness.close(b).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn documents_sharing_modules_are_checked_together() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        tree.write("lib/a.dol", "pub def f x@Int\n  x\n");
        let one = Uri::from_file_path(tree.0.join("one.dol")).unwrap();
        let two = Uri::from_file_path(tree.0.join("two.dol")).unwrap();
        let mut harness = Harness::checking(Duration::from_millis(200));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(one.clone(), "import a\na.f \"s\"\n", 1).await;
        harness.open(two.clone(), "import a\na.f 1\n", 1).await;
        let mut checked = [harness.next_publish().await, harness.next_publish().await]
            .map(|published| (published.uri, published.diagnostics.len()));
        checked.sort_by_key(|(uri, _)| *uri == two);
        assert_eq!(checked, [(one.clone(), 1), (two.clone(), 0)]);

        let backend = harness.service.inner();
        let analyzed = async |uri| backend.document(uri).await.unwrap().analyzed().unwrap();
        let (one, two) = (analyzed(&one).await, analyzed(&two).await);
        assert!(Arc::ptr_eq(&one.analysis, &two.analysis));
        harness.quiet().await;
    }

    /// Where go to definition at a position goes
    async fn definition(
        harness: &mut Harness,
        uri: &Uri,
        line: u32,
        character: u32,
    ) -> Option<GotoDefinitionResponse> {
        harness
            .send_request::<request::GotoDefinition>(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, character),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
    }

    async fn references(
        harness: &mut Harness,
        uri: &Uri,
        line: u32,
        character: u32,
        include_declaration: bool,
    ) -> Vec<Location> {
        harness
            .send_request::<request::References>(ReferenceParams {
                text_document_position: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    position: Position::new(line, character),
                },
                context: ReferenceContext {
                    include_declaration,
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await
            .unwrap_or_default()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn references_reach_every_module_on_the_module_path() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        let a_text = "\
pub def f x
  (x * 2)
pub def g _x
  f 1
pub class B
  pub def get _self
    1
  pub def twice self
    (self.get() * 2)
";
        let a = Uri::from_file_path(tree.write("lib/a.dol", a_text)).unwrap();
        let re = Uri::from_file_path(tree.write("lib/re.dol", "pub import a:\n  - f\n")).unwrap();
        // No open document imports it
        let user_text = "import a\npub def h b @ a.B\n  b.get()\n  a.f 1\n";
        let user = Uri::from_file_path(tree.write("lib/user.dol", user_text)).unwrap();
        tree.write("lib/other.dol", "pub def f\n  1\n");
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let text = "\
import a
import re
import a:
  - f
a.f 1
re.f 1
f 1
";
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), text, 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        let at = |uri: &Uri, line, start, end| {
            let range = Range::new(Position::new(line, start), Position::new(line, end));
            Location::new(uri.clone(), range)
        };
        let declaration = at(&a, 0, 8, 9);
        let uses = vec![
            at(&a, 3, 2, 3),
            at(&re, 1, 4, 5),
            at(&user, 3, 4, 5),
            at(&main, 3, 4, 5),
            at(&main, 4, 2, 3),
            at(&main, 5, 3, 4),
            at(&main, 6, 0, 1),
        ];
        // From a path through the module, a re-export, an imported item's use
        // and the import itself
        for (line, character) in [(4, 2), (5, 3), (6, 0), (3, 4)] {
            let found = references(&mut harness, &main, line, character, false).await;
            assert_eq!(found, uses, "at {line}:{character}");
        }
        let found = references(&mut harness, &main, 4, 2, true).await;
        assert_eq!(found, [&[declaration][..], &uses].concat());

        // An edit's uses are found once its check is
        let edited = format!("{text}f 2\n");
        harness.open(main.clone(), &edited, 2).await;
        harness.next_publish_for(&main).await;
        let found = references(&mut harness, &main, 4, 2, false).await;
        assert_eq!(found, [&uses[..], &[at(&main, 7, 0, 1)]].concat());

        // A member, from its declaration, used through its class in another
        // module and through `self` in its own
        harness.open(a.clone(), a_text, 1).await;
        harness.next_publish_for(&a).await;
        let found = references(&mut harness, &a, 5, 10, true).await;
        let get = [at(&a, 5, 10, 13), at(&a, 8, 10, 13), at(&user, 2, 4, 7)];
        assert_eq!(found, get);

        // A class a type names through its module, at its name alone
        let found = references(&mut harness, &a, 4, 10, false).await;
        assert_eq!(found, [at(&user, 1, 16, 17)]);
    }

    #[test]
    fn symbols_rank_exact_then_prefix_then_subsequence() {
        assert_eq!(rank("Pick", "pick"), Some(0));
        assert_eq!(rank("picked", "PICK"), Some(1));
        assert_eq!(rank("prick", "pick"), Some(2));
        assert_eq!(rank("pi", "pick"), None);
        assert_eq!(rank("kcip", "pick"), None);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn workspace_symbols_cover_every_module_on_the_module_path() {
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        let a_text = "\
@def pick x@Int -> Int
@def pick x@Str -> Str
pub def pick x
  let inner = x
  inner
pub class Box
  pub field item = nil
  def (init) self item
    self.item = item
  pub def picked self
    self.item
pub @let Pair = Tuple[Int, Int]
";
        let a = Uri::from_file_path(tree.write("lib/a.dol", a_text)).unwrap();
        // No open document imports it
        let other_text = "pub def pickle()\n  1\npub def prick()\n  1\n";
        let other = Uri::from_file_path(tree.write("lib/other.dol", other_text)).unwrap();
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness
            .open(main.clone(), "def pick_local()\n  1\n", 1)
            .await;

        let mut search = async |query: &str| {
            let found = harness
                .send_request::<request::WorkspaceSymbolRequest>(WorkspaceSymbolParams {
                    query: query.to_owned(),
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                })
                .await;
            let at = |location: Location| {
                let start = location.range.start;
                (location.uri, start.line, start.character)
            };
            // A symbol with a whole location reads back as the flat form,
            // which has the same fields
            match found.expect("workspace symbols") {
                WorkspaceSymbolResponse::Flat(symbols) => (symbols.into_iter())
                    .map(|symbol| {
                        let location = at(symbol.location);
                        (symbol.name, symbol.kind, symbol.container_name, location)
                    })
                    .collect::<Vec<_>>(),
                WorkspaceSymbolResponse::Nested(symbols) => (symbols.into_iter())
                    .map(|symbol| {
                        let OneOf::Left(location) = symbol.location else {
                            panic!("expected a location");
                        };
                        (
                            symbol.name,
                            symbol.kind,
                            symbol.container_name,
                            at(location),
                        )
                    })
                    .collect(),
            }
        };
        let named = |name: &str, kind, container: Option<&str>, uri: &Uri, line, character| {
            let at = (uri.clone(), line, character);
            (name.to_owned(), kind, container.map(str::to_owned), at)
        };
        // An overload once, as its implementation; a script's own item with no
        // container
        let pick = vec![
            named("pick", SymbolKind::FUNCTION, Some("a"), &a, 2, 8),
            named("picked", SymbolKind::METHOD, Some("a.Box"), &a, 9, 10),
            named("pickle", SymbolKind::FUNCTION, Some("other"), &other, 0, 8),
            named("pick_local", SymbolKind::FUNCTION, None, &main, 0, 4),
            named("prick", SymbolKind::FUNCTION, Some("other"), &other, 2, 8),
        ];
        assert_eq!(search("pick").await, pick);
        // Class members, an alias, and no locals or parameters
        let item = vec![named("item", SymbolKind::FIELD, Some("a.Box"), &a, 6, 12)];
        assert_eq!(search("item").await, item);
        let init = vec![named(
            "(init)",
            SymbolKind::CONSTRUCTOR,
            Some("a.Box"),
            &a,
            7,
            6,
        )];
        assert_eq!(search("init").await, init);
        let pair = vec![named(
            "Pair",
            SymbolKind::TYPE_PARAMETER,
            Some("a"),
            &a,
            11,
            9,
        )];
        assert_eq!(search("pair").await, pair);
        assert_eq!(search("inner").await, []);
        assert_eq!(search("").await, []);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn definitions_and_docs_of_module_items() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        let a_text = "# A module\n\n# Doubles its argument\npub def f x @ Int -> Int\n  (x * 2)\n";
        let a = Uri::from_file_path(tree.write("lib/a.dol", a_text)).unwrap();
        tree.write("lib/re.dol", "pub import a:\n  - f\n");
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let text = "\
import a
import re
import a:
  - f
a.f 1
re.f 1
f 1
import re: {f: g, .: r}
g 1
r.f 1
";
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), text, 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        let at = |line| {
            let range = Range::new(Position::new(line, 8), Position::new(line, 9));
            Some(GotoDefinitionResponse::Scalar(Location::new(
                a.clone(),
                range,
            )))
        };
        // A path through the module, through a re-export, an imported item's
        // use, and the import itself, written in a block or in braces
        let found = [(4, 2), (5, 3), (6, 0), (3, 4), (7, 12), (8, 0), (9, 2)];
        for (line, character) in found {
            let found = definition(&mut harness, &main, line, character).await;
            assert_eq!(found, at(3), "at {line}:{character}");
        }
        // The module's name is still its import
        let module = definition(&mut harness, &main, 4, 0).await;
        let import = Range::new(Position::new(0, 7), Position::new(0, 8));
        assert_eq!(
            module,
            Some(GotoDefinitionResponse::Scalar(Location::new(
                main.clone(),
                import
            )))
        );
        // A module named by `.` is its import's binding
        let renamed = definition(&mut harness, &main, 9, 0).await;
        let dot = Range::new(Position::new(7, 21), Position::new(7, 22));
        assert_eq!(
            renamed,
            Some(GotoDefinitionResponse::Scalar(Location::new(
                main.clone(),
                dot
            )))
        );
        let hover = hover_text(&mut harness, main.clone(), 4, 2).await.unwrap();
        // A function's docs open with its signature, in place of its type
        assert!(
            hover.starts_with("```dolang\n# module a\npub def f x @ Int -> Int\n  ...\n```"),
            "{hover}"
        );
        assert!(hover.ends_with("Doubles its argument"), "{hover}");
        // The module in a path, not the item the path names, has its source's
        // opening comment
        let module = hover_text(&mut harness, main.clone(), 4, 0).await;
        assert_eq!(module.unwrap(), "```dolang\nimport a\n```\n\nA module");

        // The next check sees an edit move the item, checking both
        harness.open(a.clone(), &format!("\n{a_text}"), 1).await;
        let mut checked = [harness.next_publish().await, harness.next_publish().await]
            .map(|published| published.uri);
        checked.sort_by_key(|uri| *uri == main);
        assert_eq!(checked, [a.clone(), main.clone()]);
        let found = definition(&mut harness, &main, 4, 2).await;
        assert_eq!(found, at(4));
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn modules_have_the_configured_prelude() {
        // The prelude's modules are bundled only by `dodo lsp-test`
        if typelib_index::lookup("term").is_none() {
            return;
        }
        let tree = Directory::repo();
        // No `[prelude]` table, so the shell's
        tree.write(CONFIG_FILE_NAME, "[modules]\npath = [\"lib\"]\n");
        tree.write("lib/a.dol", "pub def f x @ Int\n  echo $x\n");
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "import a\na.f 1\n", 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn definitions_and_docs_of_members_and_overloads() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        let a_text = "\
# A module

pub class B
  # Its size
  pub field size = 0
  @def scale self x @ Int -> Int
  @def scale self x @ Str -> Str
  # Scales anything
  pub def scale self x
    x
pub class C: B
  pub def grow self
    nil
# Doubles a number
@def g x @ Int -> Int
# Doubles a string
@def g x @ Str -> Str
pub def g x
  ...
import std:
  - getter
pub class D
  # Its area
  #[getter]
  pub def area _self -> Int
    1
";
        let a = Uri::from_file_path(tree.write("lib/a.dol", a_text)).unwrap();
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let text = "\
import a
pub class Local
  pub def grow _self
    nil
# Twice a number
@def twice x @ Int -> Int
@def twice x @ Str -> Str
# Twice anything
def twice x
  ...
pub def run l @ Local b @ a.B u @ (Local | a.C)
  l.grow()
  u.grow()
  b.scale(\"s\")
  twice(\"s\")
  a.g(1)
pub def size c @ a.C
  c.size
pub def area d @ a.D
  d.area
";
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), text, 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        let at = |uri: &Uri, line, start, end| {
            let range = Range::new(Position::new(line, start), Position::new(line, end));
            Location::new(uri.clone(), range)
        };
        let scalar = |location| Some(GotoDefinitionResponse::Scalar(location));
        // A member here, an inherited one in `a`, and a union receiver's in
        // each class
        let found = definition(&mut harness, &main, 11, 4).await;
        assert_eq!(found, scalar(at(&main, 2, 10, 14)));
        let found = definition(&mut harness, &main, 17, 4).await;
        assert_eq!(found, scalar(at(&a, 4, 12, 16)));
        let Some(GotoDefinitionResponse::Array(mut found)) =
            definition(&mut harness, &main, 12, 4).await
        else {
            panic!("expected a definition in each class");
        };
        found.sort_by_key(|location| location.uri == a);
        assert_eq!(found, [at(&main, 2, 10, 14), at(&a, 11, 10, 14)]);
        // The overload a call chose, of a method, a function here, and a
        // function in `a`
        let found = definition(&mut harness, &main, 13, 4).await;
        assert_eq!(found, scalar(at(&a, 6, 7, 12)));
        let found = definition(&mut harness, &main, 14, 2).await;
        assert_eq!(found, scalar(at(&main, 6, 5, 10)));
        let found = definition(&mut harness, &main, 15, 4).await;
        assert_eq!(found, scalar(at(&a, 14, 5, 6)));

        // A script has no module to qualify its own declarations by
        let hover = hover_text(&mut harness, main.clone(), 11, 2).await.unwrap();
        assert!(hover.contains("Local"), "{hover}");
        assert!(!hover.contains("main."), "{hover}");

        // An overload without docs has its implementation's
        for (line, character, doc) in [
            (17, 4, "Its size"),
            (13, 4, "Scales anything"),
            (14, 2, "Twice anything"),
            (15, 4, "Doubles a number"),
            (19, 4, "Its area"),
        ] {
            let hover = hover_text(&mut harness, main.clone(), line, character).await;
            let hover = hover.unwrap();
            assert!(hover.ends_with(doc), "at {line}:{character}: {hover}");
        }
        // Where each is declared: a member in its class, and noted with its
        // module when that isn't this one
        for (line, character, opening) in [
            (
                13,
                4,
                "# module a\nclass B\n  @def scale self x@Str -> Str\n",
            ),
            (15, 4, "# module a\n@def g x @ Int -> Int\n"),
            (11, 4, "class Local\n  pub def grow _self\n    ...\n"),
            (14, 2, "@def twice x @ Str -> Str\n"),
        ] {
            let hover = hover_text(&mut harness, main.clone(), line, character).await;
            let hover = hover.unwrap();
            let opening = format!("```dolang\n{opening}```");
            assert!(
                hover.starts_with(&opening),
                "at {line}:{character}: {hover}"
            );
        }
        // A getter is used as a field, which its declaration says
        let found = definition(&mut harness, &main, 19, 4).await;
        assert_eq!(found, scalar(at(&a, 24, 10, 14)));
        let hover = hover_text(&mut harness, main.clone(), 19, 4).await.unwrap();
        assert!(hover.contains("#[getter]\n  pub def area"), "{hover}");
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn disk_changes_recheck_importers() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        let a = tree.write("lib/a.dol", "pub def f x@Int\n  x\n");
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "import a\na.f \"s\"\n", 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);

        tree.write("lib/a.dol", "pub def f x@Str\n  x\n");
        harness.watched(&[(&a, FileChangeType::CHANGED)]).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        fs::remove_file(&a).unwrap();
        harness.watched(&[(&a, FileChangeType::DELETED)]).await;
        let checked = harness.next_publish_for(&main).await;
        let messages: Vec<_> = checked
            .diagnostics
            .iter()
            .map(|diagnostic| &diagnostic.message[..])
            .collect();
        assert_eq!(messages, ["module `a` not found"]);

        tree.write("lib/a.dol", "pub def f x@Str\n  x\n");
        harness.watched(&[(&a, FileChangeType::CREATED)]).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        // An open buffer of the module stands in for its file
        let buffer = Uri::from_file_path(&a).unwrap();
        harness
            .open(buffer.clone(), "# buffer\npub def f x@Str\n  x\n", 1)
            .await;
        // Its check, and its importer's against the buffer
        let mut checked = [harness.next_publish().await, harness.next_publish().await];
        checked.sort_by_key(|published| published.uri == main);
        assert_eq!(
            checked.map(|published| (published.uri, published.diagnostics)),
            [(buffer, vec![]), (main, vec![])]
        );
        tree.write("lib/a.dol", "pub def f x@Int\n  x\n");
        harness.watched(&[(&a, FileChangeType::CHANGED)]).await;
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn importers_keep_the_last_good_typelib_of_a_broken_module() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        let a = Uri::from_file_path(tree.write("lib/a.dol", "pub def f x@Int\n  x\n")).unwrap();
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let other = Uri::from_file_path(tree.0.join("other.dol")).unwrap();
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "import a\na.f \"s\"\n", 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);

        // A later check takes `a` as the typelib the first wrote, and finds
        // its declarations in the unit it was written of
        harness.open(other.clone(), "import a\na.f 1\n", 1).await;
        let checked = harness.next_publish_for(&other).await;
        assert_eq!(checked.diagnostics, []);
        let found = definition(&mut harness, &other, 1, 2).await;
        let f = Range::new(Position::new(0, 8), Position::new(0, 9));
        assert_eq!(
            found,
            Some(GotoDefinitionResponse::Scalar(Location::new(a.clone(), f)))
        );

        /// The diagnostics of `main` and `other` the next checks publish
        async fn importers(harness: &mut Harness, main: &Uri, other: &Uri) -> [Vec<Diagnostic>; 2] {
            let (mut main_diags, mut other_diags) = (None, None);
            while main_diags.is_none() || other_diags.is_none() {
                let published = harness.next_publish().await;
                if published.uri == *main {
                    main_diags = Some(published.diagnostics);
                } else if published.uri == *other {
                    other_diags = Some(published.diagnostics);
                }
            }
            [main_diags.unwrap(), other_diags.unwrap()]
        }

        // Broken, `a` reports its failure itself, and its importers are
        // checked against its last good typelib
        harness.open(a.clone(), "pub def\n", 1).await;
        let [main_diags, other_diags] = importers(&mut harness, &main, &other).await;
        assert_eq!(main_diags.len(), 1, "{main_diags:#?}");
        assert!(
            !main_diags[0].message.contains("not found"),
            "{main_diags:#?}"
        );
        assert_eq!(other_diags, []);

        // Fixed, its source replaces it
        harness.open(a.clone(), "pub def f x@Str\n  x\n", 2).await;
        let [main_diags, other_diags] = importers(&mut harness, &main, &other).await;
        assert_eq!(main_diags, []);
        assert_eq!(other_diags.len(), 1, "{other_diags:#?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn config_changes_resolve_documents_again() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        let config = tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"one\"]\n");
        tree.write("one/a.dol", "pub def f x@Str\n  x\n");
        tree.write("two/a.dol", "pub def f x@Int\n  x\n");
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "import a\na.f \"s\"\n", 1).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"two\"]\n");
        harness.watched(&[(&config, FileChangeType::CHANGED)]).await;
        // Compiled again, then checked against the new module path
        let projected = harness.next_publish_for(&main).await;
        assert_eq!(projected.diagnostics, []);
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn subtree_config_changes_compile_documents_again() {
        let tree = Directory::repo();
        let script = Uri::from_file_path(tree.0.join("tests/a.dol")).unwrap();
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let opened = harness.open(script.clone(), "echo hi\n", 1).await;
        assert_eq!(opened.diagnostics, []);

        // An empty prelude for the subtree leaves `echo` unbound
        let config = tree.write(&format!("tests/{CONFIG_FILE_NAME}"), "[prelude]\n");
        harness.watched(&[(&config, FileChangeType::CREATED)]).await;
        let projected = harness.next_publish_for(&script).await;
        assert_eq!(
            projected.diagnostics.len(),
            1,
            "{:#?}",
            projected.diagnostics
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn project_files_move_roots() {
        let tree = Directory::repo();
        let repo = through_uri(&tree.0);
        let app = through_uri(&tree.dir("app"));
        let lib = tree.dir("app/lib");
        let script = tree.write("app/main.dol", "echo hi\n");
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        // An open document keeps its workspace live
        let uri = Uri::from_file_path(&script).unwrap();
        harness.open(uri, "echo hi\n", 1).await;
        assert_eq!(harness.module_path(&script).await, (repo.clone(), vec![]));

        // A nested project's `doze.toml` makes it a root of its own
        let project = tree.write(&format!("app/{PROJECT_FILE_NAME}"), "");
        harness
            .watched(&[(&project, FileChangeType::CREATED)])
            .await;
        assert_eq!(harness.module_path(&script).await, (app, vec![lib]));

        // Without it, the repository is the root again
        fs::remove_file(&project).unwrap();
        harness
            .watched(&[(&project, FileChangeType::DELETED)])
            .await;
        assert_eq!(harness.module_path(&script).await, (repo, vec![]));
    }

    /// `path` as the server sees it in a URI.  The root it reports is in that
    /// form, which on Windows differs from the canonical path of a scratch
    /// directory.
    fn through_uri(path: &Path) -> PathBuf {
        let uri = Uri::from_file_path(path).unwrap();
        uri.to_file_path().unwrap().into_owned()
    }

    #[tokio::test(flavor = "current_thread")]
    async fn module_path_request_follows_the_convention() {
        let tree = Directory::repo();
        let root = through_uri(&tree.0);
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;

        // Without `lib/`, the module path names no directory
        let script = tree.write("sub/main.dol", "echo hi\n");
        assert_eq!(harness.module_path(&script).await, (root.clone(), vec![]));

        // Checker-only stubs are left off: the client runs scripts with it
        tree.dir("stub");
        let lib = tree.dir("lib");
        assert_eq!(
            harness.module_path(&script).await,
            (root.clone(), vec![lib.clone()])
        );
        // A directory resolves like a document in it
        assert_eq!(
            harness.module_path(&tree.dir("sub")).await,
            (root.clone(), vec![lib])
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn module_path_request_follows_the_root_configuration() {
        let tree = Directory::repo();
        tree.dir("src");
        tree.dir("vendor/a");
        tree.dir("vendor/b");
        tree.dir("lib");
        tree.write(
            CONFIG_FILE_NAME,
            "[modules]\npath = [\"src\", \"vendor/*\"]\n",
        );
        tree.write(&format!("tests/{CONFIG_FILE_NAME}"), "[prelude]\n");
        let script = tree.write("tests/main.dol", "echo hi\n");
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;

        // In order, and unaffected by the configuration below the root
        let root = through_uri(&tree.0);
        let dirs = ["src", "vendor/a", "vendor/b"].map(|dir| tree.0.join(dir));
        assert_eq!(
            harness.module_path(&script).await,
            (root.clone(), dirs.to_vec())
        );
    }

    /// The patterns of the file watchers a server registers when the client
    /// watches files as `watched` allows.
    async fn registered(
        mut harness: Harness,
        watched: DidChangeWatchedFilesClientCapabilities,
    ) -> Vec<GlobPattern> {
        harness
            .send_request::<request::Initialize>(InitializeParams {
                capabilities: ClientCapabilities {
                    workspace: Some(WorkspaceClientCapabilities {
                        did_change_watched_files: Some(watched),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                ..Default::default()
            })
            .await;
        let initialized = harness.service.ready().await.unwrap().call(
            Request::build(notification::Initialized::METHOD)
                .params(json!({}))
                .finish(),
        );
        let client = async {
            let request = tokio::time::timeout(Duration::from_secs(1), harness.socket.next())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(request.method(), request::RegisterCapability::METHOD);
            let params: RegistrationParams =
                serde_json::from_value(request.params().cloned().unwrap()).unwrap();
            let [registration] = &params.registrations[..] else {
                panic!("expected one registration: {params:#?}");
            };
            assert_eq!(
                registration.method,
                notification::DidChangeWatchedFiles::METHOD
            );
            let options: DidChangeWatchedFilesRegistrationOptions =
                serde_json::from_value(registration.register_options.clone().unwrap()).unwrap();
            let id = request.id().cloned().unwrap();
            harness
                .socket
                .send(Response::from_ok(id, Value::Null))
                .await
                .unwrap();
            options
                .watchers
                .into_iter()
                .map(|watcher| watcher.glob_pattern)
                .collect()
        };
        let (response, patterns) = tokio::join!(initialized, client);
        assert!(response.unwrap().is_none());
        patterns
    }

    #[tokio::test(flavor = "current_thread")]
    async fn file_watchers_register_when_the_client_allows() {
        let watched = DidChangeWatchedFilesClientCapabilities {
            dynamic_registration: Some(true),
            ..Default::default()
        };
        let sources = ["**/*.dol", "**/.dolang-lsp.toml", "**/doze.toml"]
            .map(|pattern| GlobPattern::String(pattern.into()));
        assert_eq!(registered(Harness::new(), watched).await, sources);

        // With relative patterns, the site directory's bundles and link files
        // and the user-private `doze` manifests directory too
        let site = Directory::new();
        let manifests = Directory::new();
        let relative = DidChangeWatchedFilesClientCapabilities {
            relative_pattern_support: Some(true),
            ..watched
        };
        let harness = Harness::with_dirs(None, Some(site.0.clone()), Some(manifests.0.clone()));
        let patterns = registered(harness, relative).await;
        let base_uri = Uri::from_file_path(site.0.join("pkg")).unwrap();
        let installed = ["*.dolz", "*.json"].map(|pattern| {
            GlobPattern::Relative(RelativePattern {
                base_uri: OneOf::Right(base_uri.clone()),
                pattern: pattern.to_owned(),
            })
        });
        let manifest_watcher = [GlobPattern::Relative(RelativePattern {
            base_uri: OneOf::Right(Uri::from_file_path(&manifests.0).unwrap()),
            pattern: "*.json".to_owned(),
        })];
        assert_eq!(
            patterns,
            [&sources[..], &installed[..], &manifest_watcher[..]].concat()
        );
        // Not without them
        let harness = Harness::with_dirs(None, Some(site.0.clone()), Some(manifests.0.clone()));
        assert_eq!(registered(harness, watched).await, sources);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn files_outside_projects_see_installed_exports() {
        // The exports import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let site = Directory::new();
        let bundle = site.0.join("pkg/host.dolz");
        let install = |source: &[u8]| {
            write_bundle(
                &bundle,
                r#"{"format": 1, "exports": ["host"]}"#,
                &[("main.dol", b""), ("lib/host.dol", source)],
            )
        };
        install(b"pub def f x@Int\n  x\n");
        let tree = Directory::repo();
        let project = Directory::new();
        project.write(PROJECT_FILE_NAME, "");
        let mut harness = Harness::with_site(Some(Duration::from_millis(10)), Some(site.0.clone()));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let text = "import host\nhost.f \"s\"\n";
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        harness.open(main.clone(), text, 1).await;
        let checked = harness.next_publish_for(&main).await;
        let [diagnostic] = &checked.diagnostics[..] else {
            panic!("expected one diagnostic: {:#?}", checked.diagnostics);
        };
        assert!(!diagnostic.message.contains("not found"), "{diagnostic:#?}");

        // A reinstall changes what files are checked against
        install(b"pub def f x@Str\n  x # changed\n");
        harness.watched(&[(&bundle, FileChangeType::CHANGED)]).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        // A module on the module path comes first
        let lib = tree.write("lib/host.dol", "pub def f x@Int\n  x\n");
        harness.watched(&[(&lib, FileChangeType::CREATED)]).await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics.len(), 1, "{:#?}", checked.diagnostics);

        // Inside a project, installed exports aren't in scope
        let app = Uri::from_file_path(project.0.join("main.dol")).unwrap();
        harness.open(app.clone(), text, 1).await;
        let checked = harness.next_publish_for(&app).await;
        let messages: Vec<_> = (checked.diagnostics.iter())
            .map(|diagnostic| &diagnostic.message[..])
            .collect();
        assert_eq!(messages, ["module `host` not found"]);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn hover_shows_docs_of_installed_exports() {
        // The export imports `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let site = Directory::new();
        let source = b"\
# A host

# Doubles a number
@def g x @ Int -> Int
# Doubles a string
@def g x @ Str -> Str
pub def g x
  ...
# Triples a number
pub def f x @ Int -> Int
  (x * 3)
";
        write_bundle(
            &site.0.join("pkg/host.dolz"),
            r#"{"format": 1, "exports": ["host"]}"#,
            &[("main.dol", b""), ("lib/host.dol", source)],
        );
        let tree = Directory::repo();
        let mut harness = Harness::with_site(Some(Duration::from_millis(10)), Some(site.0.clone()));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        harness
            .open(main.clone(), "import host\nhost.f 1\nhost.g \"s\"\n", 1)
            .await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        // Its items, the overload a call chose, and the module, as for a
        // module on the module path
        for (line, character, opening, doc) in [
            (
                1,
                5,
                "# module host\npub def f x @ Int -> Int\n  ...\n",
                "Triples a number",
            ),
            (
                2,
                5,
                "# module host\n@def g x @ Str -> Str\n",
                "Doubles a string",
            ),
            (1, 0, "import host\n", "A host"),
        ] {
            let hover = hover_text(&mut harness, main.clone(), line, character).await;
            let hover = hover.unwrap();
            let opening = format!("```dolang\n{opening}```");
            assert!(
                hover.starts_with(&opening),
                "at {line}:{character}: {hover}"
            );
            assert!(hover.ends_with(doc), "at {line}:{character}: {hover}");
        }
        // Its source is in its bundle, which this client doesn't show
        assert_eq!(definition(&mut harness, &main, 1, 5).await, None);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn definitions_reach_installed_exports_as_source_documents() {
        // The export imports `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let site = Directory::new();
        let source = "# A host\n\n# Triples a number\npub def f x @ Int -> Int\n  (x * 3)\n";
        write_bundle(
            &site.0.join("pkg/host.dolz"),
            r#"{"format": 1, "exports": ["host"]}"#,
            &[("main.dol", b""), ("lib/host.dol", source.as_bytes())],
        );
        let tree = Directory::repo();
        let mut harness = Harness::with_site(Some(Duration::from_millis(10)), Some(site.0.clone()));
        harness.shows_sources = true;
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let main = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        harness
            .open(main.clone(), "import host\nhost.f 1\n", 1)
            .await;
        let checked = harness.next_publish_for(&main).await;
        assert_eq!(checked.diagnostics, []);

        // The declaration is in the bundle's member, which the server names
        // and gives the text of
        let host: Uri = "dolang-source:/pkg/host.dolz/lib/host.dol".parse().unwrap();
        let at = |line, from, to| {
            let range = Range::new(Position::new(line, from), Position::new(line, to));
            Some(GotoDefinitionResponse::Scalar(Location::new(
                host.clone(),
                range,
            )))
        };
        assert_eq!(definition(&mut harness, &main, 1, 5).await, at(3, 8, 9));
        assert_eq!(harness.source_text(&host).await.as_deref(), Some(source));
        let missing: Uri = "dolang-source:/pkg/host.dolz/lib/other.dol"
            .parse()
            .unwrap();
        assert_eq!(harness.source_text(&missing).await, None);

        // Opened, it is read without a check: lookups find what it declares
        harness.open_source(host.clone(), source).await;
        let hover = hover_text(&mut harness, host.clone(), 3, 8).await.unwrap();
        assert!(hover.ends_with("Triples a number"), "{hover}");
        assert_eq!(definition(&mut harness, &host, 4, 3).await, at(3, 10, 11));
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn definitions_reach_bundled_modules_as_source_documents() {
        if typelib_index::lookup("term").is_none() {
            return;
        }
        let main: Uri = "file:///bundled-definition.dol".parse().unwrap();
        let found = async |harness: &mut Harness| match definition(harness, &main, 0, 2).await {
            Some(GotoDefinitionResponse::Scalar(location)) => location,
            other => panic!("unexpected definition response: {other:?}"),
        };
        // A client that doesn't show such sources is given none
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "echo hello\n", 1).await;
        assert_eq!(found(&mut harness).await.uri, main);

        // With no check, the prelude's name for it locates it
        let mut harness = Harness::new();
        harness.shows_sources = true;
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "echo hello\n", 1).await;
        let unchecked = found(&mut harness).await;
        assert_eq!(unchecked.uri.as_str(), "dolang-source:/std/term.dol");
        let text = harness.source_text(&unchecked.uri).await.unwrap();
        let line = text
            .lines()
            .nth(unchecked.range.start.line as usize)
            .unwrap();
        assert!(line.starts_with("pub def echo"), "{line}");

        // And a check locates it in the same place
        let mut harness = Harness::checking(Duration::from_millis(10));
        harness.shows_sources = true;
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        harness.open(main.clone(), "echo hello\n", 1).await;
        harness.next_publish_for(&main).await;
        assert_eq!(found(&mut harness).await, unchecked);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn document_on_the_module_path_is_its_module() {
        let tree = Directory::repo();
        tree.write(CONFIG_FILE_NAME, "[prelude]\n[modules]\npath = [\"lib\"]\n");
        tree.write("lib/a.dol", "");
        let mut harness = Harness::new();
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        // A module can't return at top level; a script can
        let text = "return 1\n";
        let module = harness
            .open(
                Uri::from_file_path(tree.0.join("lib/a.dol")).unwrap(),
                text,
                1,
            )
            .await;
        assert_eq!(module.diagnostics.len(), 1, "{:#?}", module.diagnostics);
        let script = harness
            .open(
                Uri::from_file_path(tree.0.join("main.dol")).unwrap(),
                text,
                1,
            )
            .await;
        assert_eq!(script.diagnostics, []);
    }

    #[test]
    fn parse_check_delay_handles_valid_and_invalid_values() {
        assert_eq!(parse_check_delay(None), None);
        assert_eq!(parse_check_delay(Some(&json!({}))), None);
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": null }))),
            None
        );
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": 0 }))),
            Some(Duration::ZERO)
        );
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": 25 }))),
            Some(Duration::from_millis(25))
        );
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": -1 }))),
            None
        );
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": 1.5 }))),
            None
        );
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": "0" }))),
            None
        );
        assert_eq!(
            parse_check_delay(Some(&json!({ "checkDelayMs": true }))),
            None
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn check_delay_ms_overrides_default_delay() {
        let mut harness = Harness::checking(Duration::from_secs(60));
        harness.check_delay_ms = Some(json!(10));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///override-delay.dol".parse().unwrap();
        let compiled = harness
            .open(uri, "import not_bundled\nnot_bundled.f 1\n", 1)
            .await;
        assert_eq!(compiled.diagnostics, []);
        let checked = harness.next_publish().await;
        let messages: Vec<_> = checked
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(messages, ["module `not_bundled` not found"]);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn check_delay_zero_publishes_merged_diagnostics_once() {
        let mut harness = Harness::checking(Duration::from_secs(60));
        harness.check_delay_ms = Some(json!(0));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///sync-check.dol".parse().unwrap();
        let text = "let unused = 1\nimport not_bundled\nnot_bundled.f 1\n";

        let opened = harness.open(uri.clone(), text, 1).await;
        let messages: Vec<_> = opened
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(
            messages,
            ["unused variable", "module `not_bundled` not found"]
        );
        harness.quiet().await;

        let changed = "import still_missing\nstill_missing.f 1\n";
        harness.change(uri.clone(), changed, 2).await;
        let updated = harness.next_publish().await;
        assert_eq!(updated.version, Some(2));
        let messages: Vec<_> = updated
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(messages, ["module `still_missing` not found"]);
        harness.quiet().await;

        let request = Request::build(notification::DidSaveTextDocument::METHOD)
            .params(json!(DidSaveTextDocumentParams {
                text: Some(changed.to_owned()),
                text_document: TextDocumentIdentifier { uri },
            }))
            .finish();
        let service = &mut harness.service;
        let socket = &mut harness.socket;
        let save = async move { service.ready().await.unwrap().call(request).await.unwrap() };
        let observe = async move {
            let published = socket.next().await.unwrap();
            let params: PublishDiagnosticsParams =
                serde_json::from_value(published.params().cloned().unwrap()).unwrap();
            let refresh = socket.next().await.unwrap();
            assert_eq!(refresh.method(), request::SemanticTokensRefresh::METHOD);
            let (_, id, _) = refresh.into_parts();
            socket
                .send(Response::from_ok(id.unwrap(), Value::Null))
                .await
                .unwrap();
            params
        };
        let (save, saved) = tokio::join!(save, observe);
        assert_eq!(save, None);
        let messages: Vec<_> = saved
            .diagnostics
            .iter()
            .map(|d| d.message.as_str())
            .collect();
        assert_eq!(messages, ["module `still_missing` not found"]);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn check_delay_zero_publishes_checked_for_importers() {
        // The modules import `std`, which only `dodo lsp-test` bundles
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let tree = Directory::repo();
        let a_source = "pub def f x @ Int -> Int\n  x\n";
        let b_source = "import a\na.f 1\n";
        tree.write("lib/a.dol", a_source);
        tree.write("main.dol", b_source);
        let mut harness = Harness::checking(Duration::from_secs(60));
        harness.check_delay_ms = Some(json!(0));
        harness
            .initialize_in(vec![PositionEncodingKind::UTF16], &[&tree.0])
            .await;

        let a_uri = Uri::from_file_path(tree.0.join("lib/a.dol")).unwrap();
        let b_uri = Uri::from_file_path(tree.0.join("main.dol")).unwrap();
        assert_eq!(
            harness.open(a_uri.clone(), a_source, 1).await.diagnostics,
            []
        );
        assert_eq!(
            harness.open(b_uri.clone(), b_source, 1).await.diagnostics,
            []
        );
        harness.quiet().await;

        harness
            .change(a_uri.clone(), "pub def f x @ Str -> Str\n  x\n", 2)
            .await;
        let first = harness.next_publish().await;
        let second = harness.next_publish().await;
        let by_uri: HashMap<Uri, PublishDiagnosticsParams> =
            [(first.uri.clone(), first), (second.uri.clone(), second)]
                .into_iter()
                .collect();
        assert_eq!(by_uri[&a_uri].diagnostics, []);
        assert_eq!(by_uri[&b_uri].diagnostics.len(), 1);
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn check_delay_zero_refreshes_inlay_hints() {
        // The checker knows `Int` only with the bundled std typelib
        if typelib_index::lookup("std").is_none() {
            return;
        }
        let mut harness = Harness::checking(Duration::from_secs(60));
        harness.refreshes_hints = true;
        harness.check_delay_ms = Some(json!(0));
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;
        let uri: Uri = "file:///sync-inlay-hints.dol".parse().unwrap();
        let text = "let s = 1\nlet n = (s + 1)\necho $n\n";
        let opened = harness.open(uri.clone(), text, 1).await;
        assert_eq!(opened.diagnostics, []);
        let refresh = harness.next_client_request().await;
        assert_eq!(refresh.method(), request::InlayHintRefreshRequest::METHOD);
        let (_, id, _) = refresh.into_parts();
        harness
            .socket
            .send(Response::from_ok(id.unwrap(), Value::Null))
            .await
            .unwrap();
        assert!(!inlay_hints(&mut harness, uri).await.is_empty());
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn doze_manifest_resolves_dependencies_and_reloads_on_change() {
        let project = Directory::new();
        let external_dep = Directory::new();
        let dev_dep = Directory::new();
        project.write(PROJECT_FILE_NAME, "");
        let local_lib = project.dir("lib");
        let ext_lib = external_dep.dir("lib");
        let ext_mod = external_dep.write("lib/ext_util.dol", "pub def add x y\n  (x + y)\n");
        let dev_lib = dev_dep.dir("lib");
        dev_dep.write("lib/dev_helper.dol", "pub def check x\n  x\n");
        let main = project.write("main.dol", "import ext_util\next_util.add 1 2\n");
        let manifests = Directory::new();
        let main_uri = Uri::from_file_path(&main).unwrap();

        let mut harness = Harness::with_dirs(
            Some(Duration::from_millis(10)),
            None,
            Some(manifests.0.clone()),
        );
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;

        // Unprimed project: `ext_util` is unresolved
        harness
            .open(main_uri.clone(), "import ext_util\next_util.add 1 2\n", 1)
            .await;
        let checked = harness.next_publish_for(&main_uri).await;
        assert_eq!(checked.diagnostics.len(), 1);
        assert_eq!(
            harness.module_path(&main).await,
            (project.0.clone(), vec![local_lib.clone()])
        );

        // Priming writes the user-private manifest and notifies via watched files
        let manifest = crate::module_path::doze_manifest_path(&manifests.0, &project.0).unwrap();
        fs::write(
            &manifest,
            serde_json::json!({
                "format": 1,
                "root": project.0,
                "module_path": [local_lib, ext_lib],
                "dev_module_path": [dev_lib],
            })
            .to_string(),
        )
        .unwrap();
        harness
            .watched(&[(&manifest, FileChangeType::CREATED)])
            .await;
        // First publish is compilation, second is typechecking
        let _ = harness.next_publish_for(&main_uri).await;
        let checked = harness.next_publish_for(&main_uri).await;
        assert_eq!(checked.diagnostics, []);
        assert_eq!(
            harness.module_path(&main).await,
            (
                project.0.clone(),
                vec![local_lib.clone(), ext_lib.clone(), dev_lib.clone()]
            )
        );

        // Go-to-definition resolves into the external dependency file
        let response = harness
            .send_request::<request::GotoDefinition>(GotoDefinitionParams {
                text_document_position_params: TextDocumentPositionParams {
                    text_document: TextDocumentIdentifier {
                        uri: main_uri.clone(),
                    },
                    position: Position::new(1, 10),
                },
                work_done_progress_params: Default::default(),
                partial_result_params: Default::default(),
            })
            .await;
        let Some(GotoDefinitionResponse::Scalar(location)) = response else {
            panic!("expected scalar goto_definition location: {response:?}");
        };
        assert_eq!(location.uri, Uri::from_file_path(&ext_mod).unwrap());

        // Removing the manifest falls back to local `lib/`
        fs::remove_file(&manifest).unwrap();
        harness
            .watched(&[(&manifest, FileChangeType::DELETED)])
            .await;
        let _ = harness.next_publish_for(&main_uri).await;
        let checked = harness.next_publish_for(&main_uri).await;
        assert_eq!(checked.diagnostics.len(), 1);
        assert_eq!(
            harness.module_path(&main).await,
            (project.0.clone(), vec![local_lib])
        );
        harness.quiet().await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn doze_manifest_reloads_without_file_watcher() {
        let project = Directory::new();
        let dep = Directory::new();
        let manifests = Directory::new();
        project.write(PROJECT_FILE_NAME, "");
        let local_lib = project.dir("lib");
        let dep_lib = dep.dir("lib");
        dep.write("lib/ext_util.dol", "pub def add x y\n  (x + y)\n");
        let main = project.write("main.dol", "import ext_util\next_util.add 1 2\n");
        let main_uri = Uri::from_file_path(&main).unwrap();

        let mut harness = Harness::with_dirs(
            Some(Duration::from_millis(10)),
            None,
            Some(manifests.0.clone()),
        );
        harness.initialize(vec![PositionEncodingKind::UTF16]).await;

        harness
            .open(main_uri.clone(), "import ext_util\next_util.add 1 2\n", 1)
            .await;
        let checked = harness.next_publish_for(&main_uri).await;
        assert_eq!(checked.diagnostics.len(), 1);

        // Write the user-private manifest without sending any `didChangeWatchedFiles`
        let manifest = crate::module_path::doze_manifest_path(&manifests.0, &project.0).unwrap();
        fs::write(
            &manifest,
            serde_json::json!({
                "format": 1,
                "root": project.0,
                "module_path": [local_lib, dep_lib],
            })
            .to_string(),
        )
        .unwrap();
        // `dolang/modulePath` immediately sees the updated manifest
        assert_eq!(
            harness.module_path(&main).await,
            (project.0.clone(), vec![local_lib, dep_lib])
        );

        // Editing the open document reloads the workspace and clears the diagnostic
        harness
            .change(main_uri.clone(), "import ext_util\next_util.add 1 3\n", 2)
            .await;
        let _ = harness.next_publish_for(&main_uri).await;
        let checked = harness.next_publish_for(&main_uri).await;
        assert_eq!(checked.diagnostics, []);
        harness.quiet().await;
    }
}
