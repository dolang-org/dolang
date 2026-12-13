"""mkdocstrings handler for the Do language."""

from __future__ import annotations

import copy
import functools
import html
import io
import json
import os
import re
from pathlib import Path
from typing import Any

# How many parameters a signature keeps once a parameter table repeats them.
MAX_SIGNATURE_PARAMS = 3

ALIAS_LINE_LENGTH = 90
ALIAS_UNION_MEMBERS = 5
ALIAS_SCHEMA_ITEMS = 4

from mkdocstrings._internal.handlers.base import BaseHandler, CollectionError

_SUPERSCRIPT_DIGITS = str.maketrans("0123456789", "⁰¹²³⁴⁵⁶⁷⁸⁹")

# Characters Markdown reads as syntax, escaped in the text of a type
_MARKDOWN_SPECIAL = re.compile(r"([\\`*_\[\]])")


def get_handler(
    *,
    theme: str,
    custom_templates: str | None,
    mdx: Any,
    mdx_config: Any,
    handler_config: dict,
    tool_config: Any,
) -> "DoHandler":
    return DoHandler(
        theme=theme,
        custom_templates=custom_templates,
        mdx=mdx,
        mdx_config=mdx_config,
        handler_config=handler_config,
    )


class DoHandler(BaseHandler):
    name = "do"
    domain = "do"
    fallback_theme = "material"

    def __init__(self, *, handler_config: dict, **kwargs: Any) -> None:
        super().__init__(**kwargs)
        self._global_config = handler_config.get("options", {})
        # Keyed by module name: raw (unannotated) doc_data read from the
        # pre-extracted JSON cache. Every entity/member under a module is
        # documented via its own `::: module.Foo.bar` directive, each
        # triggering a separate `collect()` call -- without this cache, every
        # one of them would re-read and re-parse the same cache file.
        self._doc_cache: dict[str, dict] = {}
        # Keyed by module name, like `_doc_cache`: what the names in the module's
        # types refer to, from the raw nodes alongside its documentation.
        self._type_scopes: dict[str, _TypeScope] = {}

    def get_templates_dir(self, handler: str | None = None) -> Path:
        return Path(__file__).parent / "templates"

    def get_options(self, local_options: dict) -> dict:
        merged = dict(self._global_config)
        merged.update(local_options)
        return merged

    def _load_module(self, cache_dir: Path, module: str) -> dict:
        cached = self._doc_cache.get(module)
        if cached is not None:
            return cached
        cache_file = cache_dir / f"{module}.json"
        if not cache_file.is_file():
            raise CollectionError(f"Doc reference names missing module '{module}'.")
        try:
            # `dolang -m compile extract --doc` nests the cooked documentation
            # projection under "doc" alongside the raw nodes/tokens/diagnostics
            # dump. Types in the former refer to the raw nodes by index.
            extracted = json.loads(cache_file.read_text())
        except json.JSONDecodeError as e:
            raise CollectionError(
                f"doc cache file '{cache_file}' is invalid JSON: {e}"
            ) from e
        cached = extracted["doc"]
        self._doc_cache[module] = cached
        self._type_scopes[module] = _TypeScope(module, extracted.get("nodes", []))
        return cached

    def _resolve_entity(
        self,
        cache_dir: Path,
        module: str,
        entity: dict,
        chain: tuple[tuple[str, str], ...] = (),
    ) -> dict:
        kind = entity.get("kind")
        if kind == "import_module":
            result = copy.deepcopy(entity)
            result["kind"] = "value"
            return result
        if kind != "import_item":
            result = copy.deepcopy(entity)
            result["_doc_source"] = f"{module}.{entity.get('name', '')}"
            # Types are rendered in the module declaring them, which a
            # re-export does not change
            self._load_module(cache_dir, module)
            _render_annotations(result, self._type_scopes[module])
            return result

        key = (module, entity.get("name", ""))
        if key in chain:
            path = " -> ".join(f"{m}.{n}" for m, n in (*chain, key))
            raise CollectionError(f"Cyclic public doc re-export: {path}")
        source_module = entity.get("module", "")
        source_item = entity.get("item", "")
        source = self._load_module(cache_dir, source_module)
        target = _find_entity(source.get("entities", []), [source_item])
        if target is None:
            path = " -> ".join(
                [
                    *(f"{m}.{n}" for m, n in chain),
                    f"{module}.{key[1]}",
                    f"{source_module}.{source_item}",
                ]
            )
            raise CollectionError(f"Unresolved public doc re-export: {path}")
        result = self._resolve_entity(cache_dir, source_module, target, (*chain, key))
        result["name"] = entity.get("name", source_item)
        result["pub"] = entity.get("pub", True)
        if result.get("kind") in ("alias", "family"):
            source_module = result["_doc_source"].rsplit(".", 1)[0]
            _render_annotations(result, self._type_scopes[source_module])
        return result

    def _resolve_entities(
        self, cache_dir: Path, module: str, entities: list[dict]
    ) -> list[dict]:
        resolved = [
            self._resolve_entity(cache_dir, module, entity) for entity in entities
        ]
        aliases = {
            result["_doc_source"]: f"{module}.{source.get('name')}"
            for source, result in zip(entities, resolved)
            if source.get("kind") == "import_item" and "_doc_source" in result
        }
        for entity in resolved:
            _rewrite_doc_refs(entity, aliases)
        return resolved

    def collect(self, identifier: str, options: dict) -> dict:
        """Collect documentation for an identifier.

        Identifier formats:
          - ``module``                      → entire module (all public entities)
          - ``module.sub``                  → sub-module or entity named ``sub``
          - ``module.ClassName``            → a class
          - ``module.function_name``        → a top-level function or value
          - ``module.ClassName.member``     → a class member (method or field)

        Resolution tries the longest module prefix first so that dotted module
        names (e.g. ``_container.dockman``) are preferred over treating the
        last component as an entity name. A prefix is a module if a file for
        it exists in the pre-extracted JSON cache (``DOLANG_DOC_CACHE``) --
        one file per module, named ``<module name>.json``, produced ahead of
        the mkdocs build by the ``dodo mkdocs`` extraction step (see
        ``extract_docs`` in ``dodo.dol``). This handler never runs the
        ``dolang`` extractor itself.
        """
        cache_dir = os.environ.get("DOLANG_DOC_CACHE")
        if not cache_dir:
            raise CollectionError(
                "DOLANG_DOC_CACHE is not set. It must point at the "
                "pre-extracted doc JSON directory produced by the "
                "`dodo mkdocs` build (see extract_docs/with_mkdocs in dodo.dol)."
            )

        # Find the longest dotted prefix of the identifier that names a module.
        parts = identifier.split(".")
        module_name = None
        entity_parts: list[str] = []
        cached = None

        for split in range(len(parts), 0, -1):
            candidate = ".".join(parts[:split])
            cached = self._doc_cache.get(candidate)
            if cached is None:
                cache_file = Path(cache_dir) / f"{candidate}.json"
                if cache_file.is_file():
                    cached = self._load_module(Path(cache_dir), candidate)
            if cached is not None:
                module_name = candidate
                entity_parts = parts[split:]
                break

        if cached is None:
            raise CollectionError(
                f"Could not resolve module for identifier '{identifier}' in "
                f"doc cache '{cache_dir}'."
            )

        doc_data = copy.deepcopy(cached)
        entities = self._resolve_entities(Path(cache_dir), module_name, doc_data.get("entities", []))
        _sort_entities(entities)
        _fold_overloads(entities)

        show_undocumented = options.get("show_undocumented", False)
        if not show_undocumented:
            _strip_undocumented(entities)

        _annotate_params(entities)

        if not entity_parts:
            # Module-level: return all public entities as a synthetic module object.
            _annotate_entities(entities, module_name)
            return {
                "kind": "module",
                "module": module_name,
                "doc": doc_data.get("doc") or "",
                "entities": entities,
                "_identifier": identifier,
                "_module": module_name,
            }

        entity = _find_entity(entities, entity_parts)
        if entity is None:
            raise CollectionError(
                f"Entity '{'.'.join(entity_parts)}' not found in module '{module_name}'"
            )

        entity["_identifier"] = identifier
        entity["_module"] = module_name
        for member in entity.get("members", []):
            member["_identifier"] = f"{identifier}.{member['name']}"
            member["_module"] = module_name
        _assign_anchors(entity.get("members", []))
        entity["_anchor"] = identifier
        return entity

    def render(self, data: dict, options: dict, *, locale: str | None = None) -> str:
        kind = data.get("kind", "function")
        template = self.env.get_template(f"{kind}.html.jinja2")
        if kind == "module":
            return template.render(
                entity=data,
                entities=data.get("entities", []),
                options=options,
            )
        return template.render(entity=data, options=options)


