use dolang::runtime::{with_instance, with_interrupt_mask, with_slots};
use std::{
    cell::Cell,
    collections::{BTreeSet, HashSet},
    hash::{Hash, Hasher},
    mem,
    ops::{Deref, Range},
    path::Path,
    sync::Arc,
};

use dolang_util::spill::SpillWriter;
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
use futures::future::Either;
use futures::{future, io::AsyncReadExt as _};

use dolang::runtime::AllocExt;
use dolang::{
    compile::{self, Config, Diag, Mode},
    extension::CompilerExt,
    runtime::{
        Args, Error, Instance, Object, Result, Slot, State, Strand, Sym, Type, Value,
        error::ErrorKind,
        io::{self, IoCaps, IoErrorExt as _, IoResultExt as _, StaticBytes},
        object::{ArrayLike, Mut, Ref, TypeBuilder},
        strand::InterruptMask,
        unpack,
        value::{Array, Dict, Nil, TypeObject, View},
        vm::{Register, StateTag},
    },
};

#[cfg(feature = "diagnostic-rendering")]
use dolang::runtime::method;

pub(crate) struct Types<'v> {
    unit: Type<'v, UnitObject>,
    node_iter: Type<'v, NodeIter>,
    token_iter: Type<'v, TokenIter<'v>>,
    token: Type<'v, TokenObject>,
    node_id: Type<'v, NodeIdObject>,
    node: Type<'v, NodeObject>,
    declaration: Type<'v, NodeObject>,
    import: Type<'v, NodeObject>,
    param: Type<'v, NodeObject>,
    block: Type<'v, NodeObject>,
    reference: Type<'v, NodeObject>,
    binder: Type<'v, NodeObject>,
    rest_binder: Type<'v, NodeObject>,
    rest_param: Type<'v, NodeObject>,
    implicit_param: Type<'v, NodeObject>,
    type_expr: Type<'v, NodeObject>,
    type_item: Type<'v, NodeObject>,
    concrete_nodes: ConcreteNodeTypes<'v>,
    diagnostic: Type<'v, Diagnostic>,
    span: Type<'v, Span>,
    source_span: Type<'v, SourceSpan>,
    pos: Type<'v, Pos>,
    annotation: Type<'v, Annotation>,
    note: Type<'v, Note>,
    patch: Type<'v, Patch>,
    check: Type<'v, CheckObject>,
    checked: Type<'v, CheckedObject>,
    typelib: Type<'v, TypelibObject>,
}

pub(crate) struct Syms<'v> {
    quant_opt: Sym<'v, 'v>,
    quant_star: Sym<'v, 'v>,
    quant_include: Sym<'v, 'v>,
    token_annotation: Sym<'v, 'v>,
    token_binder: Sym<'v, 'v>,
    error: Sym<'v, 'v>,
    warning: Sym<'v, 'v>,
    lint: Sym<'v, 'v>,
    primary: Sym<'v, 'v>,
    context: Sym<'v, 'v>,
    info: Sym<'v, 'v>,
    help: Sym<'v, 'v>,
    token_comment: Sym<'v, 'v>,
    token_constant: Sym<'v, 'v>,
    token_delim: Sym<'v, 'v>,
    token_escape: Sym<'v, 'v>,
    token_field: Sym<'v, 'v>,
    token_method: Sym<'v, 'v>,
    token_key: Sym<'v, 'v>,
    token_module_name: Sym<'v, 'v>,
    token_module_item: Sym<'v, 'v>,
    token_keyword: Sym<'v, 'v>,
    token_literal: Sym<'v, 'v>,
    token_number: Sym<'v, 'v>,
    token_operator: Sym<'v, 'v>,
    token_string_delim: Sym<'v, 'v>,
    token_type: Sym<'v, 'v>,
    token_type_key: Sym<'v, 'v>,
    token_variable: Sym<'v, 'v>,
    token_sigil: Sym<'v, 'v>,
    token_context_call: Sym<'v, 'v>,
    typelibs: Sym<'v, 'v>,
}

pub(crate) struct Global<'v> {
    types: Types<'v>,
    syms: Syms<'v>,
    next_unit_id: Cell<u64>,
}

pub(crate) struct ConcreteNodeTypes<'v> {
    root: Type<'v, NodeObject>,
    class: Type<'v, NodeObject>,
    function: Type<'v, NodeObject>,
    method: Type<'v, NodeObject>,
    special_method: Type<'v, NodeObject>,
    field: Type<'v, NodeObject>,
    bind: Type<'v, NodeObject>,
    alias: Type<'v, NodeObject>,
    family: Type<'v, NodeObject>,
    case: Type<'v, NodeObject>,
    alternative: Type<'v, NodeObject>,
    self_param: Type<'v, NodeObject>,
    import_module: Type<'v, NodeObject>,
    import_item: Type<'v, NodeObject>,
    prelude_module: Type<'v, NodeObject>,
    prelude_item: Type<'v, NodeObject>,
    positional_param: Type<'v, NodeObject>,
    key_param: Type<'v, NodeObject>,
    mixed_rest_param: Type<'v, NodeObject>,
    pos_rest_param: Type<'v, NodeObject>,
    key_rest_param: Type<'v, NodeObject>,
    input_param: Type<'v, NodeObject>,
    output_param: Type<'v, NodeObject>,
    lambda: Type<'v, NodeObject>,
    if_node: Type<'v, NodeObject>,
    else_node: Type<'v, NodeObject>,
    arm: Type<'v, NodeObject>,
    while_node: Type<'v, NodeObject>,
    loop_node: Type<'v, NodeObject>,
    for_node: Type<'v, NodeObject>,
    try_node: Type<'v, NodeObject>,
    catch: Type<'v, NodeObject>,
    finally: Type<'v, NodeObject>,
    for_elem: Type<'v, NodeObject>,
    if_elem: Type<'v, NodeObject>,
    decorator: Type<'v, NodeObject>,
    break_node: Type<'v, NodeObject>,
    continue_node: Type<'v, NodeObject>,
    return_node: Type<'v, NodeObject>,
    type_node: Type<'v, NodeObject>,
    pos_binder: Type<'v, NodeObject>,
    key_binder: Type<'v, NodeObject>,
    mixed_rest_binder: Type<'v, NodeObject>,
    pos_rest_binder: Type<'v, NodeObject>,
    key_rest_binder: Type<'v, NodeObject>,
    name_type: Type<'v, NodeObject>,
    const_type: Type<'v, NodeObject>,
    app_type: Type<'v, NodeObject>,
    schema_type: Type<'v, NodeObject>,
    parens_type: Type<'v, NodeObject>,
    union_type: Type<'v, NodeObject>,
    func_type: Type<'v, NodeObject>,
    quant_type: Type<'v, NodeObject>,
    pos_type_item: Type<'v, NodeObject>,
    key_type_item: Type<'v, NodeObject>,
    any_pos_type_item: Type<'v, NodeObject>,
    any_key_type_item: Type<'v, NodeObject>,
    open_type_item: Type<'v, NodeObject>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        let node = builder.build_type::<NodeObject>((), "Node").build();
        let mut subtype = |name: &'static str, base: Type<'v, NodeObject>| {
            builder
                .build_type::<NodeObject>((), name)
                .nominal_supertype(base)
                .build()
        };
        let declaration = subtype("Declaration", node);
        let import = subtype("Import", declaration);
        let param = subtype("Param", node);
        let block = subtype("Block", node);
        let reference = subtype("Reference", node);
        let binder = subtype("Binder", declaration);
        let rest_param = subtype("RestParam", param);
        let implicit_param = subtype("ImplicitParam", param);
        let rest_binder = subtype("RestBinder", binder);
        let type_expr = subtype("TypeExpr", node);
        let type_item = subtype("TypeItem", node);
        let concrete_nodes = ConcreteNodeTypes {
            root: subtype("Root", node),
            class: subtype("Class", declaration),
            function: subtype("Function", declaration),
            method: subtype("Method", declaration),
            special_method: subtype("SpecialMethod", declaration),
            field: subtype("Field", declaration),
            bind: subtype("Bind", declaration),
            alias: subtype("Alias", declaration),
            family: subtype("Family", declaration),
            case: subtype("Case", node),
            alternative: subtype("Alternative", node),
            self_param: subtype("SelfParam", declaration),
            import_module: subtype("ImportModule", import),
            import_item: subtype("ImportItem", import),
            prelude_module: subtype("PreludeModule", import),
            prelude_item: subtype("PreludeItem", import),
            positional_param: subtype("PositionalParam", param),
            key_param: subtype("KeyParam", param),
            mixed_rest_param: subtype("MixedRestParam", rest_param),
            pos_rest_param: subtype("PosRestParam", rest_param),
            key_rest_param: subtype("KeyRestParam", rest_param),
            input_param: subtype("InputParam", implicit_param),
            output_param: subtype("OutputParam", implicit_param),
            lambda: subtype("Lambda", block),
            if_node: subtype("If", block),
            else_node: subtype("Else", block),
            arm: subtype("Arm", block),
            while_node: subtype("While", block),
            loop_node: subtype("Loop", block),
            for_node: subtype("For", block),
            try_node: subtype("Try", block),
            catch: subtype("Catch", block),
            finally: subtype("Finally", block),
            for_elem: subtype("ForElem", block),
            if_elem: subtype("IfElem", block),
            decorator: subtype("Decorator", reference),
            break_node: subtype("Break", reference),
            continue_node: subtype("Continue", reference),
            return_node: subtype("Return", reference),
            type_node: subtype("Type", node),
            pos_binder: subtype("PosBinder", binder),
            key_binder: subtype("KeyBinder", binder),
            mixed_rest_binder: subtype("MixedRestBinder", rest_binder),
            pos_rest_binder: subtype("PosRestBinder", rest_binder),
            key_rest_binder: subtype("KeyRestBinder", rest_binder),
            name_type: subtype("NameType", type_expr),
            const_type: subtype("ConstType", type_expr),
            app_type: subtype("AppType", type_expr),
            schema_type: subtype("SchemaType", type_expr),
            parens_type: subtype("ParensType", type_expr),
            union_type: subtype("UnionType", type_expr),
            func_type: subtype("FuncType", type_expr),
            quant_type: subtype("QuantType", type_expr),
            pos_type_item: subtype("PosTypeItem", type_item),
            key_type_item: subtype("KeyTypeItem", type_item),
            any_pos_type_item: subtype("AnyPosTypeItem", type_item),
            any_key_type_item: subtype("AnyKeyTypeItem", type_item),
            open_type_item: subtype("OpenTypeItem", type_item),
        };
        Self {
            types: Types {
                unit: builder.register_type(),
                node_iter: builder.register_type(),
                token_iter: builder.register_type(),
                token: builder.register_type(),
                node_id: builder.register_type(),
                node,
                declaration,
                import,
                param,
                block,
                reference,
                binder,
                rest_binder,
                rest_param,
                implicit_param,
                type_expr,
                type_item,
                concrete_nodes,
                diagnostic: builder.register_type(),
                span: builder.register_type(),
                source_span: builder.register_type(),
                pos: builder.register_type(),
                annotation: builder.register_type(),
                note: builder.register_type(),
                patch: builder.register_type(),
                check: builder.register_type(),
                checked: builder.register_type(),
                typelib: builder.register_type(),
            },
            syms: Syms {
                quant_opt: builder.sym("OPT"),
                quant_star: builder.sym("STAR"),
                quant_include: builder.sym("INCLUDE"),
                token_annotation: builder.sym("ANNOTATION"),
                token_binder: builder.sym("BINDER"),
                error: builder.sym("ERROR"),
                warning: builder.sym("WARNING"),
                lint: builder.sym("LINT"),
                primary: builder.sym("PRIMARY"),
                context: builder.sym("CONTEXT"),
                info: builder.sym("INFO"),
                help: builder.sym("HELP"),
                token_comment: builder.sym("COMMENT"),
                token_constant: builder.sym("CONSTANT"),
                token_delim: builder.sym("DELIM"),
                token_escape: builder.sym("ESCAPE"),
                token_field: builder.sym("FIELD"),
                token_method: builder.sym("METHOD"),
                token_key: builder.sym("KEY"),
                token_module_name: builder.sym("MODULE_NAME"),
                token_module_item: builder.sym("MODULE_ITEM"),
                token_keyword: builder.sym("KEYWORD"),
                token_literal: builder.sym("LITERAL"),
                token_number: builder.sym("NUMBER"),
                token_operator: builder.sym("OPERATOR"),
                token_string_delim: builder.sym("STRING_DELIM"),
                token_type: builder.sym("TYPE"),
                token_type_key: builder.sym("TYPE_KEY"),
                token_variable: builder.sym("VARIABLE"),
                token_sigil: builder.sym("SIGIL"),
                token_context_call: builder.sym("CALL"),
                typelibs: builder.sym("typelibs"),
            },
            next_unit_id: Cell::new(1),
        }
    }
}

pub(crate) struct UnitObject {
    unit: UnitState,
    path: Box<Path>,
    /// The module it was compiled as, or `None` for a script
    module: Option<Box<str>>,
    identity: u64,
}

