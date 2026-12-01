//! Text rules the tracker's output and requests depend on: quoting, URL escaping,
//! and operating system errors.

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use std::{fmt::Display, io, path::Path};
use unicode_general_category::{GeneralCategory, get_general_category};

const UNRESERVED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

/// What one path segment may hold unescaped.
const PATH_SEGMENT: &AsciiSet = &UNRESERVED
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b':')
    .remove(b'=')
    .remove(b'@');

/// Escape one URL path segment.
pub fn path_escape(text: &str) -> String {
    utf8_percent_encode(text, PATH_SEGMENT).to_string()
}

/// Escape a URL query value, with a plus for each space.
pub fn query_escape(text: &str) -> String {
    utf8_percent_encode(text, UNRESERVED)
        .to_string()
        .replace("%20", "+")
}

/// Decode a URL path segment, or name the escape that is not one.
pub fn path_unescape(text: &str) -> Result<String, String> {
    let bytes = text.as_bytes();
    for (start, _) in text.match_indices('%') {
        let escape = &bytes[start..bytes.len().min(start + 3)];
        if escape.len() < 3 || !escape[1..].iter().all(u8::is_ascii_hexdigit) {
            return Err(format!(
                "invalid URL escape {}",
                quote(&String::from_utf8_lossy(escape))
            ));
        }
    }
    Ok(percent_decode_str(text).decode_utf8_lossy().into_owned())
}

/// Quote text the way GraphQL documents and messages show it: double quotes, with
/// control and unprintable characters escaped.
pub fn quote(text: &str) -> String {
    let mut quoted = String::with_capacity(text.len() + 2);
    quoted.push('"');
    for c in text.chars() {
        match c {
            '"' | '\\' => {
                quoted.push('\\');
                quoted.push(c);
            }
            '\x07' => quoted.push_str("\\a"),
            '\x08' => quoted.push_str("\\b"),
            '\x0c' => quoted.push_str("\\f"),
            '\n' => quoted.push_str("\\n"),
            '\r' => quoted.push_str("\\r"),
            '\t' => quoted.push_str("\\t"),
            '\x0b' => quoted.push_str("\\v"),
            c if is_printable(c) => quoted.push(c),
            c if u32::from(c) < 0x20 || c == '\x7f' => {
                quoted.push_str(&format!("\\x{:02x}", u32::from(c)));
            }
            c if u32::from(c) < 0x10000 => quoted.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => quoted.push_str(&format!("\\U{:08x}", u32::from(c))),
        }
    }
    quoted.push('"');
    quoted
}

fn is_printable(c: char) -> bool {
    use GeneralCategory::{
        Control, Format, LineSeparator, ParagraphSeparator, PrivateUse, SpaceSeparator, Surrogate,
        Unassigned,
    };
    c == ' '
        || !matches!(
            get_general_category(c),
            Control
                | Format
                | LineSeparator
                | ParagraphSeparator
                | PrivateUse
                | SpaceSeparator
                | Surrogate
                | Unassigned
        )
}

/// Fold all whitespace onto one line.
pub fn fold(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Join values with a separator.
pub fn join<T: Display>(values: impl IntoIterator<Item = T>, separator: &str) -> String {
    values
        .into_iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(separator)
}

/// The system's reason for an error, in lower case and without its number.
pub fn os_reason(error: &io::Error) -> String {
    let text = error.to_string();
    let text = match error.raw_os_error() {
        Some(code) => text
            .strip_suffix(&format!(" (os error {code})"))
            .unwrap_or(&text),
        None => &text,
    };
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if cfg!(unix) && error.raw_os_error().is_some() => {
            first.to_lowercase().collect::<String>() + chars.as_str()
        }
        _ => text.to_owned(),
    }
}

/// A failed operation on a path, as "open <path>: <reason>".
pub fn path_error(operation: &str, path: &Path, error: &io::Error) -> String {
    format!("{operation} {}: {}", path.display(), os_reason(error))
}

/// Read a file, or say which step failed.
pub fn read_file(path: &Path) -> Result<Vec<u8>, (String, io::Error)> {
    let mut bytes = Vec::new();
    let mut file =
        std::fs::File::open(path).map_err(|error| (path_error("open", path, &error), error))?;
    io::Read::read_to_end(&mut file, &mut bytes)
        .map_err(|error| (path_error("read", path, &error), error))?;
    Ok(bytes)
}

/// How a child process ended, as "exit status 1" or "signal: killed".
pub fn exit_reason(status: std::process::ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            let name = match signal {
                1 => "hangup".to_owned(),
                2 => "interrupt".to_owned(),
                3 => "quit".to_owned(),
                6 => "aborted".to_owned(),
                9 => "killed".to_owned(),
                11 => "segmentation fault".to_owned(),
                13 => "broken pipe".to_owned(),
                15 => "terminated".to_owned(),
                other => other.to_string(),
            };
            return format!("signal: {name}");
        }
    }
    format!("exit status {}", status.code().unwrap_or(-1))
}

