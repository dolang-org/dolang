use dolang::runtime::{
    AllocExt, Error, Result, State, Strand, Value, unpack, value::View, vm::Register,
};
use subtle::ConstantTimeEq;

use crate::crypto::global::Global;

fn as_bytes_vec<'v, 's>(strand: &mut Strand<'v, 's>, value: &Value<'v>) -> Result<'v, 's, Vec<u8>> {
    match value.view(strand.vm()) {
        View::Str(s) => Ok(strand.access(|x| s.as_str(x).as_bytes().to_vec())),
        View::Bin(b) => Ok(b.to_vec()),
        _ => Err(Error::type_error(strand, "expected Str or Bin")),
    }
}

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    builder
        .module("crypto")
        .function("constant_time_eq", async move |strand, args, out| {
            unpack!(strand, args => a, b);
            let eq = match (a.view(strand.vm()), b.view(strand.vm())) {
                (View::Str(a), View::Str(b)) => strand
                    .access(|x| bool::from(a.as_str(x).as_bytes().ct_eq(b.as_str(x).as_bytes()))),
                (View::Bin(a), View::Bin(b)) => {
                    strand.access(|x| bool::from(a.as_slice(x).ct_eq(b.as_slice(x))))
                }
                (View::Str(a), View::Bin(b)) => {
                    strand.access(|x| bool::from(a.as_str(x).as_bytes().ct_eq(b.as_slice(x))))
                }
                (View::Bin(a), View::Str(b)) => {
                    strand.access(|x| bool::from(a.as_slice(x).ct_eq(b.as_str(x).as_bytes())))
                }
                _ => {
                    // Validate both arguments to give a clear TypeError.
                    let _ = as_bytes_vec(strand, &a)?;
                    let _ = as_bytes_vec(strand, &b)?;
                    unreachable!()
                }
            };
            strand.store(out, eq);
            Ok(())
        })
        .commit();

    builder
        .module("crypto.ed25519")
        .value("PublicKey", global.types.ed25519_public_key)
        .value("PrivateKey", global.types.ed25519_private_key)
        .commit();
}
