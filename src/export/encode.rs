//! A record encoder shared by preview, clipboard and both file paths.
use crate::db::{query::ColumnMeta, value::CellValue};
use std::collections::HashSet;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Format {
    Csv,
    Tsv,
    Jsonl,
    Markdown,
}

impl Format {
    pub(crate) const ALL: [Self; 4] = [Self::Csv, Self::Tsv, Self::Jsonl, Self::Markdown];
    pub(crate) fn extension(self) -> &'static str {
        match self {
            Self::Csv => "csv",
            Self::Tsv => "tsv",
            Self::Jsonl => "jsonl",
            Self::Markdown => "md",
        }
    }
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Csv => "CSV",
            Self::Tsv => "TSV",
            Self::Jsonl => "JSONL",
            Self::Markdown => "Markdown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Options {
    pub format: Format,
    pub headers: bool,
    pub empty_null: bool,
    pub protect: bool,
}

impl Options {
    pub(crate) fn new(file: bool) -> Self {
        Self {
            format: if file { Format::Csv } else { Format::Tsv },
            headers: true,
            empty_null: false,
            protect: false,
        }
    }
    pub(crate) fn delimited(self) -> bool {
        matches!(self.format, Format::Csv | Format::Tsv)
    }
}

pub(crate) struct Encoder<'a> {
    columns: &'a [ColumnMeta],
    options: Options,
    pub pairs: bool,
}

impl<'a> Encoder<'a> {
    pub(crate) fn new(columns: &'a [ColumnMeta], options: Options) -> Self {
        let mut seen = HashSet::new();
        let pairs = options.format == Format::Jsonl
            && columns
                .iter()
                .any(|c| c.name.trim().is_empty() || !seen.insert(&c.name));
        Self {
            columns,
            options,
            pairs,
        }
    }

    pub(crate) fn header(&self) -> Option<String> {
        let names = self.columns.iter().map(|c| c.name.as_str());
        match self.options.format {
            Format::Jsonl => None,
            Format::Markdown => Some(format!(
                "{}\n{}",
                markdown(names),
                markdown(self.columns.iter().map(|_| "---"))
            )),
            _ if self.options.headers => Some(self.delimited(names.map(|s| self.field(s, true)))),
            _ => None,
        }
    }

    fn field(&self, text: &str, protect: bool) -> String {
        let sep = if self.options.format == Format::Csv {
            ','
        } else {
            '\t'
        };
        let prefix = protect
            && self.options.protect
            && (text.starts_with(['\r', '\n', '\t'])
                || text.trim_start().starts_with(['=', '+', '-', '@']));
        let protect = if prefix { "'" } else { "" };
        if text.is_empty() || text == r"\N" || text.contains([sep, '\r', '\n', '"']) {
            format!("\"{protect}{}\"", text.replace('"', "\"\""))
        } else {
            format!("{protect}{text}")
        }
    }

    fn delimited(&self, fields: impl Iterator<Item = String>) -> String {
        fields
            .collect::<Vec<_>>()
            .join(if self.options.format == Format::Csv {
                ","
            } else {
                "\t"
            })
    }

    pub(crate) fn record<'b>(
        &self,
        row: impl ExactSizeIterator<Item = &'b CellValue>,
        number: usize,
    ) -> Result<String, String> {
        if row.len() != self.columns.len() {
            return Err(format!("Row {number} does not match the column count"));
        }
        let mut cells = Vec::with_capacity(self.columns.len());
        for (i, value) in row.enumerate() {
            if matches!(value, CellValue::Unsupported { .. }) {
                return Err(format!("Row {number}, column {} has only a preview", i + 1));
            }
            let field = match self.options.format {
                Format::Jsonl => {
                    let name = &self.columns[i].name;
                    let value = json_value(value);
                    if self.pairs {
                        serde_json::json!({"column":name,"value":value}).to_string()
                    } else {
                        format!("{}:{value}", serde_json::Value::String(name.clone()))
                    }
                }
                Format::Markdown => match value {
                    CellValue::Null => "NULL".into(),
                    CellValue::Text(s) if s.is_empty() => "''".into(),
                    _ => value.clipboard_text(),
                },
                _ => match value {
                    CellValue::Null if self.options.empty_null => String::new(),
                    CellValue::Null => r"\N".into(),
                    _ => self.field(&machine_text(value), matches!(value, CellValue::Text(_))),
                },
            };
            cells.push(field);
        }
        Ok(match self.options.format {
            Format::Jsonl if self.pairs => format!("[{}]", cells.join(",")),
            Format::Jsonl => format!("{{{}}}", cells.join(",")),
            Format::Markdown => markdown(cells.iter().map(String::as_str)),
            _ => self.delimited(cells.into_iter()),
        })
    }
}