/// The last element of a slash-separated path, as "." for an empty one.
pub fn slash_base(path: &str) -> &str {
    if path.is_empty() {
        return ".";
    }
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() {
        return "/";
    }
    trimmed.rsplit('/').next().unwrap_or(trimmed)
}

/// The shortest equivalent of a path of this system.
pub fn clean_native(path: &str) -> String {
    if cfg!(windows) {
        clean_windows(path)
    } else {
        clean(path, '/')
    }
}

/// The shortest equivalent of a Windows path, written with backslashes. A drive or share
/// at its start stays whole.
fn clean_windows(path: &str) -> String {
    let path = path.replace('/', "\\");
    let (volume, rest) = path.split_at(windows_volume(&path));
    if rest.is_empty() {
        // A share names its root by itself.
        return if volume.len() > 1 && volume.starts_with(r"\\") {
            path
        } else {
            format!("{volume}.")
        };
    }
    let cleaned = clean(rest, '\\');
    // What is left must not turn into a drive or a device.
    let guard = if !volume.is_empty() || rest.starts_with(&cleaned) {
        ""
    } else if cleaned
        .split('\\')
        .next()
        .is_some_and(|part| part.contains(':'))
    {
        r".\"
    } else if cleaned.starts_with(r"\??\") || cleaned == r"\??" {
        r"\."
    } else {
        ""
    };
    format!("{volume}{guard}{cleaned}")
}