def _annotate_entities(entities: list[dict], module_name: str) -> None:
    """Recursively set ``_identifier`` and ``_module`` on every entity and member."""
    for entity in entities:
        name = entity.get("name", "")
        entity["_identifier"] = f"{module_name}.{name}"
        entity["_module"] = module_name
        for member in entity.get("members", []):
            member["_identifier"] = f"{module_name}.{name}.{member['name']}"
            member["_module"] = module_name
        _assign_anchors(entity.get("members", []))
    _assign_anchors(entities)


def _assign_anchors(entities: list[dict]) -> None:
    """Set ``_anchor``, the heading id, on each entity from its ``_identifier``.

    Overloads share a name, and so an identifier, which links to the first of
    them; sorting keeps them together in source order. Each later one gets an
    anchor of its own so that no heading id is repeated.
    """
    counts: dict[str, int] = {}
    for entity in entities:
        identifier = entity["_identifier"]
        count = counts.get(identifier, 0) + 1
        counts[identifier] = count
        entity["_anchor"] = identifier if count == 1 else f"{identifier}--overload-{count}"


def _fold_overloads(entities: list[dict]) -> None:
    """Document overloaded functions and methods by their overloads alone.

    The overloads are the function's type, not the implementation behind them,
    so it is dropped; its doc comment is kept for any overload that has none of
    its own. Each overload is labeled with its
    position among them, in source order.
    """
    groups: dict[tuple, list[dict]] = {}
    for entity in entities:
        if entity.get("kind") in ("function", "method"):
            key = (entity["kind"], entity.get("name"), entity.get("scope"))
            groups.setdefault(key, []).append(entity)
    dropped: set[int] = set()
    for group in groups.values():
        overloads = [e for e in group if e.get("type_only")]
        if not overloads:
            continue
        impls = [e for e in group if not e.get("type_only")]
        fallback = next((e["doc"] for e in impls if e.get("doc")), None)
        dropped.update(id(e) for e in impls)
        for index, overload in enumerate(overloads, 1):
            if not overload.get("doc") and fallback:
                overload["doc"] = fallback
            if len(overloads) > 1:
                overload["overload"] = {
                    "label": f"overload {index} of {len(overloads)}",
                    # The table of contents takes plain text, so its mark is
                    # written with superscript digits
                    "mark": str(index).translate(_SUPERSCRIPT_DIGITS),
                }
    entities[:] = [e for e in entities if id(e) not in dropped]
    for entity in entities:
        members = entity.get("members")
        if members:
            _fold_overloads(members)


