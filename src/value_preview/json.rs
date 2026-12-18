use std::collections::HashSet;

use serde_json::{Map, Number, Value};

use super::{MAX_PREVIEW_INPUT_BYTES, MAX_PREVIEW_OUTPUT_BYTES};
use crate::db::{query::ColumnMeta, value::CellValue};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct JsonProjection {
    pub text: String,
    pub formatted: bool,
}

impl JsonProjection {
    fn formatted(text: String) -> Self {
        Self {
            text,
            formatted: true,
        }
    }

    fn raw(text: String) -> Self {
        Self {
            text,
            formatted: false,
        }
    }
}

pub fn cell_json(value: &CellValue) -> JsonProjection {
    match value {
        CellValue::Text(text) => text_cell_json(text),
        _ => format_json(&cell_scalar_json(value)).map_or_else(
            || JsonProjection::raw(value.clipboard_text()),
            JsonProjection::formatted,
        ),
    }
}

pub fn row_json(columns: &[ColumnMeta], values: &[CellValue]) -> JsonProjection {
    row_json_by(columns, |index| values.get(index))
}

pub fn row_json_by<'a>(
    columns: &[ColumnMeta],
    value_at: impl Fn(usize) -> Option<&'a CellValue>,
) -> JsonProjection {
    project_row(columns, &value_at)
        .and_then(|value| format_json(&value))
        .map_or_else(
            || JsonProjection::raw(raw_row(columns, &value_at)),
            JsonProjection::formatted,
        )
}

fn text_cell_json(text: &str) -> JsonProjection {
    if text.len() > MAX_PREVIEW_INPUT_BYTES {
        return JsonProjection::raw(text.to_owned());
    }
    let Ok(value) = serde_json::from_str::<Value>(text) else {
        return JsonProjection::raw(text.to_owned());
    };
    format_json(&value).map_or_else(
        || JsonProjection::raw(text.to_owned()),
        JsonProjection::formatted,
    )
}

fn project_row<'a>(
    columns: &[ColumnMeta],
    value_at: &impl Fn(usize) -> Option<&'a CellValue>,
) -> Option<Value> {
    if has_duplicate_names(columns) {
        let mut entries = Vec::with_capacity(columns.len());
        for (index, column) in columns.iter().enumerate() {
            let value = match value_at(index) {
                Some(value) => row_cell_json(value)?,
                None => Value::Null,
            };
            let mut entry = Map::new();
            entry.insert("column".into(), Value::String(column.name.clone()));
            entry.insert("value".into(), value);
            entries.push(Value::Object(entry));
        }
        Some(Value::Array(entries))
    } else {
        let mut object = Map::new();
        for (index, column) in columns.iter().enumerate() {
            let value = match value_at(index) {
                Some(value) => row_cell_json(value)?,
                None => Value::Null,
            };
            object.insert(column.name.clone(), value);
        }
        Some(Value::Object(object))
    }
}

fn row_cell_json(value: &CellValue) -> Option<Value> {
    match value {
        CellValue::Text(text) => {
            if text.len() > MAX_PREVIEW_INPUT_BYTES {
                return None;
            }
            match serde_json::from_str::<Value>(text) {
                Ok(value @ (Value::Object(_) | Value::Array(_))) => Some(value),
                _ => Some(Value::String(text.clone())),
            }
        }
        _ => Some(cell_scalar_json(value)),
    }
}

fn cell_scalar_json(value: &CellValue) -> Value {
    match value {
        CellValue::Null => Value::Null,
        CellValue::Boolean(value) => Value::Bool(*value),
        CellValue::Integer(value) => Value::Number((*value).into()),
        CellValue::Unsigned(value) => Value::Number((*value).into()),
        CellValue::Float(value) => Number::from_f64(*value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(value.to_string())),
        CellValue::Text(value) => Value::String(value.clone()),
        CellValue::Bytes(_)
        | CellValue::MySqlGeometry { .. }
        | CellValue::Date(_)
        | CellValue::Time(_)
        | CellValue::DateTime(_)
        | CellValue::Timestamp(_)
        | CellValue::Unsupported { .. } => Value::String(value.clipboard_text()),
    }
}

fn format_json(value: &Value) -> Option<String> {
    let text = serde_json::to_string_pretty(value).ok()?;
    (text.len() <= MAX_PREVIEW_OUTPUT_BYTES).then_some(text)
}

fn has_duplicate_names(columns: &[ColumnMeta]) -> bool {
    let mut seen = HashSet::with_capacity(columns.len());
    columns
        .iter()
        .any(|column| !seen.insert(column.name.as_str()))
}

