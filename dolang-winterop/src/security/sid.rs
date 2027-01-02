use std::{error, fmt, str::FromStr};

#[cfg(feature = "serde")]
use serde::{
    Deserialize, Deserializer, Serialize, Serializer,
    de::{self, SeqAccess, Visitor},
    ser::SerializeSeq,
};

const REVISION: u8 = SidRevision::One as u8;
const MIN_SUB_AUTHORITIES: usize = 1;
const MAX_SUB_AUTHORITIES: usize = 15;
const IDENTIFIER_AUTHORITY_MAX: u64 = (1 << 48) - 1;

/// A Windows security identifier (SID).
///
/// The text form is canonical `S-1-...` notation and the binary helpers use
/// the native Windows packet layout.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Sid {
    identifier_authority: SidIdentifierAuthority,
    sub_authorities: Box<[u32]>,
}

impl Sid {
    /// Creates a revision-1 SID from its identifier authority and sub-authorities.
    ///
    /// The authority must fit in 48 bits and a SID must have one through 15
    /// sub-authorities.
    pub fn new(
        identifier_authority: impl Into<SidIdentifierAuthority>,
        sub_authorities: impl IntoIterator<Item = u32>,
    ) -> Result<Self, SidError> {
        let identifier_authority = identifier_authority.into();
        let identifier_authority_value = u64::from(identifier_authority);
        if identifier_authority_value > IDENTIFIER_AUTHORITY_MAX {
            return Err(SidError::IdentifierAuthority);
        }
        let sub_authorities = sub_authorities.into_iter().collect::<Box<[_]>>();
        if !(MIN_SUB_AUTHORITIES..=MAX_SUB_AUTHORITIES).contains(&sub_authorities.len()) {
            return Err(SidError::SubAuthorityCount(sub_authorities.len()));
        }
        Ok(Self {
            identifier_authority,
            sub_authorities,
        })
    }

    /// Returns the SID revision.
    #[must_use]
    pub const fn revision(&self) -> SidRevision {
        SidRevision::One
    }

    /// Returns the identifier authority.
    #[must_use]
    pub const fn identifier_authority(&self) -> SidIdentifierAuthority {
        self.identifier_authority
    }

    /// Returns the SID sub-authorities.
    #[must_use]
    pub fn sub_authorities(&self) -> &[u32] {
        &self.sub_authorities
    }

    /// Parses a Windows-native SID packet.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SidError> {
        if bytes.len() < 8 {
            return Err(SidError::PacketLength);
        }
        if bytes[0] != REVISION {
            return Err(SidError::Revision(bytes[0]));
        }
        let count = usize::from(bytes[1]);
        if !(MIN_SUB_AUTHORITIES..=MAX_SUB_AUTHORITIES).contains(&count) {
            return Err(SidError::SubAuthorityCount(count));
        }
        let expected = 8 + count * 4;
        if bytes.len() != expected {
            return Err(SidError::PacketLength);
        }

        let mut identifier_authority_bytes = [0; 8];
        identifier_authority_bytes[2..].copy_from_slice(&bytes[2..8]);
        let identifier_authority = u64::from_be_bytes(identifier_authority_bytes);
        let sub_authorities = bytes[8..]
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(u32::from_le_bytes);
        Self::new(identifier_authority, sub_authorities)
    }

    /// Converts this SID to the Windows-native SID packet.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(8 + self.sub_authorities.len() * 4);
        bytes.push(REVISION);
        bytes.push(u8::try_from(self.sub_authorities.len()).unwrap());
        bytes.extend_from_slice(&u64::from(self.identifier_authority).to_be_bytes()[2..]);
        for sub_authority in &self.sub_authorities {
            bytes.extend_from_slice(&sub_authority.to_le_bytes());
        }
        bytes
    }

    #[cfg(feature = "serde")]
    fn identifier_authority_bytes(&self) -> [u8; 6] {
        u64::from(self.identifier_authority).to_be_bytes()[2..]
            .try_into()
            .unwrap()
    }
}

