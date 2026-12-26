//! The UI's files: the page, and everything under `/static`.

use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

use jiff::Timestamp;
use jiff::fmt::rfc2822;
use serde_json::json;
use sha1_smol::Sha1;

use crate::http::{Body, Request, Response};

/// The folders whose scripts the page imports; each module is mapped to its URL with its hash.
const MODULE_DIRS: [&str; 2] = ["js", "vendor"];
/// Where a page read from a folder takes the import map that gives every module its hash, so only
/// what changed is fetched again. The built-in page has none: its scripts are one file.
const IMPORT_MAP_MARK: &str = "@@importmap@@";
const HASH_MARK_START: &str = "@@v:";
const HASH_MARK_END: &str = "@@";

/// A year, for files whose URL carries their hash.
const CACHE_FOREVER: &str = "public, max-age=31536000, immutable";

include!(concat!(env!("OUT_DIR"), "/embedded.rs"));

/// A built-in file: its path, bytes and hash, and its bytes compressed if it is a script or style.
type BuiltIn = (&'static str, &'static [u8], &'static str, &'static [u8]);

/// The UI's files: built into the program, or read from a folder.
#[derive(Debug, Clone)]
pub struct Assets {
    dir: Option<PathBuf>,
}

/// A file's bytes, the tag that changes with them, and when it last changed if that is known.
struct Found {
    bytes: Cow<'static, [u8]>,
    etag: String,
    modified: Option<i64>,
    /// The bytes compressed with gzip; empty when there is no such copy.
    gzip: &'static [u8],
}

impl Assets {
    /// The files in `dir`, read on every request, so changes show without a rebuild.
    pub fn new(dir: PathBuf) -> Self {
        Self { dir: Some(dir) }
    }

    /// The files built into the program.
    pub fn embedded() -> Self {
        Self { dir: None }
    }