/// Where a unit object's compiler unit is
enum UnitState {
    Ready(Box<compile::Unit<'static>>),
    /// Taken out by a running check, which puts it back
    Checking,
    /// Consumed by emission
    Emitted,
}

impl UnitObject {
    /// The compiler unit, unless it is emitted or being checked
    fn unit<'v, 's>(&self, strand: &mut Strand<'v, 's>) -> Result<'v, 's, &compile::Unit<'static>> {
        match &self.unit {
            UnitState::Ready(unit) => Ok(unit),
            UnitState::Checking => Err(Error::conflict_msg(strand, "unit is being checked")),
            UnitState::Emitted => Err(Error::state_error(strand, "unit was emitted")),
        }
    }

    /// Take the compiler unit out, leaving `state` in its place
    fn take<'v, 's>(
        &mut self,
        strand: &mut Strand<'v, 's>,
        state: UnitState,
    ) -> Result<'v, 's, Box<compile::Unit<'static>>> {
        self.unit(strand)?;
        let UnitState::Ready(unit) = mem::replace(&mut self.unit, state) else {
            unreachable!("the unit is ready");
        };
        Ok(unit)
    }
}

/// A module's typelib, as validated bytes, which each check reads afresh
pub(crate) struct TypelibObject {
    bytes: TypelibBytes,
    module: Box<str>,
    path: Box<str>,
}

/// A typelib's bytes: borrowed from a bundled resource, or shared
#[derive(Clone)]
enum TypelibBytes {
    Static(&'static [u8]),
    Shared(Arc<[u8]>),
}

impl Deref for TypelibBytes {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        match self {
            TypelibBytes::Static(bytes) => bytes,
            TypelibBytes::Shared(bytes) => bytes,
        }
    }
}

/// Run `work` on the blocking pool when there is a tokio runtime, or inline when
/// there isn't.
#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn offload<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = T> {
    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
        let task = runtime.spawn_blocking(work);
        return Either::Left(async move {
            task.await
                .unwrap_or_else(|err| std::panic::resume_unwind(err.into_panic()))
        });
    }
    Either::Right(future::ready(work()))
}

/// Run `work` inline, as there is no blocking pool.
#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn offload<T: Send + 'static>(
    work: impl FnOnce() -> T + Send + 'static,
) -> impl Future<Output = T> {
    future::ready(work())
}

/// Gets `value`'s byte handle to write to; `what` names the operation in a type error.
fn writer<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    what: &str,
) -> Result<'v, 's, Box<dyn io::Write>> {
    let handle = io::get(strand, value, |strand, caps| {
        if caps.contains(IoCaps::WRITE) {
            Ok(())
        } else {
            Err(Error::value(strand, "output must be writable"))
        }
    })
    .map_err(|err| {
        if err.kind() == ErrorKind::Unsupported {
            Error::type_error(strand, format!("{what}: expected a writable Io"))
        } else {
            err
        }
    })?;
    handle
        .into_write()
        .map_err(|_| Error::value(strand, "output must be writable"))
}

/// Reads `value`, a readable `Io`, to its end; `expected` is the type error's message.
async fn read_all<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    expected: &'static str,
    unreadable: &'static str,
) -> Result<'v, 's, Vec<u8>> {
    let handle = io::get(strand, value, |strand, caps| {
        if caps.contains(IoCaps::READ) {
            Ok(())
        } else {
            Err(Error::value(strand, unreadable))
        }
    })
    .map_err(|err| {
        if err.kind() == ErrorKind::Unsupported {
            Error::type_error(strand, expected)
        } else {
            err
        }
    })?;
    let mut reader = handle
        .into_read()
        .map_err(|_| Error::value(strand, unreadable))?;
    let mut bytes = Vec::new();
    reader.read_to_end(&mut bytes).await.into_do_io(strand)?;
    Ok(bytes)
}

/// Takes the unread rest of `io` without copying, if it is a stream over static bytes
fn static_bytes<'v, 's>(
    strand: &mut Strand<'v, 's>,
    io: &Value<'v>,
) -> Result<'v, 's, Option<&'static [u8]>> {
    match io.query::<StaticBytes, _>(strand, |strand, io| io.take(strand)) {
        Err(err) if err.kind() == ErrorKind::Unsupported => Ok(None),
        result => result,
    }
}

// What crosses to and from the blocking pool
const _: () = {
    const fn send<T: Send + 'static>() {}
    send::<Config<'static>>();
    send::<TypelibBytes>();
    send::<compile::Unit<'static>>();
    send::<compile::typeck::Checked>();
    send::<Diag>();
    send::<SpillWriter<Box<dyn io::Write>>>();
    send::<Ranges>();
    send::<compile::Error>();
};

pub(crate) struct DiagnosticAnnex<'v> {
    global: State<'v, Global<'v>>,
    diag: Diag,
    #[cfg(feature = "diagnostic-rendering")]
    paths: Vec<String>,
    /// Where the diagnostic's locations lie in their sources, found while the
    /// units were at hand
    #[cfg_attr(not(feature = "diagnostic-rendering"), allow(dead_code))]
    ranges: Ranges,
}

#[cfg(feature = "diagnostic-rendering")]
type Ranges = crate::compile::render::Ranges;
#[cfg(not(feature = "diagnostic-rendering"))]
type Ranges = ();

/// Where each location of `diag` lies in the source of its unit, as `unit` gives
/// it by the location's unit, for rendering
#[cfg_attr(not(feature = "diagnostic-rendering"), allow(unused_variables))]
fn ranges<'u>(
    diag: &Diag,
    unit: impl Fn(Option<compile::UnitId>) -> Option<&'u compile::Unit<'u>>,
) -> Ranges {
    #[cfg(feature = "diagnostic-rendering")]
    return crate::compile::render::ranges(diag, unit);
}

#[derive(Clone)]
pub(crate) struct SpanAnnex<'v> {
    global: State<'v, Global<'v>>,
    span: compile::Span,
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct SourceSpanData {
    unit: Option<compile::UnitId>,
    span: compile::Span,
}

pub(crate) struct SourceSpanAnnex<'v> {
    global: State<'v, Global<'v>>,
    location: SourceSpanData,
}

#[derive(Clone)]
pub(crate) struct PosAnnex {
    pos: compile::Pos,
}

pub(crate) struct AnnotationAnnex<'v> {
    global: State<'v, Global<'v>>,
    kind: compile::AnnotationKind,
    span: SourceSpanData,
    message: String,
}

pub(crate) struct NoteAnnex<'v> {
    global: State<'v, Global<'v>>,
    kind: compile::NoteKind,
    message: String,
}

pub(crate) struct PatchAnnex<'v> {
    global: State<'v, Global<'v>>,
    span: SourceSpanData,
    message: String,
    sub: String,
}

/// The array view of a unit's diagnostics
struct UnitDiagnostics;

/// The array view of a check's diagnostics
struct CheckedDiagnostics;

/// The array views of a diagnostic's annotations, notes and patches
struct DiagAnnotations;
struct DiagNotes;
struct DiagPatches;

/// The array view of a list of a unit's nodes, each created when read
struct NodeList(Vec<compile::NodeId>);

/// Units and typelibs to check together, and the modules they need
pub(crate) struct CheckObject {
    /// Whether the check keeps what it writes its modules' typelibs from
    typelibs: bool,
    /// The modules of the inputs added
    modules: HashSet<String>,
    /// The modules the inputs added need, which may include some of `modules`
    depends: BTreeSet<String>,
}

/// The result of checking units together
pub(crate) struct CheckedObject;
pub(crate) struct CheckedAnnex {
    /// The paths of the accepted inputs, by unit ID
    paths: Vec<String>,
    /// The checker's diagnostics, with their locations' ranges in the sources
    diags: Vec<(Ranges, Diag)>,
    /// The check, if it was asked for typelibs, with the ID of each input it
    /// accepted, in the order of `CHECKED_INPUTS`
    check: Option<(compile::typeck::Checked, Vec<compile::UnitId>)>,
}
pub(crate) struct NodeIter {
    cursor: Option<compile::NodeId>,
}
// Tokens are popped off the end, so `tokens` is stored in reverse emission order.
pub(crate) struct TokenIter<'v> {
    tokens: Vec<TokenAnnex<'v>>,
}
pub(crate) struct TokenObject;
pub(crate) struct TokenAnnex<'v> {
    global: State<'v, Global<'v>>,
    kind: compile::Token,
    span: compile::Span,
    node: Option<compile::NodeId>,
    context: compile::Context,
}
pub(crate) struct NodeIdObject;

#[derive(Copy, Clone, Eq, PartialEq, Hash)]
pub(crate) struct NodeIdAnnex {
    unit: u64,
    id: compile::NodeId,
}
pub(crate) struct NodeObject {
    /// The identity of the owning unit, as [`NodeIdAnnex::unit`]
    unit: u64,
    id: compile::NodeId,
}
pub(crate) struct Diagnostic;
pub(crate) struct Span;
pub(crate) struct SourceSpan;
pub(crate) struct Pos;
pub(crate) struct Annotation;
pub(crate) struct Note;
pub(crate) struct Patch;

const OWNER: usize = 0;
const UNIT_SOURCE: usize = 0;

const DIAG_SOURCE: usize = 0;

/// The inputs added to a check
const CHECK_INPUTS: usize = 0;

/// The sources of the inputs the checker accepted, by unit ID; never modified
const CHECKED_SOURCES: usize = 0;
/// The inputs the checker accepted, by unit ID
const CHECKED_INPUTS: usize = 1;

/// The types `strand`'s pipe placeholders stand for: the shell's pipelines
/// connect stages with `proc`'s pipes
const PIPES: [(&str, &str); 2] = [("proc", "PipeSender"), ("proc", "PipeReceiver")];

/// The types `strand`'s script channel placeholders stand for: the shell runs
/// scripts with any input and output its protocols describe
const SCRIPTS: [(&str, &str); 2] = [("shell", "Input"), ("shell", "Output")];

fn severity<'v>(global: State<'v, Global<'v>>, severity: compile::Severity) -> Sym<'v, 'v> {
    match severity {
        compile::Severity::Error => global.syms.error,
        compile::Severity::Warning => global.syms.warning,
        _ => global.syms.lint,
    }
}

/// The severity a symbol names: `:LINT:`, `:WARNING:` or `:ERROR:`
fn parse_severity<'v>(
    global: State<'v, Global<'v>>,
    sym: Option<Sym<'v, 'v>>,
) -> Option<compile::Severity> {
    let syms = &global.syms;
    match sym? {
        sym if sym == syms.error => Some(compile::Severity::Error),
        sym if sym == syms.warning => Some(compile::Severity::Warning),
        sym if sym == syms.lint => Some(compile::Severity::Lint),
        _ => None,
    }
}

fn token_kind_sym<'v>(global: State<'v, Global<'v>>, token: compile::Token) -> Sym<'v, 'v> {
    match token {
        compile::Token::Annotation => global.syms.token_annotation,
        compile::Token::Binder => global.syms.token_binder,
        compile::Token::Comment => global.syms.token_comment,
        compile::Token::Constant => global.syms.token_constant,
        compile::Token::Delim => global.syms.token_delim,
        compile::Token::Escape => global.syms.token_escape,
        compile::Token::Field => global.syms.token_field,
        compile::Token::Method => global.syms.token_method,
        compile::Token::Key => global.syms.token_key,
        compile::Token::ModuleName => global.syms.token_module_name,
        compile::Token::ModuleItem => global.syms.token_module_item,
        compile::Token::Keyword => global.syms.token_keyword,
        compile::Token::Literal => global.syms.token_literal,
        compile::Token::Number => global.syms.token_number,
        compile::Token::Operator => global.syms.token_operator,
        compile::Token::StringDelim => global.syms.token_string_delim,
        compile::Token::Type => global.syms.token_type,
        compile::Token::TypeKey => global.syms.token_type_key,
        compile::Token::Variable => global.syms.token_variable,
        compile::Token::Sigil => global.syms.token_sigil,
    }
}

fn create_pos<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    pos: compile::Pos,
    out: Slot<'v, '_>,
) {
    global
        .types
        .pos
        .create_with_annex(strand, Pos, PosAnnex { pos }, out);
}

fn create_span<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    span: compile::Span,
    out: Slot<'v, '_>,
) {
    global
        .types
        .span
        .create_with_annex(strand, Span, SpanAnnex { global, span }, out);
}

fn source_span_data(location: compile::SourceSpan) -> SourceSpanData {
    SourceSpanData {
        unit: location.unit(),
        span: location.span(),
    }
}

fn create_source_span<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    location: SourceSpanData,
    out: Slot<'v, '_>,
) {
    global.types.source_span.create_with_annex(
        strand,
        SourceSpan,
        SourceSpanAnnex { global, location },
        out,
    );
}

fn create_annotation<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    annotation: compile::Annotation,
    out: Slot<'v, '_>,
) {
    global.types.annotation.create_with_annex(
        strand,
        Annotation,
        AnnotationAnnex {
            global,
            kind: annotation.kind(),
            span: source_span_data(annotation.span()),
            message: annotation.message().to_string(),
        },
        out,
    );
}

fn create_note<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    note: compile::Note,
    out: Slot<'v, '_>,
) {
    global.types.note.create_with_annex(
        strand,
        Note,
        NoteAnnex {
            global,
            kind: note.kind(),
            message: note.message().to_string(),
        },
        out,
    );
}

