use dolang::runtime::{
    Sym, Type,
    object::{FlagLikeExt, Flags},
    vm::{Register, StateTag},
};

use crate::crypto::{
    aes_gcm::AesGcmKey,
    ed25519::{PrivateKey, PublicKey},
    error::AuthError,
    hkdf::HkdfPrk,
    hmac::{HmacInstance, HmacState},
    p256, rsa, x509, x25519,
};

pub(crate) struct Types<'v> {
    pub(crate) auth_error: Type<'v, AuthError>,
    pub(crate) aes_gcm_key: Type<'v, AesGcmKey>,
    pub(crate) ed25519_public_key: Type<'v, PublicKey>,
    pub(crate) ed25519_private_key: Type<'v, PrivateKey>,
    pub(crate) p256_public_key: Type<'v, p256::PublicKey>,
    pub(crate) p256_private_key: Type<'v, p256::PrivateKey>,
    pub(crate) rsa_public_key: Type<'v, rsa::PublicKey>,
    pub(crate) rsa_private_key: Type<'v, rsa::PrivateKey>,
    pub(crate) x25519_public_key: Type<'v, x25519::PublicKey>,
    pub(crate) x25519_private_key: Type<'v, x25519::PrivateKey>,
    pub(crate) x509_certificate: Type<'v, x509::Certificate>,
    pub(crate) x509_csr: Type<'v, x509::Csr>,
    pub(crate) x509_name: Type<'v, x509::Name>,
    pub(crate) x509_sans: Type<'v, x509::SubjectAltNames>,
    pub(crate) x509_key_usage: Type<'v, Flags<x509::KeyUsage>>,
    pub(crate) hmac_state: Type<'v, HmacState>,
    pub(crate) hmac_sha1: Type<'v, HmacInstance>,
    pub(crate) hmac_sha256: Type<'v, HmacInstance>,
    pub(crate) hmac_sha384: Type<'v, HmacInstance>,
    pub(crate) hmac_sha512: Type<'v, HmacInstance>,
    pub(crate) hkdf_sha256: Type<'v, HkdfPrk>,
    pub(crate) hkdf_sha384: Type<'v, HkdfPrk>,
    pub(crate) hkdf_sha512: Type<'v, HkdfPrk>,
}

pub(crate) struct Syms<'v> {
    pub(crate) format: Sym<'v, 'v>,
    pub(crate) comment: Sym<'v, 'v>,
    pub(crate) password: Sym<'v, 'v>,
    pub(crate) raw: Sym<'v, 'v>,
    pub(crate) der: Sym<'v, 'v>,
    pub(crate) pem: Sym<'v, 'v>,
    pub(crate) openssh: Sym<'v, 'v>,
    pub(crate) salt: Sym<'v, 'v>,
    pub(crate) memory_kib: Sym<'v, 'v>,
    pub(crate) iterations: Sym<'v, 'v>,
    pub(crate) parallelism: Sym<'v, 'v>,
    pub(crate) info: Sym<'v, 'v>,
    pub(crate) len: Sym<'v, 'v>,
    pub(crate) aad: Sym<'v, 'v>,
    pub(crate) nonce: Sym<'v, 'v>,
    pub(crate) bits: Sym<'v, 'v>,
    pub(crate) scheme: Sym<'v, 'v>,
    pub(crate) hash: Sym<'v, 'v>,
    pub(crate) pkcs1_v1_5: Sym<'v, 'v>,
    pub(crate) pss: Sym<'v, 'v>,
    pub(crate) sha256: Sym<'v, 'v>,
    pub(crate) sha384: Sym<'v, 'v>,
    pub(crate) sha512: Sym<'v, 'v>,
    pub(crate) server_auth: Sym<'v, 'v>,
    pub(crate) client_auth: Sym<'v, 'v>,
    pub(crate) code_signing: Sym<'v, 'v>,
    pub(crate) email_protection: Sym<'v, 'v>,
    pub(crate) time_stamping: Sym<'v, 'v>,
    pub(crate) ocsp_signing: Sym<'v, 'v>,
    pub(crate) subject: Sym<'v, 'v>,
    pub(crate) not_before: Sym<'v, 'v>,
    pub(crate) not_after: Sym<'v, 'v>,
    pub(crate) validity: Sym<'v, 'v>,
    pub(crate) serial: Sym<'v, 'v>,
    pub(crate) is_ca: Sym<'v, 'v>,
    pub(crate) path_len: Sym<'v, 'v>,
    pub(crate) sans: Sym<'v, 'v>,
    pub(crate) key_usage: Sym<'v, 'v>,
    pub(crate) extended_key_usage: Sym<'v, 'v>,
    pub(crate) common_name: Sym<'v, 'v>,
    pub(crate) organization: Sym<'v, 'v>,
    pub(crate) organizational_unit: Sym<'v, 'v>,
    pub(crate) country: Sym<'v, 'v>,
    pub(crate) locality: Sym<'v, 'v>,
    pub(crate) state: Sym<'v, 'v>,
    pub(crate) dns: Sym<'v, 'v>,
    pub(crate) ip: Sym<'v, 'v>,
    pub(crate) uri: Sym<'v, 'v>,
    pub(crate) email: Sym<'v, 'v>,
}

