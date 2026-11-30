//! The fixture index: field mappings and documents, and the source schema derived from them.
//! Pure data; `client::load` creates the index.

use crate::spec::Schema;
use crate::ty::{Ty, V, Vals};
use serde_json::{Value, json};

pub const INDEX: &str = "ppl_hegel";

/// Fixture field -> OpenSearch mapping type, PPL type.
pub const FIELDS: &[(&str, &str, Ty)] = &[
    ("k", "keyword", Ty::Str),
    ("kn", "keyword", Ty::Str), // only numeric-looking strings: valid string->number coercions
    ("t", "text", Ty::Str),
    ("i", "integer", Ty::Int),
    ("l", "long", Ty::Bigint),
    ("d", "double", Ty::Double),
    ("b", "boolean", Ty::Bool),
    ("ts", "date", Ty::Ts),
];

/// The `mappings` body for index creation.
pub fn mappings() -> Value {
    let props: serde_json::Map<String, Value> =
        FIELDS.iter().map(|(n, m, _)| (n.to_string(), json!({ "type": m }))).collect();
    json!({ "properties": props })
}

/// Fixture documents. Values include nulls, missing fields, zeros, negatives and 1e10.
pub fn docs() -> Vec<Value> {
    vec![
        json!({"k":"a","kn":"42","t":"x complete 12 ms","i":1,"l":2,"d":1.5,"b":true,"ts":"2024-01-01T00:00:00Z"}),
        json!({"k":"b","kn":"-7","t":"done complete 7 ms","i":0,"l":-3,"d":0.0,"b":false,"ts":"2024-01-02T12:30:00Z"}),
        json!({"k":"a","kn":"3.5","t":"no match here","i":-5,"l":10000000000i64,"d":-2.25,"b":true,"ts":"2023-12-31T23:59:59Z"}),
        json!({"k":"","kn":"0","t":"","i":7,"l":0,"d":1e10,"b":false,"ts":"2024-06-01T00:00:00Z"}),
        json!({"k":"complete","kn":null,"t":"complete","i":null,"l":null,"d":null,"b":null,"ts":null}),
        json!({"k":"c"}),
        json!({"i":3,"d":3.0}),
    ]
}

/// Exact non-null value sets per column, read off `docs()`. Dates stay Top (no predicate uses them).
fn source_vals() -> std::collections::BTreeMap<String, Vals> {
    let docs = docs();
    FIELDS
        .iter()
        .filter(|(_, m, _)| *m != "date")
        .map(|(n, _, _)| {
            let vs = docs
                .iter()
                .filter_map(|d| match &d[*n] {
                    Value::String(s) => Some(V::S(s.clone())),
                    Value::Bool(b) => Some(V::B(*b)),
                    Value::Number(x) => Some(x.as_i64().map(V::I).unwrap_or_else(|| V::F(x.as_f64().unwrap()))),
                    _ => None,
                })
                .collect();
            (n.to_string(), Vals::Exact(vs))
        })
        .collect()
}

pub fn source_schema() -> Schema {
    Schema {
        cols: FIELDS.iter().map(|(n, _, t)| (n.to_string(), *t)).collect(),
        ordered: false,
        global_agg: false,
        vals: source_vals(),
        all_rows: true,
    }
}