impl TryFrom<&[u8]> for Sid {
    type Error = SidError;

    fn try_from(value: &[u8]) -> Result<Self, Self::Error> {
        Self::from_bytes(value)
    }
}

impl fmt::Display for Sid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "S-{REVISION}-")?;
        let identifier_authority = u64::from(self.identifier_authority);
        if identifier_authority < (1 << 32) {
            write!(f, "{identifier_authority}")?;
        } else {
            write!(f, "0x{identifier_authority:012X}")?;
        }
        for sub_authority in &self.sub_authorities {
            write!(f, "-{sub_authority}")?;
        }
        Ok(())
    }
}

/// SID packet format revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SidRevision {
    /// Revision 1, the only SID format revision.
    One = 1,
}

#[cfg(feature = "serde")]
impl Serialize for SidRevision {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_u8(*self as u8)
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for SidRevision {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match u8::deserialize(deserializer)? {
            REVISION => Ok(Self::One),
            revision => Err(de::Error::custom(SidError::Revision(revision))),
        }
    }
}

/// Authority responsible for issuing a SID.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SidIdentifierAuthority {
    /// Null authority.
    Null,
    /// World authority.
    World,
    /// Local authority.
    Local,
    /// Creator authority.
    Creator,
    /// Non-unique authority.
    NonUnique,
    /// NT authority.
    Nt,
    /// Resource manager authority.
    ResourceManager,
    /// Application package authority.
    AppPackage,
    /// Mandatory label authority.
    MandatoryLabel,
    /// Scoped policy identifier authority.
    ScopedPolicy,
    /// Authentication authority.
    Authentication,
    /// Process trust authority.
    ProcessTrust,
    /// An authority not known by this version of the crate.
    Unknown(u64),
}

impl From<u64> for SidIdentifierAuthority {
    fn from(value: u64) -> Self {
        match value {
            0 => Self::Null,
            1 => Self::World,
            2 => Self::Local,
            3 => Self::Creator,
            4 => Self::NonUnique,
            5 => Self::Nt,
            9 => Self::ResourceManager,
            15 => Self::AppPackage,
            16 => Self::MandatoryLabel,
            17 => Self::ScopedPolicy,
            18 => Self::Authentication,
            19 => Self::ProcessTrust,
            value => Self::Unknown(value),
        }
    }
}

impl From<SidIdentifierAuthority> for u64 {
    fn from(authority: SidIdentifierAuthority) -> Self {
        match authority {
            SidIdentifierAuthority::Null => 0,
            SidIdentifierAuthority::World => 1,
            SidIdentifierAuthority::Local => 2,
            SidIdentifierAuthority::Creator => 3,
            SidIdentifierAuthority::NonUnique => 4,
            SidIdentifierAuthority::Nt => 5,
            SidIdentifierAuthority::ResourceManager => 9,
            SidIdentifierAuthority::AppPackage => 15,
            SidIdentifierAuthority::MandatoryLabel => 16,
            SidIdentifierAuthority::ScopedPolicy => 17,
            SidIdentifierAuthority::Authentication => 18,
            SidIdentifierAuthority::ProcessTrust => 19,
            SidIdentifierAuthority::Unknown(value) => value,
        }
    }
}

#[cfg(feature = "serde")]
impl Serialize for SidIdentifierAuthority {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_u64((*self).into())
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for SidIdentifierAuthority {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        Ok(u64::deserialize(deserializer)?.into())
    }
}