def _sort_entities(entities: list[dict]) -> None:
    """Alphabetize entities and their members in place.

    Declaration order in the source has no documentation value and produces
    pages whose ordering varies file to file; every list a template iterates
    -- a module's types/functions/values, a class's fields/methods -- is
    built by filtering this list while preserving relative order, so sorting
    it once here alphabetizes each of those downstream lists too.
    """
    entities.sort(key=lambda e: (e.get("name") or "").lower())
    for entity in entities:
        members = entity.get("members")
        if members:
            _sort_entities(members)


def _rewrite_doc_refs(entity: dict, aliases: dict[str, str]) -> None:
    """Retarget source-module links to names re-exported by this module.

    This covers the links in doc comments and those in the annotations already
    rendered in the source module's scope.
    """

    def rewrite(text: str) -> str:
        for source, target in aliases.items():
            for open_, close in (("](", ")"), ('identifier="', '"')):
                text = text.replace(f"{open_}{source}{close}", f"{open_}{target}{close}")
                # A member of a re-exported class moves with it
                text = text.replace(f"{open_}{source}.", f"{open_}{target}.")
        return text

    def walk(value):
        if isinstance(value, str):
            return rewrite(value)
        if isinstance(value, list):
            return [walk(item) for item in value]
        if isinstance(value, dict):
            return {key: walk(item) for key, item in value.items()}
        return value

    if aliases:
        entity.update(walk(entity))


def _split_doc(doc: str) -> tuple[str, str]:
    """Split a doc comment into its first paragraph and whatever follows it.

    The first paragraph is what a parameter table can hold; anything past it
    needs room of its own.
    """
    text = (doc or "").strip()
    if not text:
        return "", ""
    head, _, rest = text.partition("\n\n")
    return head.strip(), rest.strip()


def _split_intro(doc: str) -> tuple[str, str]:
    """Split prose before the first Markdown section from those sections."""
    text = (doc or "").strip()
    fence = None
    for match in re.finditer(r"(?m)^.*(?:\n|$)", text):
        line = match.group().rstrip("\r\n")
        marker = re.match(r"^\s*(`{3,}|~{3,})", line)
        if marker:
            run = marker.group(1)
            if fence is None:
                fence = run[0]
            elif run[0] == fence:
                fence = None
        elif fence is None and re.match(r"^#{1,6}(?:\s+|$)", line):
            return text[: match.start()].rstrip(), text[match.start() :].strip()
    return text, ""


class _TypeScope:
    """What the names in one module's types refer to.

    A name in a type gives the index of the raw node it refers to. Only the
    nodes that decide how a name renders are kept: the prelude bindings, the
    classes the module declares at top level, and the items it re-exports.
    """

    def __init__(self, module: str, nodes: list[dict]) -> None:
        self.module = module
        root = next(
            (index for index, node in enumerate(nodes) if node.get("kind") == "Root"),
            None,
        )
        self.targets = {
            index: node
            for index, node in enumerate(nodes)
            if node.get("kind") in ("PreludeItem", "PreludeModule")
            or (
                node.get("kind") in ("Class", "Alias", "Family")
                and node.get("parent") == root
            )
            or (
                node.get("kind") == "ImportItem"
                and node.get("is_pub")
                and node.get("parent") == root
            )
        }

    def name(self, ty: dict) -> tuple[str, str | None]:
        """How to show a possibly dotted name, and what to link it to, if anything.

        A name the module has in scope without importing it -- a prelude binding
        or its own class -- is shown as written, and so is a name it re-exports,
        which is documented as its own. Any other imported name is shown with
        its module, since the page it appears on does not show the import.
        """
        name = ty.get("name", "")
        head, dot, fields = name.partition(".")
        rest = dot + fields
        node = self.targets.get(ty.get("target"))
        kind = node.get("kind") if node else None
        if kind == "PreludeItem":
            return name, f"{node['module']}.{node['item']}{rest}"
        if kind == "PreludeModule":
            return name, f"{node['module']}{rest}"
        if kind in ("Class", "Alias", "Family", "ImportItem"):
            return name, f"{self.module}.{name}"
        if "item" in ty:
            path = f"{ty['module']}.{ty['item']}{rest}"
            return path, path
        if "module" in ty:
            module = ty["module"]
            # `import time` binds the first name of the path, which the type
            # then spells out in full
            path = name if name.startswith(f"{module}.") else f"{module}{rest}"
            return path, path
        # A binder, or a declaration with no page of its own
        return name, None


# How tightly each type form binds, so that it is parenthesized where needed
_BINDS_FUNC, _BINDS_UNION, _BINDS_COMPACT = range(3)

# The sigil that declares each kind of parameter or binder
_SIGILS = {
    "pos": "",
    "key": ":",
    "mixed_rest": "...",
    "pos_rest": "*",
    "key_rest": "**",
    "input": "<",
    "output": ">",
}

