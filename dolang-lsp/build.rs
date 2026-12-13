//! Bakes the per-module doc JSON dump (see `extract_doc_json` in dodo.dol)
//! into a static table for `src/doc_index.rs`, keyed by `(module, item)` and
//! sorted for binary search.
//!
//! `DOLANG_LSP_DOC_JSON_DIR` names the directory to read; a plain `cargo
//! build`/`dodo build` doesn't set it (extraction requires a working
//! `dolang` binary and is comparatively slow), so that case just emits an
//! empty table rather than failing the build.
//!
//! `DOLANG_LSP_TYPELIB_DIR` similarly supplies regenerated bundled typelibs;
//! `typelib_build` validates and embeds them for `src/typelib_index.rs`.

use std::{collections::HashMap, env, fmt::Write as _, fs, path::PathBuf};

pub(crate) mod doc_markdown;
pub(crate) mod typelib_build;

// `dolang -m compile extract --doc` nests the cooked documentation
// projection this build script wants under "doc", alongside the raw
// nodes/tokens/diagnostics dump it doesn't.
#[derive(serde::Deserialize)]
struct ExtractJson {
    doc: ModuleJson,
}

#[derive(serde::Deserialize)]
struct ModuleJson {
    module: String,
    #[serde(default)]
    doc: Option<String>,
    #[serde(default)]
    entities: Vec<Entity>,
}

#[derive(Clone, serde::Deserialize)]
struct Entity {
    kind: String,
    name: String,
    #[serde(default, rename = "pub")]
    is_pub: bool,
    /// An `@def` overload, or a protocol or its member
    #[serde(default)]
    type_only: bool,
    #[serde(default)]
    doc: Option<String>,
    #[serde(default)]
    binders: Vec<BinderJson>,
    /// A class's `final` and `mixable` decorators
    #[serde(default)]
    decorators: Vec<String>,
    #[serde(default)]
    params: Vec<ParamJson>,
    /// A member's scope: `instance`, `class` or `static`
    #[serde(default)]
    scope: String,
    /// A field's `get` and `set` access
    #[serde(default)]
    access: Vec<String>,
    #[serde(default)]
    members: Vec<Entity>,
    #[serde(default)]
    module: String,
    #[serde(default)]
    item: String,
    /// A field's annotated type
    #[serde(default, rename = "type")]
    type_: Option<TypeJson>,
    /// A function or method's annotated return type
    #[serde(default)]
    returns: Option<TypeJson>,
}

#[derive(Clone, serde::Deserialize)]
struct ParamJson {
    #[serde(default)]
    type_spread: bool,
    kind: String,
    /// The name, or the key of a keyword parameter; absent for an anonymous rest
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    optional: bool,
    #[serde(default, rename = "type")]
    type_: Option<TypeJson>,
}

impl ParamJson {
    /// The name as its declaration writes it
    fn written(&self) -> String {
        format!(
            "{}{}",
            sigil(&self.kind),
            self.name.as_deref().unwrap_or_default()
        )
    }
}

/// A type binder, as the extractor gives it
#[derive(Clone, serde::Deserialize)]
struct BinderJson {
    kind: String,
    name: String,
    #[serde(default)]
    bound: Option<TypeJson>,
    #[serde(default)]
    default: Option<TypeJson>,
}

impl BinderJson {
    /// The binder as its declaration writes it
    fn render(&self) -> String {
        let mut text = format!("{}{}", sigil(&self.kind), self.name);
        if let Some(bound) = &self.bound {
            write!(text, " @ {}", bound.render(Binding::Compact))
                .expect("writing to a String cannot fail");
        }
        if let Some(default) = &self.default {
            write!(text, " = {}", default.render(Binding::Compact))
                .expect("writing to a String cannot fail");
        }
        text
    }
}

/// An annotated type, as the tree the extractor gives
#[derive(Clone, serde::Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum TypeJson {
    Name {
        name: String,
    },
    Const {
        text: String,
    },
    App {
        base: Box<TypeJson>,
        args: Vec<TypeParamJson>,
    },
    Schema {
        params: Vec<TypeParamJson>,
    },
    /// A parenthesized tuple or `Pack` form
    Parens {
        params: Vec<TypeParamJson>,
    },
    Union {
        members: Vec<TypeJson>,
    },
    Func {
        params: Vec<TypeParamJson>,
        /// The `<` implicit parameter, giving the ambient input
        #[serde(default)]
        input: Option<Box<TypeJson>>,
        /// The `>` implicit parameter, giving the ambient output
        #[serde(default)]
        output: Option<Box<TypeJson>>,
        ret: Box<TypeJson>,
    },
    /// A function type quantified over binders
    Quant {
        binders: Vec<BinderJson>,
        func: Box<TypeJson>,
    },
}

