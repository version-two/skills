use serde_json::{Map, Value};

use crate::error::Error;

/// The `--fields` selection: dotted paths into an item, e.g. `id`, `price.amount`, `parameters.name`.
#[derive(Debug)]
pub struct Fields(Vec<Vec<String>>);

impl Fields {
    pub fn parse(raw: &[String]) -> Result<Option<Self>, Error> {
        if raw.is_empty() {
            return Ok(None);
        }
        let mut paths = Vec::new();
        for field in raw {
            let path: Vec<String> = field.split('.').map(|s| s.trim().to_string()).collect();
            if path.iter().any(String::is_empty) {
                return Err(Error::InvalidQuery(format!("empty name in --fields `{field}`")));
            }
            paths.push(path);
        }
        Ok(Some(Self(paths)))
    }

    /// Projects one item, or every item of an array.
    pub fn project(&self, value: &Value) -> Result<Value, Error> {
        match value {
            Value::Array(items) => items.iter().map(|i| self.project(i)).collect::<Result<Vec<_>, _>>().map(Value::Array),
            item => {
                let mut out = Value::Object(Map::new());
                for path in &self.0 {
                    merge(&mut out, pick(item, path, path)?);
                }
                Ok(out)
            }
        }
    }
}

fn pick(src: &Value, rest: &[String], full: &[String]) -> Result<Value, Error> {
    let Some((key, deeper)) = rest.split_first() else {
        return Ok(src.clone());
    };
    match src {
        Value::Object(map) => {
            let inner = map.get(key).ok_or_else(|| {
                let known: Vec<&str> = map.keys().map(String::as_str).collect();
                Error::InvalidQuery(format!(
                    "unknown field `{key}` in --fields `{}`; available: {}",
                    full.join("."),
                    known.join(", ")
                ))
            })?;
            Ok(Value::Object(Map::from_iter([(key.clone(), pick(inner, deeper, full)?)])))
        }
        Value::Array(items) => items.iter().map(|i| pick(i, rest, full)).collect::<Result<Vec<_>, _>>().map(Value::Array),
        Value::Null => Ok(Value::Null),
        _ => Err(Error::InvalidQuery(format!("--fields `{}`: `{key}` is not inside an object", full.join(".")))),
    }
}

fn merge(into: &mut Value, from: Value) {
    match (into, from) {
        (Value::Object(a), Value::Object(b)) => {
            for (key, value) in b {
                match a.get_mut(&key) {
                    Some(existing) => merge(existing, value),
                    None => {
                        a.insert(key, value);
                    }
                }
            }
        }
        (Value::Array(a), Value::Array(b)) => {
            for (x, y) in a.iter_mut().zip(b) {
                merge(x, y);
            }
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn fields(raw: &[&str]) -> Fields {
        Fields::parse(&raw.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap().unwrap()
    }

    fn rejected(raw: &[&str], item: &Value) -> String {
        match fields(raw).project(item) {
            Err(Error::InvalidQuery(m)) => m,
            other => panic!("expected invalid_query, got {other:?}"),
        }
    }

    fn item() -> Value {
        json!({
            "id": 7,
            "name": "ThinkPad",
            "price": {"amount": 709.0, "currency": "EUR", "raw": "709 €"},
            "parameters": [
                {"name": "Displej", "parameters": [{"name": "Panel", "values": ["OLED"]}]},
                {"name": "Pamäť", "parameters": [{"name": "RAM", "values": ["16 GB"]}]}
            ]
        })
    }

    #[test]
    fn no_selection_means_no_projection() {
        assert!(Fields::parse(&[]).unwrap().is_none());
    }

    #[test]
    fn keeps_the_requested_order() {
        let out = fields(&["name", "id"]).project(&item()).unwrap();
        assert_eq!(serde_json::to_string(&out).unwrap(), r#"{"name":"ThinkPad","id":7}"#);
    }

    #[test]
    fn nested_paths_merge_into_one_object() {
        let out = fields(&["price.amount", "id", "price.currency"]).project(&item()).unwrap();
        assert_eq!(out, json!({"price": {"amount": 709.0, "currency": "EUR"}, "id": 7}));
        let whole = fields(&["price.amount", "price"]).project(&item()).unwrap();
        assert_eq!(whole, json!({"price": item()["price"]}));
    }

    #[test]
    fn paths_run_through_arrays() {
        let out = fields(&["parameters.name", "parameters.parameters.values"]).project(&item()).unwrap();
        assert_eq!(
            out,
            json!({"parameters": [
                {"name": "Displej", "parameters": [{"values": ["OLED"]}]},
                {"name": "Pamäť", "parameters": [{"values": ["16 GB"]}]}
            ]})
        );
    }

    #[test]
    fn projects_every_item_of_a_list() {
        let out = fields(&["id"]).project(&json!([{"id": 1, "name": "a"}, {"id": 2, "name": "b"}])).unwrap();
        assert_eq!(out, json!([{"id": 1}, {"id": 2}]));
    }

    #[test]
    fn a_null_parent_stays_null() {
        let out = fields(&["id", "price.amount"]).project(&json!({"id": 1, "price": null})).unwrap();
        assert_eq!(out, json!({"id": 1, "price": null}));
    }

    #[test]
    fn rejects_unknown_and_malformed_fields() {
        assert!(rejected(&["nope"], &item()).contains("available: id, name, price, parameters"));
        assert!(rejected(&["price.nope"], &item()).contains("available: amount, currency, raw"));
        assert!(rejected(&["id.x"], &item()).contains("not inside an object"));
        let raw = vec!["price..amount".to_string()];
        assert!(matches!(Fields::parse(&raw), Err(Error::InvalidQuery(_))));
    }
}
