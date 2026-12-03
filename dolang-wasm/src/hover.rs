//! What hover shows at a position, as data for the page to render.
//!
//! The playground's one unit is a script, and every other is a bundled
//! typelib, so a declaration found in one is left as a key into the doc index
//! the page loads. Signatures are returned in parts, since how one is laid out
//! is up to the page.
use dolang::compile::{Unit, UnitId, typeck};
use dolang_ide::{Declaration, Reference, TypeLine};
use dolang_util::utf16::Offsets;
use serde::Serialize;

/// What a check concluded about the unit
pub(crate) struct Checked {
    pub(crate) unit: UnitId,
    /// The unit's module name in the check, absent for a script, as the
    /// source is
    pub(crate) name: Option<String>,
    pub(crate) analysis: typeck::Analysis,
}

impl Checked {
    /// The check as `dolang_ide` takes it, `unit` being the source's unit,
    /// the only module with one
    pub(crate) fn ide<'a>(
        &'a self,
        unit: &'a Unit<'static>,
    ) -> dolang_ide::Checked<'a, impl Fn(Option<&str>) -> Option<(&'a Unit<'a>, ())>> {
        dolang_ide::Checked {
            analysis: &self.analysis,
            unit: self.unit,
            name: self.name.as_deref(),
            resolve: move |module: Option<&str>| {
                (module == self.name.as_deref()).then_some((unit, ()))
            },
        }
    }
}

/// What hover shows at a position. Offsets are UTF-16.
#[derive(Debug, Serialize)]
pub(crate) struct Hover {
    /// The reference under the position, or else the checked node's span
    pub from: usize,
    pub to: usize,
    /// What the check concluded there, empty before a check
    pub types: Vec<TypeLine>,
    /// The declarations named there
    pub declarations: Vec<Declaration>,
    /// Whether every declaration in the source found by the check was
    /// described. A bundled key the page has no docs for isn't either.
    pub complete: bool,
}

/// A token naming a declaration, by UTF-16 offsets
#[derive(Debug, Serialize)]
pub(crate) struct Occurrence {
    pub from: usize,
    pub to: usize,
    /// Whether it's the name the declaration binds, as a `let` or a
    /// parameter does, which is the only write one unit can be sure of
    pub write: bool,
}

/// Every token naming the declaration that the token under the UTF-16
/// offset `pos` names, its own name included, in source order. Nothing there
/// names a declaration if it's empty.
pub(crate) fn occurrences(
    unit: &Unit<'_>,
    offsets: &Offsets,
    refs: &[Reference],
    pos: usize,
) -> Vec<Occurrence> {
    let start = offsets.byte(pos);
    let at = unit.locate(start..start);
    let Some(id) = dolang_ide::reference_at(unit, refs, at).map(|reference| reference.id) else {
        return Vec::new();
    };
    let definition = unit
        .node(id)
        .and_then(|node| node.definition())
        .map(|span| unit.byte_range(span));
    refs.iter()
        .filter(|reference| reference.id == id)
        .map(|reference| {
            let range = unit.byte_range(reference.span);
            Occurrence {
                from: offsets.utf16(range.start),
                to: offsets.utf16(range.end),
                write: definition == Some(range),
            }
        })
        .collect()
}

/// What hover shows of `unit` at the UTF-16 offsets `from` to `to`: a
/// position when they're equal, else the innermost node containing the range.
pub(crate) fn hover(
    unit: &Unit<'static>,
    offsets: &Offsets,
    refs: &[Reference],
    checked: Option<&Checked>,
    from: usize,
    to: usize,
) -> Option<Hover> {
    let (start, end) = (offsets.byte(from), offsets.byte(to));
    if end < start {
        return None;
    }
    let at = unit.locate(start..end);
    let checked = checked.map(|checked| checked.ide(unit));
    let hover = dolang_ide::hover(unit, refs, checked.as_ref(), at, |declared| vec![declared])?;
    let range = unit.byte_range(hover.span);
    Some(Hover {
        from: offsets.utf16(range.start),
        to: offsets.utf16(range.end),
        types: hover.types,
        declarations: hover.declarations,
        complete: hover.complete,
    })
}