/// A parameter of a schema or function type, or a type argument
#[derive(Clone, serde::Deserialize)]
struct TypeParamJson {
    kind: String,
    /// How many of the element the item admits, absent for exactly one
    #[serde(default)]
    quant: Option<String>,
    #[serde(default)]
    key: Option<String>,
    /// The key type of a schema key given as a type
    #[serde(default)]
    key_type: Option<TypeJson>,
    #[serde(rename = "type")]
    ty: Option<TypeJson>,
}

/// The sigil that declares a parameter or binder of the given kind
fn sigil(kind: &str) -> &'static str {
    match kind {
        "key" => ":",
        "mixed_rest" => "...",
        "pos_rest" => "*",
        "key_rest" => "**",
        "input" => "<",
        "output" => ">",
        _ => "",
    }
}

/// The sigil a schema item's quantifier is written with
fn quant_sigil(quant: Option<&str>) -> &'static str {
    match quant {
        Some("opt") => "?",
        Some("star") => "*",
        Some("include") => "...",
        _ => "",
    }
}

/// How tightly a type form binds, so that it is parenthesized where it would have
/// to be in source
#[derive(Copy, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Binding {
    Func,
    Union,
    Compact,
}

impl TypeJson {
    /// The type as written in a position binding as tightly as `context`
    fn render(&self, context: Binding) -> String {
        let (text, binding) = match self {
            TypeJson::Name { name } => return name.clone(),
            TypeJson::Const { text } => return text.clone(),
            TypeJson::App { base, args } => (
                format!("{}[{}]", base.render(Binding::Compact), render_params(args)),
                Binding::Compact,
            ),
            TypeJson::Schema { params } => {
                (format!("{{{}}}", render_params(params)), Binding::Compact)
            }
            TypeJson::Parens { params } => {
                // A lone item without a quantifier would only group without its comma
                let lone =
                    matches!(&params[..], [param] if param.kind == "pos" && param.quant.is_none());
                let comma = if lone { "," } else { "" };
                (
                    format!("({}{comma})", render_params(params)),
                    Binding::Compact,
                )
            }
            TypeJson::Union { members } => (
                members
                    .iter()
                    .map(|member| member.render(Binding::Compact))
                    .collect::<Vec<_>>()
                    .join(" | "),
                Binding::Union,
            ),
            TypeJson::Func {
                params,
                input,
                output,
                ret,
            } => {
                // A lone parameter needs no list, but a union must still be grouped
                let params = match lone_param(params, input.as_deref(), output.as_deref()) {
                    Some(param) => param.render(Binding::Compact),
                    None => format!(
                        "({})",
                        render_list(params, input.as_deref(), output.as_deref())
                    ),
                };
                (
                    format!("{params} -> {}", ret.render(Binding::Func)),
                    Binding::Func,
                )
            }
            // The binders juxtapose with the signature, which binds as a function does
            TypeJson::Quant { binders, func } => (
                format!(
                    "@[{}] {}",
                    binders
                        .iter()
                        .map(BinderJson::render)
                        .collect::<Vec<_>>()
                        .join(", "),
                    func.render(Binding::Func)
                ),
                Binding::Func,
            ),
        };
        if binding < context {
            format!("({text})")
        } else {
            text
        }
    }
}

/// The type of a function type's only parameter, if it can go without `()`: one
/// positional item and no input or output. A tuple's own parentheses would read
/// as the parameter list, so it keeps the list's.
fn lone_param<'a>(
    params: &'a [TypeParamJson],
    input: Option<&TypeJson>,
    output: Option<&TypeJson>,
) -> Option<&'a TypeJson> {
    if input.is_some() || output.is_some() {
        return None;
    }
    match params {
        [param] if param.kind == "pos" && param.quant.is_none() => match &param.ty {
            Some(TypeJson::Parens { .. }) => None,
            ty => ty.as_ref(),
        },
        _ => None,
    }
}

