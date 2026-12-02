//! Column types, value sets (refinements) and value predicates.
//!
//! Types describe columns; refinements describe the values in them. The spec tracks, per column,
//! the exact set of non-null values that may occur (known for fixture columns and literals, `Top`
//! once a function computes something). Value checks on signatures (`[[sig.check]]`) use these sets
//! to predict data-dependent outcomes. Refinements never enter signature matching or schema comparison.

use std::fmt;

string_enum! {
    /// Strings are the names used in the `_plugins/_ppl` response schema and in registry files.
    pub enum Ty {
        Int = "int",
        Bigint = "bigint",
        Double = "double",
        Str = "string",
        Bool = "boolean",
        Ts = "timestamp",
    }
}

/// A registry argument class: a concrete type, or `integral` / `numeric` / `any`.
#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Deserialize)]
#[serde(try_from = "String")]
pub enum ArgClass {
    Any,
    Integral,
    Numeric,
    Is(Ty),
}

impl ArgClass {
    pub fn admits(self, t: Ty) -> bool {
        match self {
            ArgClass::Any => true,
            ArgClass::Integral => matches!(t, Ty::Int | Ty::Bigint),
            ArgClass::Numeric => matches!(t, Ty::Int | Ty::Bigint | Ty::Double),
            ArgClass::Is(c) => c == t,
        }
    }
}

impl TryFrom<String> for ArgClass {
    type Error = String;
    fn try_from(s: String) -> Result<Self, String> {
        match s.as_str() {
            "any" => Ok(ArgClass::Any),
            "integral" => Ok(ArgClass::Integral),
            "numeric" => Ok(ArgClass::Numeric),
            c => Ty::parse(c).map(ArgClass::Is).ok_or_else(|| format!("unknown argument class {c:?}")),
        }
    }
}

impl fmt::Display for ArgClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ArgClass::Any => "any",
            ArgClass::Integral => "integral",
            ArgClass::Numeric => "numeric",
            ArgClass::Is(t) => t.as_str(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum V {
    S(String),
    I(i64),
    F(f64),
    B(bool),
}

/// The non-null values an expression may take. `Exact` lists them all; `Top` means unknown.
#[derive(Clone, Debug, PartialEq)]
pub enum Vals {
    Top,
    Exact(Vec<V>),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Tri {
    Yes,
    No,
    Unknown,
}

string_enum! {
    /// Value predicates usable as `requires` in a signature check.
    pub enum Predicate {
        NumericString = "numeric-string",
        Nonneg = "nonneg",
        Positive = "positive",
        Nonzero = "nonzero",
        TimestampString = "timestamp-string",
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Three-valued on purpose: only clearly-valid and clearly-invalid values give a definite answer,
/// so engine parser quirks (`1e3`, `" 12"`, `NaN`) land on Unknown instead of a wrong prediction.
pub fn pred(p: Predicate, v: &V) -> Tri {
    use Predicate::*;
    let any_digit = |s: &str| s.bytes().any(|b| b.is_ascii_digit());
    let yes_no = |b: bool| if b { Tri::Yes } else { Tri::No };
    match (p, v) {
        (NumericString, V::S(s)) => {
            let body = s.strip_prefix('-').unwrap_or(s);
            let mut parts = body.splitn(2, '.');
            let (a, b) = (parts.next().unwrap_or(""), parts.next());
            if digits(a) && b.is_none_or(digits) {
                Tri::Yes
            } else if !any_digit(s) {
                Tri::No
            } else {
                Tri::Unknown
            }
        }
        (Nonneg, V::I(i)) => yes_no(*i >= 0),
        (Nonneg, V::F(f)) => yes_no(*f >= 0.0),
        (Positive, V::I(i)) => yes_no(*i > 0),
        (Positive, V::F(f)) => yes_no(*f > 0.0),
        (Nonzero, V::I(i)) => yes_no(*i != 0),
        (TimestampString, V::S(s)) => {
            let b = s.as_bytes();
            let shape = b.len() == 19
                && b.iter().enumerate().all(|(i, c)| match i {
                    4 | 7 => *c == b'-',
                    10 => *c == b' ',
                    13 | 16 => *c == b':',
                    _ => c.is_ascii_digit(),
                });
            if shape { Tri::Yes } else if !any_digit(s) { Tri::No } else { Tri::Unknown }
        }
        _ => Tri::Unknown,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn predicates_are_three_valued() {
        use Predicate::*;
        let s = |x: &str| V::S(x.into());
        for (p, v, want) in [
            (NumericString, s("42"), Tri::Yes),
            (NumericString, s("-3.5"), Tri::Yes),
            (NumericString, s("abc"), Tri::No),
            (NumericString, s(""), Tri::No),
            (NumericString, s(" 12"), Tri::Unknown), // engine parser quirks stay unpredicted
            (NumericString, s("1e3"), Tri::Unknown),
            (Nonneg, V::I(0), Tri::Yes),
            (Nonneg, V::I(-1), Tri::No),
            (TimestampString, s("2024-01-01 00:00:00"), Tri::Yes),
            (TimestampString, s("x"), Tri::No),
            (TimestampString, s("2024-01-01"), Tri::Unknown),
        ] {
            assert_eq!(pred(p, &v), want, "{p}({v:?})");
        }
    }
}
