//! Structural traversal and De Bruijn / rigid rewriters.

use std::{convert::Infallible, ops::ControlFlow};

use rustc_hash::{FxHashMap, FxHashSet};

use super::{Binder, BoundRef, Database, DeclId, DeclKind, Escape, RemovedBinder, Type, TypeId};

impl Database {
    /// Visit each `(node, enclosing-group count)` once, without exposing
    /// declarations, until a visit breaks with a value.
    pub(crate) fn walk<B>(
        &self,
        root: TypeId,
        mut visit: impl FnMut(TypeId, u32) -> ControlFlow<B>,
    ) -> ControlFlow<B> {
        let mut broke = None;
        let _ = self.walk_each(root, &mut |id, depth| {
            visit(id, depth).map_break(|value| broke = Some(value))
        });
        match broke {
            Some(value) => ControlFlow::Break(value),
            None => ControlFlow::Continue(()),
        }
    }

    /// [`Database::walk`], not monomorphized for each visitor
    fn walk_each(
        &self,
        root: TypeId,
        visit: &mut dyn FnMut(TypeId, u32) -> ControlFlow<()>,
    ) -> ControlFlow<()> {
        let mut pending = vec![(root, 0u32)];
        let mut seen = FxHashSet::default();
        while let Some((id, depth)) = pending.pop() {
            if !seen.insert((id, depth)) {
                continue;
            }
            visit(id, depth)?;
            self.ty(id).visit_children(|child, groups| {
                pending.push((
                    child,
                    depth.checked_add(groups).expect("type nesting too deep"),
                ));
            });
        }
        ControlFlow::Continue(())
    }

    /// Depth-tracked memoized folder over a type tree. When `only_open` is set,
    /// subtrees with `open_groups(id) <= cutoff` are skipped untouched. `rewrite`
    /// returns `Ok(Some(id))` to replace a node without recursing into its
    /// children, or `Ok(None)` to rebuild it if any child changes.
    fn fold_at_depth<E>(
        &self,
        root: TypeId,
        cutoff: u32,
        only_open: bool,
        memo: &mut FxHashMap<(TypeId, u32), TypeId>,
        rewrite: &mut impl FnMut(TypeId, &Type, u32) -> Result<Option<TypeId>, E>,
    ) -> Result<TypeId, E> {
        if only_open && self.open_groups(root) <= cutoff {
            return Ok(root);
        }
        if let Some(&result) = memo.get(&(root, cutoff)) {
            return Ok(result);
        }
        let ty = self.ty(root);
        let result = if let Some(replaced) = rewrite(root, ty, cutoff)? {
            replaced
        } else {
            let mut changed = false;
            let mapped = ty.map_children(|child, groups| {
                let next = self.fold_at_depth(
                    child,
                    cutoff.checked_add(groups).expect("binder cutoff overflow"),
                    only_open,
                    memo,
                    rewrite,
                )?;
                changed |= next != child;
                Ok(next)
            })?;
            if changed { self.intern(mapped) } else { root }
        };
        memo.insert((root, cutoff), result);
        Ok(result)
    }

    /// Insert groups at `cutoff` (positive amount), or remove groups beginning
    /// there (negative amount). References to removed groups are an error.
    /// Locally bound references beneath quantifiers are never shifted.
    pub(crate) fn shift(
        &self,
        root: TypeId,
        cutoff: u16,
        amount: i32,
    ) -> Result<TypeId, RemovedBinder> {
        let cutoff = u32::from(cutoff);
        if amount == 0 || self.open_groups(root) <= cutoff {
            return Ok(root);
        }
        self.fold_at_depth(
            root,
            cutoff,
            true,
            &mut FxHashMap::default(),
            &mut |id, ty, cutoff| {
                let Type::Bound { reference, kind } = *ty else {
                    return Ok(None);
                };
                let depth = u32::from(reference.depth);
                if depth < cutoff {
                    return Ok(Some(id));
                }
                let shifted = i64::from(depth) + i64::from(amount);
                if shifted < i64::from(cutoff) {
                    return Err(RemovedBinder(reference));
                }
                Ok(Some(self.intern(Type::Bound {
                    reference: BoundRef {
                        depth: shifted.try_into().expect("binder depth overflow"),
                        ..reference
                    },
                    kind,
                })))
            },
        )
    }

    /// `root` with each occurrence of `from` replaced by `to`. All three are
    /// closed (see [`Self::open_groups`]), so an occurrence means the same at
    /// any depth.
    pub(crate) fn replace_closed(&self, root: TypeId, from: TypeId, to: TypeId) -> TypeId {
        debug_assert!([root, from, to].iter().all(|&ty| self.open_groups(ty) == 0));
        self.replace_closed_inner(root, from, to, &mut FxHashMap::default())
    }