    fn built_in(relative: &str) -> Option<&'static BuiltIn> {
        let relative = relative.trim_start_matches('/');
        EMBEDDED.iter().find(|(path, ..)| *path == relative)
    }

    /// The first ten hex digits of the SHA-1 of the file, or `0` when it cannot be read.
    fn digest(&self, relative: &str) -> String {
        let Some(dir) = &self.dir else {
            return Self::built_in(relative)
                .map_or("0", |(_, _, digest, _)| digest)
                .to_owned();
        };
        locate(dir, relative)
            .and_then(|path| fs::read(path).ok())
            .map_or_else(
                || "0".to_owned(),
                |bytes| {
                    Sha1::from(bytes)
                        .digest()
                        .to_string()
                        .chars()
                        .take(10)
                        .collect()
                },
            )
    }

    /// The paths of the scripts under [`MODULE_DIRS`]; none when they are built in as one file.
    fn modules(&self) -> Vec<String> {
        let Some(dir) = &self.dir else {
            return Vec::new();
        };
        let mut modules = Vec::new();
        for folder in MODULE_DIRS {
            collect_scripts(&dir.join(folder), &mut modules);
        }
        modules
            .iter()
            .filter_map(|path| path.strip_prefix(dir).ok())
            .map(slashed)
            .collect()
    }

    fn read(&self, relative: &str) -> Option<Found> {
        let Some(dir) = &self.dir else {
            let (_, bytes, digest, gzip) = Self::built_in(relative)?;
            return Some(Found {
                bytes: Cow::Borrowed(bytes),
                etag: format!("\"{digest}\""),
                modified: None,
                gzip,
            });
        };
        let path = locate(dir, relative)?;
        let meta = fs::metadata(&path).ok()?;
        let bytes = fs::read(&path).ok()?;
        let modified = meta
            .modified()
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok());
        Some(Found {
            etag: format!(
                "\"{}\"",
                &Sha1::from(bytes.as_slice()).digest().to_string()[..10]
            ),
            bytes: Cow::Owned(bytes),
            modified: Some(
                modified.map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(0)),
            ),
            gzip: &[],
        })
    }

    /// Every module under [`MODULE_DIRS`] mapped to its URL with its hash, so the modules a
    /// module imports are versioned too.
    fn import_map(&self) -> String {
        let mut urls: Vec<String> = self
            .modules()
            .iter()
            .map(|relative| format!("/static/{relative}"))
            .collect();
        urls.sort();
        let entries: Vec<String> = urls
            .iter()
            .map(|url| {
                let versioned = format!(
                    "{url}?v={}",
                    self.digest(url.trim_start_matches("/static/"))
                );
                format!("{}: {}", json!(url), json!(versioned))
            })
            .collect();
        format!("{{\"imports\": {{{}}}}}", entries.join(", "))
    }

    /// `index.html` with every `@@v:path@@` replaced by a hash of that file and `@@importmap@@`
    /// by the import map, so a deploy busts the browser cache.
    pub fn page(&self) -> Response {
        let Some(found) = self.read("index.html") else {
            return not_found();
        };
        // The page reads the same whatever line endings the files were checked out with.
        let raw = String::from_utf8_lossy(&found.bytes).replace("\r\n", "\n");
        let mut html = String::with_capacity(raw.len());
        let mut rest = raw.as_str();
        while let Some(start) = rest.find(HASH_MARK_START) {
            let after = &rest[start + HASH_MARK_START.len()..];
            let marked = after.find(HASH_MARK_END).map(|end| &after[..end]);
            match marked.filter(|path| is_mark_path(path)) {
                Some(path) => {
                    html.push_str(&rest[..start]);
                    html.push_str(&self.digest(path));
                    rest = &after[path.len() + HASH_MARK_END.len()..];
                }
                None => {
                    html.push_str(&rest[..start + HASH_MARK_START.len()]);
                    rest = after;
                }
            }
        }
        html.push_str(rest);
        if html.contains(IMPORT_MAP_MARK) {
            html = html.replace(IMPORT_MAP_MARK, &self.import_map());
        }
        Response::text(200, "text/html; charset=utf-8", html)
            .with("cache-control", "no-store, must-revalidate")
    }

    /// A file under `/static`: served for a year when the URL carries its hash, and revalidated
    /// otherwise. Honours ranges and conditional requests, and sends the compressed copy, if there
    /// is one, to a client that takes it.
    pub fn file(&self, relative: &str, request: &Request<'_>) -> Response {
        let Some(Found {
            mut bytes,
            mut etag,
            modified,
            gzip,
        }) = self.read(relative)
        else {
            return not_found();
        };
        let versioned = request
            .raw_query
            .split('&')
            .any(|pair| pair.strip_prefix("v=") == Some(etag.trim_matches('"')));
        // A range is always one of the plain file.
        let packed = !gzip.is_empty()
            && request.header("range").is_none()
            && request.header("accept-encoding").is_some_and(accepts_gzip);
        if packed {
            bytes = Cow::Borrowed(gzip);
            etag.insert_str(1, "gz-");
        }
        let cache = if versioned { CACHE_FOREVER } else { "no-cache" };
        let tagged = |response: Response| {
            let response = response
                .with("cache-control", cache)
                .with("etag", etag.clone());
            if gzip.is_empty() {
                response
            } else {
                response.with("vary", "accept-encoding")
            }
        };
        if is_unchanged(request, &etag, modified) {
            return tagged(Response::new(304, Body::Empty));
        }
        let size = bytes.len();
        let base = |response: Response| {
            let ranges = if packed { "none" } else { "bytes" };
            let response = tagged(response).with("accept-ranges", ranges);
            match modified {
                Some(seconds) => response.with("last-modified", http_date(seconds)),
                None => response,
            }
        };
        let content_type = content_type_of(Path::new(relative));
        match request.header("range").map(|range| byte_range(range, size)) {
            Some(ByteRange::Unsatisfiable) => {
                return Response::text(416, "text/plain; charset=utf-8", "Range Not Satisfiable")
                    .with("content-range", format!("bytes */{size}"));
            }
            Some(ByteRange::Part(start, end)) => {
                let part = bytes.get(start..=end).unwrap_or_default().to_vec();
                return base(
                    Response::new(206, Body::Bytes(part))
                        .with("content-type", content_type)
                        .with("content-range", format!("bytes {start}-{end}/{size}")),
                );
            }
            Some(ByteRange::Whole) | None => {}
        }
        let whole = base(
            Response::new(200, Body::Bytes(bytes.into_owned())).with("content-type", content_type),
        );
        if packed {
            whole.with("content-encoding", "gzip")
        } else {
            whole
        }
    }
}

/// The file a path under `/static` names, if it is one inside `dir`.
fn locate(dir: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = dir.to_path_buf();
    for part in Path::new(relative.trim_start_matches('/')).components() {
        match part {
            Component::Normal(name) if !name.to_string_lossy().contains(['\\', ':']) => {
                path.push(name);
            }
            _ => return None,
        }
    }
    path.is_file().then_some(path)
}