/// A SID whose full value is a constant.
///
/// Every variant names a SID that is identical on every Windows installation,
/// so converting one to a [`Sid`] never consults the environment. SIDs that
/// are relative to a domain or a machine — `Domain Admins`
/// (`S-1-5-21-<domain>-512`), the local `Administrator` account
/// (`S-1-5-21-<machine>-500`) — are omitted because they require lookup.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum WellKnownSid {
    /// `S-1-0-0`, the null SID.
    Null,
    /// `S-1-1-0`, the world (everyone).
    Everyone,
    /// `S-1-2-0`, users who log on to local terminals.
    Local,
    /// `S-1-2-1`, users who log on to the physical console.
    ConsoleLogon,
    /// `S-1-3-0`, a placeholder replaced by the creating user's SID.
    CreatorOwner,
    /// `S-1-3-1`, a placeholder replaced by the creating user's primary group.
    CreatorGroup,
    /// `S-1-3-4`, the rights granted to an object's current owner.
    OwnerRights,
    /// `S-1-5-1`, users logged on through a dial-up connection.
    Dialup,
    /// `S-1-5-2`, users logged on through a network connection.
    Network,
    /// `S-1-5-3`, users logged on through a batch queue facility.
    Batch,
    /// `S-1-5-4`, users logged on interactively.
    Interactive,
    /// `S-1-5-6`, accounts logged on as a service.
    Service,
    /// `S-1-5-7`, anonymous logon.
    Anonymous,
    /// `S-1-5-10`, a placeholder replaced by the SID of the object itself.
    PrincipalSelf,
    /// `S-1-5-11`, users authenticated by the system.
    AuthenticatedUsers,
    /// `S-1-5-12`, code running in a restricted security context.
    RestrictedCode,
    /// `S-1-5-14`, users logged on through a remote interactive session.
    RemoteInteractiveLogon,
    /// `S-1-5-15`, users of the same organization as the account.
    ThisOrganization,
    /// `S-1-5-18`, the local system account.
    LocalSystem,
    /// `S-1-5-19`, the local service account.
    LocalService,
    /// `S-1-5-20`, the network service account.
    NetworkService,
    /// `S-1-5-113`, any local account.
    LocalAccount,
    /// `S-1-5-114`, any local account that is a member of Administrators.
    LocalAccountAdministrator,
    /// `S-1-5-32-544`, the builtin Administrators group.
    BuiltinAdministrators,
    /// `S-1-5-32-545`, the builtin Users group.
    BuiltinUsers,
    /// `S-1-5-32-546`, the builtin Guests group.
    BuiltinGuests,
    /// `S-1-5-32-547`, the builtin Power Users group.
    BuiltinPowerUsers,
    /// `S-1-5-32-551`, the builtin Backup Operators group.
    BuiltinBackupOperators,
    /// `S-1-5-32-555`, the builtin Remote Desktop Users group.
    BuiltinRemoteDesktopUsers,
    /// `S-1-5-32-580`, the builtin Remote Management Users group.
    BuiltinRemoteManagementUsers,
    /// `S-1-15-2-1`, all application packages.
    AllApplicationPackages,
    /// `S-1-15-2-2`, all restricted application packages.
    AllRestrictedApplicationPackages,
    /// `S-1-16-0`, the untrusted integrity level.
    UntrustedLabel,
    /// `S-1-16-4096`, the low integrity level.
    LowLabel,
    /// `S-1-16-8192`, the medium integrity level.
    MediumLabel,
    /// `S-1-16-8448`, the medium-plus integrity level.
    MediumPlusLabel,
    /// `S-1-16-12288`, the high integrity level.
    HighLabel,
    /// `S-1-16-16384`, the system integrity level.
    SystemLabel,
}