/// The length of the drive or share a Windows path starts with.
fn windows_volume(path: &str) -> usize {
    let bytes = path.as_bytes();
    let share = |start: usize| {
        let parts = path.get(start..).unwrap_or_default();
        parts
            .match_indices('\\')
            .nth(1)
            .map_or(path.len(), |(end, _)| start + end)
    };
    let starts = |prefix: &str| {
        path.get(..prefix.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
            && bytes.get(prefix.len()).is_none_or(|byte| *byte == b'\\')
    };
    if bytes.get(1) == Some(&b':') {
        2
    } else if bytes.first() != Some(&b'\\') {
        0
    } else if starts(r"\\.\UNC") {
        share(8)
    } else if starts(r"\\.") || starts(r"\\?") || starts(r"\??") {
        let device = path.get(4..).unwrap_or_default();
        device.find('\\').map_or(path.len(), |end| 4 + end)
    } else if bytes.get(1) == Some(&b'\\') {
        share(2)
    } else {
        0
    }
}

/// The shortest equivalent of a path written with `separator`: no empty, "." or
/// resolvable ".." elements.
pub fn clean(path: &str, separator: char) -> String {
    let rooted = path.starts_with(separator);
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split(separator) {
        match part {
            "" | "." => {}
            ".." => match parts.last() {
                Some(&"..") | None if !rooted => parts.push(".."),
                None => {}
                Some(_) => {
                    parts.pop();
                }
            },
            part => parts.push(part),
        }
    }
    let joined = parts.join(&separator.to_string());
    match (rooted, joined.is_empty()) {
        (true, _) => format!("{separator}{joined}"),
        (false, true) => ".".to_owned(),
        (false, false) => joined,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting_escapes_what_cannot_be_printed() {
        let cases = [
            ("plain é 日本 😀", "\"plain é 日本 😀\""),
            ("a\"b\\c", r#""a\"b\\c""#),
            (
                "\x07\x08\x0c\n\r\t\x0b\x1b\x7f",
                r#""\a\b\f\n\r\t\v\x1b\x7f""#,
            ),
            (
                "\u{200d}\u{a0}\u{e000}\u{85}",
                concat!("\"", "\\u200d", "\\u00a0", "\\ue000", "\\u0085", "\""),
            ),
            ("\u{e0001}", r#""\U000e0001""#),
        ];
        for (text, want) in cases {
            assert_eq!(quote(text), want);
        }
    }

    #[test]
    fn urls_escape_segments_and_queries() {
        assert_eq!(
            path_escape("a b/c;d,e?f$&+:=@!"),
            "a%20b%2Fc%3Bd%2Ce%3Ff$&+:=@%21"
        );
        assert_eq!(query_escape("a b+c&é"), "a+b%2Bc%26%C3%A9");
        assert_eq!(path_unescape("a%20b+c"), Ok("a b+c".into()));
        assert_eq!(
            path_unescape("a%zz"),
            Err("invalid URL escape \"%zz\"".into())
        );
        assert_eq!(path_unescape("%2"), Err("invalid URL escape \"%2\"".into()));
    }

    #[test]
    fn paths_clean_like_the_shell_reads_them() {
        for (path, want) in [
            ("", "."),
            ("./a//b/", "a/b"),
            ("a/../b", "b"),
            ("../a/..", ".."),
            ("../../x", "../../x"),
            ("/../a", "/a"),
            ("/", "/"),
            ("a/..", "."),
        ] {
            assert_eq!(clean(path, '/'), want, "{path}");
        }
        for (path, want) in [("", "."), ("/", "/"), ("a/b/", "b"), ("b", "b")] {
            assert_eq!(slash_base(path), want);
        }
    }

    #[test]
    fn windows_paths_keep_their_drive_or_share() {
        for (path, want) in [
            ("./run.log", "run.log"),
            (r"logs\..\run.log", "run.log"),
            ("a/b\\./c", r"a\b\c"),
            ("C:/a/../b", r"C:\b"),
            (r"C:\..\b", r"C:\b"),
            ("C:", "C:."),
            ("C:a/../..", "C:.."),
            ("//server/share/a/../b", r"\\server\share\b"),
            (r"\\server\share\..\..", r"\\server\share\"),
            (r"\\server\share", r"\\server\share"),
            (r"\\server", r"\\server"),
            (r"\\?\C:\a\..\b", r"\\?\C:\b"),
            (r"\\.\UNC\server\share\x\..", r"\\.\UNC\server\share\"),
            (r"\\?\UNC\server\share\x\..\y", r"\\?\UNC\server\share\y"),
            (r"\a\..\??\c:", r"\.\??\c:"),
            (r"a\..\c:", r".\c:"),
            ("", "."),
            (r"\", r"\"),
            (r"c:", r"c:."),
            (r"c:\", r"c:\"),
            (r"c:\abc", r"c:\abc"),
            (r"c:abc\..\..\.\.\..\def", r"c:..\..\def"),
            (r"c:\abc\def\..\..", r"c:\"),
            (r"c:\..\abc", r"c:\abc"),
            (r"c:..\abc", r"c:..\abc"),
            (r"c:\b:\..\..\..\d", r"c:\d"),
            (r"\", r"\"),
            (r"/", r"\"),
            (r"\\i\..\c$", r"\\i\..\c$"),
            (r"\\i\..\i\c$", r"\\i\..\i\c$"),
            (r"\\i\..\I\c$", r"\\i\..\I\c$"),
            (r"\\host\share\foo\..\bar", r"\\host\share\bar"),
            (r"//host/share/foo/../baz", r"\\host\share\baz"),
            (r"\\host\share\foo\..\..\..\..\bar", r"\\host\share\bar"),
            (r"\\.\C:\a\..\..\..\..\bar", r"\\.\C:\bar"),
            (r"\\.\C:\\\\a", r"\\.\C:\a"),
            (r"\\a\b\..\c", r"\\a\b\c"),
            (r"\\a\b", r"\\a\b"),
            (r".\c:", r".\c:"),
            (r".\c:\foo", r".\c:\foo"),
            (r".\c:foo", r".\c:foo"),
            (r"//abc", r"\\abc"),
            (r"///abc", r"\\\abc"),
            (r"//abc//", r"\\abc\\"),
            (r"\\?\C:\", r"\\?\C:\"),
            (r"\\?\C:\a", r"\\?\C:\a"),
            (r"a/../c:", r".\c:"),
            (r"a\..\c:", r".\c:"),
            (r"a/../c:/a", r".\c:\a"),
            (r"a/../../c:", r"..\c:"),
            (r"foo:bar", r"foo:bar"),
            (r"/a/../??/a", r"\.\??\a"),
        ] {
            assert_eq!(clean_windows(path), want, "{path}");
        }
        assert_eq!(
            clean_native("./a//b/../c"),
            ["a", "c"].join(std::path::MAIN_SEPARATOR_STR)
        );
    }

    #[cfg(unix)]
    #[test]
    fn errors_read_as_the_system_names_them() {
        let missing = std::fs::metadata("/definitely/missing").unwrap_err();
        assert_eq!(
            path_error("stat", Path::new("x"), &missing),
            "stat x: no such file or directory"
        );
        assert_eq!(os_reason(&io::Error::other("Custom")), "Custom");
        assert_eq!(fold(" a\n b\t c "), "a b c");
        assert_eq!(join([1, 2], ", "), "1, 2");
    }

    #[cfg(unix)]
    #[test]
    fn exits_name_their_status_or_signal() {
        use std::os::unix::process::ExitStatusExt;
        use std::process::ExitStatus;
        assert_eq!(exit_reason(ExitStatus::from_raw(3 << 8)), "exit status 3");
        for (signal, want) in [
            (1, "hangup"),
            (2, "interrupt"),
            (3, "quit"),
            (6, "aborted"),
            (9, "killed"),
            (11, "segmentation fault"),
            (13, "broken pipe"),
            (15, "terminated"),
            (30, "30"),
        ] {
            assert_eq!(
                exit_reason(ExitStatus::from_raw(signal)),
                format!("signal: {want}")
            );
        }
    }
}
