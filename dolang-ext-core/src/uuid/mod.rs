mod extension;
mod global;
mod guid;
mod module;

pub use self::guid::{create_guid, downcast_guid, value_to_guid};
pub use self::module::{cast_uuid, create_uuid, value_to_uuid};

pub use extension::UuidExt;
