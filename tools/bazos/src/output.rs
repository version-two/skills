use std::io::{self, BufWriter, IsTerminal, Write};

use clap::ValueEnum;
use serde::Serialize;
use serde_json::{Map, Value};

use crate::error::Error;
use crate::model::{Ad, Category, Listing, Nested, Price, SearchResult};

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Format {
    /// Single JSON document: indented on a terminal, compact when piped or captured
    Json,
    /// One JSON object per line (listings, ads or categories)
    Jsonl,
    /// Human-readable table
    Table,
}

pub struct Output {
    format: Format,
    fields: Vec<(String, Option<String>)>,
    pretty: bool,
}

impl Output {
    /// A field is `name`, or `name.inner` for the object-valued fields listed in `nested`.
    pub fn new(format: Format, fields: Vec<String>, known: &[&str], nested: Nested) -> Result<Self, Error> {
        if !fields.is_empty() && format == Format::Table {
            return Err(Error::InvalidQuery("--fields applies to json and jsonl output, not to table".into()));
        }
        let fields = fields
            .iter()
            .map(|field| {
                let (name, inner) = match field.split_once('.') {
                    Some((name, inner)) => (name, Some(inner)),
                    None => (field.as_str(), None),
                };
                if !known.contains(&name) {
                    return Err(Error::InvalidQuery(format!("unknown field `{field}`; valid: {}", known.join(", "))));
                }
                if let Some(inner) = inner {
                    let inner_known = nested.iter().find(|(n, _)| *n == name).map(|(_, f)| *f).unwrap_or_default();
                    if !inner_known.contains(&inner) {
                        return Err(Error::InvalidQuery(match inner_known {
                            [] => format!("unknown field `{field}`: `{name}` has no inner fields"),
                            _ => format!("unknown field `{field}`; `{name}` has: {}", inner_known.join(", ")),
                        }));
                    }
                }
                Ok((name.to_string(), inner.map(str::to_string)))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { format, fields, pretty: io::stdout().is_terminal() })
    }

    pub fn search(&self, result: &SearchResult) -> Result<(), Error> {
        self.write(|out| match (self.format, &result.details) {
            (Format::Table, Some(ads)) => ad_table(out, ads),
            (Format::Table, None) => listing_table(out, result.total, &result.listings),
            (Format::Jsonl, Some(ads)) => self.lines(out, ads),
            (Format::Jsonl, None) => self.lines(out, &result.listings),
            (Format::Json, _) => {
                let mut doc = serde_json::to_value(result)?;
                for key in ["listings", "details"] {
                    if let Some(Value::Array(items)) = doc.get_mut(key) {
                        for item in items {
                            *item = self.project(item.take());
                        }
                    }
                }
                self.document(out, &doc)
            }
        })
    }

    pub fn ads(&self, ads: &[Ad]) -> Result<(), Error> {
        self.write(|out| match self.format {
            Format::Table => ad_table(out, ads),
            Format::Jsonl => self.lines(out, ads),
            Format::Json => match self.projected(ads)?.as_slice() {
                [single] => self.document(out, single),
                many => self.document(out, &many),
            },
        })
    }

    pub fn categories(&self, categories: &[Category]) -> Result<(), Error> {
        self.write(|out| match self.format {
            Format::Table => {
                for c in categories {
                    writeln!(out, "{:<16} {:<28} {}", c.slug, c.name, c.url)?;
                }
                Ok(())
            }
            Format::Jsonl => self.lines(out, categories),
            Format::Json => self.document(out, &self.projected(categories)?),
        })
    }

    fn write(&self, render: impl FnOnce(&mut BufWriter<io::StdoutLock>) -> io::Result<()>) -> Result<(), Error> {
        let mut out = BufWriter::new(io::stdout().lock());
        render(&mut out).and_then(|()| out.flush()).map_err(Error::Output)
    }

    fn project(&self, item: Value) -> Value {
        let object = match item {
            Value::Object(object) if !self.fields.is_empty() => object,
            other => return other,
        };
        let mut out = Map::new();
        for (name, inner) in &self.fields {
            match (object.get(name), inner) {
                (Some(value), None) => {
                    out.insert(name.clone(), value.clone());
                }
                (Some(Value::Object(source)), Some(inner)) => {
                    let target = out.entry(name.clone()).or_insert_with(|| Value::Object(Map::new()));
                    if let (Value::Object(target), Some(value)) = (target, source.get(inner)) {
                        target.insert(inner.clone(), value.clone());
                    }
                }
                (Some(Value::Null), Some(_)) => {
                    out.insert(name.clone(), Value::Null);
                }
                // With --details a name such as `category` is an object on the ad but a plain string on the listing.
                _ => {}
            }
        }
        Value::Object(out)
    }

    fn projected<T: Serialize>(&self, items: &[T]) -> io::Result<Vec<Value>> {
        items.iter().map(|item| Ok(self.project(serde_json::to_value(item)?))).collect()
    }

    fn document(&self, out: &mut impl Write, doc: &impl Serialize) -> io::Result<()> {
        if self.pretty {
            serde_json::to_writer_pretty(&mut *out, doc)?;
        } else {
            serde_json::to_writer(&mut *out, doc)?;
        }
        writeln!(out)
    }

    fn lines<T: Serialize>(&self, out: &mut impl Write, items: &[T]) -> io::Result<()> {
        for item in self.projected(items)? {
            serde_json::to_writer(&mut *out, &item)?;
            writeln!(out)?;
        }
        Ok(())
    }
}

fn price_cell(p: &Price) -> String {
    match (p.amount, &p.currency) {
        (Some(a), Some(c)) => format!("{a} {c}"),
        _ => p.raw.clone(),
    }
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        format!("{}…", s.chars().take(n - 1).collect::<String>())
    }
}

