//! Tests for `src/util/json.rs`, attached to it by `#[path]`.

use super::top_level_str;
use serde_json::Value;

#[test]
fn a_top_level_string_reads_as_a_value_reads_it() {
    let texts = [
        r#"{"name":"a"}"#,
        r#"{"name":"a","name":"b"}"#,
        r#"{"name":5}"#,
        r#"{"name":{"name":"inner"}}"#,
        r#"{"other":"a"}"#,
        r#"["name"]"#,
        r#""name""#,
        r#"null"#,
        // A key spelled with a unicode escape still names the field.
        concat!(r#"{"n\"#, r#"u0061me":"escaped"}"#),
    ];
    for text in texts {
        let value: Value = serde_json::from_str(text).unwrap();
        let expected = value
            .get("name")
            .and_then(Value::as_str)
            .map(str::to_string);
        assert_eq!(top_level_str(text, "name").unwrap(), expected, "{text}");
    }
    assert!(top_level_str(r#"{"name":1e999}"#, "name").is_err());
    assert!(top_level_str(r#"{"name":"a"} x"#, "name").is_err());
}