fn create_patch<'v>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, '_>,
    patch: compile::Patch,
    out: Slot<'v, '_>,
) {
    global.types.patch.create_with_annex(
        strand,
        Patch,
        PatchAnnex {
            global,
            span: source_span_data(patch.span()),
            message: patch.message().to_owned(),
            sub: patch.sub().to_owned(),
        },
        out,
    );
}

/// The sources a diagnostic's locations refer to, for rendering
#[derive(Clone, Copy)]
// The paths are only read for rendering
#[cfg_attr(not(feature = "diagnostic-rendering"), allow(dead_code))]
enum DiagSources<'a, 'v> {
    /// One unit's path and source
    Unit(&'a str, &'a Value<'v>),
    /// The paths of checked units by unit ID, and an array of their sources
    /// that is never modified
    Checked(&'a [String], &'a Value<'v>),
}

fn create_diagnostic<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    sources: DiagSources<'_, 'v>,
    (ranges, diag): (Ranges, Diag),
    out: &mut Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    global.types.diagnostic.create_with_annex(
        strand,
        Diagnostic,
        DiagnosticAnnex {
            global,
            diag,
            ranges,
            #[cfg(feature = "diagnostic-rendering")]
            paths: match sources {
                DiagSources::Unit(path, _) => vec![path.to_owned()],
                DiagSources::Checked(paths, _) => paths.to_vec(),
            },
        },
        &mut *out,
    );

    with_instance!(
        strand,
        global.types.diagnostic.cast(&*out).unwrap(),
        |inst| {
            {
                let mut borrow = inst.borrow_mut_unwrap();
                match sources {
                    DiagSources::Unit(..) => {
                        strand.new_array(Mut::slot_mut::<DIAG_SOURCE>(&mut borrow))
                    }
                    DiagSources::Checked(_, array) => {
                        strand.store(Mut::slot_mut::<DIAG_SOURCE>(&mut borrow), array)
                    }
                }
            }

            if let DiagSources::Unit(_, source) = sources {
                let borrow = inst.borrow(strand)?;
                let source_array = Ref::slot::<DIAG_SOURCE>(&borrow).as_array(strand).unwrap();
                source_array.push(strand, source)?;
            }
            Ok(())
        }
    )
}

fn with_unit<'v, 's, R>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    f: impl for<'a> FnOnce(&mut Strand<'v, 's>, Instance<'v, 'a, UnitObject>) -> Result<'v, 's, R>,
) -> Result<'v, 's, R> {
    let mut f = Some(f);
    let mut out = None;
    with_unit_inner(strand, value, &mut |strand, unit| {
        out = Some(f.take().unwrap()(strand, unit)?);
        Ok(())
    })?;
    Ok(out.unwrap())
}

fn with_unit_inner<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
    f: &mut dyn for<'a> FnMut(
        &mut Strand<'v, 's>,
        Instance<'v, 'a, UnitObject>,
    ) -> Result<'v, 's, ()>,
) -> Result<'v, 's, ()> {
    let cast = strand
        .state::<Tag>()
        .types
        .unit
        .cast(value)
        .ok_or_else(|| Error::state_error(strand, "invalid unit reference"))?;
    with_instance!(strand, cast, |unit| f(strand, unit))
}

/// What a check takes from one of its inputs
enum Taken {
    Unit(Box<compile::Unit<'static>>),
    Typelib(TypelibBytes),
}

/// Take the compiler unit out of an input to a check, or share a typelib's
/// bytes. Sets `source` to a unit's source, or nil for a typelib.
fn take_input<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    input: &Value<'v>,
    source: &mut Slot<'v, '_>,
) -> Result<'v, 's, Taken> {
    match global.types.typelib.cast(input) {
        Some(typelib) => with_instance!(strand, typelib, |typelib| {
            let bytes = typelib.borrow(strand)?.bytes.clone();
            strand.store(&mut *source, Nil);
            Ok(Taken::Typelib(bytes))
        }),
        None => with_unit(strand, input, |strand, unit| {
            let mut borrow = unit.borrow_mut(strand)?;
            let inner = borrow.take(strand, UnitState::Checking)?;
            strand.store(&mut *source, Mut::slot::<UNIT_SOURCE>(&borrow));
            Ok(Taken::Unit(inner))
        }),
    }
}

/// Put a unit [`take_input`] took back into its input.
fn put_input<'v, 's>(
    strand: &mut Strand<'v, 's>,
    input: &Value<'v>,
    taken: Taken,
) -> Result<'v, 's, ()> {
    match taken {
        Taken::Unit(inner) => with_unit(strand, input, |strand, unit| {
            unit.borrow_mut(strand)?.unit = UnitState::Ready(inner);
            Ok(())
        }),
        Taken::Typelib(_) => Ok(()),
    }
}

/// The module an input to a check is, or `None` for a script.
fn input_module<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    input: &Value<'v>,
) -> Result<'v, 's, Option<String>> {
    match global.types.typelib.cast(input) {
        Some(typelib) => with_instance!(strand, typelib, |typelib| {
            Ok(Some(typelib.borrow(strand)?.module.to_string()))
        }),
        None => with_unit(strand, input, |strand, unit| {
            Ok(unit.borrow(strand)?.module.as_deref().map(str::to_owned))
        }),
    }
}

/// A check with the shell's pipe and script placeholders nominated
fn new_check<'u>() -> compile::typeck::Check<'u> {
    let mut check = compile::typeck::Check::new();
    check
        .pipes(PIPES[0], PIPES[1])
        .scripts(SCRIPTS[0], SCRIPTS[1]);
    check
}

/// The modules a check of a unit or typelib needs, or `None` for a unit that
/// failed to compile.
fn depends(taken: &Taken) -> std::result::Result<Option<Vec<String>>, compile::Error> {
    let mut check = new_check();
    let typelib;
    let added = match taken {
        Taken::Unit(unit) => check.unit(unit),
        Taken::Typelib(bytes) => {
            typelib = compile::typeck::Typelib::read(bytes)?;
            check.typelib(&typelib)
        }
    };
    match added {
        Ok(id) => Ok(Some(
            check.depends(id).into_iter().map(str::to_owned).collect(),
        )),
        Err(error) if matches!(error.kind(), compile::ErrorKind::Fail) => Ok(None),
        Err(error) => Err(error),
    }
}

/// What a check finds, by the position in its inputs of each input it accepted
struct Found {
    /// The positions of the accepted inputs in what was taken, by unit ID
    accepted: Vec<usize>,
    paths: Vec<String>,
    diags: Vec<(Ranges, Diag)>,
    check: Option<(compile::typeck::Checked, Vec<compile::UnitId>)>,
}

/// Check what was taken from a check's inputs together. This is the work done
/// on the blocking pool.
fn run_check(taken: &[Taken], typelibs: bool) -> std::result::Result<Found, compile::Error> {
    let read: Vec<Option<compile::typeck::Typelib<'_>>> = taken
        .iter()
        .map(|input| match input {
            Taken::Unit(_) => Ok(None),
            Taken::Typelib(bytes) => compile::typeck::Typelib::read(bytes).map(Some),
        })
        .collect::<std::result::Result<_, _>>()?;
    let mut builder = new_check();
    builder.typelibs(typelibs);
    // The units the checker accepted, by unit ID, and the position in `taken` of
    // each
    let mut ids = Vec::new();
    let mut accepted = Vec::new();
    for (position, (input, typelib)) in taken.iter().zip(&read).enumerate() {
        let added = match (input, typelib) {
            (Taken::Unit(unit), _) => builder.unit(unit),
            (Taken::Typelib(_), Some(typelib)) => builder.typelib(typelib),
            (Taken::Typelib(_), None) => unreachable!("every typelib is read"),
        };
        match added {
            Ok(id) => {
                ids.push(id);
                accepted.push(position);
            }
            // Its own diagnostics report it
            Err(error) if matches!(error.kind(), compile::ErrorKind::Fail) => {}
            Err(error) => return Err(error),
        }
    }
    let check = builder.run();
    let paths: Vec<String> = ids
        .iter()
        .map(|&id| check.path(id).to_string_lossy().into_owned())
        .collect();
    let unit = |id: Option<compile::UnitId>| {
        let index = ids.iter().position(|&checked| Some(checked) == id)?;
        match &taken[accepted[index]] {
            Taken::Unit(unit) => Some(&**unit),
            Taken::Typelib(_) => None,
        }
    };
    let diags: Vec<(Ranges, Diag)> = check
        .diagnostics()
        .map(|diag| (ranges(diag, unit), diag.clone()))
        .collect();
    Ok(Found {
        accepted,
        paths,
        diags,
        check: typelibs.then_some((check, ids)),
    })
}

/// Check an array of units and typelibs together on the blocking pool. Each
/// input's compiler unit is taken out of its object while the check runs, and
/// put back afterwards; interrupts are masked meanwhile, so that it always is.
async fn check_units<'v, 's>(
    global: State<'v, Global<'v>>,
    strand: &mut Strand<'v, 's>,
    units: &Value<'v>,
    typelibs: bool,
    out: &mut Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let units = units
        .as_array(strand)
        .expect("units are collected into an array");
    with_slots!(strand, |mut item,
                         mut source,
                         mut taken_sources,
                         mut sources,
                         mut inputs| {
        strand.new_array(&mut taken_sources);
        strand.new_array(&mut sources);
        strand.new_array(&mut inputs);
        let taken_array = taken_sources.as_array(strand).unwrap();
        let sources_array = sources.as_array(strand).unwrap();
        let inputs_array = inputs.as_array(strand).unwrap();

        let (indices, found) = with_interrupt_mask!(strand, InterruptMask::all(), {
            // What is taken from each input, and its position in `units`. Its
            // source is at the same position in `taken_sources`, or nil for a
            // typelib.
            let mut taken = Vec::new();
            let mut indices = Vec::new();
            let mut outcome = Ok(());
            for index in 0..units.len(strand)? {
                units.get(strand, index, &mut item)?;
                match take_input(global, strand, &item, &mut source) {
                    Ok(input) => {
                        taken_array.push(strand, &*source)?;
                        taken.push(input);
                        indices.push(index);
                    }
                    Err(error) => {
                        outcome = Err(error);
                        break;
                    }
                }
            }

            let mut found = None;
            if outcome.is_ok() {
                let ran;
                (taken, ran) = offload(move || {
                    let found = run_check(&taken, typelibs);
                    (taken, found)
                })
                .await;
                found = Some(ran);
            }
            for (&index, input) in indices.iter().zip(taken) {
                units.get(strand, index, &mut item)?;
                put_input(strand, &item, input)?;
            }
            outcome?;
            (
                indices,
                found.expect("the check runs once every input is taken"),
            )
        });
        let found = found.map_err(|error| Error::value(strand, error.to_string()))?;

        for &position in &found.accepted {
            taken_array.get(strand, position, &mut item)?;
            sources_array.push(strand, &*item)?;
            units.get(strand, indices[position], &mut item)?;
            inputs_array.push(strand, &*item)?;
        }
        global.types.checked.create_with_annex(
            strand,
            CheckedObject,
            CheckedAnnex {
                paths: found.paths,
                diags: found.diags,
                check: found.check,
            },
            &mut *out,
        );
        with_instance!(strand, global.types.checked.cast(&*out).unwrap(), |check| {
            let mut borrow = check.borrow_mut_unwrap();
            strand.store(Mut::slot_mut::<CHECKED_SOURCES>(&mut borrow), &*sources);
            strand.store(Mut::slot_mut::<CHECKED_INPUTS>(&mut borrow), &*inputs);
        });
        Ok(())
    })
}

fn prelude_item_name<'a, 'v, 's>(
    strand: &mut Strand<'v, 's>,
    name: &'a str,
) -> Result<'v, 's, (&'a str, bool)> {
    match name.strip_prefix('@') {
        Some("") => Err(Error::value(
            strand,
            "checker-only prelude item name cannot be empty",
        )),
        Some(name) => Ok((name, true)),
        None => Ok((name, false)),
    }
}

fn apply_prelude_module_items<'v, 's>(
    strand: &mut Strand<'v, 's>,
    config: &mut Config,
    module_name: &str,
    arr: &Array<'v, '_>,
) -> std::result::Result<(), Error<'v, 's>> {
    let vm = strand.vm();
    let len = arr.len(strand)?;

    for i in 0..len {
        let item_name: String = with_slots!(strand, |mut elem| {
            arr.get(strand, i, &mut elem)?;
            match elem.view(vm) {
                View::Str(s) => s.into(),
                View::Sym(sym) => sym.as_str(vm).to_owned(),
                _ => return Err(Error::type_error(strand, "prelude item must be Str or Sym")),
            }
        });
        let (item_name, type_only) = prelude_item_name(strand, &item_name)?;
        let builder = config.prelude().import_items(module_name);
        let builder = if type_only {
            builder.type_item(item_name)
        } else {
            builder.item(item_name)
        };
        builder.commit();
    }
    Ok(())
}

