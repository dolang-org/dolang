//! Stand-ins for interactive scopes in the browser, which has no terminal for
//! indicatif to draw on. Every scope there is plain, so these types are
//! uninhabited, and the code that dispatches on them compiles unchanged.

use std::{rc::Rc, time::Duration};

use dolang::runtime::{Result, Strand};

use super::ShowOptions;
use crate::progress::style::{Style, Units};

pub(super) enum Scope {}

impl Scope {
    /// Opens no scope: the browser has no terminal.
    pub(super) fn open(_strand: &mut Strand<'_, '_>, _style: &Style) -> Option<Rc<Self>> {
        None
    }

    pub(super) fn is_open(&self) -> bool {
        match *self {}
    }

    pub(super) async fn run<'v, 's>(
        &self,
        _strand: &mut Strand<'v, 's>,
        _f: impl AsyncFnOnce(&mut Strand<'v, 's>) -> Result<'v, 's, ()>,
    ) -> Result<'v, 's, ()> {
        match *self {}
    }

    pub(super) fn show<'v, 's>(
        self: &Rc<Self>,
        _strand: &mut Strand<'v, 's>,
        _depth: u16,
        _parent_id: u64,
        _options: &ShowOptions,
        _tick: Duration,
    ) -> Result<'v, 's, Bar> {
        match **self {}
    }
}

pub(crate) enum SharedBar {}

impl SharedBar {
    pub(crate) fn inc(&self, _n: u64) {
        match *self {}
    }
}

#[derive(Clone)]
pub(super) enum Bar {}

impl Bar {
    pub(super) fn id(&self) -> u64 {
        match *self {}
    }

    pub(super) fn prefix(&self) -> String {
        match *self {}
    }

    pub(super) fn set_prefix(&self, _prefix: String) {
        match *self {}
    }

    pub(super) fn message(&self) -> String {
        match *self {}
    }

    pub(super) fn set_message(&self, _message: String) {
        match *self {}
    }

    pub(super) fn length(&self) -> Option<u64> {
        match *self {}
    }

    pub(super) fn position(&self) -> u64 {
        match *self {}
    }

    pub(super) fn inc(&self, _n: u64) {
        match *self {}
    }

    pub(super) fn dec(&self, _n: u64) {
        match *self {}
    }

    pub(super) fn shared(&self) -> SharedBar {
        match *self {}
    }

    pub(super) fn set_total(&self, _total: Option<u64>) {
        match *self {}
    }

    pub(super) fn set_units(&self, _units: Option<Units>) {
        match *self {}
    }

    pub(super) fn set_position(&self, _pos: u64, _first: bool) {
        match *self {}
    }

    pub(super) fn finish(&self) {
        match *self {}
    }
}