fn not_found() -> Response {
    Response::json(404, &json!({"detail": "Not Found"}))
}

/// A path a hash mark may name: letters, digits, dots, slashes and dashes.
fn is_mark_path(path: &str) -> bool {
    !path.is_empty()
        && path
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '/' | '-'))
}

fn slashed(path: &Path) -> String {
    path.components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/")
}

fn collect_scripts(folder: &Path, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_scripts(&path, found);
        } else if path.extension().is_some_and(|extension| extension == "js") {
            found.push(path);
        }
    }
}

/// The types the UI's files are served with; the same on every platform.
fn content_type_of(path: &Path) -> &'static str {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

pub(crate) fn http_date(seconds: i64) -> String {
    Timestamp::from_second(seconds)
        .map(|at| at.strftime("%a, %d %b %Y %H:%M:%S GMT").to_string())
        .unwrap_or_default()
}

/// Whether an `Accept-Encoding` header names gzip without a weight of zero.
fn accepts_gzip(accepted: &str) -> bool {
    accepted.split(',').any(|coding| {
        let (name, weight) = coding.split_once(';').unwrap_or((coding, ""));
        let refused = weight
            .split_once('=')
            .is_some_and(|(_, weight)| weight.trim().parse() == Ok(0.0_f32));
        name.trim().eq_ignore_ascii_case("gzip") && !refused
    })
}

/// Whether the client holds the current file: its `ETag`, or else the time it was fetched after
/// the file last changed.
fn is_unchanged(request: &Request<'_>, etag: &str, modified: Option<i64>) -> bool {
    if let Some(held) = request.header("if-none-match") {
        return held
            .split(',')
            .map(|tag| tag.trim().trim_start_matches("W/"))
            .any(|tag| tag == etag || tag == "*");
    }
    request
        .header("if-modified-since")
        .and_then(|date| rfc2822::parse(without_weekday(date)).ok())
        .is_some_and(|date| {
            modified.is_some_and(|modified| modified <= date.timestamp().as_second())
        })
}

/// The date without its day name, which is not checked against the date.
fn without_weekday(date: &str) -> &str {
    date.split_once(',')
        .map_or(date, |(_, rest)| rest.trim_start())
}

enum ByteRange {
    /// A range the file has no bytes for.
    Unsatisfiable,
    /// The first and last byte, both included.
    Part(usize, usize),
    /// Not a single byte range: the whole file is sent.
    Whole,
}