fn apply_prelude_dict_items<'v, 's>(
    strand: &mut Strand<'v, 's>,
    config: &mut Config,
    module_name: &str,
    dict: &Dict<'v, '_>,
) -> std::result::Result<(), Error<'v, 's>> {
    let vm = strand.vm();
    let mut pairs = dict.pairs();
    let mut items_builder = Some(config.prelude().import_items(module_name));

    with_slots!(strand, |mut k, mut v| {
        loop {
            let has_next = pairs.next(strand, &mut k, &mut v)?;
            if !has_next {
                break;
            }

            let item_name = match k.view(vm) {
                View::Str(s) => s.into(),
                View::Sym(sym) => sym.as_str(vm).to_owned(),
                _ => {
                    return Err(Error::type_error(
                        strand,
                        "prelude item key must be Str or Sym",
                    ));
                }
            };
            let bind_name = match v.view(vm) {
                View::Str(s) => s.into(),
                View::Sym(sym) => sym.as_str(vm).to_owned(),
                _ => {
                    return Err(Error::type_error(
                        strand,
                        "prelude item binding must be Str or Sym",
                    ));
                }
            };
            let (item_name, type_only) = prelude_item_name(strand, &item_name)?;
            let builder = items_builder.take().unwrap();
            items_builder = Some(if type_only {
                builder.type_item_with_name(item_name, &bind_name)
            } else {
                builder.item_with_name(item_name, &bind_name)
            });
        }
    });

    if let Some(builder) = items_builder {
        let _prelude = builder.commit();
    }
    Ok(())
}

/// Applies one entry of a `compile.Prelude` dict or record: a module and how
/// to import it (`true` imports it as is), or, from a record, a positional
/// module name
fn apply_prelude_entry<'v, 's>(
    strand: &mut Strand<'v, 's>,
    config: &mut Config,
    positional: bool,
    k: &Value<'v>,
    v: &Value<'v>,
) -> Result<'v, 's, ()> {
    if positional && k.as_int(strand).is_some() {
        let name = match v.view(strand) {
            View::Str(name) => name.to_string(),
            View::Sym(name) => name.as_str(strand).to_owned(),
            _ => {
                return Err(Error::type_error(
                    strand,
                    "positional prelude entry must be Str or Sym",
                ));
            }
        };
        config.prelude().import_module(name);
        return Ok(());
    }

    let module = match k.view(strand) {
        View::Str(s) => s.into(),
        View::Sym(sym) => sym.as_str(strand).to_owned(),
        _ => {
            return Err(Error::type_error(
                strand,
                "prelude module key must be Str or Sym",
            ));
        }
    };

    match v.view(strand.vm()) {
        View::Bool(true) => {
            config.prelude().import_module(module);
        }
        View::Str(bind) => {
            strand.access(|access| {
                config
                    .prelude()
                    .import_module_with_name(&module, bind.as_str(access));
            });
        }
        View::Sym(bind) => {
            config
                .prelude()
                .import_module_with_name(&module, bind.as_str(strand));
        }
        View::Array(arr) => {
            apply_prelude_module_items(strand, config, &module, &arr)?;
        }
        View::Dict(dict) => {
            apply_prelude_dict_items(strand, config, &module, &dict)?;
        }
        _ => {
            return Err(Error::type_error(
                strand,
                "prelude module value must be true, str, sym, array, or Dict",
            ));
        }
    }
    Ok(())
}

/// Applies a Do `compile.Prelude` value without initializing extension state.
pub fn apply_prelude_value<'v, 's>(
    strand: &mut Strand<'v, 's>,
    config: &mut Config,
    value: &Value<'v>,
) -> Result<'v, 's, ()> {
    with_slots!(strand, |mut elem, mut k, mut v| {
        match value.view(strand.vm()) {
            View::Str(module) => {
                strand.access(|access| config.prelude().import_module(module.as_str(access)));
            }
            View::Sym(sym) => {
                config.prelude().import_module(sym.as_str(strand));
            }
            View::Array(arr) => {
                let len = arr.len(strand)?;
                for i in 0..len {
                    arr.get(strand, i, &mut elem)?;
                    let name = match elem.view(strand) {
                        View::Str(s) => s.into(),
                        View::Sym(sym) => sym.as_str(strand).to_owned(),
                        _ => {
                            return Err(Error::type_error(
                                strand,
                                "prelude array item must be Str or Sym",
                            ));
                        }
                    };
                    config.prelude().import_module(name);
                }
            }
            View::Dict(dict) => {
                let mut pairs = dict.pairs();
                while pairs.next(strand, &mut k, &mut v)? {
                    apply_prelude_entry(strand, config, false, &k, &v)?;
                }
            }
            View::Record(record) => {
                let mut pairs = record.pairs();
                while pairs.next(strand, &mut k, &mut v)? {
                    apply_prelude_entry(strand, config, true, &k, &v)?;
                }
            }
            _ => {
                return Err(Error::type_error(
                    strand,
                    "prelude must be a module name, array, or Dict",
                ));
            }
        }

        Ok(())
    })
}

impl<'v> Object<'v> for UnitObject {
    const NAME: &'v str = "Unit";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("diagnostics", |this, strand, out| {
                this.borrow(strand)?.unit(strand)?;
                strand.array_view(this, UnitDiagnostics, out);
                Ok(())
            })
            .get("imports", |this, strand, out| {
                let imports: Option<Vec<String>> = {
                    let borrow = this.borrow(strand)?;
                    let unit = borrow.unit(strand)?;
                    (unit.imports()).map(|modules| modules.into_iter().map(str::to_owned).collect())
                };
                let Some(imports) = imports else {
                    return Err(Error::value(
                        strand,
                        "unit was compiled without `typecheck: true` or `document: true`, or failed",
                    ));
                };
                let imports: Vec<&str> = imports.iter().map(String::as_str).collect();
                strand.tuple(imports, out);
                Ok(())
            })
            .method("nodes", async move |this, strand, args, mut out| {
                unpack!(strand, args =>);
                this.borrow(strand)?.unit(strand)?;
                let ty = strand.state::<Tag>().types.node_iter;
                ty.create(strand, NodeIter { cursor: None }, &mut out);
                with_instance!(strand, ty.cast(&out).unwrap(), |iter| {
                    strand.store(Mut::slot_mut::<OWNER>(&mut iter.borrow_mut_unwrap()), this);
                });
                Ok(())
            })
            .get("root", |this, strand, mut out| {
                let root = this.borrow(strand)?.unit(strand)?.root();
                match root {
                    Some(id) => create_node(strand, this, id, &mut out)?,
                    None => strand.store(out, Nil),
                }
                Ok(())
            })
            .method("node", async move |this, strand, args, mut out| {
                unpack!(strand, args => id);
                let Some(id_obj) = strand.state::<Tag>().types.node_id.cast(&id) else {
                    return Err(Error::type_error(strand, "expected `compile.NodeId`"));
                };
                let id_data = with_instance!(strand, id_obj, |id| *id.annex());
                let borrow = this.borrow(strand)?;
                let unit = borrow.unit(strand)?;
                if id_data.unit != borrow.identity || unit.node(id_data.id).is_none() {
                    strand.store(out, Nil);
                    return Ok(());
                }
                create_node(strand, this, id_data.id, &mut out)
            })
            .method("tokens", async move |this, strand, args, mut out| {
                unpack!(strand, args =>);
                let global = strand.state::<Tag>();
                let mut tokens = {
                    let borrow = this.borrow(strand)?;
                    let unit = borrow.unit(strand)?;
                    let mut tokens = Vec::new();
                    unit.tokens(&mut |kind, span, node, context| {
                        tokens.push(TokenAnnex {
                            global,
                            kind,
                            span,
                            node,
                            context,
                        });
                    });
                    tokens
                };
                // Popped off the end by TokenIter::next, so store in reverse.
                tokens.reverse();
                let ty = global.types.token_iter;
                ty.create(strand, TokenIter { tokens }, &mut out);
                with_instance!(strand, ty.cast(&out).unwrap(), |iter| {
                    strand.store(Mut::slot_mut::<OWNER>(&mut iter.borrow_mut_unwrap()), this);
                });
                Ok(())
            })
            .method("emit", async move |this, strand, args, out| {
                unpack!(strand, args => ?output);
                // Get the handle first, so a bad output leaves the unit usable.
                let output = output
                    .map(|output| writer(strand, &output, "emit"))
                    .transpose()?;
                let unit = this.borrow_mut(strand)?.take(strand, UnitState::Emitted)?;
                let Some(output) = output else {
                    let bytecode = offload(move || {
                        let mut bytecode = Vec::new();
                        unit.emit(&mut bytecode).map(|()| bytecode)
                    })
                    .await
                    .map_err(|err| Error::compile(strand, err))?;
                    strand.store(out, bytecode.as_slice());
                    return Ok(());
                };
                let mut output = SpillWriter::new(output);
                let (result, mut output) = offload(move || (unit.emit(&mut output), output)).await;
                if let Some(error) = output.take_error() {
                    return Err(error.into_do_io(strand));
                }
                result.map_err(|err| Error::compile(strand, err))?;
                output.finish().await.into_do_io(strand)?;
                strand.store(out, Nil);
                Ok(())
            })
            .method("text", async move |this, strand, args, out| {
                unpack!(strand, args => span);
                let range = span_range(this, strand, &span)?;
                let borrow = this.borrow(strand)?;
                let text = {
                    let UnitState::Ready(unit) = &borrow.unit else {
                        unreachable!("span_range checked the unit");
                    };
                    unit.source()[range].to_owned()
                };
                strand.store(out, text.as_str());
                Ok(())
            })
            .method("byte_range", async move |this, strand, args, out| {
                unpack!(strand, args => span);
                let range = span_range(this, strand, &span)?;
                strand.range(range.start, range.end, out);
                Ok(())
            })
            .method("end", async move |this, strand, args, out| {
                unpack!(strand, args => span);
                let span = span_arg(strand, &span)?;
                let end = this.borrow(strand)?.unit(strand)?.end(span);
                create_pos(strand.state::<Tag>(), strand, end, out);
                Ok(())
            })
    }
}

/// A `compile.Span` argument
fn span_arg<'v, 's>(
    strand: &mut Strand<'v, 's>,
    value: &Value<'v>,
) -> Result<'v, 's, compile::Span> {
    let Some(span) = strand.state::<Tag>().types.span.cast(value) else {
        return Err(Error::type_error(strand, "expected `compile.Span`"));
    };
    Ok(with_instance!(strand, span, |span| span.annex().span))
}

/// Where a `compile.Span` argument lies in the source of a unit, in bytes
fn span_range<'v, 's>(
    this: Instance<'v, '_, UnitObject>,
    strand: &mut Strand<'v, 's>,
    span: &Value<'v>,
) -> Result<'v, 's, Range<usize>> {
    let span = span_arg(strand, span)?;
    Ok(this.borrow(strand)?.unit(strand)?.byte_range(span))
}

impl<'v> Object<'v> for CheckObject {
    const NAME: &'v str = "Check";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let typelibs = strand.state::<Tag>().syms.typelibs;
        unpack!(strand, args => ?:typelibs);
        let typelibs = typelibs
            .map(|value| value.to_bool(strand))
            .transpose()?
            .unwrap_or(false);
        this.create(
            strand,
            CheckObject {
                typelibs,
                modules: HashSet::new(),
                depends: BTreeSet::new(),
            },
            &mut out,
        );
        with_instance!(strand, this.cast(&out).unwrap(), |check| {
            strand.new_array(Mut::slot_mut::<CHECK_INPUTS>(
                &mut check.borrow_mut_unwrap(),
            ))
        });
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .method_with_slots(
                "add",
                async move |this, strand, args, _out, [mut source, mut inputs]| {
                    unpack!(strand, args => input);
                    let global = strand.state::<Tag>();
                    let module = input_module(global, strand, &input)?;
                    if let Some(module) = &module
                        && this.borrow(strand)?.modules.contains(module)
                    {
                        return Err(Error::value(strand, format!("duplicate module `{module}`")));
                    }
                    let taken = take_input(global, strand, &input, &mut source)?;
                    let depends = depends(&taken);
                    put_input(strand, &input, taken)?;
                    let depends =
                        depends.map_err(|error| Error::value(strand, error.to_string()))?;
                    {
                        let mut borrow = this.borrow_mut(strand)?;
                        borrow.modules.extend(module);
                        borrow.depends.extend(depends.into_iter().flatten());
                        strand.store(&mut inputs, Mut::slot::<CHECK_INPUTS>(&borrow));
                    }
                    inputs.as_array(strand).unwrap().push(strand, &input)?;
                    Ok(())
                },
            )
            .method("missing", async move |this, strand, args, out| {
                unpack!(strand, args =>);
                let missing: Vec<String> = {
                    let borrow = this.borrow(strand)?;
                    (borrow.depends.iter())
                        .filter(|module| !borrow.modules.contains(*module))
                        .cloned()
                        .collect()
                };
                let missing: Vec<&str> = missing.iter().map(String::as_str).collect();
                strand.tuple(missing, out);
                Ok(())
            })
            .method_with_slots(
                "run",
                async move |this, strand, args, mut out, [mut inputs]| {
                    unpack!(strand, args =>);
                    let typelibs = {
                        let borrow = this.borrow(strand)?;
                        strand.store(&mut inputs, Ref::slot::<CHECK_INPUTS>(&borrow));
                        borrow.typelibs
                    };
                    check_units(strand.state::<Tag>(), strand, &inputs, typelibs, &mut out).await
                },
            )
    }
}