/// A function type's parameters, with its implicits after them
fn render_list(
    params: &[TypeParamJson],
    input: Option<&TypeJson>,
    output: Option<&TypeJson>,
) -> String {
    let implicits = [("<", input), (">", output)]
        .into_iter()
        .filter_map(|(sigil, ty)| Some(format!("{sigil}{}", ty?.render(Binding::Func))));
    params
        .iter()
        .map(render_param)
        .chain(implicits)
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_params(params: &[TypeParamJson]) -> String {
    params
        .iter()
        .map(render_param)
        .collect::<Vec<_>>()
        .join(", ")
}

fn render_param(param: &TypeParamJson) -> String {
    let quant = quant_sigil(param.quant.as_deref());
    let Some(ty) = param.ty.as_ref() else {
        // An element standing alone
        return match param.kind.as_str() {
            "open" => "...",
            "any_pos" => "*",
            _ => "**",
        }
        .to_string();
    };
    let ty = ty.render(Binding::Func);
    match (param.kind.as_str(), &param.key_type, &param.key) {
        ("any_key", _, _) => format!("**{ty}"),
        // A name must be parenthesized to not be taken as a symbol key
        ("key", Some(key @ TypeJson::Name { .. }), _) => {
            format!("{quant}({}): {ty}", key.render(Binding::Compact))
        }
        ("key", Some(key), _) => {
            format!("{quant}{}: {ty}", key.render(Binding::Compact))
        }
        ("key", None, Some(key)) => format!("{quant}{key}: {ty}"),
        _ => format!("{quant}{ty}"),
    }
}

/// One row of the generated table, before Rust-literal rendering.
struct Row {
    module: String,
    item: String,
    kind: &'static str,
    doc: String,
    binders: Vec<String>,
    decorators: Vec<String>,
    params: Vec<ParamJson>,
    type_: Option<String>,
    type_only: bool,
}

fn main() {
    typelib_build::generate();
    println!("cargo:rerun-if-env-changed=DOLANG_LSP_DOC_JSON_DIR");

    let out_dir = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR is always set by cargo"));
    let out_path = out_dir.join("doc_index_data.rs");

    let rows = match env::var("DOLANG_LSP_DOC_JSON_DIR") {
        Ok(dir) => {
            println!("cargo:rerun-if-changed={dir}");
            collect_rows(&dir)
        }
        Err(_) => Vec::new(),
    };

    fs::write(&out_path, render(&rows)).expect("failed to write generated doc index");
}

fn collect_rows(dir: &str) -> Vec<Row> {
    let mut rows = Vec::new();
    let mut modules = HashMap::new();
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("failed to read DOLANG_LSP_DOC_JSON_DIR {dir}: {e}"));
    for entry in entries {
        let path = entry.expect("failed to read directory entry").path();
        if path.extension().and_then(|ext| ext.to_str()) != Some("json") {
            continue;
        }
        let text = fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", path.display()));
        let module: ModuleJson = serde_json::from_str::<ExtractJson>(&text)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", path.display()))
            .doc;
        modules.insert(module.module.clone(), module);
    }
    for module in modules.values() {
        add_module(&mut rows, &modules, module);
    }
    // Sorted by (module, item) so doc_index::lookup can binary search it.
    rows.sort_by(|a, b| (&a.module, &a.item).cmp(&(&b.module, &b.item)));
    rows
}

fn add_module(rows: &mut Vec<Row>, modules: &HashMap<String, ModuleJson>, module: &ModuleJson) {
    rows.push(Row {
        module: module.module.clone(),
        item: String::new(),
        kind: "module",
        doc: doc_markdown::for_hover(module.doc.as_deref().unwrap_or_default()),
        binders: Vec::new(),
        decorators: Vec::new(),
        params: Vec::new(),
        type_: None,
        type_only: false,
    });
    for entity in &module.entities {
        if entity.is_pub {
            let entity = resolve_entity(modules, &module.module, entity, &mut Vec::new());
            add_entity(rows, &module.module, "", &entity);
        }
    }
}

fn resolve_entity(
    modules: &HashMap<String, ModuleJson>,
    module: &str,
    entity: &Entity,
    chain: &mut Vec<(String, String)>,
) -> Entity {
    if entity.kind == "import_module" {
        let mut result = entity.clone();
        result.kind = "value".to_owned();
        return result;
    }
    if entity.kind != "import_item" {
        return entity.clone();
    }
    let key = (module.to_owned(), entity.name.clone());
    if chain.contains(&key) {
        chain.push(key);
        let path = chain
            .iter()
            .map(|(module, item)| format!("{module}.{item}"))
            .collect::<Vec<_>>()
            .join(" -> ");
        panic!("cyclic public doc re-export: {path}");
    }
    chain.push(key);
    let source = modules.get(&entity.module).unwrap_or_else(|| {
        let path = chain
            .iter()
            .map(|(module, item)| format!("{module}.{item}"))
            .chain(std::iter::once(entity.module.clone()))
            .collect::<Vec<_>>()
            .join(" -> ");
        panic!(
            "public doc re-export names missing module '{}': {path}",
            entity.module,
        )
    });
    let target = source
        .entities
        .iter()
        .find(|candidate| candidate.name == entity.item)
        .unwrap_or_else(|| {
            let path = chain
                .iter()
                .map(|(module, item)| format!("{module}.{item}"))
                .chain(std::iter::once(format!(
                    "{}.{}",
                    entity.module, entity.item
                )))
                .collect::<Vec<_>>()
                .join(" -> ");
            panic!(
                "public doc re-export names missing item '{}.{}': {path}",
                entity.module, entity.item
            )
        });
    let mut result = resolve_entity(modules, &entity.module, target, chain);
    chain.pop();
    result.name.clone_from(&entity.name);
    result.is_pub = entity.is_pub;
    result
}

