//! Stand-ins for the parts of `net` a platform doesn't have: the types exist,
//! and every function that would open something raises.

/// Defines native types with no members, all in one module.
macro_rules! types {
    ($module:literal, $($name:ident: $super:expr),+ $(,)?) => {
        $(
            pub(crate) struct $name;

            impl<'v> ::dolang::runtime::Object<'v> for $name {
                const NAME: &'v str = stringify!($name);
                const MODULE: &'v str = $module;
                type Annex = ();
                type Type = ();
                type TypeAnnex = ();

                fn build<'a>(
                    builder: ::dolang::runtime::object::TypeBuilder<'v, 'a, Self>,
                ) -> ::dolang::runtime::object::TypeBuilder<'v, 'a, Self> {
                    match $super {
                        Some(supertype) => builder.supertype(supertype),
                        None => builder,
                    }
                }
            }
        )+
    };
}

pub(crate) use types;