impl<'v> Object<'v> for CheckedObject {
    const NAME: &'v str = "Checked";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 2;
    type Annex = CheckedAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("diagnostics", |this, strand, out| {
                strand.array_view(this, CheckedDiagnostics, out);
                Ok(())
            })
            .method_with_slots(
                "typelib",
                async move |this, strand, args, out, [mut item, mut inputs]| {
                    unpack!(strand, args => unit, ?output);
                    // Get the handle first, so a bad output fails before the lookup.
                    let output = output
                        .map(|output| writer(strand, &output, "typelib"))
                        .transpose()?;
                    let Some((check, ids)) = &this.annex().check else {
                        return Err(Error::value(strand, "the check was not asked for typelibs"));
                    };
                    let identity = |strand: &mut Strand<'v, '_>, value: &Value<'v>| match value
                        .view(strand.vm())
                    {
                        View::Object(object) => Some(object.id().addr()),
                        _ => None,
                    };
                    let wanted = identity(strand, &unit);
                    {
                        let borrow = this.borrow(strand)?;
                        strand.store(&mut inputs, Ref::slot::<CHECKED_INPUTS>(&borrow));
                    }
                    let inputs = inputs.as_array(strand).unwrap();
                    let mut found = None;
                    for (index, &id) in ids.iter().enumerate() {
                        inputs.get(strand, index, &mut item)?;
                        if wanted.is_some() && identity(strand, &item) == wanted {
                            found = Some(id);
                            break;
                        }
                    }
                    let Some(id) = found else {
                        return Err(Error::value(strand, "the unit was not checked"));
                    };
                    let Some(output) = output else {
                        let mut bytes = Vec::new();
                        check
                            .typelib(id, &mut bytes)
                            .map_err(|err| Error::compile(strand, err))?;
                        strand.store(out, bytes.as_slice());
                        return Ok(());
                    };
                    // The typelib is already in memory, so it is written inline.
                    let mut output = SpillWriter::new(output);
                    let result = check.typelib(id, &mut output);
                    if let Some(error) = output.take_error() {
                        return Err(error.into_do_io(strand));
                    }
                    result.map_err(|err| Error::compile(strand, err))?;
                    output.finish().await.into_do_io(strand)?;
                    strand.store(out, Nil);
                    Ok(())
                },
            )
    }
}

impl<'v> Object<'v> for TypelibObject {
    const NAME: &'v str = "Typelib";
    const MODULE: &'v str = "compile";
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();

    async fn new<'a, 's>(
        this: Type<'v, Self>,
        strand: &'a mut Strand<'v, 's>,
        args: Args<'v, 'a>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        unpack!(strand, args => bytes);
        // The rest of an `Io` over static bytes is borrowed rather than read.
        let bytes = if let View::Bin(bin) = bytes.view(strand) {
            TypelibBytes::Shared(Arc::from(&*bin.pin()))
        } else if let Some(bytes) = static_bytes(strand, &bytes)? {
            TypelibBytes::Static(bytes)
        } else {
            let expected = "bytes: expected `Bin` or a readable `Io`";
            let read = read_all(strand, &bytes, expected, "bytes must be readable").await?;
            TypelibBytes::Shared(read.into())
        };
        let (module, path) = match compile::typeck::Typelib::read(&bytes) {
            Ok(typelib) => (
                typelib.module().into(),
                typelib.path().to_string_lossy().into(),
            ),
            Err(error) => return Err(Error::data(strand, error.to_string())),
        };
        this.create(
            strand,
            TypelibObject {
                bytes,
                module,
                path,
            },
            &mut out,
        );
        Ok(())
    }

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("module", |this, strand, out| {
                let module = this.borrow(strand)?.module.clone();
                strand.store(out, &*module);
                Ok(())
            })
            .get("path", |this, strand, out| {
                let path = this.borrow(strand)?.path.clone();
                strand.store(out, &*path);
                Ok(())
            })
    }
}

impl<'v> ArrayLike<'v> for UnitDiagnostics {
    type Object = UnitObject;
    const MODULE: &'v str = "compile";
    const NAME: &'v str = "UnitDiagnostics";

    /// Zero once the unit is emitted, or while it is being checked
    fn len(&self, this: Instance<'v, '_, UnitObject>, _strand: &mut Strand<'v, '_>) -> usize {
        match &this.borrow_unwrap().unit {
            UnitState::Ready(unit) => unit.diagnostic_count(),
            UnitState::Checking | UnitState::Emitted => 0,
        }
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, UnitObject>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let borrow = this.borrow(strand)?;
        let unit = borrow.unit(strand)?;
        let diag = unit.diagnostic(index).expect("index is within len");
        let source = Ref::slot::<UNIT_SOURCE>(&borrow);
        let path = borrow.path.to_string_lossy();
        create_diagnostic(
            strand.state::<Tag>(),
            strand,
            DiagSources::Unit(&path, source),
            (ranges(&diag, |_| Some(unit)), diag),
            &mut out,
        )
    }
}

impl<'v> ArrayLike<'v> for CheckedDiagnostics {
    type Object = CheckedObject;
    const MODULE: &'v str = "compile";
    const NAME: &'v str = "CheckedDiagnostics";

    fn len(&self, this: Instance<'v, '_, CheckedObject>, _strand: &mut Strand<'v, '_>) -> usize {
        this.annex().diags.len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, CheckedObject>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let annex = this.annex();
        let borrow = this.borrow(strand)?;
        create_diagnostic(
            strand.state::<Tag>(),
            strand,
            DiagSources::Checked(&annex.paths, Ref::slot::<CHECKED_SOURCES>(&borrow)),
            annex.diags[index].clone(),
            &mut out,
        )
    }
}

/// Implements [`ArrayLike`] for a view of one of a diagnostic's lists, whose
/// items are created by `$create` when read
macro_rules! diagnostic_list {
    ($view:ident, $name:literal, $list:ident, $create:ident) => {
        impl<'v> ArrayLike<'v> for $view {
            type Object = Diagnostic;
            const MODULE: &'v str = "compile";
            const NAME: &'v str = $name;

            fn len(
                &self,
                this: Instance<'v, '_, Diagnostic>,
                _strand: &mut Strand<'v, '_>,
            ) -> usize {
                this.annex().diag.$list().count()
            }

            fn get<'a, 's>(
                &self,
                this: Instance<'v, '_, Diagnostic>,
                strand: &'a mut Strand<'v, 's>,
                index: usize,
                out: Slot<'v, 'a>,
            ) -> Result<'v, 's, ()> {
                let annex = this.annex();
                let item = annex.diag.$list().nth(index).expect("index is within len");
                $create(annex.global, strand, item, out);
                Ok(())
            }
        }
    };
}

diagnostic_list!(
    DiagAnnotations,
    "DiagnosticAnnotations",
    annotations,
    create_annotation
);
diagnostic_list!(DiagNotes, "DiagnosticNotes", notes, create_note);
diagnostic_list!(DiagPatches, "DiagnosticPatches", patches, create_patch);

impl<'v> ArrayLike<'v> for NodeList {
    type Object = UnitObject;
    const MODULE: &'v str = "compile";
    const NAME: &'v str = "NodeList";

    fn len(&self, _this: Instance<'v, '_, UnitObject>, _strand: &mut Strand<'v, '_>) -> usize {
        self.0.len()
    }

    fn get<'a, 's>(
        &self,
        this: Instance<'v, '_, UnitObject>,
        strand: &'a mut Strand<'v, 's>,
        index: usize,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        create_node(strand, this, self.0[index], &mut out)
    }
}

impl<'v> Object<'v> for NodeIter {
    const NAME: &'v str = "NodeIter";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();
    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iter)
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }
    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let mut iter = this.borrow_mut(strand)?;
        let cursor = iter.cursor;
        let result = with_unit(strand, Mut::slot::<OWNER>(&iter), |strand, owner| {
            let owner_borrow = owner.borrow(strand)?;
            let unit = owner_borrow.unit(strand)?;
            let Some(id) = unit.next_id(cursor) else {
                return Ok(None);
            };
            with_slots!(strand, |mut id_out, mut node_out| {
                create_node_id(strand, owner_borrow.identity, id, &mut id_out);
                create_node(strand, owner, id, &mut node_out)?;
                strand.tuple([&id_out, &node_out], &mut out);
                Ok(())
            })?;
            Ok(Some(id))
        })?;
        let Some(id) = result else { return Ok(false) };
        iter.cursor = Some(id);
        Ok(true)
    }
}

impl<'v> Object<'v> for TokenIter<'v> {
    const NAME: &'v str = "TokenIter";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = ();
    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder.supertype(TypeObject::Iter)
    }

    async fn iter<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        strand.store(out, this);
        Ok(())
    }
    async fn next<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        mut out: Slot<'v, 'a>,
    ) -> Result<'v, 's, bool> {
        let mut iter = this.borrow_mut(strand)?;
        let Some(annex) = iter.tokens.pop() else {
            return Ok(false);
        };
        let ty = annex.global.types.token;
        with_unit(strand, Mut::slot::<OWNER>(&iter), |strand, owner| {
            ty.create_with_annex(strand, TokenObject, annex, &mut out);
            with_instance!(strand, ty.cast(&out).unwrap(), |tok| {
                strand.store(Mut::slot_mut::<OWNER>(&mut tok.borrow_mut_unwrap()), owner)
            });
            Ok(())
        })?;
        Ok(true)
    }
}

impl<'v> Object<'v> for TokenObject {
    const NAME: &'v str = "Token";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = TokenAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();
    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("kind", |this, strand, out| {
                strand.store(out, token_kind_sym(this.annex().global, this.annex().kind));
                Ok(())
            })
            .get("span", |this, strand, out| {
                create_span(this.annex().global, strand, this.annex().span, out);
                Ok(())
            })
            .get("node", |this, strand, mut out| {
                let b = this.borrow(strand)?;
                if let Some(id) = this.annex().node {
                    let u = with_unit(strand, Ref::slot::<OWNER>(&b), |strand, owner| {
                        Ok(owner.borrow(strand)?.identity)
                    })?;
                    create_node_id(strand, u, id, &mut out)
                } else {
                    strand.store(out, Nil)
                };
                Ok(())
            })
            .get("context", |this, strand, out| {
                match this.annex().context {
                    compile::Context::Call => {
                        strand.store(out, this.annex().global.syms.token_context_call)
                    }
                    _ => strand.store(out, Nil),
                };
                Ok(())
            })
    }
}

impl<'v> Object<'v> for NodeIdObject {
    const NAME: &'v str = "NodeId";
    const MODULE: &'v str = "compile";
    type Annex = NodeIdAnnex;
    type Type = ();
    type TypeAnnex = ();
    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        let Some(other) = strand.state::<Tag>().types.node_id.cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        Ok(with_instance!(strand, other, |other| *this.annex() == *other.annex()))
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        h: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().hash(h);
        Ok(())
    }
}

fn create_node_id<'v>(
    strand: &mut Strand<'v, '_>,
    unit: u64,
    id: compile::NodeId,
    out: &mut Slot<'v, '_>,
) {
    strand.state::<Tag>().types.node_id.create_with_annex(
        strand,
        NodeIdObject,
        NodeIdAnnex { unit, id },
        out,
    )
}

fn create_typed_node<'v>(
    strand: &mut Strand<'v, '_>,
    ty: Type<'v, NodeObject>,
    owner: Instance<'v, '_, UnitObject>,
    unit: u64,
    id: compile::NodeId,
    out: &mut Slot<'v, '_>,
) {
    ty.create(strand, NodeObject { unit, id }, &mut *out);
    with_instance!(strand, ty.cast(out).unwrap(), |node| {
        strand.store(Mut::slot_mut::<OWNER>(&mut node.borrow_mut_unwrap()), owner)
    });
}

