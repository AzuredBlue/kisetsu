//! Builds the UI's files into the program: a table of each file's path under `/static`, its bytes,
//! the first ten hex digits of its SHA-1 and, for scripts and styles, its bytes compressed. The
//! scripts go in as one file, since a browser takes far longer to load fifty modules than one, even
//! from its cache.

#![expect(
    clippy::panic,
    reason = "a build that cannot read the UI's files must stop"
)]

use std::fmt::Write as _;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::{env, fs};

use flate2::Compression;
use flate2::write::GzEncoder;
use sha1_smol::Sha1;

const BUNDLE: &str = "app.js";

fn collect(folder: &Path, found: &mut Vec<PathBuf>) {
    let mut entries: Vec<PathBuf> = fs::read_dir(folder)
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", folder.display()))
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| panic!("cannot read {}: {error}", folder.display()));
    entries.sort();
    for path in entries {
        if path.is_dir() {
            collect(&path, found);
        } else {
            found.push(path);
        }
    }
}

/// The scripts joined into one, each after those it imports.
#[derive(Default)]
struct Bundle {
    text: String,
    /// The modules already in `text`; a module is named after its place here.
    done: Vec<PathBuf>,
    open: Vec<PathBuf>,
}

impl Bundle {
    /// Adds a module as a function that returns what it exports, and returns its place. Only the
    /// forms the UI uses are understood; any other `import` or `export` stops the build.
    fn add(&mut self, path: &Path) -> usize {
        if let Some(place) = self.done.iter().position(|done| done == path) {
            return place;
        }
        let shown = path.display();
        assert!(
            !self.open.iter().any(|open| open == path),
            "{shown} imports itself through another module"
        );
        self.open.push(path.to_path_buf());
        let source = fs::read_to_string(path)
            .unwrap_or_else(|error| panic!("cannot read {shown}: {error}"))
            .replace("\r\n", "\n");
        // A list of exports closes its file; everywhere else `export` starts a declaration.
        let (code, list) = match source
            .rsplit_once("export{")
            .or(source.rsplit_once("\nexport {"))
        {
            Some((code, list)) => {
                let list = list.trim_end().trim_end_matches(';').strip_suffix('}');
                let list = list.unwrap_or_else(|| panic!("{shown}: code after its export list"));
                (code, list)
            }
            None => (source.as_str(), ""),
        };
        let mut exports: Vec<String> = pairs(list)
            .map(|(name, exported)| format!("{exported}: {name}"))
            .collect();
        let mut body = String::new();
        for line in code.lines() {
            if let Some(rest) = line.strip_prefix("import") {
                let (names, from) = rest
                    .trim()
                    .strip_prefix('{')
                    .and_then(|rest| rest.strip_suffix("';"))
                    .and_then(|rest| rest.split_once("} from '"))
                    .filter(|(_, from)| from.starts_with('.'))
                    .unwrap_or_else(|| panic!("{shown}: cannot bundle `{line}`"));
                let target = path.with_file_name(from);
                let target = fs::canonicalize(&target)
                    .unwrap_or_else(|error| panic!("{shown}: cannot find {from}: {error}"));
                let place = self.add(&target);
                let names: Vec<String> = pairs(names)
                    .map(|(name, local)| format!("{name}: {local}"))
                    .collect();
                let _ = writeln!(body, "const {{ {} }} = $module{place};", names.join(", "));
            } else if let Some(rest) = line.strip_prefix("export") {
                let declared = rest.trim_start();
                let name: String = ["async function ", "function ", "const ", "class "]
                    .iter()
                    .find_map(|keyword| declared.strip_prefix(keyword))
                    .unwrap_or_default()
                    .chars()
                    .take_while(|c| c.is_alphanumeric() || matches!(c, '_' | '$'))
                    .collect();
                assert!(!name.is_empty(), "{shown}: cannot bundle `{line}`");
                exports.push(name);
                let _ = writeln!(body, "{declared}");
            } else {
                let _ = writeln!(body, "{line}");
            }
        }
        self.open.pop();
        let place = self.done.len();
        self.done.push(path.to_path_buf());
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let _ = writeln!(
            self.text,
            "// {name}\nconst $module{place} = (() => {{\n{body}return {{ {} }};\n}})();",
            exports.join(", ")
        );
        place
    }
}

/// The names in the braces of an import or export, each with the name it goes by after `as`.
fn pairs(names: &str) -> impl Iterator<Item = (&str, &str)> {
    names
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(|name| name.split_once(" as ").unwrap_or((name, name)))
}

/// The page with its import map and module loader replaced by the one script.
fn bundled_page(page: &str) -> String {
    let start = page.find("  <script type=\"importmap\">");
    let end = page.find("</body>");
    let (Some(start), Some(end)) = (start, end) else {
        panic!("index.html has no import map before the end of its body");
    };
    format!(
        "{}  <script type=\"module\" src=\"/static/{BUNDLE}?v=@@v:{BUNDLE}@@\"></script>\n{}",
        &page[..start],
        &page[end..]
    )
}

fn main() {
    let manifest = PathBuf::from(env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root = manifest.join("../../../kisetsu/web/static");
    let root = fs::canonicalize(&root)
        .unwrap_or_else(|error| panic!("cannot find the UI at {}: {error}", root.display()));
    println!("cargo:rerun-if-changed={}", root.display());

    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap_or_default());
    let save = |name: &str, text: &str| {
        let path = out.join(name);
        fs::write(&path, text)
            .unwrap_or_else(|error| panic!("cannot write {}: {error}", path.display()));
        path
    };
    let mut bundle = Bundle::default();
    bundle.add(&root.join("js/main.js"));
    let page = fs::read_to_string(root.join("index.html"))
        .unwrap_or_else(|error| panic!("cannot read index.html: {error}"));

    let mut found = Vec::new();
    collect(&root, &mut found);
    let mut files = vec![(BUNDLE.to_owned(), save(BUNDLE, &bundle.text))];
    for path in found {
        println!("cargo:rerun-if-changed={}", path.display());
        let relative = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .components()
            .map(|part| part.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if relative == "index.html" {
            files.push((relative, save("index.html", &bundled_page(&page))));
        } else if !bundle.done.contains(&path) {
            files.push((relative, path));
        }
    }
    let mut table =
        String::from("pub(crate) static EMBEDDED: &[(&str, &[u8], &str, &[u8])] = &[\n");
    for (relative, path) in &files {
        let bytes = fs::read(path)
            .unwrap_or_else(|error| panic!("cannot read {}: {error}", path.display()));
        let gzip = if relative.ends_with(".js") || relative.ends_with(".css") {
            let mut encoder = GzEncoder::new(Vec::new(), Compression::best());
            encoder
                .write_all(&bytes)
                .and_then(|()| encoder.finish())
                .unwrap_or_else(|error| panic!("cannot compress {relative}: {error}"))
        } else {
            Vec::new()
        };
        let digest: String = Sha1::from(bytes).digest().to_string()[..10].to_owned();
        let _ = writeln!(
            table,
            "    ({relative:?}, include_bytes!({:?}), {digest:?}, b\"{}\"),",
            path.display().to_string(),
            gzip.escape_ascii()
        );
    }
    table.push_str("];\n");
    save("embedded.rs", &table);
}
