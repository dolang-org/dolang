use dolang::runtime::{State, unpack, vm::Register};

use crate::net::{addr, global::Global, sock_addr, tcp, unix, windows};

pub(crate) fn configure_vm<'v>(builder: &mut Register<'v>, global: State<'v, Global<'v>>) {
    let module = builder
        .module("net")
        .value("IpAddr", global.types.ip)
        .value("Ip4Addr", global.types.ip4)
        .value("Ip6Addr", global.types.ip6)
        .value("SockAddr", global.types.sock)
        .value("Stream", global.types.stream)
        .value("ResolveError", global.types.resolve_error)
        .function("ip_addr", async move |strand, args, out| {
            unpack!(strand, args => value);
            let addr = addr::coerce(global, strand, &value)?;
            addr::create_with_global(global, strand, addr, out);
            Ok(())
        })
        .function("sock_addr", async move |strand, args, out| {
            unpack!(strand, args => value);
            sock_addr::coerce(global, strand, &value, out)
        });
    tcp::configure(module, global).commit();
    unix::configure(builder.module("net.unix"), global).commit();
    windows::configure(builder.module("net.windows"), global).commit();
}
