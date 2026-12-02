//! Executable type spec for a PPL subset. See `GLOSSARY.md` for the terms.
//!
//! - `ty`: column types, value sets and value predicates.
//! - `registry`: the spec's data (`registry/`), typed and validated at load.
//! - `ppl`: the query AST and its rendering.
//! - `spec`: the typing judgment. `predict` turns a query into a `Prediction`; never talks to the engine.
//! - `outcome`: observations, and classifying them against a prediction into buckets.
//! - `fixture`: the fixture index's mappings and documents (pure data).
//! - `client`: engine I/O only.
//! - `records`: the repro ledger and survey records.

/// A closed set of names, one string per variant. Generates `ALL`, `as_str`, `parse`, `Display`,
/// and serde as that string, so an unknown name in a registry file fails at load with the options.
macro_rules! string_enum {
    ($(#[$m:meta])* $vis:vis enum $name:ident { $($(#[$vm:meta])* $v:ident = $s:literal),+ $(,)? }) => {
        $(#[$m])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Debug)]
        $vis enum $name { $($(#[$vm])* $v),+ }

        impl $name {
            pub const ALL: &'static [$name] = &[$($name::$v),+];

            pub fn as_str(self) -> &'static str {
                match self { $($name::$v => $s),+ }
            }

            pub fn parse(s: &str) -> Option<$name> {
                Self::ALL.iter().copied().find(|v| v.as_str() == s)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                let s = String::deserialize(d)?;
                $name::parse(&s).ok_or_else(|| {
                    let all: Vec<&str> = Self::ALL.iter().map(|v| v.as_str()).collect();
                    serde::de::Error::custom(format!("unknown {} {s:?}, expected one of {all:?}", stringify!($name)))
                })
            }
        }
    };
}

pub mod client;
pub mod fixture;
pub mod outcome;
pub mod ppl;
pub mod records;
pub mod registry;
pub mod spec;
pub mod ty;