impl WellKnownSid {
    /// Identifier authority and sub-authorities of this SID.
    const fn parts(self) -> (SidIdentifierAuthority, &'static [u32]) {
        use SidIdentifierAuthority::{AppPackage, Creator, Local, MandatoryLabel, Nt, Null, World};
        match self {
            Self::Null => (Null, &[0]),
            Self::Everyone => (World, &[0]),
            Self::Local => (Local, &[0]),
            Self::ConsoleLogon => (Local, &[1]),
            Self::CreatorOwner => (Creator, &[0]),
            Self::CreatorGroup => (Creator, &[1]),
            Self::OwnerRights => (Creator, &[4]),
            Self::Dialup => (Nt, &[1]),
            Self::Network => (Nt, &[2]),
            Self::Batch => (Nt, &[3]),
            Self::Interactive => (Nt, &[4]),
            Self::Service => (Nt, &[6]),
            Self::Anonymous => (Nt, &[7]),
            Self::PrincipalSelf => (Nt, &[10]),
            Self::AuthenticatedUsers => (Nt, &[11]),
            Self::RestrictedCode => (Nt, &[12]),
            Self::RemoteInteractiveLogon => (Nt, &[14]),
            Self::ThisOrganization => (Nt, &[15]),
            Self::LocalSystem => (Nt, &[18]),
            Self::LocalService => (Nt, &[19]),
            Self::NetworkService => (Nt, &[20]),
            Self::LocalAccount => (Nt, &[113]),
            Self::LocalAccountAdministrator => (Nt, &[114]),
            Self::BuiltinAdministrators => (Nt, &[32, 544]),
            Self::BuiltinUsers => (Nt, &[32, 545]),
            Self::BuiltinGuests => (Nt, &[32, 546]),
            Self::BuiltinPowerUsers => (Nt, &[32, 547]),
            Self::BuiltinBackupOperators => (Nt, &[32, 551]),
            Self::BuiltinRemoteDesktopUsers => (Nt, &[32, 555]),
            Self::BuiltinRemoteManagementUsers => (Nt, &[32, 580]),
            Self::AllApplicationPackages => (AppPackage, &[2, 1]),
            Self::AllRestrictedApplicationPackages => (AppPackage, &[2, 2]),
            Self::UntrustedLabel => (MandatoryLabel, &[0]),
            Self::LowLabel => (MandatoryLabel, &[4096]),
            Self::MediumLabel => (MandatoryLabel, &[8192]),
            Self::MediumPlusLabel => (MandatoryLabel, &[8448]),
            Self::HighLabel => (MandatoryLabel, &[12288]),
            Self::SystemLabel => (MandatoryLabel, &[16384]),
        }
    }
}

impl From<WellKnownSid> for Sid {
    fn from(value: WellKnownSid) -> Self {
        let (identifier_authority, sub_authorities) = value.parts();
        Self {
            identifier_authority,
            sub_authorities: sub_authorities.into(),
        }
    }
}

impl FromStr for Sid {
    type Err = SidError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let mut parts = value.split('-');
        if parts.next() != Some("S") || parts.next() != Some("1") {
            return Err(SidError::StringSyntax);
        }
        let authority = parts.next().ok_or(SidError::StringSyntax)?;
        let identifier_authority = if let Some(hex) = authority.strip_prefix("0x") {
            if hex.len() != 12 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                return Err(SidError::StringSyntax);
            }
            let authority = u64::from_str_radix(hex, 16).map_err(|_| SidError::StringSyntax)?;
            if authority < (1 << 32) {
                return Err(SidError::StringSyntax);
            }
            authority
        } else {
            if authority.is_empty()
                || (authority.len() > 1 && authority.starts_with('0'))
                || !authority.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(SidError::StringSyntax);
            }
            let authority = authority
                .parse::<u64>()
                .map_err(|_| SidError::IdentifierAuthority)?;
            if authority >= (1 << 32) {
                return Err(SidError::StringSyntax);
            }
            authority
        };

        let sub_authorities = parts
            .map(|part| {
                if part.is_empty()
                    || (part.len() > 1 && part.starts_with('0'))
                    || !part.bytes().all(|byte| byte.is_ascii_digit())
                {
                    return Err(SidError::StringSyntax);
                }
                part.parse::<u32>().map_err(|_| SidError::StringSyntax)
            })
            .collect::<Result<Vec<_>, _>>()?;
        Self::new(identifier_authority, sub_authorities)
    }
}