pub(crate) struct Global<'v> {
    pub(crate) types: Types<'v>,
    pub(crate) syms: Syms<'v>,
}

pub(crate) struct Tag;

impl StateTag for Tag {
    type State<'v> = Global<'v>;
}

impl<'v> Global<'v> {
    pub(crate) fn new(builder: &mut Register<'v>) -> Self {
        let hmac_state = builder.register_type::<HmacState>();
        let hmac_sha1 = crate::crypto::hmac::build_type(
            builder,
            hmac_state,
            "Sha1",
            crate::crypto::hmac::HmacHash::Sha1,
        );
        let hmac_sha256 = crate::crypto::hmac::build_type(
            builder,
            hmac_state,
            "Sha256",
            crate::crypto::hmac::HmacHash::Sha256,
        );
        let hmac_sha384 = crate::crypto::hmac::build_type(
            builder,
            hmac_state,
            "Sha384",
            crate::crypto::hmac::HmacHash::Sha384,
        );
        let hmac_sha512 = crate::crypto::hmac::build_type(
            builder,
            hmac_state,
            "Sha512",
            crate::crypto::hmac::HmacHash::Sha512,
        );
        let hkdf_sha256 = crate::crypto::hkdf::build_type(
            builder,
            "Sha256",
            crate::crypto::hkdf::HkdfHash::Sha256,
        );
        let hkdf_sha384 = crate::crypto::hkdf::build_type(
            builder,
            "Sha384",
            crate::crypto::hkdf::HkdfHash::Sha384,
        );
        let hkdf_sha512 = crate::crypto::hkdf::build_type(
            builder,
            "Sha512",
            crate::crypto::hkdf::HkdfHash::Sha512,
        );
        let auth_error = builder.register_type();
        let x509_key_usage = x509::KeyUsage::register_type(builder);
        Self {
            types: Types {
                auth_error,
                aes_gcm_key: builder.register_type(),
                ed25519_public_key: builder.register_type(),
                ed25519_private_key: builder.register_type(),
                p256_public_key: builder.register_type(),
                p256_private_key: builder.register_type(),
                rsa_public_key: builder.register_type(),
                rsa_private_key: builder.register_type(),
                x25519_public_key: builder.register_type(),
                x25519_private_key: builder.register_type(),
                x509_certificate: builder.register_type(),
                x509_csr: builder.register_type(),
                x509_name: builder.register_type(),
                x509_sans: builder.register_type(),
                x509_key_usage,
                hmac_state,
                hmac_sha1,
                hmac_sha256,
                hmac_sha384,
                hmac_sha512,
                hkdf_sha256,
                hkdf_sha384,
                hkdf_sha512,
            },
            syms: Syms {
                format: builder.sym("format"),
                comment: builder.sym("comment"),
                password: builder.sym("password"),
                raw: builder.sym("RAW"),
                der: builder.sym("DER"),
                pem: builder.sym("PEM"),
                openssh: builder.sym("OPENSSH"),
                salt: builder.sym("salt"),
                memory_kib: builder.sym("memory_kib"),
                iterations: builder.sym("iterations"),
                parallelism: builder.sym("parallelism"),
                info: builder.sym("info"),
                len: builder.sym("len"),
                aad: builder.sym("aad"),
                nonce: builder.sym("nonce"),
                bits: builder.sym("bits"),
                scheme: builder.sym("scheme"),
                hash: builder.sym("hash"),
                pkcs1_v1_5: builder.sym("PKCS1_V1_5"),
                pss: builder.sym("PSS"),
                sha256: builder.sym("SHA256"),
                sha384: builder.sym("SHA384"),
                sha512: builder.sym("SHA512"),
                server_auth: builder.sym("SERVER_AUTH"),
                client_auth: builder.sym("CLIENT_AUTH"),
                code_signing: builder.sym("CODE_SIGNING"),
                email_protection: builder.sym("EMAIL_PROTECTION"),
                time_stamping: builder.sym("TIME_STAMPING"),
                ocsp_signing: builder.sym("OCSP_SIGNING"),
                subject: builder.sym("subject"),
                not_before: builder.sym("not_before"),
                not_after: builder.sym("not_after"),
                validity: builder.sym("validity"),
                serial: builder.sym("serial"),
                is_ca: builder.sym("is_ca"),
                path_len: builder.sym("path_len"),
                sans: builder.sym("sans"),
                key_usage: builder.sym("key_usage"),
                extended_key_usage: builder.sym("extended_key_usage"),
                common_name: builder.sym("common_name"),
                organization: builder.sym("organization"),
                organizational_unit: builder.sym("organizational_unit"),
                country: builder.sym("country"),
                locality: builder.sym("locality"),
                state: builder.sym("state"),
                dns: builder.sym("dns"),
                ip: builder.sym("ip"),
                uri: builder.sym("uri"),
                email: builder.sym("email"),
            },
        }
    }
}
