//! A key that holds a table, or `false` to turn off what would otherwise be inherited.

use serde::de::value::MapAccessDeserializer;
use serde::de::{Deserialize, Deserializer, MapAccess, Visitor};
use serde::ser::{Serialize, Serializer};

/// A table, or `false`.
#[derive(Debug, Clone, PartialEq)]
pub enum TableOrOff<T> {
    /// `false`: nothing here, whatever `[server]` says.
    Off,
    Table(Box<T>),
}

/// How a table behind a [`TableOrOff`] key names itself in an error.
pub trait Switchable {
    /// The key, e.g. `basic_auth`.
    const KEY: &'static str;
    /// What to write instead of `true`, e.g. `write a table naming the users`.
    const INSTEAD_OF_TRUE: &'static str;
}

/// Written by hand so that a misspelled key inside the table is reported by name, which an untagged
/// enum cannot do.
impl<'de, T: Deserialize<'de> + Switchable> Deserialize<'de> for TableOrOff<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct Setting<T>(std::marker::PhantomData<T>);

        impl<'de, T: Deserialize<'de> + Switchable> Visitor<'de> for Setting<T> {
            type Value = TableOrOff<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "a {} table, or `false`", T::KEY)
            }

            fn visit_bool<E: serde::de::Error>(self, value: bool) -> Result<Self::Value, E> {
                if value {
                    return Err(E::custom(format_args!(
                        "`{} = true` turns nothing on; {}",
                        T::KEY,
                        T::INSTEAD_OF_TRUE
                    )));
                }
                Ok(TableOrOff::Off)
            }

            fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                T::deserialize(MapAccessDeserializer::new(map))
                    .map(|table| TableOrOff::Table(Box::new(table)))
            }
        }

        deserializer.deserialize_any(Setting(std::marker::PhantomData))
    }
}

impl<T: Serialize> Serialize for TableOrOff<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            TableOrOff::Off => serializer.serialize_bool(false),
            TableOrOff::Table(table) => table.serialize(serializer),
        }
    }
}
