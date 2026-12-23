use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum CellValue {
    Null,
    Boolean(bool),
    Integer(i64),
    Unsigned(u64),
    Float(f64),
    Text(String),
    Bytes(Vec<u8>),
    MySqlGeometry { bytes: Vec<u8>, wkt: String },
    Date(NaiveDate),
    Time(NaiveTime),
    DateTime(NaiveDateTime),
    Timestamp(DateTime<FixedOffset>),
    Unsupported { type_name: String, preview: String },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CellPreview {
    pub text: String,
    pub original_len: usize,
    pub truncated: bool,
}

impl CellValue {
    /// Render-only representation which avoids calculating the full source
    /// length. The grid only needs the visible prefix and an ellipsis marker.
    pub fn display_text(&self, max_len: usize) -> String {
        match self {
            Self::Null => "<null>".into(),
            Self::Boolean(value) => value.to_string(),
            Self::Integer(value) => value.to_string(),
            Self::Unsigned(value) => value.to_string(),
            Self::Float(value) => value.to_string(),
            Self::Text(value) => bounded_text(value, max_len),
            Self::Bytes(value) => bounded_bytes(value, max_len),
            Self::MySqlGeometry { wkt, .. } => bounded_text(wkt, max_len),
            Self::Date(value) => bounded_text(&value.format("%Y-%m-%d").to_string(), max_len),
            Self::Time(value) => bounded_text(&format_time(*value), max_len),
            Self::DateTime(value) => bounded_text(&format_datetime(*value), max_len),
            Self::Timestamp(value) => bounded_text(&format_timestamp(*value), max_len),
            Self::Unsupported { preview, .. } => bounded_text(preview, max_len),
        }
    }

    pub fn clipboard_text(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Boolean(value) => value.to_string(),
            Self::Integer(value) => value.to_string(),
            Self::Unsigned(value) => value.to_string(),
            Self::Float(value) => value.to_string(),
            Self::Text(value) => value.clone(),
            Self::Bytes(value) => {
                let mut text = String::with_capacity(2 + value.len() * 2);
                text.push_str("0x");
                for byte in value {
                    use std::fmt::Write;
                    let _ = write!(text, "{byte:02X}");
                }
                text
            }
            Self::MySqlGeometry { wkt, .. } => wkt.clone(),
            Self::Date(value) => value.format("%Y-%m-%d").to_string(),
            Self::Time(value) => format_time(*value),
            Self::DateTime(value) => format_datetime(*value),
            Self::Timestamp(value) => format_timestamp(*value),
            Self::Unsupported { preview, .. } => preview.clone(),
        }
    }

    pub fn preview(&self, max_len: usize) -> CellPreview {
        match self {
            Self::Null => CellPreview::complete("<null>", 0),
            Self::Boolean(value) => CellPreview::complete(if *value { "true" } else { "false" }, 1),
            Self::Integer(value) => CellPreview::complete(value.to_string(), 1),
            Self::Unsigned(value) => CellPreview::complete(value.to_string(), 1),
            Self::Float(value) => CellPreview::complete(value.to_string(), 1),
            Self::Text(value) => preview_text(value, max_len),
            Self::Bytes(value) => preview_bytes(value, max_len),
            Self::MySqlGeometry { wkt, .. } => preview_text(wkt, max_len),
            Self::Date(value) => preview_text(&value.format("%Y-%m-%d").to_string(), max_len),
            Self::Time(value) => preview_text(&format_time(*value), max_len),
            Self::DateTime(value) => preview_text(&format_datetime(*value), max_len),
            Self::Timestamp(value) => preview_text(&format_timestamp(*value), max_len),
            Self::Unsupported { preview, .. } => preview_text(preview, max_len),
        }
    }
}

fn format_time(value: NaiveTime) -> String {
    format_seconds(value.format("%H:%M:%S").to_string(), value.nanosecond())
}

pub(crate) fn format_datetime(value: NaiveDateTime) -> String {
    format_seconds(
        value.format("%Y-%m-%d %H:%M:%S").to_string(),
        value.nanosecond(),
    )
}

fn format_timestamp(value: DateTime<FixedOffset>) -> String {
    let base = value.format("%Y-%m-%d %H:%M:%S").to_string();
    let with_fraction = format_seconds(base, value.nanosecond());
    format!("{with_fraction}{}", value.format("%:z"))
}

fn format_seconds(mut base: String, nanoseconds: u32) -> String {
    if nanoseconds != 0 {
        let fraction = format!("{nanoseconds:09}").trim_end_matches('0').to_owned();
        base.push('.');
        base.push_str(&fraction);
    }
    base
}

impl CellPreview {
    fn complete(text: impl Into<String>, original_len: usize) -> Self {
        Self {
            text: text.into(),
            original_len,
            truncated: false,
        }
    }
}

