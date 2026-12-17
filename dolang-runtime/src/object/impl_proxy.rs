//! `impl(C)`: a type's instance methods, reached without dispatching on an instance

use std::ops::ControlFlow;

use crate::{
    arg::Args,
    error::{Error, Result},
    gc::{self, arena::Visit},
    object::{
        BoundMethod,
        class::ClassEntry,
        protocol::{
            Inspect, MemberKind, Protocol, Recv, is_special_mcall, is_universal_member, members,
        },
    },
    strand::Strand,
    sym::{self, Sym},
    value::{Slot, TypeObject, Value},
    vm::{AllocExt, Vm},
};

/// What `impl(C)` returns: a proxy whose members are `C`'s instance methods,
/// unbound. Calling one runs `C`'s implementation on the instance passed first,
/// without dispatching on it.
pub(crate) struct ImplProxy<'v> {
    class: Value<'v>,
}

impl<'v> ImplProxy<'v> {
    /// The proxy of the type object `class`'s instance methods
    pub(crate) fn create(strand: &mut Strand<'v, '_>, class: &Value<'v>, out: Slot<'v, '_>) {
        let embryo = strand.vm().builtin_types().impl_proxy.embryo(strand);
        // SAFETY: the proxy is allocated; the class, rooted by the caller, is copied
        // straight into its payload
        let class = unsafe { class.dup() };
        embryo.finish_imm(strand, ImplProxy { class }, out);
    }
}

unsafe impl<'v> gc::ImmState for ImplProxy<'v> {
    const CYCLIC: bool = true;
}

impl<'v> gc::Annex for ImplProxy<'v> {
    fn accept(&self, visit: &mut dyn Visit) -> ControlFlow<()> {
        self.class.accept(visit)
    }
}

pub(crate) type ImplProxyObj<'v> = gc::Imm<ImplProxy<'v>>;

impl<'v> Protocol<'v> for ImplProxyObj<'v> {
    const NATIVE_FRAMES: bool = false;
    // A special method called by name is the class's, as any other is
    const SPECIAL_MCALL: bool = false;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().impl_type)
    }

    fn op_display<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn crate::value::fmt::Format<'v>,
    ) -> Result<'v, 's, ()> {
        crate::fmt!(strand, w, "impl(")?;
        this.get().class.display(strand, w)?;
        crate::fmt!(strand, w, ")")
    }

    fn op_debug<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        w: &mut dyn crate::value::fmt::Format<'v>,
    ) -> Result<'v, 's, ()> {
        Self::op_display(this, strand, w)
    }

    async fn op_mcall<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        method: Sym<'v, 'a>,
        args: Args<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        this.get().class.op_tcall(strand, method, args, out).await
    }

    /// The unbound method: a Do class's own function, or else a method bound to the
    /// proxy, whose call takes the instance first. `(get)` and `(set)` are always
    /// bound to the proxy, since their call accesses the field by name, reaching a
    /// class's own only as the fallback.
    fn op_get<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        field: Sym<'v, 'a>,
        out: Slot<'v, 'a>,
    ) -> Result<'v, 's, ()> {
        let class = &this.get().class;
        if matches!(field.tag(), sym::GET_METHOD | sym::SET_METHOD) {
            BoundMethod::create(strand, &this, field, out);
            return Ok(());
        }
        let any = is_universal_member(field) || is_special_mcall(field.tag());
        let found = match class.downcast_ref(strand.builtin_types().class_object) {
            Some(object) => match object.annex().entry(field) {
                Some(ClassEntry::Method(function)) => {
                    strand.store(out, function);
                    return Ok(());
                }
                Some(
                    ClassEntry::Abstract(_, MemberKind::Method)
                    | ClassEntry::Delegate(_, MemberKind::Method),
                ) => true,
                Some(_) => false,
                None => any,
            },
            None => {
                any || field.tag() == sym::INIT_METHOD
                    || class.op_inspect(strand.vm()).is_none_or(|inspect| {
                        inspect
                            .members
                            .iter()
                            .any(|member| member.sym == field && member.kind == MemberKind::Method)
                    })
            }
        };
        if !found {
            return Err(Error::field(strand, field));
        }
        BoundMethod::create(strand, &this, field, out);
        Ok(())
    }
}

/// The type of `impl(C)`'s proxy, `std.Impl`
pub(crate) struct ImplType;

unsafe impl gc::ImmState for ImplType {
    const CYCLIC: bool = false;
}

impl gc::Annex for ImplType {
    fn accept(&self, _visit: &mut dyn Visit) -> ControlFlow<()> {
        ControlFlow::Continue(())
    }
}

pub(crate) type ImplTypeObj = gc::Imm<ImplType>;

impl<'v> Protocol<'v> for ImplTypeObj {
    const MODULE: &'v str = "std";
    const NAME: &'v str = "Impl";
    const TYPE_OBJECT: bool = true;

    fn op_type<'a, 's>(
        _this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        out: Slot<'v, 'a>,
    ) {
        strand.store(out, &strand.singletons().type_obj)
    }

    fn op_subtype<'a, 's>(
        this: Recv<'v, 'a, Self>,
        strand: &'a mut Strand<'v, 's>,
        supertype: &Value<'v>,
    ) -> bool {
        supertype.eq(strand, &this).unwrap_or(false)
            || supertype.eq(strand, TypeObject::Value).unwrap_or(false)
    }

    // Final; `impl` makes its instances
    fn op_inspect<'a>(_this: Recv<'v, 'a, Self>, _vm: &Vm<'v>) -> Option<Inspect<'v, 'a>> {
        Some(Inspect {
            is_abstract: false,
            is_final: true,
            is_mixable: false,
            members: members![..Value],
            type_members: &[],
        })
    }
}

/// `impl cls`: the proxy of a type object's instance methods
pub(crate) fn impl_of<'v, 's>(
    strand: &mut Strand<'v, 's>,
    class: &Value<'v>,
    out: Slot<'v, '_>,
) -> Result<'v, 's, ()> {
    if !class.is_instance_of(strand, &strand.singletons().type_obj) {
        return Err(Error::type_error(strand, "expected a type"));
    }
    ImplProxy::create(strand, class, out);
    Ok(())
}
