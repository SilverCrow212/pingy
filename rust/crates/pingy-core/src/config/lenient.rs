//! Lenient-JSON preprocessor.
//!
//! C# read configs with `JsonCommentHandling.Skip` + `AllowTrailingCommas`;
//! `serde_json` accepts neither. This strips `//` and `/* */` comments and
//! trailing commas — string-aware, so a `"host": "http://x"` value survives —
//! turning lenient input into strict JSON. ~60 lines beats vendoring `json5`
//! (air-gap, plan §5).

/// Strip comments and trailing commas, yielding strict JSON. A leading UTF-8
/// BOM is dropped too: C# read configs via `StreamReader`, which consumes the
/// BOM during decoding, so files written by PowerShell 5.1 / older Notepad
/// parsed fine there — `fs::read_to_string` keeps it and serde rejects it.
/// Malformed input is passed through best-effort — the JSON parser will
/// produce the real error message on whatever remains.
pub fn strip(input: &str) -> String {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let chars: Vec<char> = input.chars().collect();
    let mut out = String::with_capacity(input.len());
    let mut i = 0;

    while i < chars.len() {
        let c = chars[i];
        match c {
            '"' => {
                // Copy the whole string literal verbatim, honoring escapes.
                out.push(c);
                i += 1;
                while i < chars.len() {
                    out.push(chars[i]);
                    match chars[i] {
                        '\\' if i + 1 < chars.len() => {
                            out.push(chars[i + 1]);
                            i += 2;
                        }
                        '"' => {
                            i += 1;
                            break;
                        }
                        _ => i += 1,
                    }
                }
            }
            '/' if i + 1 < chars.len() && chars[i + 1] == '/' => {
                // Line comment — drop to end of line (keep the newline).
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
            }
            '/' if i + 1 < chars.len() && chars[i + 1] == '*' => {
                // Block comment — drop through the closing */.
                i += 2;
                while i + 1 < chars.len() && !(chars[i] == '*' && chars[i + 1] == '/') {
                    i += 1;
                }
                i = (i + 2).min(chars.len());
            }
            ',' => {
                // Trailing comma? Look ahead past whitespace and comments for
                // a closing bracket; if found, the comma is dropped.
                let mut j = i + 1;
                loop {
                    while j < chars.len() && chars[j].is_whitespace() {
                        j += 1;
                    }
                    if j + 1 < chars.len() && chars[j] == '/' && chars[j + 1] == '/' {
                        while j < chars.len() && chars[j] != '\n' {
                            j += 1;
                        }
                    } else if j + 1 < chars.len() && chars[j] == '/' && chars[j + 1] == '*' {
                        j += 2;
                        while j + 1 < chars.len() && !(chars[j] == '*' && chars[j + 1] == '/') {
                            j += 1;
                        }
                        j = (j + 2).min(chars.len());
                    } else {
                        break;
                    }
                }
                if j < chars.len() && (chars[j] == '}' || chars[j] == ']') {
                    // Trailing — skip the comma, keep scanning normally so the
                    // whitespace/comments in between still get processed.
                } else {
                    out.push(',');
                }
                i += 1;
            }
            _ => {
                out.push(c);
                i += 1;
            }
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::strip;
    use serde_json::Value;

    fn parses(s: &str) -> bool {
        serde_json::from_str::<Value>(s).is_ok()
    }

    #[test]
    fn plain_strict_json_is_unchanged() {
        let s = r#"{"a": [1, 2], "b": "x"}"#;
        assert_eq!(strip(s), s);
    }

    #[test]
    fn leading_utf8_bom_is_dropped() {
        // What PowerShell 5.1's `-Encoding utf8` / older Notepad write.
        let s = "\u{feff}{\"a\": 1}";
        assert_eq!(strip(s), "{\"a\": 1}");
        // Only a *leading* BOM is a BOM; anywhere else it's content.
        let mid = "{\"a\": \"\u{feff}\"}";
        assert_eq!(strip(mid), mid);
    }

    #[test]
    fn line_and_block_comments_are_stripped() {
        let s = "{\n  // interval in seconds\n  \"a\": 1, /* inline */ \"b\": 2\n}";
        let out = strip(s);
        assert!(parses(&out), "not strict JSON: {out}");
        assert!(!out.contains("interval in seconds"));
        assert!(!out.contains("inline"));
    }

    #[test]
    fn slashes_inside_strings_survive() {
        // The critical case: a host value that looks like a comment.
        let s = r#"{"host": "http://example.com/path", "p": "a/*b*/c"}"#;
        assert_eq!(strip(s), s);
    }

    #[test]
    fn escaped_quotes_inside_strings_are_handled() {
        let s = r#"{"a": "say \"hi\" // not a comment"}"#;
        assert_eq!(strip(s), s);
    }

    #[test]
    fn trailing_commas_in_objects_and_arrays_are_removed() {
        let s = "{\"a\": [1, 2,], \"b\": {\"c\": 3,},}";
        let out = strip(s);
        assert!(parses(&out), "not strict JSON: {out}");
        assert_eq!(out, "{\"a\": [1, 2], \"b\": {\"c\": 3}}");
    }

    #[test]
    fn trailing_comma_followed_by_comment_then_bracket() {
        let s = "{\"a\": 1, // last\n}";
        let out = strip(s);
        assert!(parses(&out), "not strict JSON: {out}");
    }

    #[test]
    fn commas_inside_strings_survive() {
        let s = r#"{"a": "x,y,z", "tags": ["a,b"]}"#;
        assert_eq!(strip(s), s);
    }

    #[test]
    fn non_trailing_commas_are_kept() {
        let s = "[1,\n2,\n3]";
        assert_eq!(strip(s), s);
    }
}
