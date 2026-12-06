use std::fmt;

use serde::{Deserialize, Serialize};

pub const SYSTEM_ROOM_ID: &str = "system";
pub const SYSTEM_FRICTION_MEMORY_ID: &str = "mem:system:friction";

macro_rules! string_id_newtype {
    ($name:ident) => {
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
        #[serde(transparent)]
        pub struct $name(pub String);

        impl $name {
            pub fn new(value: impl Into<String>) -> Self {
                Self(value.into())
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl AsRef<str> for $name {
            fn as_ref(&self) -> &str {
                &self.0
            }
        }

        impl From<String> for $name {
            fn from(value: String) -> Self {
                Self(value)
            }
        }

        impl From<&str> for $name {
            fn from(value: &str) -> Self {
                Self(value.to_string())
            }
        }
    };
}

string_id_newtype!(ActorId);
string_id_newtype!(RoomId);
string_id_newtype!(EventId);
string_id_newtype!(MessageId);
string_id_newtype!(ProjectId);
string_id_newtype!(WorkspaceId);
string_id_newtype!(ScheduleId);
string_id_newtype!(MemoryId);
string_id_newtype!(ExecutionId);
string_id_newtype!(TokenId);