fn create_node<'v, 's>(
    strand: &mut Strand<'v, 's>,
    owner: Instance<'v, '_, UnitObject>,
    id: compile::NodeId,
    out: &mut Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let t = &strand.state::<Tag>().types.concrete_nodes;
    let (ty, unit) = {
        let b = owner.borrow(strand)?;
        let ty = match b.unit(strand)?.node(id).unwrap().kind() {
            compile::Kind::Root => t.root,
            compile::Kind::Class { .. } => t.class,
            compile::Kind::Function { .. } => t.function,
            compile::Kind::Method { .. } => t.method,
            compile::Kind::SpecialMethod { .. } => t.special_method,
            compile::Kind::Field { .. } => t.field,
            compile::Kind::Bind { .. } => t.bind,
            compile::Kind::Alias { .. } => t.alias,
            compile::Kind::Family { .. } => t.family,
            compile::Kind::Case { .. } => t.case,
            compile::Kind::Alternative { .. } => t.alternative,
            compile::Kind::SelfParam { .. } => t.self_param,
            compile::Kind::ImportModule { .. } => t.import_module,
            compile::Kind::ImportItem { .. } => t.import_item,
            compile::Kind::PreludeModule { .. } => t.prelude_module,
            compile::Kind::PreludeItem { .. } => t.prelude_item,
            compile::Kind::PositionalParam { .. } => t.positional_param,
            compile::Kind::KeyParam { .. } => t.key_param,
            compile::Kind::ImplicitParam { kind } => match kind {
                compile::ImplicitKind::In => t.input_param,
                compile::ImplicitKind::Out => t.output_param,
                _ => {
                    return Err(Error::unsupported(
                        strand,
                        "this implicit parameter kind is not representable",
                    ));
                }
            },
            compile::Kind::RestParam { kind, .. } => match kind {
                compile::RestKind::Mixed => t.mixed_rest_param,
                compile::RestKind::Pos => t.pos_rest_param,
                compile::RestKind::Key => t.key_rest_param,
                _ => {
                    return Err(Error::unsupported(
                        strand,
                        "this rest parameter kind is not representable",
                    ));
                }
            },
            compile::Kind::Lambda => t.lambda,
            compile::Kind::If => t.if_node,
            compile::Kind::Else => t.else_node,
            compile::Kind::Arm => t.arm,
            compile::Kind::While => t.while_node,
            compile::Kind::Loop => t.loop_node,
            compile::Kind::For => t.for_node,
            compile::Kind::Try => t.try_node,
            compile::Kind::Catch => t.catch,
            compile::Kind::Finally => t.finally,
            compile::Kind::ForElem => t.for_elem,
            compile::Kind::IfElem => t.if_elem,
            compile::Kind::Decorator { .. } => t.decorator,
            compile::Kind::Break { .. } => t.break_node,
            compile::Kind::Continue { .. } => t.continue_node,
            compile::Kind::Return { .. } => t.return_node,
            compile::Kind::Type { .. } => t.type_node,
            compile::Kind::Binder { kind, .. } => match kind {
                compile::BinderKind::Pos => t.pos_binder,
                compile::BinderKind::Key => t.key_binder,
                compile::BinderKind::Rest(compile::RestKind::Mixed) => t.mixed_rest_binder,
                compile::BinderKind::Rest(compile::RestKind::Pos) => t.pos_rest_binder,
                compile::BinderKind::Rest(compile::RestKind::Key) => t.key_rest_binder,
                _ => {
                    return Err(Error::unsupported(
                        strand,
                        "this binder kind is not representable",
                    ));
                }
            },
            compile::Kind::NameType { .. } => t.name_type,
            compile::Kind::ConstType(_) => t.const_type,
            compile::Kind::AppType { .. } => t.app_type,
            compile::Kind::SchemaType { .. } => t.schema_type,
            compile::Kind::ParensType { .. } => t.parens_type,
            compile::Kind::UnionType { .. } => t.union_type,
            compile::Kind::FuncType { .. } => t.func_type,
            compile::Kind::QuantType { .. } => t.quant_type,
            compile::Kind::TypeItem { kind, .. } => match kind {
                compile::TypeItemKind::Pos { .. } => t.pos_type_item,
                compile::TypeItemKind::Key { .. } => t.key_type_item,
                compile::TypeItemKind::AnyPos => t.any_pos_type_item,
                compile::TypeItemKind::AnyKey => t.any_key_type_item,
                compile::TypeItemKind::Open => t.open_type_item,
                _ => {
                    return Err(Error::unsupported(
                        strand,
                        "this type item kind is not representable",
                    ));
                }
            },
            _ => unreachable!(),
        };
        (ty, b.identity)
    };
    create_typed_node(strand, ty, owner, unit, id, out);
    Ok(())
}

impl<'v> Object<'v> for NodeObject {
    const NAME: &'v str = "Node";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = ();
    type Type = ();
    type TypeAnnex = &'static str;
    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        // A unit projects a node to one class, so a node of another class is
        // another node. Declining lets strict equality report it unequal.
        let Some(other) = this.ty(strand.vm()).cast(other) else {
            return Err(Error::unsupported(strand, "`==`"));
        };
        let this = this.borrow(strand)?;
        let key = (this.unit, this.id);
        let other_key = with_instance!(strand, other, |other| {
            other.borrow(strand).map(|other| (other.unit, other.id))
        })?;
        Ok(key == other_key)
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        h: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        let this = this.borrow(strand)?;
        (this.unit, this.id).hash(h);
        Ok(())
    }

    fn build<'a>(mut builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        let name = *builder.type_annex();
        builder = builder.name(name);
        builder = builder.get("id", |this, strand, mut out| {
            let (unit, id) = {
                let b = this.borrow(strand)?;
                (b.unit, b.id)
            };
            create_node_id(strand, unit, id, &mut out);
            Ok(())
        });
        builder = builder.get("children", |this, strand, out| {
            let ids: Vec<_> = with_node(this, strand, |n, _| n.children().collect())?;
            project_nodes(this, strand, ids, out)
        });
        builder = builder.get("parent", |this, strand, mut out| {
            let (id, unit) = with_node(this, strand, |n, u| (n.parent(), u))?;
            if let Some(id) = id {
                create_node_id(strand, unit, id, &mut out)
            } else {
                strand.store(out, Nil)
            };
            Ok(())
        });
        builder = builder.get("span", |this, strand, out| {
            let span = with_node(this, strand, |n, _| n.span())?;
            if let Some(span) = span {
                create_span(strand.state::<Tag>(), strand, span, out)
            } else {
                strand.store(out, Nil)
            };
            Ok(())
        });
        // Every node answers, rather than only the kinds that can be
        // documented: which of them those are is the compiler's determination,
        // and a consumer that has to know it in advance gains nothing.
        builder = builder.get("doc", |this, strand, out| {
            let doc = with_node(this, strand, |n, _| n.doc())?;
            if let Some(doc) = doc {
                create_span(strand.state::<Tag>(), strand, doc, out)
            } else {
                strand.store(out, Nil)
            };
            Ok(())
        });
        if matches!(
            name,
            "Class"
                | "Function"
                | "Method"
                | "SpecialMethod"
                | "Field"
                | "Bind"
                | "Alias"
                | "Family"
                | "SelfParam"
                | "ImportModule"
                | "ImportItem"
                | "PreludeModule"
                | "PreludeItem"
                | "PositionalParam"
                | "KeyParam"
                | "MixedRestParam"
                | "PosRestParam"
                | "KeyRestParam"
                | "InputParam"
                | "OutputParam"
                | "PosBinder"
                | "KeyBinder"
                | "MixedRestBinder"
                | "PosRestBinder"
                | "KeyRestBinder"
        ) {
            builder = builder.get("name", |this, strand, out| project_name(this, strand, out));
        }
        if matches!(
            name,
            "Class"
                | "Function"
                | "Method"
                | "Field"
                | "Bind"
                | "Alias"
                | "Family"
                | "ImportModule"
                | "ImportItem"
        ) {
            builder = builder.get("is_pub", |this, strand, out| project_pub(this, strand, out));
        }
        if matches!(name, "PositionalParam" | "KeyParam") {
            builder = builder.get("default", |this, strand, out| {
                project_default(this, strand, out)
            });
        }
        if matches!(name, "MixedRestParam" | "PosRestParam" | "KeyRestParam") {
            builder = builder.get("type_ellipsis", |this, strand, out| {
                let span = with_node(this, strand, |n, _| match n.kind() {
                    compile::Kind::RestParam { type_ellipsis, .. } => type_ellipsis,
                    _ => None,
                })?;
                if let Some(span) = span {
                    create_span(strand.state::<Tag>(), strand, span, out)
                } else {
                    strand.store(out, Nil)
                };
                Ok(())
            });
        }
        if name == "KeyParam" {
            builder = builder.get("key", |this, strand, out| {
                project_span_field(this, strand, "key", out)
            });
        }
        if matches!(
            name,
            "ImportModule" | "ImportItem" | "PreludeModule" | "PreludeItem"
        ) {
            builder = builder.get("module", |this, strand, out| {
                project_import(this, strand, false, out)
            });
        }
        if matches!(name, "ImportItem" | "PreludeItem") {
            builder = builder.get("item", |this, strand, out| {
                project_import(this, strand, true, out)
            });
        }
        if name == "Decorator" {
            builder = builder.get("callee", |this, strand, out| {
                project_callee(this, strand, out)
            });
        }
        if matches!(name, "Decorator" | "Break" | "Continue" | "Return") {
            builder = builder.get("target", |this, strand, out| {
                project_target(this, strand, out)
            });
        }
        if matches!(
            name,
            "Class"
                | "Function"
                | "Method"
                | "SpecialMethod"
                | "ImportModule"
                | "ImportItem"
                | "PreludeItem"
                | "Type"
        ) {
            builder = builder.get("type_only", |this, strand, out| {
                project_type_only(this, strand, out)
            });
        }
        if name == "Alias" {
            builder = builder.get("opaque", |this, strand, out| {
                let v = with_node(this, strand, |n, _| match n.kind() {
                    compile::Kind::Alias { opaque, .. } => opaque,
                    _ => unreachable!(),
                })?;
                strand.store(out, v);
                Ok(())
            });
        }
        // A getter projecting the node a field of the kind refers to, or `nil`
        macro_rules! node_field {
            ($pat:pat => $id:expr) => {
                |this, strand, out| {
                    let id = with_node(this, strand, |n, _| match n.kind() {
                        $pat => $id,
                        _ => unreachable!(),
                    })?;
                    project_nodes(this, strand, id, out)
                }
            };
        }
        // A getter projecting the nodes a field of the kind lists, as an array
        macro_rules! node_list {
            ($pat:pat => $ids:expr) => {
                |this, strand, out| {
                    let ids: Vec<_> = with_node(this, strand, |n, _| match n.kind() {
                        $pat => $ids.collect(),
                        _ => unreachable!(),
                    })?;
                    project_nodes(this, strand, ids, out)
                }
            };
        }
        if name == "Type" {
            builder = builder.get(
                "expr",
                node_field!(compile::Kind::Type { expr, .. } => Some(expr)),
            );
        }
        if name == "Case" {
            builder = builder.get(
                "result",
                node_field!(compile::Kind::Case { result } => result),
            );
        }
        if name == "Alternative" {
            builder = builder.get(
                "body",
                node_field!(compile::Kind::Alternative { body } => Some(body)),
            );
        }
        if matches!(
            name,
            "PosBinder" | "KeyBinder" | "MixedRestBinder" | "PosRestBinder" | "KeyRestBinder"
        ) {
            builder = builder
                .get(
                    "bound",
                    node_field!(compile::Kind::Binder { bound, .. } => bound),
                )
                .get(
                    "default",
                    node_field!(compile::Kind::Binder { default, .. } => default),
                );
        }
        if matches!(name, "PosTypeItem" | "KeyTypeItem") {
            builder = builder.get("quant", |this, strand, out| {
                let quant = with_node(this, strand, |n, _| match n.kind() {
                    compile::Kind::TypeItem {
                        kind:
                            compile::TypeItemKind::Pos { quant }
                            | compile::TypeItemKind::Key { quant, .. },
                        ..
                    } => quant,
                    _ => unreachable!(),
                })?;
                let syms = &strand.state::<Tag>().syms;
                match quant {
                    Some(compile::TypeQuant::Opt) => strand.store(out, syms.quant_opt),
                    Some(compile::TypeQuant::Star) => strand.store(out, syms.quant_star),
                    Some(compile::TypeQuant::Include) => strand.store(out, syms.quant_include),
                    _ => strand.store(out, Nil),
                }
                Ok(())
            });
        }
        if matches!(name, "PosTypeItem" | "KeyTypeItem" | "AnyKeyTypeItem") {
            builder = builder.get("ty", node_field!(compile::Kind::TypeItem { ty, .. } => ty));
        }
        match name {
            "NameType" => builder
                .get("head", |this, strand, out| {
                    let head = with_node(this, strand, |n, _| match n.kind() {
                        compile::Kind::NameType { head, .. } => head,
                        _ => unreachable!(),
                    })?;
                    create_span(strand.state::<Tag>(), strand, head, out);
                    Ok(())
                })
                .get("target", |this, strand, mut out| {
                    let (target, unit) = with_node(this, strand, |n, unit| match n.kind() {
                        compile::Kind::NameType { target, .. } => (target, unit),
                        _ => unreachable!(),
                    })?;
                    match target {
                        Some(target) => create_node_id(strand, unit, target, &mut out),
                        None => strand.store(out, Nil),
                    }
                    Ok(())
                }),
            "ConstType" => builder.get("value", |this, strand, out| {
                enum Value {
                    Sym(String),
                    Str(String),
                    Int(i128),
                    Bool(bool),
                    Nil,
                }
                let value = with_node(this, strand, |n, _| match n.kind() {
                    compile::Kind::ConstType(value) => Some(match value {
                        compile::TypeConst::Sym(name) => Value::Sym(name.to_owned()),
                        compile::TypeConst::Str(value) => Value::Str(value.to_owned()),
                        compile::TypeConst::Int(value) => Value::Int(value),
                        compile::TypeConst::Bool(value) => Value::Bool(value),
                        compile::TypeConst::Nil => Value::Nil,
                        _ => return None,
                    }),
                    _ => unreachable!(),
                })?;
                match value.ok_or_else(|| {
                    Error::unsupported(strand, "this constant type is not representable")
                })? {
                    Value::Sym(name) => strand.intern_sym(&name, out),
                    Value::Str(value) => strand.store(out, value.as_str()),
                    Value::Int(value) => {
                        let value = i64::try_from(value).map_err(|_| {
                            Error::unsupported(
                                strand,
                                "constant type integer does not fit in `Int`",
                            )
                        })?;
                        strand.store(out, value)
                    }
                    Value::Bool(value) => strand.store(out, value),
                    Value::Nil => strand.store(out, Nil),
                }
                Ok(())
            }),
            "AppType" => builder
                .get(
                    "base",
                    node_field!(compile::Kind::AppType { base, .. } => Some(base)),
                )
                .get(
                    "args",
                    node_list!(compile::Kind::AppType { args, .. } => args),
                ),
            "SchemaType" => builder.get(
                "items",
                node_list!(compile::Kind::SchemaType { items } => items),
            ),
            "ParensType" => builder.get(
                "items",
                node_list!(compile::Kind::ParensType { items } => items),
            ),
            "UnionType" => builder.get(
                "members",
                node_list!(compile::Kind::UnionType { members } => members),
            ),
            "FuncType" => builder
                .get(
                    "items",
                    node_list!(compile::Kind::FuncType { items, .. } => items),
                )
                .get(
                    "input",
                    node_field!(compile::Kind::FuncType { input, .. } => input),
                )
                .get(
                    "output",
                    node_field!(compile::Kind::FuncType { output, .. } => output),
                )
                .get(
                    "ret",
                    node_field!(compile::Kind::FuncType { ret, .. } => Some(ret)),
                ),
            "QuantType" => builder
                .get(
                    "binders",
                    node_list!(compile::Kind::QuantType { binders, .. } => binders),
                )
                .get(
                    "func",
                    node_field!(compile::Kind::QuantType { func, .. } => Some(func)),
                ),
            "KeyTypeItem" => builder
                .get("key", |this, strand, out| {
                    let key = with_node(this, strand, |n, _| match n.kind() {
                        compile::Kind::TypeItem {
                            kind: compile::TypeItemKind::Key { key, .. },
                            ..
                        } => key,
                        _ => unreachable!(),
                    })?;
                    create_span(strand.state::<Tag>(), strand, key, out);
                    Ok(())
                })
                .get(
                    "key_ty",
                    node_field!(compile::Kind::TypeItem {
                        kind: compile::TypeItemKind::Key { key_ty, .. },
                        ..
                    } => key_ty),
                ),
            _ => builder,
        }
    }
}