/// The receiver an instance or class method declares, which the extractor
/// leaves out of its parameters: `self`, or `cls` for a class method. A static
/// method has none.
fn receiver(entity: &Entity) -> Option<ParamJson> {
    (entity.kind == "method" && entity.scope != "static").then(|| ParamJson {
        type_spread: false,
        kind: "pos".to_owned(),
        name: Some(
            if entity.scope == "class" {
                "cls"
            } else {
                "self"
            }
            .to_owned(),
        ),
        optional: false,
        type_: None,
    })
}

/// The `class` or `static` decorator that puts a method on the type object,
/// which the extractor gives as its scope
fn scope_decorator(entity: &Entity) -> Option<String> {
    (entity.kind == "method" && matches!(entity.scope.as_str(), "class" | "static"))
        .then(|| entity.scope.clone())
}

/// A field with only a getter or only a setter, as the method that declares it:
/// `#[getter] def name self -> T`, or `#[setter] def name self value@T`. A field
/// with both reads and writes as a field, so it stays one.
fn accessor(entity: &Entity) -> Option<Entity> {
    let [access] = entity.access.as_slice() else {
        return None;
    };
    if entity.kind != "field" {
        return None;
    }
    let setter = access == "set";
    let value = setter.then(|| ParamJson {
        type_spread: false,
        kind: "pos".to_owned(),
        name: Some("value".to_owned()),
        optional: false,
        type_: entity.type_.clone(),
    });
    Some(Entity {
        kind: "method".to_owned(),
        decorators: vec![if setter { "setter" } else { "getter" }.to_owned()],
        params: value.into_iter().collect(),
        returns: if setter { None } else { entity.type_.clone() },
        type_: None,
        ..entity.clone()
    })
}

/// A class's own entry uses its bare name as `item`; its members are dotted
/// onto that (`Class.method`, `Class.(init)`) -- the same qualified-name
/// convention the mkdocs-autorefs cross-references in docs/ use.
fn add_entity(rows: &mut Vec<Row>, module: &str, prefix: &str, entity: &Entity) {
    let accessor = accessor(entity);
    let entity = accessor.as_ref().unwrap_or(entity);
    let item = if prefix.is_empty() {
        entity.name.clone()
    } else {
        format!("{prefix}.{}", entity.name)
    };
    rows.push(Row {
        module: module.to_owned(),
        item: item.clone(),
        kind: match entity.kind.as_str() {
            "class" => "class",
            "function" => "function",
            "method" => "method",
            "field" => "field",
            "alias" => "alias",
            "family" => "family",
            _ => "value",
        },
        doc: doc_markdown::for_hover(entity.doc.as_deref().unwrap_or_default()),
        binders: entity.binders.iter().map(BinderJson::render).collect(),
        decorators: scope_decorator(entity)
            .into_iter()
            .chain(entity.decorators.iter().cloned())
            .collect(),
        params: receiver(entity)
            .into_iter()
            .chain(entity.params.clone())
            .collect(),
        type_: entity
            .returns
            .as_ref()
            .or(entity.type_.as_ref())
            .map(|ty| ty.render(Binding::Compact)),
        type_only: entity.type_only,
    });
    for member in &entity.members {
        if member.is_pub {
            add_entity(rows, module, &item, member);
        }
    }
}