/// One range of a `Range: bytes=` header.
fn byte_range(header: &str, size: usize) -> ByteRange {
    let Some(spec) = header.trim().strip_prefix("bytes=") else {
        return ByteRange::Whole;
    };
    if spec.contains(',') {
        return ByteRange::Whole;
    }
    let Some((first, last)) = spec.split_once('-') else {
        return ByteRange::Whole;
    };
    let last_byte = size.saturating_sub(1);
    let (start, end) = match (first.trim().parse::<usize>(), last.trim().parse::<usize>()) {
        (Ok(start), Ok(end)) => (start, end.min(last_byte)),
        (Ok(start), Err(_)) if last.trim().is_empty() => (start, last_byte),
        (Err(_), Ok(suffix)) if first.trim().is_empty() && suffix > 0 => {
            (size.saturating_sub(suffix), last_byte)
        }
        _ => return ByteRange::Whole,
    };
    if size == 0 || start > end || start >= size {
        ByteRange::Unsatisfiable
    } else {
        ByteRange::Part(start, end)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Read as _;

    use flate2::read::GzDecoder;

    use super::*;

    #[test]
    fn a_range_is_read_from_its_header() {
        assert!(matches!(
            byte_range("bytes=0-9", 100),
            ByteRange::Part(0, 9)
        ));
        assert!(matches!(
            byte_range("bytes=90-", 100),
            ByteRange::Part(90, 99)
        ));
        assert!(matches!(
            byte_range("bytes=-10", 100),
            ByteRange::Part(90, 99)
        ));
        assert!(matches!(
            byte_range("bytes=0-999", 100),
            ByteRange::Part(0, 99)
        ));
        assert!(matches!(
            byte_range("bytes=200-", 100),
            ByteRange::Unsatisfiable
        ));
        assert!(matches!(byte_range("bytes=0-1,5-6", 100), ByteRange::Whole));
        assert!(matches!(byte_range("items=0-1", 100), ByteRange::Whole));
    }

    #[test]
    fn the_built_in_page_loads_its_scripts_as_one_file() {
        let Body::Bytes(page) = Assets::embedded().page().body else {
            unreachable!("the page is built in");
        };
        let page = String::from_utf8_lossy(&page);
        let digest = Assets::embedded().digest("app.js");
        assert_ne!(digest, "0");
        assert!(page.contains(&format!("src=\"/static/app.js?v={digest}\"")));
        assert!(!page.contains("importmap") && !page.contains("@@"));
        assert!(Assets::embedded().read("js/main.js").is_none());
    }

    #[test]
    fn gzip_is_taken_only_when_named_and_not_refused() {
        for taken in ["gzip", "deflate, GZIP;q=0.5, br", "gzip ; q = 1.0"] {
            assert!(accepts_gzip(taken), "{taken}");
        }
        for refused in ["", "br", "*", "x-gzip", "gzip;q=0", "gzip; Q=0.000, br"] {
            assert!(!accepts_gzip(refused), "{refused}");
        }
    }

    fn get(path: &str, headers: &[(&str, &str)]) -> Response {
        let request = Request {
            method: "GET".to_owned(),
            path: String::new(),
            raw_query: String::new(),
            headers: headers
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
            body: &mut std::io::empty(),
        };
        Assets::embedded().file(path, &request)
    }

    fn bytes(response: Response) -> Vec<u8> {
        match response.body {
            Body::Bytes(bytes) => bytes,
            _ => Vec::new(),
        }
    }

    #[test]
    fn only_a_matching_version_makes_an_asset_immutable() {
        let assets = Assets::embedded();
        let digest = assets.digest("app.js");
        let cache = |query: &str| {
            let request = Request {
                method: "GET".to_owned(),
                path: String::new(),
                raw_query: query.to_owned(),
                headers: vec![("accept-encoding".into(), "gzip".into())],
                body: &mut std::io::empty(),
            };
            assets
                .file("app.js", &request)
                .header("cache-control")
                .unwrap()
                .to_owned()
        };
        assert_eq!(cache(&format!("x=1&v={digest}")), CACHE_FOREVER);
        for query in ["rev=abc", "v=", "v=stale"] {
            assert_eq!(cache(query), "no-cache");
        }
    }

    #[test]
    fn scripts_are_sent_compressed_to_a_client_that_takes_gzip() {
        let gzip = ("accept-encoding", "gzip, br");
        let plain = get("app.js", &[]);
        let packed = get("app.js", &[gzip]);
        assert_eq!(plain.header("content-encoding"), None);
        assert_eq!(plain.header("accept-ranges"), Some("bytes"));
        assert_eq!(packed.header("content-encoding"), Some("gzip"));
        assert_eq!(packed.header("accept-ranges"), Some("none"));
        let etag = packed.header("etag").unwrap_or_default().to_owned();
        assert_ne!(plain.header("etag"), Some(etag.as_str()));

        let held = ("if-none-match", etag.as_str());
        let unchanged = get("app.js", &[gzip, held]);
        assert_eq!(unchanged.status, 304);
        assert_eq!(get("app.js", &[held]).status, 200);
        let part = get("app.js", &[gzip, ("range", "bytes=0-9")]);
        assert_eq!(part.status, 206);
        assert_eq!(part.header("content-encoding"), None);
        for response in [&plain, &packed, &unchanged, &part] {
            assert_eq!(response.header("vary"), Some("accept-encoding"));
        }

        let whole = bytes(plain);
        assert_eq!(bytes(part), whole[..10]);
        let mut unpacked = Vec::new();
        let read = GzDecoder::new(bytes(packed).as_slice()).read_to_end(&mut unpacked);
        assert!(read.is_ok() && unpacked == whole);

        let icon = get("favicon.ico", &[gzip]);
        assert_eq!(icon.status, 200);
        assert_eq!(icon.header("content-encoding"), None);
        assert_eq!(icon.header("vary"), None);
    }

    #[test]
    fn hash_marks_name_plain_paths_only() {
        assert!(is_mark_path("css/tokens.css"));
        assert!(!is_mark_path("a b"));
        assert!(!is_mark_path(""));
    }
}