/// Project nodes of `this`'s unit: one node or `nil` from an `Option`, or an array
/// from a `Vec`.
fn project_nodes<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    ids: impl ProjectNodes,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let b = this.borrow(strand)?;
    with_unit(strand, Ref::slot::<OWNER>(&b), |strand, owner| {
        ids.project(strand, owner, &mut out)
    })
}

trait ProjectNodes {
    fn project<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        owner: Instance<'v, '_, UnitObject>,
        out: &mut Slot<'v, '_>,
    ) -> Result<'v, 's, ()>;
}

impl ProjectNodes for Option<compile::NodeId> {
    fn project<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        owner: Instance<'v, '_, UnitObject>,
        out: &mut Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        match self {
            Some(id) => create_node(strand, owner, id, out),
            None => {
                strand.store(out, Nil);
                Ok(())
            }
        }
    }
}

impl ProjectNodes for Vec<compile::NodeId> {
    fn project<'v, 's>(
        self,
        strand: &mut Strand<'v, 's>,
        owner: Instance<'v, '_, UnitObject>,
        out: &mut Slot<'v, '_>,
    ) -> Result<'v, 's, ()> {
        strand.array_view(owner, NodeList(self), out);
        Ok(())
    }
}

fn with_node<'v, 's, R>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    f: impl FnOnce(compile::Node<'_>, u64) -> R,
) -> Result<'v, 's, R> {
    let mut f = Some(f);
    let mut out = None;
    with_node_inner(this, strand, &mut |node, identity| {
        out = Some(f.take().unwrap()(node, identity));
    })?;
    Ok(out.unwrap())
}

fn with_node_inner<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    f: &mut dyn FnMut(compile::Node<'_>, u64),
) -> Result<'v, 's, ()> {
    let b = this.borrow(strand)?;
    let id = b.id;
    with_unit_inner(strand, Ref::slot::<OWNER>(&b), &mut |strand, owner| {
        let ub = owner.borrow(strand)?;
        let unit = ub.unit(strand)?;
        let node = unit
            .node(id)
            .ok_or_else(|| Error::state_error(strand, "unit was emitted"))?;
        f(node, ub.identity);
        Ok(())
    })
}

fn project_name<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    enum Name {
        Span(compile::Span),
        Text(String),
        None,
    }
    let name = with_node(this, strand, |n, _| match n.kind() {
        compile::Kind::Class { name, .. }
        | compile::Kind::Function { name, .. }
        | compile::Kind::Method { name, .. }
        | compile::Kind::SpecialMethod { name, .. }
        | compile::Kind::Field { name, .. }
        | compile::Kind::Bind { name, .. }
        | compile::Kind::Alias { name, .. }
        | compile::Kind::Family { name, .. }
        | compile::Kind::SelfParam { name }
        | compile::Kind::ImportModule { name, .. }
        | compile::Kind::ImportItem { name, .. }
        | compile::Kind::PositionalParam { name, .. }
        | compile::Kind::KeyParam { name, .. }
        | compile::Kind::Binder { name, .. } => Name::Span(name),
        compile::Kind::RestParam { name, .. } => name.map_or(Name::None, Name::Span),
        // An implicit names an ambient channel rather than binding anything
        compile::Kind::ImplicitParam { .. } => Name::None,
        compile::Kind::PreludeModule { name, .. } | compile::Kind::PreludeItem { name, .. } => {
            Name::Text(name.to_owned())
        }
        _ => unreachable!(),
    })?;
    match name {
        Name::Span(s) => create_span(strand.state::<Tag>(), strand, s, out),
        Name::Text(s) => strand.store(out, s.as_str()),
        Name::None => strand.store(out, Nil),
    };
    Ok(())
}
fn project_pub<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let v = with_node(this, strand, |n, _| match n.kind() {
        compile::Kind::Class { is_pub, .. }
        | compile::Kind::Function { is_pub, .. }
        | compile::Kind::Method { is_pub, .. }
        | compile::Kind::Field { is_pub, .. }
        | compile::Kind::Bind { is_pub, .. }
        | compile::Kind::Alias { is_pub, .. }
        | compile::Kind::Family { is_pub, .. }
        | compile::Kind::ImportModule { is_pub, .. }
        | compile::Kind::ImportItem { is_pub, .. } => is_pub,
        _ => unreachable!(),
    })?;
    strand.store(out, v);
    Ok(())
}
fn project_default<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let v = with_node(this, strand, |n, _| match n.kind() {
        compile::Kind::PositionalParam { default, .. }
        | compile::Kind::KeyParam { default, .. } => default,
        _ => unreachable!(),
    })?;
    if let Some(v) = v {
        create_span(strand.state::<Tag>(), strand, v, out)
    } else {
        strand.store(out, Nil)
    };
    Ok(())
}
fn project_span_field<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    _field: &str,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let v = with_node(this, strand, |n, _| match n.kind() {
        compile::Kind::KeyParam { key, .. } => key,
        _ => unreachable!(),
    })?;
    create_span(strand.state::<Tag>(), strand, v, out);
    Ok(())
}
fn project_import<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    item: bool,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    enum V {
        S(compile::Span),
        T(String),
    }
    let v = with_node(this, strand, |n, _| match (n.kind(), item) {
        (compile::Kind::ImportModule { module, .. }, false)
        | (compile::Kind::ImportItem { module, .. }, false) => V::S(module),
        (compile::Kind::ImportItem { item, .. }, true) => V::S(item),
        (compile::Kind::PreludeModule { module, .. }, false)
        | (compile::Kind::PreludeItem { module, .. }, false) => V::T(module.to_owned()),
        (compile::Kind::PreludeItem { item, .. }, true) => V::T(item.to_owned()),
        _ => unreachable!(),
    })?;
    match v {
        V::S(v) => create_span(strand.state::<Tag>(), strand, v, out),
        V::T(v) => strand.store(out, v.as_str()),
    };
    Ok(())
}
fn project_target<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let (v, u) = with_node(this, strand, |n, u| {
        (
            match n.kind() {
                compile::Kind::Decorator { target, .. }
                | compile::Kind::Break { target }
                | compile::Kind::Continue { target }
                | compile::Kind::Return { target } => target,
                _ => unreachable!(),
            },
            u,
        )
    })?;
    if let Some(v) = v {
        create_node_id(strand, u, v, &mut out)
    } else {
        strand.store(out, Nil)
    };
    Ok(())
}
fn project_callee<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    mut out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let (v, u) = with_node(this, strand, |n, u| match n.kind() {
        compile::Kind::Decorator { callee, .. } => (callee, u),
        _ => unreachable!(),
    })?;
    if let Some(v) = v {
        create_node_id(strand, u, v, &mut out)
    } else {
        strand.store(out, Nil)
    };
    Ok(())
}
fn project_type_only<'v, 's>(
    this: Instance<'v, '_, NodeObject>,
    strand: &mut Strand<'v, 's>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    let v = with_node(this, strand, |n, _| match n.kind() {
        compile::Kind::Class { type_only, .. }
        | compile::Kind::Function { type_only, .. }
        | compile::Kind::Method { type_only, .. }
        | compile::Kind::SpecialMethod { type_only, .. }
        | compile::Kind::ImportModule { type_only, .. }
        | compile::Kind::ImportItem { type_only, .. }
        | compile::Kind::PreludeItem { type_only, .. }
        | compile::Kind::Type { type_only, .. } => type_only,
        _ => unreachable!(),
    })?;
    strand.store(out, v);
    Ok(())
}

impl<'v> Object<'v> for Diagnostic {
    const NAME: &'v str = "Diagnostic";
    const MODULE: &'v str = "compile";
    const SLOTS: usize = 1;
    type Annex = DiagnosticAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        #[cfg(feature = "diagnostic-rendering")]
        let mut builder = builder;

        #[cfg(feature = "diagnostic-rendering")]
        let builder = {
            let preformat = builder.sym("preformat");
            builder.method_with_slots(
                "render",
                async move |this, strand, args, out, [mut term]| {
                    unpack!(strand, args =>);
                    let rendered = {
                        let borrow = this.borrow(strand)?;
                        let array = Ref::slot::<DIAG_SOURCE>(&borrow).as_array(strand).unwrap();
                        let annex = this.annex();
                        let backings = with_slots!(strand, |mut item| {
                            let mut backings = Vec::with_capacity(annex.paths.len());
                            for index in 0..annex.paths.len() {
                                array.get(strand, index, &mut item)?;
                                // Each pin keeps its source alive and in place until it
                                // is dropped at the end of this method.
                                backings.push(match item.view(strand) {
                                    View::Str(s) => Some(s.pin()),
                                    // A unit checked from its typelib
                                    View::Nil => None,
                                    _ => {
                                        return Err(Error::type_error(
                                            strand,
                                            "source: expected `Str`",
                                        ));
                                    }
                                });
                            }
                            Ok(backings)
                        })?;
                        let texts: Vec<_> = backings.iter().map(Option::as_deref).collect();
                        let paths: Vec<_> = annex.paths.iter().map(String::as_str).collect();
                        crate::compile::render::render_diag(
                            &paths,
                            &texts,
                            &annex.ranges,
                            &annex.diag,
                            crate::compile::render::ColorMode::Always,
                        )
                        .map_err(|_| {
                            Error::value(strand, "diagnostic refers to an unknown source")
                        })?
                    };

                    match strand.import("term", &mut term).await {
                        Ok(()) => method!(strand, &term, preformat, rendered.as_str(), out),
                        Err(error) if error.kind() == ErrorKind::Import => {
                            strand.store(out, rendered.as_str());
                            Ok(())
                        }
                        Err(error) => Err(error),
                    }
                },
            )
        };

        builder
            .get("severity", |this, strand, out| {
                strand.store(
                    out,
                    severity(this.annex().global, this.annex().diag.severity()),
                );
                Ok(())
            })
            .method("at_least", async move |this, strand, args, out| {
                unpack!(strand, args => level);
                let level =
                    parse_severity(this.annex().global, level.as_sym(strand)).ok_or_else(|| {
                        Error::type_error(strand, "level must be :LINT:, :WARNING:, or :ERROR:")
                    })?;
                strand.store(out, this.annex().diag.severity() >= level);
                Ok(())
            })
            .get("message", |this, strand, out| {
                let message = this.annex().diag.message().to_string();
                strand.store(out, message.as_str());
                Ok(())
            })
            .get("span", |this, strand, out| {
                create_source_span(
                    this.annex().global,
                    strand,
                    source_span_data(this.annex().diag.span()),
                    out,
                );
                Ok(())
            })
            .get("annotations", |this, strand, out| {
                strand.array_view(this, DiagAnnotations, out);
                Ok(())
            })
            .get("notes", |this, strand, out| {
                strand.array_view(this, DiagNotes, out);
                Ok(())
            })
            .get("patches", |this, strand, out| {
                strand.array_view(this, DiagPatches, out);
                Ok(())
            })
    }
}