# The implicit parameters, which name ambient channels rather than being passed
_IMPLICITS = ("input", "output")

# The sigil a schema item's quantifier is written with
_QUANTS = {
    "opt": "?",
    "star": "*",
    "include": "...",
}


def _written(decl: dict) -> str:
    """A parameter or binder's name as its declaration writes it."""
    return _SIGILS[decl["kind"]] + decl.get("name", "")


def _escape_type_text(text: str) -> str:
    """Escape text for HTML that Markdown will still read.

    Quotes are escaped too: a string constant can reach a heading, whose text
    autorefs copies into the `title` attribute of links to it.
    """
    return _MARKDOWN_SPECIAL.sub(r"\\\1", html.escape(text))


def _render_type(
    ty: dict, scope: _TypeScope, context: int, plain: bool = False,
    *, code: bool = False,
) -> str:
    """Render a type tree in a position binding as tightly as `context`.

    A `plain` rendering is bare text with no links, for a template to escape.
    A `code` rendering is linked HTML inside a preformatted declaration.
    """
    escape = (lambda text: text) if plain else (html.escape if code else _escape_type_text)
    kind = ty.get("kind")
    if kind == "name":
        name, link = scope.name(ty)
        text = escape(name)
        if link and not plain:
            return f'<autoref identifier="{html.escape(link)}" optional>{text}</autoref>'
        return text
    if kind == "const":
        return escape(ty.get("text", ""))
    if kind == "app":
        base = _render_type(ty["base"], scope, _BINDS_COMPACT, plain, code=code)
        args = _render_type_params(ty["args"], scope, plain, code=code)
        rendered = f"{base}[{args}]" if plain or code else f"{base}\\[{args}\\]"
        binding = _BINDS_COMPACT
    elif kind == "schema":
        rendered = f"{{{_render_type_params(ty['params'], scope, plain, code=code)}}}"
        binding = _BINDS_COMPACT
    elif kind == "parens":
        params = _render_type_params(ty["params"], scope, plain, code=code)
        # A lone item without a quantifier would only group without its comma
        items = ty["params"]
        lone = len(items) == 1 and items[0].get("kind") == "pos" and not items[0].get("quant")
        rendered = f"({params},)" if lone else f"({params})"
        binding = _BINDS_COMPACT
    elif kind == "union":
        rendered = " | ".join(
            _render_type(member, scope, _BINDS_COMPACT, plain, code=code) for member in ty["members"]
        )
        binding = _BINDS_UNION
    elif kind == "func" and (lone := _lone_param(ty)):
        # A lone parameter needs no list, but a union must still be grouped
        param = _render_type(lone, scope, _BINDS_COMPACT, plain, code=code)
        ret = _render_type(ty["ret"], scope, _BINDS_FUNC, plain, code=code)
        arrow = "->" if plain else "-&gt;"
        rendered = f"{param} {arrow} {ret}"
        binding = _BINDS_FUNC
    elif kind == "func":
        params = _render_type_params(ty["params"], scope, plain, code=code)
        # The implicits are written among the items, but a list holds at most
        # one of each, so they are rendered after them
        implicits = [
            escape(sigil) + _render_type(ty[key], scope, _BINDS_FUNC, plain, code=code)
            for key, sigil in (("input", "<"), ("output", ">"))
            if ty.get(key)
        ]
        params = ", ".join([p for p in [params, *implicits] if p])
        ret = _render_type(ty["ret"], scope, _BINDS_FUNC, plain, code=code)
        arrow = "->" if plain else "-&gt;"
        rendered = f"({params}) {arrow} {ret}"
        binding = _BINDS_FUNC
    elif kind == "quant":
        # The binders juxtapose with the signature, which binds as a function does
        binders = ", ".join(escape(_binder_text(binder, scope)) for binder in ty["binders"])
        func = _render_type(ty["func"], scope, _BINDS_FUNC, plain, code=code)
        rendered = f"@[{binders}] {func}" if plain or code else f"@\\[{binders}\\] {func}"
        binding = _BINDS_FUNC
    else:
        return ""
    return f"({rendered})" if binding < context else rendered


def _lone_param(ty: dict) -> dict | None:
    """The type of a function type's only parameter, if it can go without `()`.

    That takes one positional item and no input or output. A tuple's own
    parentheses would read as the parameter list, so it keeps the list's.
    """
    if ty.get("input") or ty.get("output") or len(ty["params"]) != 1:
        return None
    param = ty["params"][0]
    if param.get("kind") != "pos" or param.get("quant") or param["type"].get("kind") == "parens":
        return None
    return param["type"]


def _render_type_params(
    params: list[dict], scope: _TypeScope, plain: bool = False, *, code: bool = False,
) -> str:
    escape = (lambda text: text) if plain else (html.escape if code else _escape_type_text)
    rendered = []
    for param in params:
        # A `*` sigil would otherwise read as Markdown emphasis
        text = escape(_QUANTS.get(param.get("quant"), ""))
        if param.get("kind") == "open":
            rendered.append("...")
            continue
        elif param.get("kind") == "any_pos":
            rendered.append(escape("*"))
            continue
        elif param.get("kind") == "any_key":
            text = escape("**")
            if "type" not in param:
                rendered.append(text)
                continue
        elif param.get("kind") == "key" and "key_type" in param:
            # A name must be parenthesized to not be taken as a symbol key
            key_type = param["key_type"]
            key = _render_type(key_type, scope, _BINDS_COMPACT, plain, code=code)
            text += f"({key}): " if key_type.get("kind") == "name" else f"{key}: "
        elif param.get("kind") == "key":
            key = param.get("key", "")
            text += f"{escape(key)}: "
        rendered.append(text + _render_type(param["type"], scope, _BINDS_FUNC, plain, code=code))
    return ", ".join(rendered)


