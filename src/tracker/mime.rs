//! File types by name and back: a built-in table, extended by the system's own.

use std::{
    collections::{BTreeSet, HashMap},
    path::Path,
    sync::LazyLock,
};

const BUILT_IN: [(&str, &str); 63] = [
    (".ai", "application/postscript"),
    (".apk", "application/vnd.android.package-archive"),
    (".apng", "image/apng"),
    (".avif", "image/avif"),
    (".bin", "application/octet-stream"),
    (".bmp", "image/bmp"),
    (".com", "application/octet-stream"),
    (".css", "text/css; charset=utf-8"),
    (".csv", "text/csv; charset=utf-8"),
    (".doc", "application/msword"),
    (
        ".docx",
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
    ),
    (".ehtml", "text/html; charset=utf-8"),
    (".eml", "message/rfc822"),
    (".eps", "application/postscript"),
    (".exe", "application/octet-stream"),
    (".flac", "audio/flac"),
    (".gif", "image/gif"),
    (".gz", "application/gzip"),
    (".htm", "text/html; charset=utf-8"),
    (".html", "text/html; charset=utf-8"),
    (".ico", "image/vnd.microsoft.icon"),
    (".ics", "text/calendar; charset=utf-8"),
    (".jfif", "image/jpeg"),
    (".jpeg", "image/jpeg"),
    (".jpg", "image/jpeg"),
    (".js", "text/javascript; charset=utf-8"),
    (".json", "application/json"),
    (".m4a", "audio/mp4"),
    (".mjs", "text/javascript; charset=utf-8"),
    (".mp3", "audio/mpeg"),
    (".mp4", "video/mp4"),
    (".oga", "audio/ogg"),
    (".ogg", "audio/ogg"),
    (".ogv", "video/ogg"),
    (".opus", "audio/ogg"),
    (".pdf", "application/pdf"),
    (".pjp", "image/jpeg"),
    (".pjpeg", "image/jpeg"),
    (".png", "image/png"),
    (".ppt", "application/vnd.ms-powerpoint"),
    (
        ".pptx",
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
    ),
    (".ps", "application/postscript"),
    (".rdf", "application/rdf+xml"),
    (".rtf", "application/rtf"),
    (".shtml", "text/html; charset=utf-8"),
    (".svg", "image/svg+xml"),
    (".text", "text/plain; charset=utf-8"),
    (".tif", "image/tiff"),
    (".tiff", "image/tiff"),
    (".txt", "text/plain; charset=utf-8"),
    (".vtt", "text/vtt; charset=utf-8"),
    (".wasm", "application/wasm"),
    (".wav", "audio/wav"),
    (".webm", "audio/webm"),
    (".webp", "image/webp"),
    (".xbl", "text/xml; charset=utf-8"),
    (".xbm", "image/x-xbitmap"),
    (".xht", "application/xhtml+xml"),
    (".xhtml", "application/xhtml+xml"),
    (".xls", "application/vnd.ms-excel"),
    (
        ".xlsx",
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
    ),
    (".xml", "text/xml; charset=utf-8"),
    (".xsl", "text/xml; charset=utf-8"),
];
const ZIP: (&str, &str) = (".zip", "application/zip");

const GLOBS: [&str; 2] = ["/usr/local/share/mime/globs2", "/usr/share/mime/globs2"];
const TYPE_FILES: [&str; 4] = [
    "/etc/mime.types",
    "/etc/apache2/mime.types",
    "/etc/apache/mime.types",
    "/etc/httpd/conf/mime.types",
];

#[derive(Default)]
struct Types {
    by_extension: HashMap<String, String>,
    by_lower_extension: HashMap<String, String>,
    extensions: HashMap<String, BTreeSet<String>>,
}

static TYPES: LazyLock<Types> = LazyLock::new(|| {
    let mut types = Types::built_in();
    if cfg!(unix) {
        types.load_system(&GLOBS, &TYPE_FILES);
    }
    types
});

impl Types {
    fn built_in() -> Self {
        let mut types = Self::default();
        for (extension, media_type) in BUILT_IN.into_iter().chain([ZIP]) {
            types.set(extension, media_type);
        }
        types
    }

    /// Add the first glob database found, or else every type file.
    fn load_system(&mut self, globs: &[&str], files: &[&str]) {
        for path in globs {
            if let Ok(text) = std::fs::read_to_string(path) {
                self.load_globs(&text);
                return;
            }
        }
        for path in files {
            if let Ok(text) = std::fs::read_to_string(path) {
                self.load_types(&text);
            }
        }
    }

    /// Lines read weight:type:glob, in weight order, so the first one seen wins.
    fn load_globs(&mut self, text: &str) {
        for line in text.lines() {
            let fields: Vec<_> = line.split(':').collect();
            let [weight, media_type, glob, ..] = fields[..] else {
                continue;
            };
            let Some(extension) = glob.strip_prefix('*').filter(|_| !weight.starts_with('#'))
            else {
                continue;
            };
            let bare = extension.starts_with('.')
                && extension.len() > 1
                && !extension.contains(['?', '*', '[']);
            if bare && !weight.is_empty() && !self.by_extension.contains_key(extension) {
                self.set(extension, media_type);
            }
        }
    }