impl<'v> Object<'v> for Span {
    const NAME: &'v str = "Span";
    const MODULE: &'v str = "compile";
    type Annex = SpanAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("start", |this, strand, out| {
                create_pos(this.annex().global, strand, this.annex().span.start(), out);
                Ok(())
            })
            .get("len", |this, strand, out| {
                strand.store(out, this.annex().span.len());
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.span.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().span == other.annex().span
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().span.hash(hasher);
        Ok(())
    }

    fn lt<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.span.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().span < other.annex().span
            }))
        } else {
            Err(Error::unsupported(strand, "`<`"))
        }
    }
}

impl<'v> Object<'v> for SourceSpan {
    const NAME: &'v str = "SourceSpan";
    const MODULE: &'v str = "compile";
    type Annex = SourceSpanAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("unit", |this, strand, out| {
                if let Some(unit) = this.annex().location.unit {
                    strand.store(out, unit.index());
                } else {
                    strand.store(out, Nil);
                }
                Ok(())
            })
            .get("span", |this, strand, out| {
                create_span(this.annex().global, strand, this.annex().location.span, out);
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.source_span.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().location == other.annex().location
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().location.hash(hasher);
        Ok(())
    }

    fn lt<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = this.annex().global.types.source_span.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().location < other.annex().location
            }))
        } else {
            Err(Error::unsupported(strand, "`<`"))
        }
    }
}

impl<'v> Object<'v> for Pos {
    const NAME: &'v str = "Pos";
    const MODULE: &'v str = "compile";
    type Annex = PosAnnex;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("line", |this, strand, out| {
                strand.store(out, this.annex().pos.line_offset());
                Ok(())
            })
            .get("column", |this, strand, out| {
                strand.store(out, this.annex().pos.column_offset());
                Ok(())
            })
    }

    fn eq<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = strand.state::<Tag>().types.pos.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().pos == other.annex().pos
            }))
        } else {
            Err(Error::unsupported(strand, "`==`"))
        }
    }

    fn hash<'a, 's>(
        this: Instance<'v, 'a, Self>,
        _strand: &'a mut Strand<'v, 's>,
        hasher: &mut impl Hasher,
    ) -> Result<'v, 's, ()> {
        this.annex().pos.hash(hasher);
        Ok(())
    }

    fn lt<'a, 's>(
        this: Instance<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        other: &Value<'v>,
    ) -> Result<'v, 's, bool> {
        if let Some(other) = strand.state::<Tag>().types.pos.cast(other) {
            Ok(with_instance!(strand, other, |other| {
                this.annex().pos < other.annex().pos
            }))
        } else {
            Err(Error::unsupported(strand, "`<`"))
        }
    }
}

impl<'v> Object<'v> for Annotation {
    const NAME: &'v str = "Annotation";
    const MODULE: &'v str = "compile";
    type Annex = AnnotationAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("kind", |this, strand, out| {
                let global = this.annex().global;
                let kind = match &this.annex().kind {
                    compile::AnnotationKind::Primary => global.syms.primary,
                    compile::AnnotationKind::Context => global.syms.context,
                    _ => global.syms.context,
                };
                strand.store(out, kind);
                Ok(())
            })
            .get("span", |this, strand, out| {
                create_source_span(this.annex().global, strand, this.annex().span.clone(), out);
                Ok(())
            })
            .get("message", |this, strand, out| {
                strand.store(out, this.annex().message.as_str());
                Ok(())
            })
    }
}

impl<'v> Object<'v> for Note {
    const NAME: &'v str = "Note";
    const MODULE: &'v str = "compile";
    type Annex = NoteAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("kind", |this, strand, out| {
                let kind = match &this.annex().kind {
                    compile::NoteKind::Info => this.annex().global.syms.info,
                    compile::NoteKind::Help => this.annex().global.syms.help,
                    _ => this.annex().global.syms.info,
                };
                strand.store(out, kind);
                Ok(())
            })
            .get("message", |this, strand, out| {
                strand.store(out, this.annex().message.as_str());
                Ok(())
            })
    }
}

impl<'v> Object<'v> for Patch {
    const NAME: &'v str = "Patch";
    const MODULE: &'v str = "compile";
    type Annex = PatchAnnex<'v>;
    type Type = ();
    type TypeAnnex = ();

    fn build<'a>(builder: TypeBuilder<'v, 'a, Self>) -> TypeBuilder<'v, 'a, Self> {
        builder
            .get("span", |this, strand, out| {
                create_source_span(this.annex().global, strand, this.annex().span.clone(), out);
                Ok(())
            })
            .get("message", |this, strand, out| {
                strand.store(out, this.annex().message.as_str());
                Ok(())
            })
            .get("sub", |this, strand, out| {
                strand.store(out, this.annex().sub.as_str());
                Ok(())
            })
    }
}

pub(crate) fn configure<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    let module = builder.sym("module");
    let prelude = builder.sym("prelude");
    let recover = builder.sym("recover");
    let document = builder.sym("document");
    let typecheck = builder.sym("typecheck");
    let strict = builder.sym("strict");
    let typelibs = builder.sym("typelibs");

    builder
        .module("compile")
        .value("Unit", global.types.unit)
        .value("NodeId", global.types.node_id)
        .value("Token", global.types.token)
        .value("Node", global.types.node)
        .value("Declaration", global.types.declaration)
        .value("Import", global.types.import)
        .value("Param", global.types.param)
        .value("Block", global.types.block)
        .value("Reference", global.types.reference)
        .value("Root", global.types.concrete_nodes.root)
        .value("Class", global.types.concrete_nodes.class)
        .value("Function", global.types.concrete_nodes.function)
        .value("Method", global.types.concrete_nodes.method)
        .value("SpecialMethod", global.types.concrete_nodes.special_method)
        .value("Field", global.types.concrete_nodes.field)
        .value("Bind", global.types.concrete_nodes.bind)
        .value("Alias", global.types.concrete_nodes.alias)
        .value("Family", global.types.concrete_nodes.family)
        .value("Case", global.types.concrete_nodes.case)
        .value("Alternative", global.types.concrete_nodes.alternative)
        .value("SelfParam", global.types.concrete_nodes.self_param)
        .value("ImportModule", global.types.concrete_nodes.import_module)
        .value("ImportItem", global.types.concrete_nodes.import_item)
        .value("PreludeModule", global.types.concrete_nodes.prelude_module)
        .value("PreludeItem", global.types.concrete_nodes.prelude_item)
        .value(
            "PositionalParam",
            global.types.concrete_nodes.positional_param,
        )
        .value("KeyParam", global.types.concrete_nodes.key_param)
        .value("RestParam", global.types.rest_param)
        .value("ImplicitParam", global.types.implicit_param)
        .value("InputParam", global.types.concrete_nodes.input_param)
        .value("OutputParam", global.types.concrete_nodes.output_param)
        .value(
            "MixedRestParam",
            global.types.concrete_nodes.mixed_rest_param,
        )
        .value("PosRestParam", global.types.concrete_nodes.pos_rest_param)
        .value("KeyRestParam", global.types.concrete_nodes.key_rest_param)
        .value("Lambda", global.types.concrete_nodes.lambda)
        .value("If", global.types.concrete_nodes.if_node)
        .value("Else", global.types.concrete_nodes.else_node)
        .value("Arm", global.types.concrete_nodes.arm)
        .value("While", global.types.concrete_nodes.while_node)
        .value("Loop", global.types.concrete_nodes.loop_node)
        .value("For", global.types.concrete_nodes.for_node)
        .value("Try", global.types.concrete_nodes.try_node)
        .value("Catch", global.types.concrete_nodes.catch)
        .value("Finally", global.types.concrete_nodes.finally)
        .value("ForElem", global.types.concrete_nodes.for_elem)
        .value("IfElem", global.types.concrete_nodes.if_elem)
        .value("Decorator", global.types.concrete_nodes.decorator)
        .value("Break", global.types.concrete_nodes.break_node)
        .value("Continue", global.types.concrete_nodes.continue_node)
        .value("Return", global.types.concrete_nodes.return_node)
        .value("Type", global.types.concrete_nodes.type_node)
        .value("Binder", global.types.binder)
        .value("PosBinder", global.types.concrete_nodes.pos_binder)
        .value("KeyBinder", global.types.concrete_nodes.key_binder)
        .value("RestBinder", global.types.rest_binder)
        .value(
            "MixedRestBinder",
            global.types.concrete_nodes.mixed_rest_binder,
        )
        .value("PosRestBinder", global.types.concrete_nodes.pos_rest_binder)
        .value("KeyRestBinder", global.types.concrete_nodes.key_rest_binder)
        .value("TypeExpr", global.types.type_expr)
        .value("NameType", global.types.concrete_nodes.name_type)
        .value("ConstType", global.types.concrete_nodes.const_type)
        .value("AppType", global.types.concrete_nodes.app_type)
        .value("SchemaType", global.types.concrete_nodes.schema_type)
        .value("ParensType", global.types.concrete_nodes.parens_type)
        .value("UnionType", global.types.concrete_nodes.union_type)
        .value("FuncType", global.types.concrete_nodes.func_type)
        .value("QuantType", global.types.concrete_nodes.quant_type)
        .value("TypeItem", global.types.type_item)
        .value("PosTypeItem", global.types.concrete_nodes.pos_type_item)
        .value("KeyTypeItem", global.types.concrete_nodes.key_type_item)
        .value(
            "AnyPosTypeItem",
            global.types.concrete_nodes.any_pos_type_item,
        )
        .value(
            "AnyKeyTypeItem",
            global.types.concrete_nodes.any_key_type_item,
        )
        .value("OpenTypeItem", global.types.concrete_nodes.open_type_item)
        .value("Diagnostic", global.types.diagnostic)
        .value("Span", global.types.span)
        .value("SourceSpan", global.types.source_span)
        .value("Pos", global.types.pos)
        .value("Annotation", global.types.annotation)
        .value("Note", global.types.note)
        .value("Patch", global.types.patch)
        .value("Check", global.types.check)
        .value("Checked", global.types.checked)
        .value("Typelib", global.types.typelib)
        .function_with_slots(
            "check",
            async move |strand, args, mut out, [mut iter, mut item, mut units]| {
                unpack!(strand, args => iterable, ?:typelibs);
                let typelibs = typelibs
                    .map(|value| value.to_bool(strand))
                    .transpose()?
                    .unwrap_or(false);
                strand.new_array(&mut units);
                iterable.iter(strand, &mut iter).await?;
                while iter.next(strand, &mut item).await? {
                    units.as_array(strand).unwrap().push(strand, &*item)?;
                }
                check_units(global, strand, &units, typelibs, &mut out).await
            },
        )
        .function_with_slots("compile", async move |strand, args, mut out, [mut kept]| {
            unpack!(strand, args =>
                path,
                source,
                ?:module,
                ?:prelude,
                ?:recover,
                ?:document,
                ?:typecheck,
                ?:strict
            );

            let module = module
                .as_ref()
                .filter(|m| !m.is_nil())
                .map(|m| {
                    m.as_str(strand)
                        .ok_or_else(|| Error::type_error(strand, "module: expected `Str`"))
                        .map(|m| m.to_string())
                })
                .transpose()?;

            // The unit owns a copy of the source, so it can be built on the
            // blocking pool. The unit object keeps it as a `Str` too, for its
            // diagnostics.
            let text = if let View::Str(text) = source.view(strand) {
                let text = text.to_string();
                strand.store(&mut kept, &source);
                text
            } else {
                let expected = "source: expected `Str` or a readable `Io`";
                let bytes = read_all(strand, &source, expected, "source must be readable").await?;
                let text = String::from_utf8(bytes)
                    .map_err(|_| Error::value(strand, "source must be UTF-8"))?;
                strand.store(&mut kept, text.as_str());
                text
            };

            let path: Box<Path> = Path::new(&path.to_string(strand)?).into();
            let module_name: Option<Box<str>> = module.as_deref().map(Into::into);
            let mut config = Config::new();
            config.mode(if let Some(module) = module {
                Mode::Module {
                    name: module.into(),
                }
            } else {
                Mode::Script
            });
            config.recover(
                recover
                    .map(|value| value.to_bool(strand))
                    .transpose()?
                    .unwrap_or(false),
            );
            config.document(
                document
                    .map(|value| value.to_bool(strand))
                    .transpose()?
                    .unwrap_or(false),
            );
            config.typecheck(
                typecheck
                    .map(|value| value.to_bool(strand))
                    .transpose()?
                    .unwrap_or(false),
            );
            if let Some(strict) = strict.filter(|strict| !strict.is_nil()) {
                config.strict(strict.to_bool(strand)?);
            }

            if let Some(prelude) = prelude {
                apply_prelude_value(strand, &mut config, &prelude)?;
            }

            for ext in config.extensions() {
                ext.apply(&mut config).unwrap();
            }

            let unit = offload({
                let path = path.clone();
                move || config.unit(&path, text)
            })
            .await;
            let identity = global.next_unit_id.get();
            global.next_unit_id.set(identity.strict_add(1));
            global.types.unit.create(
                strand,
                UnitObject {
                    unit: UnitState::Ready(Box::new(unit)),
                    path,
                    module: module_name,
                    identity,
                },
                &mut out,
            );
            with_instance!(strand, global.types.unit.cast(&out).unwrap(), |unit| {
                strand.store(
                    Mut::slot_mut::<UNIT_SOURCE>(&mut unit.borrow_mut_unwrap()),
                    &*kept,
                )
            });
            Ok(())
        })
        .commit();
}