fn raw_row<'a>(
    columns: &[ColumnMeta],
    value_at: &impl Fn(usize) -> Option<&'a CellValue>,
) -> String {
    columns
        .iter()
        .enumerate()
        .map(|(index, _)| value_at(index).map_or_else(String::new, CellValue::clipboard_text))
        .collect::<Vec<_>>()
        .join("\t")
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};
    use serde_json::{Value, json};

    use super::{MAX_PREVIEW_INPUT_BYTES, cell_json, row_json};
    use crate::db::{query::ColumnMeta, value::CellValue};

    fn column(name: &str) -> ColumnMeta {
        ColumnMeta {
            name: name.into(),
            type_name: "TEXT".into(),
        }
    }

    #[test]
    fn cell_json_formats_valid_json_text_and_falls_back_to_raw_text() {
        let object = cell_json(&CellValue::Text(r#"{"name":"Ada","active":true}"#.into()));
        assert!(object.formatted);
        assert_eq!(
            serde_json::from_str::<Value>(&object.text).unwrap(),
            json!({"name": "Ada", "active": true})
        );

        let scalar = cell_json(&CellValue::Text("123".into()));
        assert!(scalar.formatted);
        assert_eq!(scalar.text, "123");

        let invalid = cell_json(&CellValue::Text("not-json".into()));
        assert!(!invalid.formatted);
        assert_eq!(invalid.text, "not-json");
    }

    #[test]
    fn cell_json_maps_scalar_and_binary_values_to_json_types() {
        let cases = [
            (CellValue::Null, "null"),
            (CellValue::Boolean(true), "true"),
            (CellValue::Integer(-7), "-7"),
            (CellValue::Unsigned(8), "8"),
            (CellValue::Float(1.5), "1.5"),
            (CellValue::Float(f64::NAN), "\"NaN\""),
            (CellValue::Bytes(vec![0, 1, 255]), "\"0x0001FF\""),
            (
                CellValue::MySqlGeometry {
                    bytes: Vec::new(),
                    wkt: "POINT (1 2)".into(),
                },
                "\"POINT (1 2)\"",
            ),
            (
                CellValue::Date(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()),
                "\"2026-01-02\"",
            ),
            (
                CellValue::Time(NaiveTime::from_hms_opt(3, 4, 5).unwrap()),
                "\"03:04:05\"",
            ),
            (
                CellValue::DateTime(
                    NaiveDateTime::parse_from_str("2026-01-02 03:04:05", "%Y-%m-%d %H:%M:%S")
                        .unwrap(),
                ),
                "\"2026-01-02 03:04:05\"",
            ),
            (
                CellValue::Timestamp(
                    DateTime::parse_from_rfc3339("2026-01-02T03:04:05+00:00").unwrap(),
                ),
                "\"2026-01-02 03:04:05+00:00\"",
            ),
            (
                CellValue::Unsupported {
                    type_name: "CUSTOM".into(),
                    preview: "preview".into(),
                },
                "\"preview\"",
            ),
        ];
        for (value, expected) in cases {
            let projection = cell_json(&value);
            assert!(projection.formatted, "{value:?}");
            assert_eq!(projection.text, expected, "{value:?}");
        }

        let timestamp = cell_json(&CellValue::Timestamp(
            DateTime::<FixedOffset>::parse_from_rfc3339("2026-01-02T03:04:05.5+02:00").unwrap(),
        ));
        assert_eq!(timestamp.text, "\"2026-01-02 03:04:05.5+02:00\"");
    }

    #[test]
    fn row_json_preserves_types_nests_structured_text_and_fills_missing_values() {
        let columns = vec![
            column("id"),
            column("active"),
            column("score"),
            column("note"),
            column("payload"),
            column("tags"),
            column("numeric_text"),
            column("created"),
            column("raw"),
            column("custom"),
            column("missing"),
        ];
        let values = vec![
            CellValue::Integer(7),
            CellValue::Boolean(true),
            CellValue::Float(1.25),
            CellValue::Text("plain".into()),
            CellValue::Text(r#"{"nested":true}"#.into()),
            CellValue::Text("[1,2]".into()),
            CellValue::Text("123".into()),
            CellValue::Date(NaiveDate::from_ymd_opt(2026, 1, 2).unwrap()),
            CellValue::Bytes(vec![0, 1, 255]),
            CellValue::Unsupported {
                type_name: "CUSTOM".into(),
                preview: "preview".into(),
            },
        ];

        let projection = row_json(&columns, &values);
        assert!(projection.formatted);
        let positions = ["\"id\"", "\"active\"", "\"score\"", "\"missing\""]
            .map(|key| projection.text.find(key).expect(key));
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        let value = serde_json::from_str::<Value>(&projection.text).unwrap();
        assert_eq!(value["id"], json!(7));
        assert_eq!(value["active"], json!(true));
        assert_eq!(value["score"], json!(1.25));
        assert_eq!(value["note"], json!("plain"));
        assert_eq!(value["payload"], json!({"nested": true}));
        assert_eq!(value["tags"], json!([1, 2]));
        assert_eq!(value["numeric_text"], json!("123"));
        assert_eq!(value["created"], json!("2026-01-02"));
        assert_eq!(value["raw"], json!("0x0001FF"));
        assert_eq!(value["custom"], json!("preview"));
        assert_eq!(value["missing"], Value::Null);
    }

    #[test]
    fn row_json_uses_column_value_entries_for_duplicate_names() {
        let columns = vec![column("id"), column("id")];
        let values = vec![CellValue::Integer(1), CellValue::Integer(2)];

        let projection = row_json(&columns, &values);
        assert!(projection.formatted);
        assert_eq!(
            serde_json::from_str::<Value>(&projection.text).unwrap(),
            json!([
                {"column": "id", "value": 1},
                {"column": "id", "value": 2},
            ])
        );
    }

    #[test]
    fn json_projection_falls_back_when_input_or_output_is_too_large() {
        let huge_text = "x".repeat(MAX_PREVIEW_INPUT_BYTES + 1);
        let cell = cell_json(&CellValue::Text(huge_text.clone()));
        assert!(!cell.formatted);
        assert_eq!(cell.text, huge_text);

        let columns = vec![column("payload"), column("other")];
        let row = row_json(
            &columns,
            &[
                CellValue::Text(huge_text.clone()),
                CellValue::Text("ok".into()),
            ],
        );
        assert!(!row.formatted);
        assert!(row.text.starts_with(&huge_text));
        assert!(row.text.ends_with("\tok"));

        let bytes = cell_json(&CellValue::Bytes(vec![0; MAX_PREVIEW_INPUT_BYTES]));
        assert!(!bytes.formatted);
        assert!(bytes.text.starts_with("0x"));
    }
}