fn listing_table(out: &mut impl Write, total: u64, listings: &[Listing]) -> io::Result<()> {
    writeln!(out, "{} of {total} results", listings.len())?;
    for l in listings {
        writeln!(
            out,
            "{:<10} {:<12} {:>12} {:<18} {:>6} {}{}",
            l.date.as_deref().unwrap_or("-"),
            l.id,
            price_cell(&l.price),
            truncate(l.location.as_deref().unwrap_or("-"), 18),
            l.views.map(|v| v.to_string()).unwrap_or_default(),
            if l.top { "[TOP] " } else { "" },
            truncate(&l.title, 70),
        )?;
        writeln!(out, "{:<10} {}", "", l.url)?;
    }
    Ok(())
}

fn ad_table(out: &mut impl Write, ads: &[Ad]) -> io::Result<()> {
    for a in ads {
        writeln!(out, "{} ({})", a.title, a.id)?;
        writeln!(out, "  url:      {}", a.url)?;
        writeln!(out, "  price:    {}", a.price.as_ref().map(price_cell).unwrap_or_default())?;
        writeln!(out, "  date:     {}", a.date.as_deref().unwrap_or("-"))?;
        writeln!(out, "  seller:   {}", a.seller_name.as_deref().unwrap_or("-"))?;
        writeln!(
            out,
            "  location: {} {}",
            a.postal_code.as_deref().unwrap_or(""),
            a.location.as_deref().unwrap_or("")
        )?;
        writeln!(out, "  views:    {}", a.views.map(|v| v.to_string()).unwrap_or_default())?;
        writeln!(out, "  images:   {}", a.images.len())?;
        writeln!(out, "\n{}\n", a.description)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn output(format: Format, fields: &[&str]) -> Result<Output, Error> {
        let fields = fields.iter().map(|f| f.to_string()).collect();
        let mut known = Listing::FIELDS.to_vec();
        known.extend(Ad::FIELDS);
        Output::new(format, fields, &known, Ad::NESTED)
    }

    fn project(fields: &[&str], item: Value) -> String {
        serde_json::to_string(&output(Format::Json, fields).unwrap().project(item)).unwrap()
    }

    #[test]
    fn projection_keeps_requested_fields_in_requested_order() {
        let item = json!({"id": 1, "url": "u", "title": "t", "snippet": "long"});
        assert_eq!(project(&["title", "id"], item.clone()), r#"{"title":"t","id":1}"#);
        assert_eq!(output(Format::Json, &[]).unwrap().project(item.clone()), item);
    }

    #[test]
    fn dotted_fields_reach_into_nested_objects() {
        let ad = json!({
            "id": 1,
            "price": {"raw": "5 €", "kind": "amount", "amount": 5, "currency": "EUR"},
            "category": {"name": "Mobily", "url": "u"},
            "subcategory": null,
        });
        assert_eq!(
            project(&["price.amount", "id", "price.currency", "category.name", "subcategory.name"], ad),
            r#"{"price":{"amount":5,"currency":"EUR"},"id":1,"category":{"name":"Mobily"},"subcategory":null}"#
        );
        let listing = json!({"id": 1, "category": "mobil"});
        assert_eq!(project(&["id", "category.name"], listing), r#"{"id":1}"#);
    }

    #[test]
    fn unknown_fields_and_table_are_rejected() {
        let message = |fields: &[&str]| output(Format::Json, fields).err().unwrap().to_string();
        assert!(message(&["nope"]).contains("valid: id, url"));
        assert!(message(&["price.nope"]).contains("`price` has: raw, kind, amount, currency"));
        assert!(message(&["title.x"]).contains("`title` has no inner fields"));
        assert!(message(&["price.amount.x"]).contains("`price` has:"));
        assert!(output(Format::Table, &["id"]).is_err());
        assert!(output(Format::Jsonl, &["id", "price.amount"]).is_ok());
    }
}
