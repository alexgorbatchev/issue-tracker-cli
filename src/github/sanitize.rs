//! Makes control characters in GitHub's JSON inert, so text written by other people
//! cannot drive the terminal that shows it.

use crate::error::{Error, Result};

/// Replace C0 and C1 control characters, written literally or as JSON escapes, with
/// caret notation. Tab, newline, vertical tab, and carriage return stay.
pub fn json(body: &[u8]) -> Result<Vec<u8>> {
    let text = std::str::from_utf8(body).map_err(|_| Error::message("invalid UTF-8 string"))?;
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
    Ok(output.into_bytes())
}

/// Replace JSON escapes of half a character with the replacement character, as a lone
/// half stands for nothing.
pub fn surrogates(body: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(body.len());
    let mut rest = body;
    while let Some(&byte) = rest.first() {
        let taken = match (byte, code_unit(rest)) {
            (_, Some(0xd800..=0xdbff)) => match code_unit(&rest[6..]) {
                Some(0xdc00..=0xdfff) => 12,
                _ => 0,
            },
            (_, Some(0xdc00..=0xdfff)) => 0,
            (b'\\', _) => 2.min(rest.len()),
            _ => 1,
        };
        if taken == 0 {
            output.extend(b"\\ufffd");
            rest = &rest[6..];
        } else {
            output.extend(&rest[..taken]);
            rest = &rest[taken..];
        }
    }
    output
}

/// The code unit a six byte JSON escape at the start of `body` stands for.
fn code_unit(body: &[u8]) -> Option<u16> {
    let digits = std::str::from_utf8(body.strip_prefix(b"\\u")?.get(..4)?).ok()?;
    if digits.starts_with('+') {
        return None;
    }
    u16::from_str_radix(digits, 16).ok()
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
            let got = String::from_utf8(json(body.as_bytes()).unwrap()).unwrap();
            assert_eq!(got, want);
        }
        assert!(json(b"\xff").is_err());
    }

    #[test]
    fn lone_halves_of_a_character_are_replaced() {
        let cases = [
            (r#""\ud83d\ude00""#, "\u{1f600}"),
            (r#""\uD83D""#, "\u{fffd}"),
            (r#""\ude00x""#, "\u{fffd}x"),
            (r#""\ud83d\ud83d\ude00""#, "\u{fffd}\u{1f600}"),
            (r#""\ud83d\u0041\n""#, "\u{fffd}A\n"),
            (r#""\\ud83d""#, r"\ud83d"),
        ];
        for (body, want) in cases {
            let body = surrogates(body.as_bytes());
            assert_eq!(serde_json::from_slice::<String>(&body).unwrap(), want);
        }
        assert_eq!(surrogates(br"\u+12\"), br"\u+12\");
    }
}