    fn replace_closed_inner(
        &self,
        id: TypeId,
        from: TypeId,
        to: TypeId,
        memo: &mut FxHashMap<TypeId, TypeId>,
    ) -> TypeId {
        if id == from {
            return to;
        }
        if let Some(&replaced) = memo.get(&id) {
            return replaced;
        }
        let Ok(mapped) = self.ty(id).map_children(|child, _| {
            Ok::<_, Infallible>(self.replace_closed_inner(child, from, to, memo))
        });
        let replaced = match mapped == *self.ty(id) {
            true => id,
            false => self.intern(mapped),
        };
        memo.insert(id, replaced);
        replaced
    }

    /// Replace the references to the group a closed type is interpreted in, as a
    /// declaration's binder bounds, defaults and body are, with `args`. The result
    /// is interpreted where `args` are.
    pub(crate) fn substitute(&self, root: TypeId, args: &[TypeId]) -> TypeId {
        self.substitute_group(root, args, false)
    }

    /// Replace the references to the innermost group of an open type, as a
    /// mapping's pattern is, with `items`, interpreted where the type is. The
    /// result is interpreted where `items` are: the groups outside the replaced one
    /// are one nearer.
    pub(crate) fn instantiate(&self, root: TypeId, items: &[TypeId]) -> TypeId {
        self.substitute_group(root, items, true)
    }

    /// Replace the references to the group at depth 0 with `args`. References
    /// beyond it are an error, unless `open` makes them one group nearer.
    fn substitute_group(&self, root: TypeId, args: &[TypeId], open: bool) -> TypeId {
        if self.open_groups(root) == 0 {
            return root;
        }
        let Ok(result) = self.fold_at_depth(
            root,
            0,
            true,
            &mut FxHashMap::default(),
            &mut |id, ty, cutoff| {
                let Type::Bound { reference, kind } = *ty else {
                    return Ok::<_, Infallible>(None);
                };
                let depth = u32::from(reference.depth);
                if depth < cutoff {
                    Ok(Some(id))
                } else if depth > cutoff {
                    assert!(open, "reference beyond a closed type's group");
                    Ok(Some(self.intern(Type::Bound {
                        reference: BoundRef {
                            depth: reference.depth - 1,
                            ..reference
                        },
                        kind,
                    })))
                } else {
                    let arg = args[usize::from(reference.slot)];
                    self.expect_kind(arg, kind);
                    let cutoff = u16::try_from(cutoff).expect("binder depth overflow");
                    Ok(Some(
                        self.shift(arg, 0, i32::from(cutoff))
                            .expect("inserting groups removes none"),
                    ))
                }
            },
        );
        result
    }

    /// Split the first `count` binders off a quantified type's group. The result is
    /// quantified over the rest, and is interpreted where a group of the first
    /// `count` binders is, so viewing it where they are bound applies them. A method,
    /// lifted over its class's binders, is applied to a class's arguments this way.
    pub(crate) fn split(&self, ty: TypeId, count: usize) -> TypeId {
        if count == 0 {
            return ty;
        }
        if let Some(&split) = self.splits.borrow().get(&(ty, count)) {
            return split;
        }
        let split = self.split_uncached(ty, count);
        self.splits.borrow_mut().insert((ty, count), split);
        split
    }