def _layout_schema(ty: dict) -> dict | None:
    """The schema that can be moved out of brackets without reordering arguments."""
    if ty.get("kind") == "schema":
        return ty if ty["params"] else None
    if ty.get("kind") == "app" and ty["args"]:
        last = ty["args"][-1]
        if last.get("kind") == "pos" and last.get("quant") in (None, "include"):
            schema = last["type"]
            if schema.get("kind") == "schema" and schema["params"]:
                return schema
    return None


def _has_schema_application(ty: dict) -> bool:
    if ty.get("kind") == "app":
        return _layout_schema(ty) is not None or any(
            _has_schema_application(arg.get("type") or {}) for arg in ty["args"]
        )
    if ty.get("kind") == "union":
        return any(_has_schema_application(member) for member in ty["members"])
    return False


def _has_docs(ty: dict) -> bool:
    """Whether a schema item or union member within the type is documented.

    Its doc can only be shown as a comment above it, so it needs a line of its own.
    """
    kind = ty.get("kind")
    if kind == "union":
        return any("doc" in member or _has_docs(member) for member in ty["members"])
    if kind in ("schema", "parens", "func"):
        return any(
            "doc" in param or _has_docs(param.get("type") or {})
            for param in ty["params"]
        )
    if kind == "app":
        return any(_has_docs(arg.get("type") or {}) for arg in ty["args"])
    if kind == "quant":
        return _has_docs(ty["func"])
    return False


def _doc_lines(doc: str | None, indent: int, plain: bool) -> list[str]:
    """A schema item's or union member's doc, as the comment written above it."""
    if not doc:
        return []
    start = " " * indent
    return [
        start + ("# " + (line if plain else html.escape(line)) if line else "#")
        for line in doc.split("\n")
    ]


def _alias_layout(ty: dict, scope: _TypeScope, column: int) -> bool:
    schema = _layout_schema(ty)
    union = ty.get("kind") == "union" and bool(ty["members"])
    if not schema and not union:
        return False
    if _has_docs(ty):
        return True
    if column + len(_render_type(ty, scope, _BINDS_COMPACT, plain=True)) > ALIAS_LINE_LENGTH:
        return True
    if union:
        return len(ty["members"]) >= ALIAS_UNION_MEMBERS
    params = schema["params"]
    return len(params) >= ALIAS_SCHEMA_ITEMS or (
        len(params) >= 2
        and any(_has_schema_application(param.get("type") or {}) for param in params)
    )


def _alias_type_lines(
    ty: dict, scope: _TypeScope, prefix: str, indent: int,
    *, plain: bool = False, force: bool = False,
) -> list[str]:
    """Render layout relative to the first token of this type's item.

    HTML changes neither indentation nor layout decisions. Compact fragments
    inside a preformatted declaration need HTML escaping, not Markdown escaping.
    """
    def compact(value: dict, context: int = _BINDS_COMPACT) -> str:
        return _render_type(value, scope, context, plain, code=not plain)

    def column(text: str) -> int:
        return len(text) if plain else len(html.unescape(re.sub(r"<[^>]*>", "", text)))

    if not force and not _alias_layout(ty, scope, column(prefix)):
        return [prefix + compact(ty)]
    if ty.get("kind") == "union":
        lines = [prefix + "$"]
        for member in ty["members"]:
            lines.extend(_doc_lines(member.get("doc"), indent + 2, plain))
            lines.extend(_alias_type_lines(
                member, scope, " " * (indent + 2) + "| ", indent + 4, plain=plain,
            ))
        return lines
    schema = _layout_schema(ty)
    if schema is None:
        return [prefix + compact(ty)]
    head = ""
    if ty["kind"] == "app":
        args = ty["args"][:-1]
        head = compact({**ty, "args": args}) if args else compact(ty["base"])
        head += " ..." if ty["args"][-1].get("quant") == "include" else " "
    return [
        prefix + head + "$",
        *_schema_item_lines(schema["params"], scope, indent, plain),
    ]


