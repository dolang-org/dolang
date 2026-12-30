use std::collections::HashMap;

use dolang::runtime::{
    Sym, Type,
    value::TypeObject,
    vm::{Register, StateTag},
};
use reqwest::Method;

use crate::http::{
    error::{Base, DataClass, HttpError, RequestClass, TransportClass},
    module::{Client, Response, StatusObject},
    sse::{Event, EventIter},
};

pub(crate) struct Types<'v> {
    pub(crate) client: Type<'v, Client>,
    pub(crate) error: Type<'v, HttpError<Base>>,
    pub(crate) transport: Type<'v, HttpError<TransportClass>>,
    pub(crate) data: Type<'v, HttpError<DataClass>>,
    pub(crate) request: Type<'v, HttpError<RequestClass>>,
    pub(crate) event: Type<'v, Event>,
    pub(crate) status: Type<'v, StatusObject>,
    pub(crate) response: Type<'v, Response>,
    pub(crate) event_iter: Type<'v, EventIter>,
    #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
    pub(crate) body_io: Type<'v, crate::http::body_io::BodyIo>,
}

pub(crate) struct Syms<'v> {
    pub(crate) body: Sym<'v, 'v>,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) broken_pipe: Sym<'v, 'v>,
    pub(crate) content_type: Sym<'v, 'v>,
    pub(crate) cookies: Sym<'v, 'v>,
    pub(crate) close: Sym<'v, 'v>,
    pub(crate) filename: Sym<'v, 'v>,
    pub(crate) headers: Sym<'v, 'v>,
    #[cfg(feature = "json")]
    pub(crate) json: Sym<'v, 'v>,
    pub(crate) multipart: Sym<'v, 'v>,
    pub(crate) name: Sym<'v, 'v>,
    pub(crate) query: Sym<'v, 'v>,
    pub(crate) request: Sym<'v, 'v>,
    pub(crate) status: Sym<'v, 'v>,
    pub(crate) ignore: Sym<'v, 'v>,
    #[cfg(feature = "json")]
    pub(crate) encode: Sym<'v, 'v>,
    pub(crate) unix_socket: Sym<'v, 'v>,
    pub(crate) named_pipe: Sym<'v, 'v>,
    pub(crate) proxy: Sym<'v, 'v>,
    pub(crate) ca_cert: Sym<'v, 'v>,
    pub(crate) identity: Sym<'v, 'v>,
    pub(crate) password: Sym<'v, 'v>,
    pub(crate) invalid_certs: Sym<'v, 'v>,
    #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
    pub(crate) danger_accept: Sym<'v, 'v>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
    pub(crate) syms: Syms<'v>,
    pub(crate) http_methods: HashMap<Sym<'v, 'v>, Method>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        let http_methods = HashMap::from_iter([
            (builder.sym("get"), Method::GET),
            (builder.sym("post"), Method::POST),
            (builder.sym("put"), Method::PUT),
            (builder.sym("delete"), Method::DELETE),
            (builder.sym("head"), Method::HEAD),
            (builder.sym("options"), Method::OPTIONS),
            (builder.sym("patch"), Method::PATCH),
        ]);

        let error = builder
            .build_type::<HttpError<Base>>((), ())
            .nominal_supertype(TypeObject::RuntimeError)
            .build();

        Self {
            http_methods,
            types: Types {
                client: builder.register_type(),
                error,
                transport: builder
                    .build_type::<HttpError<TransportClass>>((), ())
                    .nominal_supertype(error)
                    .build(),
                data: builder
                    .build_type::<HttpError<DataClass>>((), ())
                    .nominal_supertype(error)
                    .nominal_supertype(TypeObject::DataError)
                    .build(),
                request: builder
                    .build_type::<HttpError<RequestClass>>((), ())
                    .nominal_supertype(error)
                    .build(),
                event: builder.register_type(),
                status: builder
                    .build_type::<StatusObject>((), ())
                    .nominal_supertype(error)
                    .build(),
                response: builder.register_type(),
                event_iter: builder.register_type(),
                #[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
                body_io: builder.register_type(),
            },
            syms: Syms {
                body: builder.sym("body"),
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                broken_pipe: builder.sym("BrokenPipeError"),
                content_type: builder.sym("content_type"),
                cookies: builder.sym("cookies"),
                close: builder.sym("close"),
                filename: builder.sym("filename"),
                headers: builder.sym("headers"),
                #[cfg(feature = "json")]
                json: builder.sym("json"),
                multipart: builder.sym("multipart"),
                name: builder.sym("name"),
                query: builder.sym("query"),
                request: builder.sym("request"),
                status: builder.sym("status"),
                ignore: builder.sym("IGNORE"),
                #[cfg(feature = "json")]
                encode: builder.sym("encode"),
                unix_socket: builder.sym("unix_socket"),
                named_pipe: builder.sym("named_pipe"),
                proxy: builder.sym("proxy"),
                ca_cert: builder.sym("ca_cert"),
                identity: builder.sym("identity"),
                password: builder.sym("password"),
                invalid_certs: builder.sym("invalid_certs"),
                #[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
                danger_accept: builder.sym("DANGER_ACCEPT"),
            },
        }
    }
}