    fn load_types(&mut self, text: &str) {
        for line in text.lines() {
            let mut fields = line.split_whitespace();
            let Some(media_type) = fields.next().filter(|field| !field.starts_with('#')) else {
                continue;
            };
            for extension in fields.take_while(|field| !field.starts_with('#')) {
                self.set(&format!(".{extension}"), media_type);
            }
        }
    }

    fn set(&mut self, extension: &str, media_type: &str) {
        let Some(bare) = media_type_only(media_type) else {
            return;
        };
        let media_type = if bare.starts_with("text/") && !media_type.contains("charset") {
            format!("{bare}; charset=utf-8")
        } else {
            media_type.to_owned()
        };
        let lower = extension.to_lowercase();
        self.by_extension
            .insert(extension.to_owned(), media_type.clone());
        self.by_lower_extension.insert(lower.clone(), media_type);
        self.extensions.entry(bare).or_default().insert(lower);
    }

    fn by_extension(&self, extension: &str) -> Option<&str> {
        self.by_extension
            .get(extension)
            .or_else(|| self.by_lower_extension.get(&extension.to_lowercase()))
            .map(String::as_str)
    }

    fn extension(&self, media_type: &str) -> Option<&str> {
        self.extensions
            .get(&media_type_only(media_type)?)?
            .first()
            .map(String::as_str)
    }
}

/// A media type without its parameters, or `None` when it is not one.
fn media_type_only(value: &str) -> Option<String> {
    let bare = value.split(';').next()?.trim().to_lowercase();
    let token = |part: &str| {
        !part.is_empty()
            && part
                .bytes()
                .all(|byte| byte.is_ascii_graphic() && !b"()<>@,;:\\\"/[]?=".contains(&byte))
    };
    let mut parts = bare.splitn(2, '/');
    let valid = parts.next().is_some_and(token) && parts.next().is_none_or(token);
    valid.then_some(bare)
}

/// The extension of a name with its dot, empty when it has none.
pub fn extension(name: &str) -> &str {
    let base = name.rsplit(['/', std::path::MAIN_SEPARATOR]).next();
    base.and_then(|base| base.rfind('.').map(|dot| &base[dot..]))
        .unwrap_or_default()
}

/// The type of a file, by its name.
pub fn type_of(file: &Path) -> &'static str {
    let name = file.to_string_lossy();
    TYPES
        .by_extension(extension(&name))
        .unwrap_or("application/octet-stream")
}

/// The extension files of a type have.
pub fn extension_of(media_type: &str) -> Option<&'static str> {
    TYPES.extension(media_type)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_types_map_both_ways() {
        let types = Types::built_in();
        assert_eq!(types.by_extension(".PNG"), Some("image/png"));
        assert_eq!(types.by_extension(".zip"), Some("application/zip"));
        assert_eq!(types.by_extension(".unknown"), None);
        assert_eq!(types.extension("image/png; q=1"), Some(".png"));
        assert_eq!(types.extension("IMAGE/JPEG"), Some(".jfif"));
        for unknown in ["", "/", "x/y", "a b/c", "image"] {
            assert_eq!(types.extension(unknown), None, "{unknown}");
        }
    }

    #[test]
    fn system_types_extend_the_table() {
        let mut types = Types::built_in();
        types.load_globs("# comment\n50:text/x-log:*.log\n40:other/log:*.log\n50:x/y:*.[ab]\n50:x/y:README\n50:image/x-new:*.png\nbad\n:x/y:*.q\n");
        assert_eq!(
            types.by_extension(".log"),
            Some("text/x-log; charset=utf-8")
        );
        assert_eq!(types.by_extension(".png"), Some("image/png"));
        assert_eq!(types.by_extension(".q"), None);
        types.load_types("# comment\n\ntext/x-a aa ab # ignored\nbad type\nvideo/x-v vv\n");
        assert_eq!(types.by_extension(".ab"), Some("text/x-a; charset=utf-8"));
        assert_eq!(types.by_extension(".vv"), Some("video/x-v"));
        assert_eq!(types.by_extension(".ignored"), None);
    }

    #[test]
    fn the_first_database_found_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let path = |name: &str| dir.path().join(name).display().to_string();
        std::fs::write(path("types"), "x/t tt").unwrap();
        let mut types = Types::default();
        types.load_system(&[&path("globs")], &[&path("missing"), &path("types")]);
        assert_eq!(types.by_extension(".tt"), Some("x/t"));
        std::fs::write(path("globs"), "50:x/g:*.gg").unwrap();
        let mut types = Types::default();
        types.load_system(&[&path("globs")], &[&path("types")]);
        assert_eq!(types.by_extension(".gg"), Some("x/g"));
        assert_eq!(types.by_extension(".tt"), None);
    }

    #[test]
    fn extensions_come_from_the_last_element() {
        assert_eq!(extension("a/b.tar.gz"), ".gz");
        assert_eq!(extension("a.b/c"), "");
        assert_eq!(extension(".bashrc"), ".bashrc");
        assert_eq!(type_of(Path::new("x.pdf")), "application/pdf");
        assert_eq!(type_of(Path::new("x")), "application/octet-stream");
    }
}
