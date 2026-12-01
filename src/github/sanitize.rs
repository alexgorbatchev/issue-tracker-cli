//! Makes control characters in GitHub's JSON inert, so text written by other people
//! cannot drive the terminal that shows it.

/// Replace C0 and C1 control characters, written literally or as JSON escapes, with
/// caret notation. Tab, newline, vertical tab, and carriage return stay.
pub fn json(body: &[u8]) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(body) else {
        return body.to_vec();
    };
    let mut output = String::with_capacity(text.len());
    let mut rest = text;
    // Whether the text so far ends in an escaping backslash.
    let mut escaping = false;
    while let Some(c) = rest.chars().next() {
        if let Some(caret) = caret(u32::from(c)) {
            output.push_str(&caret);
            rest = &rest[c.len_utf8()..];
            continue;
        }
        if let Some(caret) = escaped_control(rest) {
            // The backslash already written escapes the caret notation's own start.
            if escaping {
                output.push('\\');
                escaping = false;
            }
            output.push_str(&caret);
            rest = &rest[6..];
            continue;
        }
        output.push(c);
        escaping = c == '\\' && !escaping;
        rest = &rest[c.len_utf8()..];
    }
    output.into_bytes()
}

/// The control character a six byte JSON escape at the start of `text` stands for.
fn escaped_control(text: &str) -> Option<String> {
    let digits = text.strip_prefix("\\u00")?.get(..2)?;
    if !digits.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    caret(u32::from_str_radix(digits, 16).ok()?)
}

fn caret(code: u32) -> Option<String> {
    let letter = match code {
        0x09 | 0x0a | 0x0b | 0x0d => return None,
        0x00..=0x1f => code,
        0x80..=0x9f => code - 0x80,
        _ => return None,
    };
    let letter = char::from_u32(letter + u32::from('@'))?;
    Some(if letter == '\\' {
        "^\\\\".into()
    } else {
        format!("^{letter}")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_characters_become_carets() {
        let cases = [
            (r#"{"a":"x\u001b[31my"}"#, r#"{"a":"x^[[31my"}"#),
            (r#""\u009B\u0000\u001c""#, r#""^[^@^\\""#),
            (r#""\\u001b""#, r#""\\^[""#),
            (r#""\t\u0009\u000a\u000d""#, r#""\t\u0009\u000a\u000d""#),
            ("\"\u{7}\u{9b}\n\"", "\"^G^[\n\""),
            (r#""é é""#, r#""é é""#),
            (r#""\u00"#, r#""\u00"#),
        ];
        for (body, want) in cases {
            let got = String::from_utf8(json(body.as_bytes())).unwrap();
            assert_eq!(got, want);
        }
        assert_eq!(json(b"\xff"), b"\xff");
    }
}