#[cfg(feature = "serde")]
impl Serialize for Sid {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        let mut seq = serializer.serialize_seq(Some(3 + self.sub_authorities.len()))?;
        seq.serialize_element(&REVISION)?;
        seq.serialize_element(&u8::try_from(self.sub_authorities.len()).unwrap())?;
        seq.serialize_element(&self.identifier_authority_bytes())?;
        for sub_authority in &self.sub_authorities {
            seq.serialize_element(sub_authority)?;
        }
        seq.end()
    }
}

#[cfg(feature = "serde")]
impl<'de> Deserialize<'de> for Sid {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct SidVisitor;

        impl<'de> Visitor<'de> for SidVisitor {
            type Value = Sid;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a structurally encoded Windows SID")
            }

            fn visit_seq<A>(self, mut seq: A) -> Result<Self::Value, A::Error>
            where
                A: SeqAccess<'de>,
            {
                let revision: u8 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(0, &self))?;
                if revision != REVISION {
                    return Err(de::Error::custom(SidError::Revision(revision)));
                }
                let count: u8 = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(1, &self))?;
                let count = usize::from(count);
                if !(MIN_SUB_AUTHORITIES..=MAX_SUB_AUTHORITIES).contains(&count) {
                    return Err(de::Error::custom(SidError::SubAuthorityCount(count)));
                }
                let authority: [u8; 6] = seq
                    .next_element()?
                    .ok_or_else(|| de::Error::invalid_length(2, &self))?;
                let mut authority_bytes = [0; 8];
                authority_bytes[2..].copy_from_slice(&authority);
                let authority = u64::from_be_bytes(authority_bytes);
                let mut sub_authorities = Vec::with_capacity(count);
                for index in 0..count {
                    sub_authorities.push(
                        seq.next_element()?
                            .ok_or_else(|| de::Error::invalid_length(3 + index, &self))?,
                    );
                }
                if seq.next_element::<de::IgnoredAny>()?.is_some() {
                    return Err(de::Error::invalid_length(4 + count, &self));
                }
                Sid::new(authority, sub_authorities).map_err(de::Error::custom)
            }
        }

        deserializer.deserialize_seq(SidVisitor)
    }
}

/// Error returned when constructing or parsing a SID.
#[non_exhaustive]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SidError {
    /// The SID uses a revision other than revision 1.
    Revision(u8),
    /// The SID has fewer than one or more than 15 sub-authorities.
    SubAuthorityCount(usize),
    /// The identifier authority exceeds the 48-bit Windows field.
    IdentifierAuthority,
    /// The binary packet length does not match its declared structure.
    PacketLength,
    /// Text was not canonical SID notation.
    StringSyntax,
}

impl fmt::Display for SidError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Revision(revision) => write!(f, "unsupported SID revision {revision}"),
            Self::SubAuthorityCount(count) => {
                write!(
                    f,
                    "SID must contain between 1 and 15 sub-authorities, got {count}"
                )
            }
            Self::IdentifierAuthority => f.write_str("SID identifier authority exceeds 48 bits"),
            Self::PacketLength => f.write_str("SID packet length does not match its structure"),
            Self::StringSyntax => f.write_str("invalid canonical SID string"),
        }
    }
}