    /// [`Self::split`], computed afresh
    fn split_uncached(&self, ty: TypeId, count: usize) -> TypeId {
        let Type::Quantified { binders, body } = self.ty(ty) else {
            panic!("splitting binders off a type without them")
        };
        assert!(count <= binders.len(), "splitting off too many binders");
        let rest = &binders[count..];
        let outer = usize::from(!rest.is_empty());
        let args: Vec<_> = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                let reference = if slot < count {
                    BoundRef::new(outer, slot)
                } else {
                    BoundRef::new(0, slot - count)
                };
                self.intern(Type::Bound {
                    reference,
                    kind: binder.kind,
                })
            })
            .collect();
        let body = self.substitute(*body, &args);
        if rest.is_empty() {
            return body;
        }
        let binders = rest
            .iter()
            .map(|binder| Binder {
                bound: binder.bound.map(|bound| self.substitute(bound, &args)),
                default: binder
                    .default
                    .map(|default| self.substitute(default, &args)),
                ..binder.clone()
            })
            .collect();
        self.intern(Type::Quantified { binders, body })
    }

    /// Quantify a type interpreted where a group of `outer` is over that group,
    /// undoing [`Self::split`]: a type quantified over its own binders is
    /// quantified over `outer` followed by them.
    pub(crate) fn merge_groups(&self, outer: &[Binder], ty: TypeId) -> TypeId {
        if outer.is_empty() {
            return ty;
        }
        let Type::Quantified { binders, body } = self.ty(ty) else {
            return self.intern(Type::Quantified {
                binders: outer.iter().cloned().collect(),
                body: ty,
            });
        };
        // The inner group's bounds, defaults and body see it at depth 0 and the
        // outer group at depth 1
        let count = u16::try_from(outer.len()).expect("binder slot overflow");
        let mut memo = FxHashMap::default();
        let mut merge = |ty| {
            let Ok(result) = self.fold_at_depth(ty, 0, true, &mut memo, &mut |id, ty, cutoff| {
                let Type::Bound { reference, kind } = *ty else {
                    return Ok::<_, Infallible>(None);
                };
                let depth = u32::from(reference.depth);
                if depth < cutoff {
                    return Ok(Some(id));
                }
                let reference = if depth == cutoff {
                    BoundRef {
                        slot: reference.slot + count,
                        ..reference
                    }
                } else {
                    BoundRef {
                        depth: reference.depth - 1,
                        ..reference
                    }
                };
                Ok(Some(self.intern(Type::Bound { reference, kind })))
            });
            result
        };
        let inner: Vec<_> = binders
            .iter()
            .map(|binder| Binder {
                bound: binder.bound.map(&mut merge),
                default: binder.default.map(&mut merge),
                ..binder.clone()
            })
            .collect();
        let body = merge(*body);
        self.intern(Type::Quantified {
            binders: outer.iter().cloned().chain(inner).collect(),
            body,
        })
    }

    /// The rigids of a declaration's binders, in slot order. Substituting them for
    /// its group gives the declaration as checked.
    pub(crate) fn rigids(&self, decl: DeclId) -> Vec<TypeId> {
        let declaration = self.declaration(decl);
        // An alias without binders may be of a quantified type
        let alias = declaration.binders.is_empty() && declaration.source.kind == DeclKind::Alias;
        let (false, Type::Quantified { binders, .. }) = (alias, self.ty(declaration.ty)) else {
            return Vec::new();
        };
        binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| {
                self.intern(Type::Rigid {
                    decl,
                    slot: slot.try_into().expect("binder slot overflow"),
                    kind: binder.kind,
                })
            })
            .collect()
    }

    /// Replace `decl`'s rigids with references to its group, undoing [`Self::substitute`]
    /// with [`Self::rigids`]. Another declaration's rigid has escaped its check.
    pub(crate) fn abstract_rigids(&self, root: TypeId, decl: DeclId) -> Result<TypeId, Escape> {
        self.fold_at_depth(
            root,
            0,
            false,
            &mut FxHashMap::default(),
            &mut |id, ty, cutoff| {
                let Type::Rigid {
                    decl: owner,
                    slot,
                    kind,
                } = *ty
                else {
                    return Ok(None);
                };
                if owner != decl {
                    return Err(Escape(id));
                }
                Ok(Some(self.intern(Type::Bound {
                    reference: BoundRef {
                        depth: cutoff.try_into().expect("binder depth overflow"),
                        slot,
                    },
                    kind,
                })))
            },
        )
    }

    /// Quantify `body`, a type `decl` was checked with, over the `count` binders
    /// of its group that follow the first `outer.len()`, which `outer` stands for
    /// in their bounds and defaults. Its rigids for those binders become
    /// references to the new group, and what `body` refers to outside itself is
    /// one group further. Any other rigid stays.
    pub(crate) fn quantify_rigids(
        &self,
        body: TypeId,
        decl: DeclId,
        outer: &[TypeId],
        count: usize,
    ) -> TypeId {
        let Type::Quantified { binders, .. } = self.ty(self.declaration(decl).ty) else {
            panic!("quantifying over a declaration without binders")
        };
        let first = outer.len();
        let args: Vec<TypeId> = binders
            .iter()
            .enumerate()
            .map(|(slot, binder)| match slot.checked_sub(first) {
                None => outer[slot],
                Some(own) if own < count => self.intern(Type::Bound {
                    reference: BoundRef::new(0, own),
                    kind: binder.kind,
                }),
                // A later binder isn't in scope of an earlier one
                Some(_) => self.unknown_of(binder.kind),
            })
            .collect();
        let binders = binders[first..first + count]
            .iter()
            .map(|binder| Binder {
                bound: binder.bound.map(|bound| self.substitute(bound, &args)),
                default: binder
                    .default
                    .map(|default| self.substitute(default, &args)),
                ..binder.clone()
            })
            .collect();
        let body = self
            .shift(body, 0, 1)
            .expect("inserting groups removes none");
        let range = first..first + count;
        let Ok(body) = self.fold_at_depth(
            body,
            0,
            false,
            &mut FxHashMap::default(),
            &mut |_, ty, cutoff| {
                let Type::Rigid {
                    decl: owner,
                    slot,
                    kind,
                } = *ty
                else {
                    return Ok::<_, Infallible>(None);
                };
                if owner == decl && range.contains(&usize::from(slot)) {
                    Ok(Some(
                        self.intern(Type::Bound {
                            reference: BoundRef {
                                depth: cutoff.try_into().expect("binder depth overflow"),
                                slot: (usize::from(slot) - range.start)
                                    .try_into()
                                    .expect("binder slot overflow"),
                            },
                            kind,
                        }),
                    ))
                } else {
                    Ok(None)
                }
            },
        );
        self.intern(Type::Quantified { binders, body })
    }
}