fn machine_text(value: &CellValue) -> String {
    if let CellValue::MySqlGeometry { bytes, .. } = value {
        CellValue::Bytes(bytes.clone()).clipboard_text()
    } else {
        value.clipboard_text()
    }
}

fn json_value(value: &CellValue) -> serde_json::Value {
    const MAX_SAFE: u64 = (1 << 53) - 1;
    match value {
        CellValue::Null => serde_json::Value::Null,
        CellValue::Boolean(b) => (*b).into(),
        CellValue::Integer(n) if n.unsigned_abs() <= MAX_SAFE => (*n).into(),
        CellValue::Unsigned(n) if *n <= MAX_SAFE => (*n).into(),
        CellValue::Float(n) if n.is_finite() => (*n).into(),
        _ => machine_text(value).into(),
    }
}

fn markdown<'a>(values: impl Iterator<Item = &'a str>) -> String {
    let fields = values
        .map(|v| {
            v.replace('&', "&amp;")
                .replace('<', "&lt;")
                .replace('>', "&gt;")
                .replace('\\', r"\\")
                .replace('|', r"\|")
                .replace("\r\n", "\n")
                .replace(['\r', '\n'], "<br>")
        })
        .collect::<Vec<_>>();
    format!("| {} |", fields.join(" | "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use CellValue::*;
    fn columns(names: &[&str]) -> Vec<ColumnMeta> {
        names
            .iter()
            .map(|name| ColumnMeta {
                name: name.to_string(),
                type_name: "text".into(),
            })
            .collect()
    }
    #[test]
    fn delimited_values_distinguish_null_and_empty_and_escape_quotes() {
        let cols = columns(&["id", "姓名", "a", "b", "c", "x", "y"]);
        let row = [
            Null,
            Text("".into()),
            Text(r"\N".into()),
            Text("a,\"张\"\n三".into()),
            Text(" =1".into()),
            Integer(-2),
            Bytes(vec![0, 255]),
        ];
        let mut opts = Options::new(true);
        opts.protect = true;
        let e = Encoder::new(&cols, opts);
        assert_eq!(e.header().unwrap(), "id,姓名,a,b,c,x,y");
        assert_eq!(
            e.record(row.iter(), 1).unwrap(),
            "\\N,\"\",\"\\N\",\"a,\"\"张\"\"\n三\",' =1,-2,0x00FF"
        );
        opts.format = Format::Tsv;
        opts.headers = false;
        let e = Encoder::new(&cols, opts);
        assert!(e.header().is_none());
        assert_eq!(
            e.record([Text("a\tb".into())].iter(), 2).unwrap_err(),
            "Row 2 does not match the column count"
        );
        assert!(
            e.record(row.iter(), 1)
                .unwrap()
                .starts_with("\\N\t\"\"\t\"\\N\"")
        );
    }
    #[test]
    fn json_lines_keep_columns_in_order_and_strings_are_never_parsed() {
        let cols = columns(&["id", "id", "", "x", "y", "z"]);
        let mut opts = Options::new(true);
        opts.format = Format::Jsonl;
        let e = Encoder::new(&cols, opts);
        let row = [
            Integer(1),
            Unsigned(u64::MAX),
            Null,
            Text("{}".into()),
            Float(f64::INFINITY),
            Text("a\nb".into()),
        ];
        let line = e.record(row.iter(), 1).unwrap();
        assert_eq!(line.lines().count(), 1);
        let v: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v[0]["value"], 1);
        assert_eq!(v[1]["value"], u64::MAX.to_string());
        assert!(v[2]["value"].is_null());
        assert_eq!(v[3]["value"], "{}");
        assert_eq!(v[4]["value"], "inf");
        assert_eq!(v[5]["value"], "a\nb");
        let cols = columns(&["x", "y"]);
        let e = Encoder::new(&cols, opts);
        assert_eq!(
            e.record([Null, Text("".into())].iter(), 1).unwrap(),
            r#"{"x":null,"y":""}"#
        );
        assert!(
            e.record(
                [
                    Null,
                    Unsupported {
                        type_name: "x".into(),
                        preview: "secret".into()
                    }
                ]
                .iter(),
                3
            )
            .unwrap_err()
            .ends_with("column 2 has only a preview")
        );
    }
    #[test]
    fn markdown_escapes_tables_and_html() {
        assert_eq!(
            markdown(["a|b", "<t>\r\nc", r"a\b"].into_iter()),
            r"| a\|b | &lt;t&gt;<br>c | a\\b |"
        );
    }
}