fn render(rows: &[Row]) -> String {
    let mut out = String::from("pub(crate) static ENTRIES: &[DocEntry] = &[\n");
    for row in rows {
        write!(
            out,
            "    DocEntry {{ module: {:?}, item: {:?}, kind: {:?}, doc: {:?}, binders: &{:?}, decorators: &{:?}, type_: {:?}, type_only: {:?}, params: &[",
            row.module, row.item, row.kind, row.doc, row.binders, row.decorators, row.type_, row.type_only,
        )
        .expect("writing to a String cannot fail");
        for param in &row.params {
            // An implicit is written as its sigil and type with no `@` between,
            // so it carries its whole spelling as the name
            let implicit = matches!(param.kind.as_str(), "input" | "output");
            let ty = param.type_.as_ref().map(|ty| {
                format!(
                    "{}{}",
                    if param.type_spread { "..." } else { "" },
                    ty.render(Binding::Compact)
                )
            });
            let (name, ty) = match (implicit, ty) {
                (true, ty) => (
                    format!("{}{}", param.written(), ty.unwrap_or_default()),
                    None,
                ),
                (false, ty) => (param.written(), ty),
            };
            write!(
                out,
                "Param {{ name: {name:?}, optional: {}, type_: {ty:?} }}, ",
                param.optional,
            )
            .expect("writing to a String cannot fail");
        }
        out.push_str("] },\n");
    }
    out.push_str("];\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_expansion_survives_static_index_generation() {
        let module: ModuleJson = serde_json::from_str(
            r#"{
            "module": "m", "entities": [{
                "kind": "function", "name": "fork", "pub": true,
                "params": [{"kind": "mixed_rest", "name": "thunks", "type_spread": true,
                    "type": {"kind": "func", "params": [], "ret": {"kind": "name", "name": "Rs"}}}]
            }]
        }"#,
        )
        .unwrap();
        let mut rows = Vec::new();
        add_module(&mut rows, &HashMap::new(), &module);
        assert!(render(&rows).contains("...(() -> Rs)"));
        let old: ParamJson = serde_json::from_str(
            r#"{"kind": "mixed_rest", "name": "args", "type": {"kind": "name", "name": "Int"}}"#,
        )
        .unwrap();
        assert!(!old.type_spread);
    }

    #[test]
    fn methods_declare_receivers_unless_static() {
        let module: ModuleJson = serde_json::from_str(
            r#"{
            "module": "m", "entities": [{
                "kind": "class", "name": "Box", "pub": true, "members": [
                    {"kind": "method", "name": "count", "pub": true, "scope": "instance", "params": []},
                    {"kind": "method", "name": "new", "pub": true, "scope": "class", "params": []},
                    {"kind": "method", "name": "make", "pub": true, "scope": "static",
                        "params": [{"kind": "pos", "name": "x"}]}
                ]
            }]
        }"#,
        )
        .unwrap();
        let mut rows = Vec::new();
        add_module(&mut rows, &HashMap::new(), &module);
        let params = |item: &str| -> Vec<String> {
            let row = rows.iter().find(|row| row.item == item).unwrap();
            row.params.iter().map(ParamJson::written).collect()
        };
        assert_eq!(params("Box.count"), ["self"]);
        assert_eq!(params("Box.new"), ["cls"]);
        assert_eq!(params("Box.make"), ["x"]);
        let decorators = |item: &str| {
            rows.iter()
                .find(|row| row.item == item)
                .unwrap()
                .decorators
                .clone()
        };
        assert!(decorators("Box.count").is_empty());
        assert_eq!(decorators("Box.new"), ["class"]);
        assert_eq!(decorators("Box.make"), ["static"]);
    }

    #[test]
    fn one_way_fields_are_indexed_as_accessors() {
        let row = |access: &str| {
            let module: ModuleJson = serde_json::from_str(&format!(
                r#"{{
                "module": "m", "entities": [{{
                    "kind": "class", "name": "C", "pub": true, "members": [{{
                        "kind": "field", "name": "x", "pub": true, "scope": "instance",
                        "access": {access}, "type": {{"kind": "name", "name": "Int"}}
                    }}]
                }}]
            }}"#
            ))
            .unwrap();
            let mut rows = Vec::new();
            add_module(&mut rows, &HashMap::new(), &module);
            let row = rows.pop().unwrap();
            let params: Vec<_> = row.params.iter().map(ParamJson::written).collect();
            (row.kind, row.decorators, params, row.type_)
        };
        let int = Some("Int".to_owned());
        assert_eq!(
            row(r#"["get", "set"]"#),
            ("field", vec![], vec![], int.clone())
        );
        assert_eq!(
            row(r#"["get"]"#),
            (
                "method",
                vec!["getter".to_owned()],
                vec!["self".to_owned()],
                int
            )
        );
        assert_eq!(
            row(r#"["set"]"#),
            (
                "method",
                vec!["setter".to_owned()],
                vec!["self".to_owned(), "value".to_owned()],
                None
            )
        );
    }
}