impl error::Error for SidError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn string_and_packet_round_trip() {
        let sid: Sid = "S-1-5-21-287454020-2864434397".parse().unwrap();
        let bytes = [
            1, 3, 0, 0, 0, 0, 0, 5, 21, 0, 0, 0, 0x44, 0x33, 0x22, 0x11, 0xDD, 0xCC, 0xBB, 0xAA,
        ];
        assert_eq!(sid.to_bytes(), bytes);
        assert_eq!(Sid::from_bytes(&bytes).unwrap(), sid);
        assert_eq!(sid.to_string(), "S-1-5-21-287454020-2864434397");
        assert_eq!(Sid::new(5, [32, 544]).unwrap().to_string(), "S-1-5-32-544");
    }

    #[test]
    fn well_known_sids_have_their_canonical_values() {
        // `canonical` is an exhaustive match, so a new variant does not
        // compile until it is spelled here; add it to `ALL` as well.
        const ALL: &[WellKnownSid] = &[
            WellKnownSid::Null,
            WellKnownSid::Everyone,
            WellKnownSid::Local,
            WellKnownSid::ConsoleLogon,
            WellKnownSid::CreatorOwner,
            WellKnownSid::CreatorGroup,
            WellKnownSid::OwnerRights,
            WellKnownSid::Dialup,
            WellKnownSid::Network,
            WellKnownSid::Batch,
            WellKnownSid::Interactive,
            WellKnownSid::Service,
            WellKnownSid::Anonymous,
            WellKnownSid::PrincipalSelf,
            WellKnownSid::AuthenticatedUsers,
            WellKnownSid::RestrictedCode,
            WellKnownSid::RemoteInteractiveLogon,
            WellKnownSid::ThisOrganization,
            WellKnownSid::LocalSystem,
            WellKnownSid::LocalService,
            WellKnownSid::NetworkService,
            WellKnownSid::LocalAccount,
            WellKnownSid::LocalAccountAdministrator,
            WellKnownSid::BuiltinAdministrators,
            WellKnownSid::BuiltinUsers,
            WellKnownSid::BuiltinGuests,
            WellKnownSid::BuiltinPowerUsers,
            WellKnownSid::BuiltinBackupOperators,
            WellKnownSid::BuiltinRemoteDesktopUsers,
            WellKnownSid::BuiltinRemoteManagementUsers,
            WellKnownSid::AllApplicationPackages,
            WellKnownSid::AllRestrictedApplicationPackages,
            WellKnownSid::UntrustedLabel,
            WellKnownSid::LowLabel,
            WellKnownSid::MediumLabel,
            WellKnownSid::MediumPlusLabel,
            WellKnownSid::HighLabel,
            WellKnownSid::SystemLabel,
        ];

        fn canonical(sid: WellKnownSid) -> &'static str {
            match sid {
                WellKnownSid::Null => "S-1-0-0",
                WellKnownSid::Everyone => "S-1-1-0",
                WellKnownSid::Local => "S-1-2-0",
                WellKnownSid::ConsoleLogon => "S-1-2-1",
                WellKnownSid::CreatorOwner => "S-1-3-0",
                WellKnownSid::CreatorGroup => "S-1-3-1",
                WellKnownSid::OwnerRights => "S-1-3-4",
                WellKnownSid::Dialup => "S-1-5-1",
                WellKnownSid::Network => "S-1-5-2",
                WellKnownSid::Batch => "S-1-5-3",
                WellKnownSid::Interactive => "S-1-5-4",
                WellKnownSid::Service => "S-1-5-6",
                WellKnownSid::Anonymous => "S-1-5-7",
                WellKnownSid::PrincipalSelf => "S-1-5-10",
                WellKnownSid::AuthenticatedUsers => "S-1-5-11",
                WellKnownSid::RestrictedCode => "S-1-5-12",
                WellKnownSid::RemoteInteractiveLogon => "S-1-5-14",
                WellKnownSid::ThisOrganization => "S-1-5-15",
                WellKnownSid::LocalSystem => "S-1-5-18",
                WellKnownSid::LocalService => "S-1-5-19",
                WellKnownSid::NetworkService => "S-1-5-20",
                WellKnownSid::LocalAccount => "S-1-5-113",
                WellKnownSid::LocalAccountAdministrator => "S-1-5-114",
                WellKnownSid::BuiltinAdministrators => "S-1-5-32-544",
                WellKnownSid::BuiltinUsers => "S-1-5-32-545",
                WellKnownSid::BuiltinGuests => "S-1-5-32-546",
                WellKnownSid::BuiltinPowerUsers => "S-1-5-32-547",
                WellKnownSid::BuiltinBackupOperators => "S-1-5-32-551",
                WellKnownSid::BuiltinRemoteDesktopUsers => "S-1-5-32-555",
                WellKnownSid::BuiltinRemoteManagementUsers => "S-1-5-32-580",
                WellKnownSid::AllApplicationPackages => "S-1-15-2-1",
                WellKnownSid::AllRestrictedApplicationPackages => "S-1-15-2-2",
                WellKnownSid::UntrustedLabel => "S-1-16-0",
                WellKnownSid::LowLabel => "S-1-16-4096",
                WellKnownSid::MediumLabel => "S-1-16-8192",
                WellKnownSid::MediumPlusLabel => "S-1-16-8448",
                WellKnownSid::HighLabel => "S-1-16-12288",
                WellKnownSid::SystemLabel => "S-1-16-16384",
            }
        }

        for well_known in ALL {
            let expected = canonical(*well_known);
            let sid = Sid::from(*well_known);
            assert_eq!(sid.to_string(), expected, "{well_known:?}");
            // Every constant is a SID the parser accepts, unchanged.
            assert_eq!(expected.parse::<Sid>().unwrap(), sid, "{well_known:?}");
        }
    }

    #[test]
    fn high_identifier_authority_uses_hexadecimal() {
        let sid: Sid = "S-1-0x010203040506-7".parse().unwrap();
        assert_eq!(
            sid.identifier_authority(),
            SidIdentifierAuthority::Unknown(0x0102_0304_0506)
        );
        assert_eq!(sid.to_string(), "S-1-0x010203040506-7");
        assert_eq!(&sid.to_bytes()[2..8], &[1, 2, 3, 4, 5, 6]);
    }

    #[test]
    fn rejects_noncanonical_or_malformed_values() {
        assert!("S-1-5".parse::<Sid>().is_err());
        assert!("S-1-05-1".parse::<Sid>().is_err());
        assert!("S-1-5-01".parse::<Sid>().is_err());
        assert!("S-1-0x000000000005-1".parse::<Sid>().is_err());
        assert!(Sid::from_bytes(&[2, 1, 0, 0, 0, 0, 0, 5, 0, 0, 0, 0]).is_err());
        assert!(Sid::from_bytes(&[1, 1, 0, 0, 0, 0, 0, 5]).is_err());
    }

    #[cfg(feature = "serde")]
    #[test]
    fn serde_is_structural() {
        let sid: Sid = "S-1-5-32-544".parse().unwrap();
        let encoded = postcard::to_stdvec(&sid).unwrap();
        let expected =
            postcard::to_stdvec(&(1u8, 2u8, [0u8, 0, 0, 0, 0, 5], 32u32, 544u32)).unwrap();
        assert_eq!(encoded, [vec![5], expected].concat());
        assert_eq!(postcard::from_bytes::<Sid>(&encoded).unwrap(), sid);
    }

    #[test]
    fn revisions_and_authorities_use_native_values() {
        assert_eq!(
            Sid::new(SidIdentifierAuthority::Nt, [32])
                .unwrap()
                .revision(),
            SidRevision::One
        );
        assert_eq!(SidIdentifierAuthority::from(5), SidIdentifierAuthority::Nt);
        assert_eq!(
            SidIdentifierAuthority::from(42),
            SidIdentifierAuthority::Unknown(42)
        );
        #[cfg(feature = "serde")]
        {
            assert_eq!(postcard::to_stdvec(&SidRevision::One).unwrap(), vec![1]);
            assert!(postcard::from_bytes::<SidRevision>(&[2]).is_err());
            assert_eq!(
                postcard::to_stdvec(&SidIdentifierAuthority::Nt).unwrap(),
                postcard::to_stdvec(&5u64).unwrap()
            );
        }
    }
}