def _schema_item_lines(
    params: list[dict], scope: _TypeScope, indent: int, plain: bool,
) -> list[str]:
    """The lines of a vertical schema's items, each with its doc above it."""
    def compact(value: dict, context: int = _BINDS_COMPACT) -> str:
        return _render_type(value, scope, context, plain, code=not plain)

    def column(text: str) -> int:
        return len(text) if plain else len(html.unescape(re.sub(r"<[^>]*>", "", text)))

    lines = []
    for param in params:
        item_indent = indent + 2
        start = " " * item_indent
        lines.extend(_doc_lines(param.get("doc"), item_indent, plain))
        quant = _QUANTS.get(param.get("quant"), "")
        kind = param.get("kind")
        if kind in ("open", "any_pos") or kind == "any_key" and "type" not in param:
            lines.append(start + {"open": "...", "any_pos": "*", "any_key": "**"}[kind])
            continue
        value = param["type"]
        if kind == "key":
            if "key_type" in param:
                key = compact(param["key_type"])
                if param["key_type"].get("kind") == "name":
                    key = f"({key})"
            else:
                key = param["key"] if plain else html.escape(param["key"])
            start += quant + key + ":"
            if value.get("kind") == "union" and _alias_layout(value, scope, column(start) + 1):
                lines.append(start)
                for member in value["members"]:
                    lines.extend(_doc_lines(member.get("doc"), item_indent + 2, plain))
                    lines.extend(_alias_type_lines(
                        member, scope, " " * (item_indent + 2) + "| ",
                        item_indent + 4, plain=plain,
                    ))
                continue
            start += " "
        elif kind == "any_key":
            start += "**"
        elif quant == "...":
            start += quant
        else:
            # A positional item on a line of its own needs no dash, unless it
            # spans lines or would itself read as a dash
            single = _alias_type_lines(value, scope, start + quant, item_indent, plain=plain)
            text = single[0][len(start):]
            if not plain:
                text = html.unescape(re.sub(r"<[^>]*>", "", text))
            if len(single) == 1 and not text.startswith("-"):
                lines.extend(single)
                continue
            # Dash items establish their baseline after `- `, not at the dash.
            start += "- " + quant
            item_indent += 2
            if value.get("kind") == "union" and _alias_layout(value, scope, column(start)):
                for index, member in enumerate(value["members"]):
                    # A comment above the dash documents the item, so the first
                    # member, which shares its line, has no doc of its own
                    if index:
                        lines.extend(_doc_lines(member.get("doc"), item_indent, plain))
                    branch = start + "| " if index == 0 else " " * item_indent + "| "
                    baseline = item_indent + (len(quant) if index == 0 else 0) + 2
                    lines.extend(_alias_type_lines(
                        member, scope, branch, baseline, plain=plain,
                    ))
                continue
        lines.extend(_alias_type_lines(value, scope, start, item_indent, plain=plain))
    return lines


def _family_lines(entity: dict, scope: _TypeScope) -> list[str]:
    """A family's declaration: its head, then each case as it is written.

    A case without `|` is one line: its binders, its items and its result. In a
    run of `|` alternatives, an alternative's first item shares the line of its
    `|`, unless the alternative has binders or the item is documented, and the
    result follows the last alternative on a line of its own. `{}` stands for no
    items.
    """
    lines = ["@match " + html.escape(_declaration_name(entity))]
    for case in entity.get("cases") or []:
        result = None
        if case.get("result"):
            result = _render_type(case["result"], scope, _BINDS_COMPACT, code=True)
        for alt in case["alternatives"]:
            lines.extend(_doc_lines(alt.get("doc"), 2, False))
            binders = alt.get("binders")
            binder_text = None
            if binders:
                text = ", ".join(_binder_text(binder, scope) for binder in binders)
                binder_text = "@[" + html.escape(text) + "]"
            items = _schema_item_lines(alt["params"], scope, 2, False)
            if not alt["bar"]:
                parts = [binder_text] if binder_text else []
                parts.extend(line.strip() for line in items)
                if not items:
                    parts.append("{}")
                if result:
                    parts.append("=&gt; " + result)
                lines.append("  " + " ".join(parts))
                continue
            if binder_text:
                lines.append("  | " + binder_text + ("" if items else " {}"))
            elif not items:
                items = ["  | {}"]
            elif not alt["params"][0].get("doc"):
                items[0] = "  | " + items[0][4:]
            else:
                lines.append("  |")
            lines.extend(items)
        if result and case["alternatives"][-1]["bar"]:
            lines.append("  =&gt; " + result)
    return lines


_AUTOREF_TAG = re.compile(r"(<autoref [^>]*>|</autoref>)")


# A module's declarations are rendered again for each of its entities a page
# documents, so each is highlighted once and its HTML kept
@functools.cache
def _highlight(code: str) -> str:
    """Highlight a declaration rendered as linked HTML, keeping its links.

    The declaration's text, without its tags, is Do source, so the lexer the
    code fences use colours it. Each link then wraps the tokens of its name,
    a token that crosses a link's edge being split there.
    """
    from pygments.formatters import HtmlFormatter
    from pygments.lexers import get_lexer_by_name

    text = ""
    links = []
    for part in _AUTOREF_TAG.split(code):
        if part.startswith("<autoref "):
            links.append([len(text), None, part])
        elif part == "</autoref>":
            links[-1][1] = len(text)
        else:
            text += html.unescape(part)
    # A lexer keeps the payload of the first text it reads, so each
    # declaration needs its own
    lexer = get_lexer_by_name("dolang", stripnl=False, ensurenl=False)
    tokens = list(lexer.get_tokens_unprocessed(text))
    formatter = HtmlFormatter(nowrap=True)

    def segment(start: int, end: int) -> str:
        """The tokens of `text[start:end]`, each cut to that range, as HTML"""
        cut = [
            (ttype, value[max(start - offset, 0):end - offset])
            for offset, ttype, value in tokens
            if offset < end and offset + len(value) > start
        ]
        out = io.StringIO()
        formatter.format(cut, out)
        # The formatter ends the last line with a newline the text may not have
        if text[start:end].endswith("\n"):
            return out.getvalue()
        return out.getvalue().removesuffix("\n")

    rendered = []
    position = 0
    for start, end, tag in links:
        rendered += [segment(position, start), tag, segment(start, end), "</autoref>"]
        position = end
    rendered.append(segment(position, len(text)))
    return "".join(rendered)