fn preview_text(value: &str, max_len: usize) -> CellPreview {
    let original_len = value.chars().count();
    let truncated = original_len > max_len;
    let mut text = value.chars().take(max_len).collect::<String>();
    if truncated {
        text.push_str("...");
    }
    CellPreview {
        text,
        original_len,
        truncated,
    }
}

fn bounded_text(value: &str, max_len: usize) -> String {
    let mut chars = value.chars();
    let mut text = chars.by_ref().take(max_len).collect::<String>();
    if chars.next().is_some() {
        text.push_str("...");
    }
    text
}

fn bounded_bytes(value: &[u8], max_len: usize) -> String {
    let mut text = String::with_capacity(2 + max_len.saturating_mul(2) + 3);
    text.push_str("0x");
    for byte in value.iter().take(max_len) {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02X}");
    }
    if value.len() > max_len {
        text.push_str("...");
    }
    text
}

fn preview_bytes(value: &[u8], max_len: usize) -> CellPreview {
    let truncated = value.len() > max_len;
    let mut text = String::with_capacity(2 + max_len.saturating_mul(2) + 3);
    text.push_str("0x");
    for byte in value.iter().take(max_len) {
        use std::fmt::Write;
        let _ = write!(text, "{byte:02X}");
    }
    if truncated {
        text.push_str("...");
    }
    CellPreview {
        text,
        original_len: value.len(),
        truncated,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{DateTime, FixedOffset, NaiveDate, NaiveDateTime, NaiveTime};

    use super::CellValue;

    #[test]
    fn null_is_distinct_from_empty_values() {
        assert_ne!(CellValue::Null, CellValue::Text(String::new()));
        assert_ne!(CellValue::Null, CellValue::Bytes(Vec::new()));
    }

    #[test]
    fn display_text_matches_preview_text_without_full_length_scan() {
        let values = [
            CellValue::Null,
            CellValue::Boolean(true),
            CellValue::Integer(-7),
            CellValue::Unsigned(8),
            CellValue::Float(1.5),
            CellValue::Text("alpha-beta".into()),
            CellValue::Bytes(vec![0, 1, 255]),
            CellValue::Unsupported {
                type_name: "CUSTOM".into(),
                preview: "unsupported-value".into(),
            },
        ];
        for value in values {
            assert_eq!(value.display_text(5), value.preview(5).text);
        }
    }

    #[test]
    fn null_preview_is_distinct_from_null_text() {
        assert_eq!(CellValue::Null.preview(40).text, "<null>");
        assert_eq!(CellValue::Text("NULL".into()).preview(40).text, "NULL");
    }

    #[test]
    fn preview_truncates_without_losing_length() {
        let value = CellValue::Text("alpha-beta".into());
        let preview = value.preview(5);

        assert_eq!(preview.text, "alpha...");
        assert_eq!(preview.original_len, 10);
        assert!(preview.truncated);
    }

    #[test]
    fn binary_preview_is_safe_and_bounded() {
        let value = CellValue::Bytes(vec![0, 1, 2, 255]);
        let preview = value.preview(2);

        assert_eq!(preview.text, "0x0001...");
        assert_eq!(preview.original_len, 4);
    }

    #[test]
    fn mysql_geometry_preview_uses_wkt_but_keeps_complete_copy_text() {
        let value = CellValue::MySqlGeometry {
            bytes: vec![0, 0, 0, 0],
            wkt: "POINT(116.397 39.908)".into(),
        };
        assert_eq!(value.clipboard_text(), "POINT(116.397 39.908)");
        assert_eq!(value.preview(5).text, "POINT...");
        assert_eq!(value.preview(5).original_len, 21);
        assert!(value.preview(5).truncated);
    }

    #[test]
    fn temporal_previews_use_database_friendly_formats() {
        let date = NaiveDate::from_ymd_opt(2026, 8, 28).unwrap();
        let time = NaiveTime::from_hms_micro_opt(10, 20, 31, 120_000).unwrap();
        let datetime = NaiveDateTime::new(date, time);
        let zoned = DateTime::<FixedOffset>::from_naive_utc_and_offset(
            datetime,
            FixedOffset::east_opt(8 * 60 * 60).unwrap(),
        );

        assert_eq!(CellValue::Date(date).preview(40).text, "2026-08-28");
        assert_eq!(CellValue::Time(time).preview(40).text, "10:20:31.12");
        assert_eq!(
            CellValue::DateTime(datetime).preview(40).text,
            "2026-08-28 10:20:31.12"
        );
        assert_eq!(
            CellValue::Timestamp(zoned).preview(40).text,
            "2026-08-28 18:20:31.12+08:00"
        );
    }

    #[test]
    fn temporal_preview_omits_zero_fractional_seconds() {
        let value = NaiveDateTime::new(
            NaiveDate::from_ymd_opt(2026, 8, 28).unwrap(),
            NaiveTime::from_hms_opt(10, 20, 31).unwrap(),
        );

        assert_eq!(
            CellValue::DateTime(value).preview(40).text,
            "2026-08-28 10:20:31"
        );
    }
}
