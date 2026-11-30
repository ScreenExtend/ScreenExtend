//! The client page's string table (`static/i18n/en.json`), embedded into a served page in place
//! of `__SE_I18N__` so the text is there on first paint without a second request.
//! `static/i18n.js` reads it.

use std::sync::OnceLock;

const PLACEHOLDER: &str = "__SE_I18N__";
const STRINGS: &str = include_str!("static/i18n/en.json");

/// `page` with its `__SE_I18N__` placeholder replaced by the string table.
pub(crate) fn embed(page: &str) -> String {
    page.replace(PLACEHOLDER, script_literal())
}

/// The table as a JavaScript literal that is safe inside an inline `<script>`.
fn script_literal() -> &'static str {
    static CELL: OnceLock<String> = OnceLock::new();
    CELL.get_or_init(|| to_script_literal(STRINGS))
}

/// Re-serialises the JSON, which validates it, then escapes what could end the `<script>`
/// element or an old engine's string literal. Those characters only ever occur inside JSON
/// strings, where a `\u` escape means the same thing. A table that does not parse becomes `{}`,
/// and the page falls back to showing keys rather than failing to load.
fn to_script_literal(raw: &str) -> String {
    let value = serde_json::from_str::<serde_json::Value>(raw).unwrap_or_else(|e| {
        teprintln!("[i18n] client string table does not parse: {e}");
        serde_json::Value::Object(serde_json::Map::new())
    });
    let json = value.to_string();
    let mut out = String::with_capacity(json.len() + 16);
    for c in json.chars() {
        match c {
            '<' => out.push_str("\\u003c"),
            '>' => out.push_str("\\u003e"),
            '&' => out.push_str("\\u0026"),
            // line terminators inside a string literal before ES2019
            '\u{2028}' => out.push_str("\\u2028"),
            '\u{2029}' => out.push_str("\\u2029"),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_shipped_table_parses_and_is_script_safe() {
        let parsed: serde_json::Value =
            serde_json::from_str(STRINGS).expect("static/i18n/en.json is valid JSON");
        assert!(parsed.is_object());
        let lit = script_literal();
        assert!(!lit.contains('<') && !lit.contains('>'));
        let back: serde_json::Value = serde_json::from_str(lit).unwrap();
        assert_eq!(back, parsed);
    }

    #[test]
    fn markup_inside_a_string_cannot_close_the_script() {
        let lit = to_script_literal(r#"{"a":"</script><b>&\u2028"}"#);
        assert_eq!(
            lit,
            r#"{"a":"\u003c/script\u003e\u003cb\u003e\u0026\u2028"}"#
        );
        let back: serde_json::Value = serde_json::from_str(&lit).unwrap();
        assert_eq!(back["a"], "</script><b>&\u{2028}");
    }

    #[test]
    fn a_broken_table_becomes_empty() {
        assert_eq!(to_script_literal("{not json"), "{}");
    }

    #[test]
    fn every_page_that_carries_the_placeholder_gets_the_table() {
        for page in [
            include_str!("static/at-capacity.html"),
            include_str!("static/index.html"),
        ] {
            let out = embed(page);
            assert!(!out.contains(PLACEHOLDER));
            if page.contains(PLACEHOLDER) {
                assert!(out.contains(script_literal()));
            }
        }
        assert!(include_str!("static/at-capacity.html").contains(PLACEHOLDER));
    }
}