def _alias_rows(ty: dict, scope: _TypeScope) -> list[dict] | None:
    """An alias's documented schema items or union members, as table rows.

    A table holds one level of docs, so this applies only where items or
    members are documented and none of their own types are. The schema may be
    the last argument of an applied type, as `BaseDict $` writes it. Each row has the
    item's name as written (`None` for a union member), its type, and its doc.
    """
    kind = ty.get("kind")
    if kind == "union":
        items = ty["members"]
        if not any("doc" in item for item in items) or any(map(_has_docs, items)):
            return None
        return [
            {"name": None, "type": _render_type(item, scope, _BINDS_UNION), "doc": item.get("doc") or ""}
            for item in items
        ]
    schema = _layout_schema(ty)
    if schema is None or not _has_docs(schema):
        return None
    if kind == "app" and any(_has_docs(arg.get("type") or {}) for arg in ty["args"][:-1]):
        return None
    if any(_has_docs(item.get("type") or {}) for item in schema["params"]):
        return None
    rows = []
    for item in schema["params"]:
        quant = _QUANTS.get(item.get("quant"), "")
        kind = item.get("kind")
        if kind in ("open", "any_pos", "any_key"):
            name = {"open": "...", "any_pos": "*", "any_key": "**"}[kind]
        elif kind == "key" and "key_type" in item:
            key = _render_type(item["key_type"], scope, _BINDS_COMPACT, plain=True)
            name = quant + (f"({key})" if item["key_type"].get("kind") == "name" else key)
        elif kind == "key":
            name = quant + item.get("key", "")
        else:
            # A quantifier alone marks a positional item well enough
            name = quant or "-"
        item_ty = item.get("type")
        rows.append({
            "name": name,
            "type": _render_type(item_ty, scope, _BINDS_FUNC) if item_ty else "",
            "doc": item.get("doc") or "",
        })
    return rows


def _schema_head(ty: dict, scope: _TypeScope) -> str:
    """An applied type with its last argument, a schema, elided"""
    base = _render_type(ty["base"], scope, _BINDS_COMPACT)
    args = _render_type_params(ty["args"][:-1], scope)
    schema = ("..." if ty["args"][-1].get("quant") == "include" else "") + "{…}"
    return f"{base}\\[{', '.join(filter(None, [args, schema]))}\\]"


def _binder_text(binder: dict, scope: _TypeScope) -> str:
    """A binder as its declaration writes it, as plain text."""
    text = _written(binder)
    if binder.get("bound"):
        text += " @ " + _render_type(binder["bound"], scope, _BINDS_COMPACT, plain=True)
    if binder.get("default"):
        text += " = " + _render_type(binder["default"], scope, _BINDS_COMPACT, plain=True)
    return text


def _type_html(ty: dict | None, scope: _TypeScope) -> str:
    """Render an annotation, linking the names documented elsewhere.

    The result passes through Markdown, which leaves the tags alone but still
    reads the text between them, so that text is escaped for both. Links are
    optional: a name with no documentation renders as plain text. Like an
    annotation in source, it is a compact type, so a union or function type is
    parenthesized. The result is not wrapped in `<code>`: a type often goes
    inside a larger code span, as in `name @ Type`, so templates add the
    wrapper where a type stands alone.
    """
    if not ty:
        return ""
    return _render_type(ty, scope, _BINDS_COMPACT)


def _render_annotations(entity: dict, scope: _TypeScope) -> None:
    """Render the annotations of an entity and its members, in its module's scope."""
    entity["binder_text"] = [
        _binder_text(binder, scope) for binder in entity.get("binders") or []
    ]
    for param in entity.get("params") or []:
        param["annotation"] = _type_html(param.get("type"), scope)
        if param.get("type_spread") and param["annotation"]:
            param["annotation"] = "..." + param["annotation"]
    if entity.get("kind") in ("function", "method"):
        entity["return_annotation"] = _type_html(entity.get("returns"), scope)
        # A method may narrow its receiver, as `self @ Iter[U]`
        entity["self_annotation"] = _type_html(entity.get("self_type"), scope)
    elif entity.get("kind") == "field":
        entity["annotation"] = _type_html(entity.get("type"), scope)
    elif entity.get("kind") == "alias":
        entity["annotation"] = _type_html(entity.get("type"), scope)
        ty = entity.get("type")
        prefix = f"@let {_declaration_name(entity)} = "
        entity["alias_vertical"] = bool(ty and _alias_layout(ty, scope, len(prefix)))
        entity["alias_rows"] = _alias_rows(ty, scope) if ty else None
        if entity["alias_rows"] is not None:
            entity["alias_kind"] = "union" if ty["kind"] == "union" else "schema"
            if ty["kind"] == "app":
                entity["alias_head"] = _schema_head(ty, scope)
        elif entity["alias_vertical"]:
            entity["alias_declaration"] = _highlight("\n".join(_alias_type_lines(
                ty, scope, html.escape(prefix), 0, force=True,
            )))
    elif entity.get("kind") == "family":
        entity["family_declaration"] = _highlight("\n".join(_family_lines(entity, scope)))
    elif entity.get("kind") == "class":
        supers = entity.get("supers") or []
        entity["super_annotations"] = [
            f"<code>{_type_html(sup, scope)}</code>"
            for sup in supers
            if not sup.get("type_only")
        ]
        entity["protocol_annotations"] = [
            f"<code>{_type_html(sup, scope)}</code>"
            for sup in supers
            if sup.get("type_only")
        ]
    for member in entity.get("members", []):
        _render_annotations(member, scope)


def _slug(name: str) -> str:
    """An anchor-safe form of a parameter name.

    Parameters are written with punctuation that does not belong in a fragment
    identifier -- ``:host``, ``...args``.
    """
    return re.sub(r"[^0-9A-Za-z_]+", "-", name).strip("-")


def _signature(entity: dict, name: str) -> str:
    """The form of a declaration used as its heading, after `name`.

    A parameter table repeats the whole list, so a declaration that renders one
    keeps only its first few required parameters in the heading; spelling out
    a keyword-heavy declaration produces a heading too long to scan or to use
    as a table-of-contents entry.
    """
    # An implicit is not passed, so it has no place in a call-shaped heading
    params = [
        p for p in (entity.get("params") or []) if p.get("kind") not in _IMPLICITS
    ]
    if not params:
        return f"{name}()"
    written = [p["written"] + ("?" if p.get("optional") else "") for p in params]
    if not any(p.get("documented") for p in params):
        return " ".join([name, *written])
    kept: list[str] = []
    for param, text in zip(params, written):
        if len(kept) == MAX_SIGNATURE_PARAMS:
            break
        if not param.get("optional"):
            kept.append(text)
    if len(kept) == len(written):
        return " ".join([name, *kept])
    return " ".join([name, *kept, "…"])


def _declaration_name(entity: dict) -> str:
    """A declaration's name followed by its type binders, as plain text.

    A protocol's name keeps the `@` it is declared with.
    """
    name = entity.get("name", "")
    if entity.get("protocol"):
        name = f"@{name}"
    binders = entity.get("binder_text") or []
    return f"{name}[{', '.join(binders)}]" if binders else name


def _toc_name(entity: dict) -> str:
    """A declaration's name followed by only its binders' names, as plain text.

    The table of contents has little room, so it leaves the bounds and defaults
    to the heading.
    """
    name = entity.get("name", "")
    if entity.get("protocol"):
        name = f"@{name}"
    binders = [_written(binder) for binder in entity.get("binders") or []]
    return f"{name}[{', '.join(binders)}]" if binders else name


def _annotate_params(entities: list[dict]) -> None:
    """Recursively prepare parameters and signatures for rendering."""
    for entity in entities:
        # The extraction format distinguishes an absent comment (`null`) from
        # a present string. Templates operate on Markdown text, so normalize
        # that absence at the rendering boundary.
        entity["doc"] = entity.get("doc") or ""
        # Punctuation is what distinguishes `:args` from `...args`, and it is
        # exactly what a slug drops, so collisions are broken by position.
        seen: set[str] = set()
        for index, param in enumerate(entity.get("params") or []):
            param["doc"] = param.get("doc") or ""
            param["written"] = _written(param)
            short, rest = _split_doc(param["doc"])
            type_ = param.get("annotation", "")
            param["type"] = type_
            param["doc_short"] = short
            param["doc_rest"] = rest
            # A type alone documents a parameter, so it is enough to earn the
            # table -- and the abbreviated signature that comes with it.
            param["documented"] = bool(type_ or short or rest)
            slug = _slug(param["written"]) or f"param{index}"
            if slug in seen:
                slug = f"{slug}-{index}"
            seen.add(slug)
            param["slug"] = slug
        # What a one-line table cell can hold, wherever an entity is listed
        # rather than rendered: the same first paragraph a parameter table takes.
        entity["doc_summary"], _ = _split_doc(entity.get("doc", ""))
        entity["declaration_name"] = _declaration_name(entity)
        entity["toc_name"] = _toc_name(entity)
        if entity.get("kind") in ("function", "method"):
            entity["signature"] = _signature(entity, entity["declaration_name"])
            entity["toc_signature"] = _signature(entity, entity["toc_name"])
            entity["return_type"] = entity.get("return_annotation", "")
            entity["doc_intro"], entity["doc_sections"] = _split_intro(entity["doc"])
        elif entity.get("kind") == "field":
            entity["type"] = entity.get("annotation", "")
            entity["doc"] = entity["doc"].strip()
            # A setter declared first still reads as `[get, set]`
            access = entity.get("access") or []
            entity["access"] = [a for a in ("get", "set") if a in access]
        _annotate_params(entity.get("members", []))


def _strip_undocumented(entities: list[dict]) -> None:
    """Remove undocumented members from classes and undocumented top-level entities."""
    for entity in entities:
        if "members" in entity:
            entity["members"] = [
                m for m in entity["members"] if m.get("doc")
            ]
    entities[:] = [e for e in entities if e.get("doc") or e.get("members")]


def _find_entity(entities: list[dict], parts: list[str]) -> dict | None:
    """Find an entity by name parts, e.g. ``['MyClass']`` or ``['MyClass', 'method']``."""
    if not parts:
        return None
    top_name = parts[0]
    for entity in entities:
        if entity.get("name") == top_name:
            if len(parts) == 1:
                return entity
            return _find_entity(entity.get("members", []), parts[1:])
    return None
