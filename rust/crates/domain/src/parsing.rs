//! Release titles: what a title says about itself (name, episode, season, group, version,
//! resolution, episode range), and how closely its name matches a show's.

use std::borrow::Cow;
use std::collections::HashSet;
use std::sync::LazyLock;

use crate::fuzz;
use crate::patterns::build_regex_pattern;
use crate::rx::{Case, Match, Regex, regexes};

/// The value of a decimal digit: ASCII, or full-width as Japanese titles write them ("Season２").
fn digit_value(c: char) -> Option<u32> {
    c.to_digit(10).or_else(|| {
        ('０'..='９')
            .contains(&c)
            .then(|| u32::from(c) - u32::from('０'))
    })
}

pub(crate) fn is_digit(c: char) -> bool {
    digit_value(c).is_some()
}

/// Quality tags and arc markers are compared as text, so both widths need one spelling.
fn ascii_digits(text: &str) -> Cow<'_, str> {
    if text.is_ascii() || !text.contains(|c| ('０'..='９').contains(&c)) {
        return Cow::Borrowed(text);
    }
    Cow::Owned(
        text.chars()
            .map(|c| {
                digit_value(c)
                    .and_then(|n| char::from_digit(n, 10))
                    .unwrap_or(c)
            })
            .collect(),
    )
}

/// Whether the text is made of digits only.
pub(crate) fn is_number(text: &str) -> bool {
    !text.is_empty() && text.chars().all(is_digit)
}

/// The value of a run of digits; a number too large for an `i64`, or written with any other
/// digits, is `i64::MAX`.
pub(crate) fn number(digits: &str) -> i64 {
    digits
        .chars()
        .try_fold(0_i64, |value, c| {
            let digit = i64::from(digit_value(c)?);
            Some(value.saturating_mul(10).saturating_add(digit))
        })
        .unwrap_or(i64::MAX)
}

/// Whether the character is part of a word.
fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Whether the text has a `first` character directly followed by a `second` one. The patterns
/// that need such a pair are not worth running on a title without it.
fn has_pair(
    text: &str,
    mut first: impl FnMut(char) -> bool,
    second: impl Fn(char) -> bool,
) -> bool {
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if first(c) && chars.peek().is_some_and(|&next| second(next)) {
            return true;
        }
    }
    false
}

/// The fuzzy score from which a release's name is taken for a show's.
pub const FUZZY_MATCH_THRESHOLD: f64 = 85.0;
/// The lowest resolution a release may name to be downloaded, unless the user picks another.
pub const DEFAULT_MIN_RESOLUTION: i64 = 1080;

const STOPWORDS: &[&str] = &[
    "the", "a", "an", "no", "wa", "ga", "to", "de", "ni", "la", "le", "el",
];
/// Words that only say which season or part a title is; two titles sharing nothing else are not
/// one show.
const SEASON_WORDS: &[&str] = &["season", "part", "cour", "final", "stage"];
const ROMAN_NUMERALS: &[(&str, &str)] = &[
    ("x", "10"),
    ("ix", "9"),
    ("viii", "8"),
    ("vii", "7"),
    ("vi", "6"),
    ("v", "5"),
    ("iv", "4"),
    ("iii", "3"),
    ("ii", "2"),
];
const NON_GROUP_TAGS: &[&str] = &[
    "1080p",
    "720p",
    "480p",
    "540p",
    "576p",
    "2160p",
    "4k",
    "hevc",
    "x264",
    "x265",
    "avc",
    "h264",
    "h265",
    "aac",
    "flac",
    "opus",
    "web-dl",
    "webrip",
    "hdtv",
    "dvd",
    "bd",
    "bluray",
    "cr",
    "multisub",
    "multi-sub",
    "multi-subs",
    "multisubs",
    "eng",
    "english",
    "raw",
    "raws",
    "sub",
    "subs",
    "dub",
    "dual-audio",
    "batch",
    "dl",
    "audio",
    "bit",
    "bits",
    "joc",
    "ac3",
    "aac2",
    "av1",
    "dual",
    "jpn",
    "ddp",
    "web",
    "rip",
    "10bit",
    "8bit",
    "multi",
];
/// The letters and digits the tags in `QUALITY_TAGS` and `TRAILING_TAG` start with.
const TAG_STARTS: &str = "124578abcdefhmnoprtuvwx";
/// Widths of a frame and the lines a full frame that wide has.
const LINES_BY_WIDTH: &[(i64, i64)] = &[(3840, 2160), (1920, 1080), (1280, 720)];
/// Which of `RANGE_REGEXES` finds a range in brackets.
const BRACKETED_RANGE: usize = 1;
const SAME_NAME_SCORE: f64 = 85.0;
/// Words a release adds to a show's name without naming anything by them.
const NAME_FILLERS: &[&str] = &["episode", "ep", "tv", "anime", "uncut", "dub", "dubbed"];
const ROMAN_SEASONS: &[(&str, i64)] = &[("ii", 2), ("iii", 3), ("iv", 4), ("v", 5), ("vi", 6)];

regexes! {
    VERSION_REGEX = r"(E[0-9０-９]+|\b[0-9０-９]+)v[0-9０-９]+", Insensitive;
    ROMAN_NUMERAL = r"\b(x|ix|viii|vii|vi|v|iv|iii|ii)\b", Sensitive;
    BRACKETED = r"\[.*?\]|\(.*?\)", Sensitive;
    ORDINAL_SEASON = r"\b([0-9０-９]+)(?:st|nd|rd|th)\s+season\b", Sensitive;
    SHORT_SEASON = r"\bs([0-9０-９]+)\b", Sensitive;
    PUNCTUATION = r#"[:\-_/\\.|+~'\"`]"#, Sensitive;
    /// "SPY×FAMILY" is "Spy x Family".
    TIMES = r"[×✕]", Sensitive;
    /// Only letters and numbers make up a name. The "△" of "Yuru Camp△" and the accents or vowel
    /// marks that follow a letter as characters of their own separate words instead.
    NOT_WORD = r"[^\p{L}\p{N}\s]", Sensitive;
    GROUP_AT_START = r"^\[(.*?)\]", Sensitive;
    /// A scene group ends the name ("...H.264-VARYG.mkv"); a hyphen earlier belongs to the title
    /// or to "WEB-DL".
    SCENE_GROUP = r"-([A-Za-z0-9_]+)(?:\s*\[[0-9a-f]{8}\])?(?:\.(?:mkv|mp4|avi|webm|mov|m4v|ts|torrent))?\s*$", Insensitive;
    EXTRA_FILE = r"\b(?:ncop|nced|op|ed|pv|ova|oad|sp|specials?|trailer|sample|extras?|preview|creditless)\s*\d*\b|\d+\.\d+\s*(?:\[|\(|$)", Insensitive;
    NUMBER_ONLY = r"^(?:E|Ep(?:isode)?[ ._-]*)?([0-9]{1,4})(?:v\d+)?$", Insensitive;
    /// A bracket that holds only an episode number: "05", "05v2", "Ep.05", "12 END".
    EPISODE_BRACKET = r"^(?:EP?\.?\s*)?(([0-9０-９]{1,4})(?:v[0-9０-９]+)?)(?:\s*(?:END|FIN))?$", Insensitive;
    SEASON_X_EPISODE = r"\b([0-9]{1,2})x([0-9]{2,3})\b", Insensitive;
    HEVC_TAG = r"\b(?:[xh][. -]?265|hevc)\b", Insensitive;
    AVC_TAG = r"\b(?:[xh][. -]?264|avc)\b", Insensitive;
    AV1_TAG = r"\bav1\b", Insensitive;
    VP9_TAG = r"\bvp9\b", Insensitive;
    DDP_TAG = r"\b(?:ddp|dd\+|e-?ac-?3)(?:\d|\b|$)", Insensitive;
    AC3_TAG = r"\b(?:ac-?3|dd)(?:\d|\b)", Insensitive;
    AAC_TAG = r"\baac(?:\d|\b)", Insensitive;
    FLAC_TAG = r"\bflac(?:\d|\b)", Insensitive;
    OPUS_TAG = r"\bopus(?:\d|\b)", Insensitive;
    DTS_TAG = r"\bdts\b", Insensitive;
    TRUEHD_TAG = r"\btruehd(?:\d|\b)", Insensitive;
    JAPANESE = r"\b(?:jpn|japanese|jap)\b", Insensitive;
    ENGLISH = r"\b(?:eng|english)\b", Insensitive;
    SPANISH = r"\b(?:spa|esp|spanish)\b", Insensitive;
    FRENCH = r"\b(?:fra|fre|french)\b", Insensitive;
    GERMAN = r"\b(?:deu|ger|german)\b", Insensitive;
    CHINESE = r"\b(?:zho|chi|chinese)\b", Insensitive;
    KOREAN = r"\b(?:kor|korean)\b", Insensitive;
    DUAL_TAG = r"\bdual\b", Insensitive;
    MULTI_TAG = r"\bmulti[ .-]?audio\b", Insensitive;
    WEBDL_TAG = r"\bweb[. -]?dl\b", Insensitive;
    WEBRIP_TAG = r"\bweb[. -]?rip\b", Insensitive;
    BD_TAG = r"\b(?:blu[. -]?ray|bd(?:rip|remux)?)\b", Insensitive;
    HDTV_TAG = r"\bhdtv\b", Insensitive;
    DVD_TAG = r"\bdvd(?:rip)?\b", Insensitive;
    BRACKET_CONTENT = r"\[(.*?)\]", Sensitive;
    VERSION_TAG = r"(?:E[0-9０-９]+|\b[0-9０-９]+)v([0-9０-９]+)\b|[\[(]v([0-9０-９]+)[\])]|\b(?:v|ver\.?|version)\s*([0-9０-９]+)\b", Insensitive;
    REPACK_OR_PROPER = r"\bREPACK[0-9０-９]*\b|\bPROPER[0-9０-９]*\b", Insensitive;
    REPACK_NUMBER = r"\bREPACK([0-9０-９]+)\b", Insensitive;
    COUNTS_SOMETHING_ELSE = r"\b(?:season|part|cour|vol(?:ume)?)\.?$", Insensitive;
    /// A standalone episode number. A "." after it is a file extension, never a fraction ("12.5"
    /// is a recap, not episode 12). "after_more" is set when an episode title (" - The Hero's
    /// Party", " - 2 Heroes") or a language tag ("VOSTFR") follows the number.
    EPISODE_NUMBER = concat!(
        r"(?P<pre>\s*-\s*|\s+)(?:EP?|#)?(?P<num>[0-9０-９]{1,4})(?:\s+(?:END|FINAL|REPACK[0-9０-９]*|PROPER[0-9０-９]*))?",
        r"(?:\s*\(|\s*\[|\s*\.(?P<after>[^0-9０-９]|$)|\s*$|(?P<after_more>\s+-\s+(?:[^0-9０-９\s]|[0-9０-９]+\s+[^\W0-9０-９_])|\s+(?:VOSTFR|VOSTA|VOSTEN|VF|RAW|ENG|x26[45])\b))",
    ), Insensitive;
    VIDEO_EXTENSION = r"\.(?:mkv|mp4|avi|webm|mov|m4v|ts)$", Insensitive;
    AUDIO_CHANNELS = r"\b(?:DDP?|EAC-?3|AC3|AAC|FLAC|OPUS|DTS(?:-HD)?|TrueHD|PCM|DD\+?|Dolby|Atmos)?\s*(?:[1-7]\.[0-2]|2\.0|5\.1|7\.1)\b", Insensitive;
    FRAME_RATE = r"\b[0-9０-９]+(?:\.[0-9０-９]+)?\s*fps\b", Insensitive;
    BIT_DEPTH = r"\b[0-9０-９]{1,2}\s*-?\s*bits?\b", Insensitive;
    QUALITY_TAGS = r"\b(?:2160p|1080p|1080i|720p|576p|540p|480p|4k|8k|UHD|FHD|HD|WEB-?DL|WEBRip|BDRip|BluRay|BD|HDTV|DVD(?:Rip)?|REMUX|Dual-Audio|Multi-Audio|Multi-Subs?|MultiSub|Uncensored|Batch|Complete)\b", Insensitive starting TAG_STARTS;
    DUAL_NUMBERING = r"-\s*([0-9０-９]{1,4})\s*\(\s*S([0-9０-９]{1,2})E([0-9０-９]{1,4})\s*\)", Insensitive;
    SEASON_EPISODE = r"\bS([0-9０-９]{1,2})\s*[-_.]?\s*E([0-9０-９]{1,4})\b", Insensitive;
    SEASON_DASH_EPISODE = r"\b(?:S|Season\s*)([0-9０-９]{1,2})\s*-\s*([0-9０-９]{1,4})\b", Insensitive;
    SEASON_ONLY = r"\b(?:S|Season\s*)([0-9０-９]{1,2})\b", Insensitive;
    YEAR = r"\b(?:19|20)[0-9０-９]{2}\b", Sensitive;
    TRAILING_TAG = concat!(
        r"\b(?:2160p|1080p|1080i|720p|576p|540p|480p|4k|8k|UHD|FHD|HD|WEB-?DL|WEBRip|BDRip|BluRay|BD|HDTV|DVD(?:Rip)?|REMUX|AVC|HEVC|x264|x265|H\.?264|H\.?265|AV1|VP9|AAC|FLAC|OPUS|DDP?|EAC3|AC3|TrueHD|PCM|Dual-Audio|Multi-Audio|Multi-Subs?|MultiSub|DUAL|NF|CR|AMZN|HIDIVE|BILI|REPACK[0-9０-９]?|PROPER|Uncensored|Batch|Complete)\b",
        r"[\s\-_|/:\(\[\{.]*$",
    ), Insensitive starting TAG_STARTS;
    TRAILING_SEPARATORS = r"[\s\-_|/:\(\[\{.]+$", Sensitive;
    LEADING_SEPARATORS = r"^[\s\-_|/:\)\]\}\.]+", Sensitive;
    RESOLUTION = r"\b(2160|1080|720|576|540|480|360)p\b|\b(4k)\b", Insensitive;
    /// A frame size, "1280x720". A cropped picture ("1920x804") is as wide as a full one, so the
    /// width decides when it says more.
    FRAME_SIZE = r"\b([0-9０-９]{3,4})x([0-9０-９]{3,4})\b", Insensitive;
    /// "Collection" only counts set apart in brackets: titles contain the word ("Kantai
    /// Collection").
    BATCH_REGEX = r"\b(?:batch|complete\s+series|complete\s+season)\b|[\[(]\s*collection\s*[\])]", Insensitive;
    BATCH_WORDS = r"[\[(]?\s*\b(?:batch|complete(?:\s+(?:series|season))?)\b\s*[\])]?|[\[(]\s*collection\s*[\])]", Insensitive;
    /// A file's name, or the CRC of one: what a single file is posted under, and a batch is not.
    SINGLE_FILE = r"\.(?:mkv|mp4|avi|webm|mov|m4v|ts)$|[\[(]([0-9A-Fa-f]{8})[\])]", Insensitive;
    OTHER_FORMAT = r"\b(?:movie|film|gekijouban|ova|oav|oads?|ona|specials?|recaps?)\b", Insensitive;
    SEASON_MARKERS = r"\bS[0-9０-９]{1,2}\b|\bseason\s*[0-9０-９]+\b|\b[0-9０-９]+(?:st|nd|rd|th)\s+season\b", Insensitive;
    STAGE = r"([0-9０-９]+)\s*(?:st|nd|rd|th)?\s*(?:[-&]\s*[0-9０-９]+\s*(?:st|nd|rd|th)?\s*)?stage", Sensitive;
    DIGITS = r"[0-9０-９]+", Sensitive;
    PART = r"part\s*([0-9０-９]+)", Sensitive;
    SEASON_NUMBER = r"season\s*([0-9０-９]+)", Sensitive;
    EPISODE_TOKEN = r"\bS[0-9０-９]{1,2}\s*[-_.]?\s*E[0-9０-９]{1,4}(?:v[0-9０-９]+)?\b|\s-\s*[0-9０-９]{1,4}(?:v[0-9０-９]+)?(?P<after>[\s\[(.]|$)", Insensitive;
    SEASON_TAG = r"\bS([0-9０-９]{1,2})\s*[-_.]?\s*E[0-9０-９]{1,4}(?:v[0-9０-９]+)?\b", Insensitive;
    TRAILING_ROMAN = r"\s(ii|iii|iv|v|vi)\s*$", Insensitive;
    LEADING_GROUP = r"^\s*\[[^\]]*\]\s*", Sensitive;
    TRAILING_NAME_SEPARATORS = r"[\s\-_|/:]+$", Sensitive;
    KEY_EXTENSION = r"\.(mkv|mp4|avi)$", Insensitive;
    NOT_ALPHANUMERIC = r"[^0-9a-z]+", Sensitive;
}

/// An episode range: "S01E01-E12", "(01-12)", "[01 ~ 24]", "01~12", a bare "E1-E12", "01-12" or
/// "- 1-12" set apart by spaces, or "- 12 + 13". A bare "1-2" is left out: it is part of a title as
/// often as not ("Ranma 1-2 2024 S03E03").
static RANGE_REGEXES: LazyLock<[Regex; 7]> = LazyLock::new(|| {
    [
        (
            r"\bS[0-9０-９]{1,2}E([0-9０-９]{1,4})\s*-\s*E?([0-9０-９]{1,4})\b",
            Case::Insensitive,
        ),
        (
            r"[\[(]\s*(?:EP?\s*)?([0-9０-９]{1,4})\s*[-~]\s*(?:EP?\s*)?([0-9０-９]{1,4})(?:\s+Fin)?\s*[\])]",
            Case::Insensitive,
        ),
        (r"\b([0-9０-９]{1,4})\s*~\s*([0-9０-９]{1,4})\b", Case::Sensitive),
        (
            r"(?:^|\s)EP?([0-9０-９]{1,4})-(?:EP?)?([0-9０-９]{1,4})(?P<after>$|\s)",
            Case::Insensitive,
        ),
        (r"(?:^|\s)([0-9０-９]{2,4})-([0-9０-９]{2,4})(?P<after>$|\s)", Case::Sensitive),
        (r"\s-\s+([0-9０-９]{1,4})-([0-9０-９]{1,4})(?P<after>$|\s)", Case::Sensitive),
        (
            r"\s-\s+([0-9０-９]{1,4})\s*[+&]\s*([0-9０-９]{1,4})(?P<after>$|[\s\[(])",
            Case::Sensitive,
        ),
    ]
    .map(|(pattern, flags)| Regex::literal(pattern, flags))
});

static SEASON_NAME_PATTERNS: LazyLock<[Regex; 3]> = LazyLock::new(|| {
    [
        r"\bseason\s*([0-9０-９]{1,2})\b",
        r"\b([0-9０-９]{1,2})(?:st|nd|rd|th)\s+season\b",
        r"\bS([0-9０-９]{1,2})\b",
    ]
    .map(|pattern| Regex::literal(pattern, Case::Insensitive))
});

/// What a release title says about itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRelease {
    pub raw_title: String,
    pub title: String,
    pub episode: Option<i64>,
    pub season: Option<i64>,
    pub release_group: Option<String>,
    pub version: i64,
    /// `is_batch` of the raw title.
    pub batch: bool,
}

/// What `match_release_to_show` and `match_parsed` take besides the title and the aliases.
#[derive(Clone, Copy, Debug)]
pub struct MatchOptions<'a> {
    pub threshold: f64,
    /// `prepare_aliases` of the aliases; None prepares them.
    pub prepared_aliases: Option<&'a [(String, String)]>,
    /// For callers that only interpret an already-downloaded release. Callers that choose which
    /// torrents to download leave it false, so a release of another cour of the same arc is never
    /// claimed.
    pub ignore_arc_marker: bool,
    pub allow_fuzzy: bool,
    pub min_resolution: i64,
}

impl Default for MatchOptions<'_> {
    fn default() -> Self {
        Self {
            threshold: FUZZY_MATCH_THRESHOLD,
            prepared_aliases: None,
            ignore_arc_marker: false,
            allow_fuzzy: true,
            min_resolution: DEFAULT_MIN_RESOLUTION,
        }
    }
}

/// Each non-empty alias with its `normalize_alias` form, leaving out those that normalize to
/// nothing.
pub fn prepare_aliases(aliases: &[impl AsRef<str>]) -> Vec<(String, String)> {
    aliases
        .iter()
        .map(AsRef::as_ref)
        .filter(|alias| !alias.is_empty())
        .filter_map(|alias| {
            let normalized = normalize_alias(alias);
            (!normalized.is_empty()).then(|| (alias.to_owned(), normalized))
        })
        .collect()
}

/// `normalize_title` for a show's own name: square brackets there are part of it ("[Oshi no
/// Ko]"), not a tag.
pub fn normalize_alias(alias: &str) -> String {
    normalize_title(&alias.replace(['[', ']'], " "))
}

/// The words of a normalized title that name the show: no stopwords, season words or the
/// season's number.
pub fn meaningful_words(normalized: &str) -> HashSet<&str> {
    let mut words = HashSet::new();
    let mut previous = "";
    for word in normalized.split_whitespace() {
        if !STOPWORDS.contains(&word)
            && !SEASON_WORDS.contains(&word)
            && !(is_number(word) && SEASON_WORDS.contains(&previous))
        {
            words.insert(word);
        }
        previous = word;
    }
    words
}

/// A title in the form names are compared in: lowercase, without bracketed tags, roman numerals
/// and ordinal seasons as numbers ("2nd Season" and "S2" as "season 2"), and only words.
pub fn normalize_title(title: &str) -> String {
    let text = title.to_lowercase().replace(['’', '\''], "");
    let text = BRACKETED.replace_all(&text, " ");
    let text = ROMAN_NUMERAL.replace_all_with(&text, |found| {
        let numeral = found.group(1).unwrap_or_default();
        ROMAN_NUMERALS
            .iter()
            .find(|(roman, _)| *roman == numeral)
            .map_or(numeral, |&(_, number)| number)
            .to_owned()
    });
    let text = if text.contains("season") {
        ORDINAL_SEASON.replace_all(&text, "season $1")
    } else {
        text
    };
    let text = SHORT_SEASON.replace_all(&text, "season $1");
    if text.is_ascii() {
        return single_spaced(&text.replace(|c: char| !c.is_ascii_alphanumeric(), " "));
    }
    let text = PUNCTUATION.replace_all(&text, " ");
    let text = TIMES.replace_all(&text, " x ");
    let text = NOT_WORD.replace_all(&text, " ");
    single_spaced(&text)
}

/// The words of the text with one space between them.
fn single_spaced(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_whitespace() {
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(word);
    }
    out
}

fn is_non_group_tag(text: &str) -> bool {
    NON_GROUP_TAGS.contains(&ascii_digits(text).to_lowercase().as_str())
}

/// A CRC in brackets: 8 or 4 hex digits.
fn is_checksum(text: &str) -> bool {
    matches!(text.len(), 4 | 8) && text.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Technical tags from the release name. A dual track does not imply a particular language.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct MediaTags {
    pub codec: &'static str,
    pub audio: &'static str,
    pub language: String,
    pub media_source: &'static str,
}

pub fn media_tags(title: &str) -> MediaTags {
    // A word in the series title (for example "English") isn't a language tag.
    let title = EPISODE_TOKEN
        .find(title)
        .map_or(title, |marker| &title[marker.end()..]);
    let title = match SCENE_GROUP.find(title).and_then(|m| m.group(1)) {
        Some(group) if !is_non_group_tag(group) => SCENE_GROUP.replace_all(title, ""),
        _ => Cow::Borrowed(title),
    };
    let first = |choices: &[(&Regex, &'static str)]| {
        choices
            .iter()
            .find(|(re, _)| re.is_match(&title))
            .map_or("", |(_, label)| *label)
    };
    let languages = [
        (&JAPANESE, "JPN"),
        (&ENGLISH, "ENG"),
        (&SPANISH, "SPA"),
        (&FRENCH, "FRA"),
        (&GERMAN, "DEU"),
        (&CHINESE, "ZHO"),
        (&KOREAN, "KOR"),
    ]
    .into_iter()
    .filter(|(re, _)| re.is_match(&title))
    .map(|(_, code)| code)
    .collect::<Vec<_>>();
    MediaTags {
        codec: first(&[
            (&HEVC_TAG, "HEVC"),
            (&AVC_TAG, "H.264"),
            (&AV1_TAG, "AV1"),
            (&VP9_TAG, "VP9"),
        ]),
        audio: first(&[
            (&DDP_TAG, "DDP"),
            (&AC3_TAG, "AC3"),
            (&AAC_TAG, "AAC"),
            (&FLAC_TAG, "FLAC"),
            (&OPUS_TAG, "Opus"),
            (&DTS_TAG, "DTS"),
            (&TRUEHD_TAG, "TrueHD"),
        ]),
        language: if languages.is_empty() {
            first(&[(&DUAL_TAG, "Dual"), (&MULTI_TAG, "Multi")]).to_owned()
        } else {
            languages.join("+")
        },
        media_source: first(&[
            (&WEBDL_TAG, "WEB-DL"),
            (&WEBRIP_TAG, "WEBRip"),
            (&BD_TAG, "BluRay"),
            (&HDTV_TAG, "HDTV"),
            (&DVD_TAG, "DVD"),
        ]),
    }
}

/// The release group, whether at the start ("[SubsPlease]"), at the end ("[Varyg]") or a scene
/// suffix ("-VARYG").
pub fn extract_release_group_tag(raw_title: &str) -> Option<String> {
    if let Some(found) = GROUP_AT_START.find(raw_title.trim()) {
        let candidate = found.group(1).unwrap_or_default().trim();
        // An empty leading bracket names no group and ends the search.
        if candidate.is_empty() {
            return None;
        }
        if !is_non_group_tag(candidate)
            && !is_number(candidate)
            && !is_checksum(candidate)
            && !SEASON_EPISODE.is_match(candidate)
        {
            return Some(candidate.to_owned());
        }
    }

    // Some releases append an alternate title after the scene group.
    // Match the outer pair, since an alternate title can contain a year
    // or another parenthesized subtitle of its own.
    let mut scene_title = raw_title.trim_end();
    if scene_title.ends_with(')') {
        let mut depth = 0;
        for (i, ch) in scene_title.char_indices().rev() {
            match ch {
                ')' => depth += 1,
                '(' => {
                    depth -= 1;
                    if depth == 0 {
                        if let Some(prefix) = scene_title[..i].strip_suffix(' ') {
                            scene_title = prefix;
                        }
                        break;
                    }
                }
                _ => {}
            }
        }
    }
    if let Some(candidate) = SCENE_GROUP
        .find(scene_title)
        .filter(|m| {
            let prefix = &raw_title[..m.start()];
            QUALITY_TAGS.is_match(prefix)
                || RESOLUTION.is_match(prefix)
                || AVC_TAG.is_match(prefix)
                || HEVC_TAG.is_match(prefix)
                || AV1_TAG.is_match(prefix)
                || VP9_TAG.is_match(prefix)
        })
        .and_then(|found| found.group(1))
        .filter(|candidate| {
            !is_non_group_tag(candidate) && candidate.len() >= 2 && !is_number(candidate)
        })
    {
        return Some(candidate.to_owned());
    }

    let brackets: Vec<&str> = BRACKET_CONTENT
        .find_iter(raw_title)
        .filter_map(|found| found.group(1))
        .collect();
    brackets
        .into_iter()
        .rev()
        .map(str::trim)
        .find(|value| {
            !value.is_empty()
                && !is_checksum(value)
                && !is_non_group_tag(value)
                && !is_number(value)
        })
        .map(str::to_owned)
}

/// The title the way most groups write one, which is what the patterns read: "[Group] Show - 05".
/// Two other styles are rewritten to it, "[Group]_Show_-_05_[1080p]" and "[Group][Show][05][1080p]".
fn plainly_written(raw_title: &str) -> Cow<'_, str> {
    bracketed_name(raw_title).map_or_else(|| spaced_name(raw_title), Cow::Owned)
}

/// The title with its underscores as spaces, when they stand for spaces: nothing else separates the
/// words, or they set the episode apart ("Show Season 2_-_05"). Any other underscore belongs to the
/// name ("SAC_2045", "Ranma 1_2"), and so does one in the group's tag.
fn spaced_name(raw_title: &str) -> Cow<'_, str> {
    if !raw_title.contains('_') {
        return Cow::Borrowed(raw_title);
    }
    let after_group = LEADING_GROUP
        .find(raw_title)
        .map_or(0, |group| group.as_str().trim_end().len());
    let (group, name) = raw_title.split_at(after_group);
    let separates = name.contains("_-_")
        || !BRACKETED
            .replace_all(name, "")
            .contains(char::is_whitespace);
    if separates {
        Cow::Owned(format!("{group}{}", name.replace('_', " ")))
    } else {
        Cow::Borrowed(raw_title)
    }
}

/// "[Group][Show][05][1080p]" as "[Group] Show - 05 [1080p]", or None when text stands outside the
/// brackets or none of them holds an episode number after a name.
fn bracketed_name(raw_title: &str) -> Option<String> {
    let between = [' ', '_'];
    let (group, mut rest) = raw_title.trim().strip_prefix('[')?.split_once(']')?;
    let mut name: Vec<&str> = Vec::new();
    let episode = loop {
        let tag = rest.trim_start_matches(between).strip_prefix('[')?;
        let (tag, after) = tag.split_once(']')?;
        rest = after;
        let tag = tag.trim();
        let episode = EPISODE_BRACKET
            .find(tag)
            .filter(|found| {
                !found
                    .group(2)
                    .map(number)
                    .is_some_and(is_year_or_resolution)
            })
            .and_then(|found| found.group(1));
        match episode {
            Some(episode) if !name.is_empty() => break episode,
            // What names the show has letters and is no quality tag.
            None if tag.contains(char::is_alphabetic) && !is_non_group_tag(tag) => name.push(tag),
            _ => {}
        }
    };
    let tags = VIDEO_EXTENSION.replace_all(rest, "");
    let outside = BRACKETED.replace_all(&tags, "");
    outside
        .trim_matches(between)
        .is_empty()
        .then(|| format!("[{group}] {} - {episode} {rest}", name.join(" ")))
}

/// Whether a number on its own is more likely a year or a resolution than an episode.
fn is_year_or_resolution(number: i64) -> bool {
    (1950..=2039).contains(&number) || matches!(number, 360 | 480 | 540 | 720 | 1080 | 1440 | 2160)
}

/// Whether `VERSION_TAG` can match: a "v" with no letter before it, then a digit, a
/// space or an "e".
fn has_version_mark(raw_title: &str) -> bool {
    let mut in_word = false;
    has_pair(
        raw_title,
        |c| {
            let starts = matches!(c, 'v' | 'V') && !in_word;
            in_word = c.is_ascii_alphabetic() || c == '_';
            starts
        },
        |next| is_digit(next) || next.is_whitespace() || matches!(next, 'e' | 'E'),
    )
}

/// The release's version: "v2", "[v3]", "ver. 2", or a REPACK or PROPER (2, or one more than the
/// REPACK's number); 1 when it names none.
pub fn extract_release_version(raw_title: &str) -> i64 {
    let raw_title = &*plainly_written(raw_title);
    if let Some(value) = has_version_mark(raw_title)
        .then(|| VERSION_TAG.find(raw_title))
        .flatten()
        .and_then(|found| (1..=3).find_map(|index| found.group(index)))
    {
        return number(value);
    }
    if REPACK_OR_PROPER.is_match(raw_title) {
        return REPACK_NUMBER
            .find(raw_title)
            .and_then(|found| found.group(1))
            .map_or(2, |digits| number(digits).saturating_add(1));
    }
    1
}

/// Parses a release title or file name into its name, episode, season, group and version.
///
/// A double release ("- 01-02") reads as its first episode; `episode_pair` gives the second.
/// The name is empty when nothing before the episode names the show, as in "[Group] [Show] - 01".
pub fn parse_release_title(raw_title: &str) -> ParsedRelease {
    let plain = plainly_written(raw_title);
    let named_batch = BATCH_REGEX.is_match(&plain);
    let range = if named_batch {
        None
    } else {
        range_match(&plain)
    };
    if let Some(pair) = range.as_ref().filter(|(_, _, span)| is_pair(*span)) {
        let mut parsed = parse_release_title(&first_of_pair(&plain, pair));
        parsed.raw_title = raw_title.to_owned();
        parsed.batch = false;
        return parsed;
    }

    let version = extract_release_version(&plain);
    let release_group = extract_release_group_tag(&plain);
    let mut cleaned = plain.trim().to_owned();
    if let Some(group) = &release_group {
        cleaned = remove_group(&cleaned, group);
    }
    let cleaned = if has_pair(&cleaned, is_digit, |next| matches!(next, 'v' | 'V')) {
        VERSION_REGEX.replace_all(&cleaned, "$1")
    } else {
        Cow::Borrowed(&*cleaned)
    };
    let cleaned = VIDEO_EXTENSION.replace_all(&cleaned, "").trim().to_owned();
    let mut cleaned = Cow::Borrowed(cleaned.as_str());
    for (pattern, mark) in [
        (&AUDIO_CHANNELS, has_channel_count as fn(&str) -> bool),
        (&FRAME_RATE, |text| has_letters(text, b"fp")),
        (&BIT_DEPTH, |text| has_letters(text, b"bit")),
    ] {
        if mark(&cleaned) {
            cleaned = Cow::Owned(pattern.replace_all(&cleaned, " ").into_owned());
        }
    }
    let cleaned = QUALITY_TAGS.replace_all(&cleaned, " ");

    let primary_segment = cleaned
        .split_once('|')
        .map_or(&*cleaned, |(first, _)| first)
        .trim();
    let (title_candidate, episode, season) = episode_and_season(primary_segment);

    let mut title = BRACKETED.replace_all(title_candidate, "").into_owned();
    title = YEAR.replace_all(&title, "").into_owned();
    for _ in 0..5 {
        let shorter = TRAILING_TAG.replace_all(&title, "");
        let shorter = TRAILING_SEPARATORS.replace_all(shorter.trim(), "");
        let shorter = shorter.trim();
        if shorter.len() == title.len() {
            break;
        }
        title = shorter.to_owned();
    }
    title = LEADING_SEPARATORS.replace_all(&title, "").trim().to_owned();
    title = single_spaced(&title);

    ParsedRelease {
        raw_title: raw_title.to_owned(),
        title,
        episode,
        season,
        release_group,
        version,
        batch: named_batch || range.is_some(),
    }
}

/// Whether the text has a channel count as `AUDIO_CHANNELS` reads it ("5.1").
fn has_channel_count(text: &str) -> bool {
    text.as_bytes()
        .windows(3)
        .any(|part| matches!(part, [b'1'..=b'7', b'.', b'0'..=b'2']))
}

/// Whether the text has the ASCII letters in either case. A pattern's "k" and "s" also match
/// letters outside ASCII, so they cannot be among them.
fn has_letters(text: &str, letters: &[u8]) -> bool {
    text.as_bytes()
        .windows(letters.len())
        .any(|part| part.eq_ignore_ascii_case(letters))
}

/// The title without the group's tags: "[Group]" at the start or anywhere, and a "-Group" that
/// ends a word, each with the whitespace after it.
fn remove_group(title: &str, group: &str) -> String {
    let bracketed = format!("[{group}]");
    let title = match title.strip_prefix(&bracketed) {
        Some(rest) => rest.trim_start(),
        None => title,
    };
    let title = remove_tags(title, &bracketed, false);
    remove_tags(&title, &format!("-{group}"), true)
}

/// `text` without each `tag` and the whitespace after it, scanning left to right.
/// With `at_word_end`, only a tag followed by a word boundary (`\b`) is removed.
fn remove_tags(text: &str, tag: &str, at_word_end: bool) -> String {
    let ends_in_word = tag.chars().next_back().is_some_and(is_word);
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(tag) {
        let after = &rest[at + tag.len()..];
        let word_follows = after.chars().next().is_some_and(is_word);
        if at_word_end && ends_in_word == word_follows {
            // No match here: the search goes on from the next character.
            let next = at + rest[at..].chars().next().map_or(1, char::len_utf8);
            out.push_str(&rest[..next]);
            rest = &rest[next..];
            continue;
        }
        out.push_str(&rest[..at]);
        rest = after.trim_start();
    }
    out.push_str(rest);
    out
}

/// Bare episode filenames are meaningful inside a known batch, never for feed matching.
pub fn batch_file_episode(name: &str) -> Option<i64> {
    let stem = VIDEO_EXTENSION.replace_all(name, "");
    if EXTRA_FILE.is_match(&stem) || is_batch(&stem) || episode_pair(&stem).is_some() {
        return None;
    }
    let n = NUMBER_ONLY
        .find(stem.trim())
        .and_then(|m| m.group(1))
        .map(number)
        .or_else(|| parse_release_title(name).episode)?;
    (n > 0 && !is_year_or_resolution(n)).then_some(n)
}

/// The part of a title before its episode and season numbers, with the episode and season.
fn episode_and_season(segment: &str) -> (&str, Option<i64>, Option<i64>) {
    let before = |found: &Match<'_>| (segment[..found.start()]).trim();
    let group_number = |found: &Match<'_>, index| found.group(index).map(number);

    if let Some(found) = DUAL_NUMBERING.find(segment) {
        return (
            before(&found),
            group_number(&found, 1),
            group_number(&found, 2),
        );
    }
    if let Some(found) = SEASON_EPISODE
        .find(segment)
        .or_else(|| SEASON_X_EPISODE.find(segment))
    {
        return (
            before(&found),
            group_number(&found, 2),
            group_number(&found, 1),
        );
    }
    if let Some(found) = SEASON_DASH_EPISODE.find(segment) {
        return (
            before(&found),
            group_number(&found, 2),
            group_number(&found, 1),
        );
    }
    let numbered = first_number(segment);
    let last_number = EPISODE_NUMBER
        .find_iter(&segment[numbered..])
        .filter(|found| is_episode_number(&segment[..numbered + found.start()], found))
        .reduce(|earlier, later| {
            // The last number is the episode's, unless it is part of an episode title that follows
            // one (" - 03 - Dinner for 101").
            if earlier.name("after_more").is_some() && !is_set_apart(&later) {
                earlier
            } else {
                later
            }
        });
    if let Some(found) = last_number {
        let name = segment[..numbered + found.start()].trim();
        return (name, found.name("num").map(number), None);
    }
    let season = SEASON_ONLY
        .find(segment)
        .and_then(|found| found.group(1))
        .map(number);
    (segment, None, season)
}

/// Where a search for `EPISODE_NUMBER` can start: at what leads up to the first digit that follows
/// a separator or an episode mark.
fn first_number(segment: &str) -> usize {
    let leads_up = |c: char| c.is_whitespace() || matches!(c, '-' | '#' | 'e' | 'E' | 'p' | 'P');
    let mut leading = None;
    for (index, c) in segment.char_indices() {
        if leads_up(c) {
            leading.get_or_insert(index);
        } else if let Some(start) = leading.filter(|_| is_digit(c)) {
            return start;
        } else {
            leading = None;
        }
    }
    segment.len()
}

/// Whether a number is marked as an episode's, by a dash before it or as "E05" or "#05".
fn is_set_apart(found: &Match<'_>) -> bool {
    found.name("pre").unwrap_or_default().contains('-') || is_prefixed(found)
}

fn is_prefixed(found: &Match<'_>) -> bool {
    let number = found.as_str().trim_matches([' ', '-', '_']);
    number.starts_with(['E', '#'])
}

/// Whether a standalone number after the text `before` is an episode's: not a year, and not the
/// number of a season, part or volume.
fn is_episode_number(before: &str, found: &Match<'_>) -> bool {
    let whole = found.as_str();
    // An episode title or a language tag may follow the number only when " - " sets it apart.
    if found.name("after_more").is_some() && !found.name("pre").unwrap_or_default().contains('-') {
        return false;
    }
    if is_prefixed(found) {
        return true;
    }
    let number = number(found.name("num").unwrap_or_default());
    if (1950..=2050).contains(&number) {
        return false;
    }
    // "Season 2", "Part 6" and "Volume 1" number something bigger than an episode.
    whole.contains('-') || !COUNTS_SOMETHING_ELSE.is_match(before)
}

/// The best fuzzy score of the title against the aliases, from 0 to 100, with the alias that gave
/// it.
///
/// An alias sharing no word that names the show (only "season 3" or "final season") is skipped.
pub fn calculate_match_score(
    parsed_title: &str,
    aliases: &[impl AsRef<str>],
    prepared_aliases: Option<&[(String, String)]>,
) -> (f64, Option<String>) {
    if parsed_title.is_empty() || aliases.is_empty() {
        return (0.0, None);
    }
    let prepared_here;
    let prepared = match prepared_aliases {
        Some(prepared) => prepared,
        None => {
            prepared_here = prepare_aliases(aliases);
            &prepared_here
        }
    };
    let (score, alias) = ReleaseName::new(parsed_title).best_score(prepared);
    (score, alias.cloned())
}

/// A release's normalized name, ready to be scored against the names of many shows.
pub(crate) struct ReleaseName {
    normalized: String,
    /// Its `meaningful_words`.
    named: Vec<String>,
    /// Whether it has a word that is no stopword.
    says_something: bool,
    /// One short word is compared whole, so it cannot match a longer name that contains it.
    short: bool,
}

impl ReleaseName {
    pub(crate) fn new(title: &str) -> Self {
        let normalized = normalize_title(title);
        let tokens: Vec<&str> = normalized
            .split_whitespace()
            .filter(|word| !STOPWORDS.contains(word))
            .collect();
        Self {
            named: meaningful_words(&normalized)
                .into_iter()
                .map(str::to_owned)
                .collect(),
            says_something: !tokens.is_empty(),
            short: matches!(tokens.as_slice(), [only] if only.chars().count() < 5),
            normalized,
        }
    }

    /// The best score against the prepared aliases, with the alias that gave it.
    pub(crate) fn best_score<'p>(
        &self,
        prepared: &'p [(String, String)],
    ) -> (f64, Option<&'p String>) {
        let mut best = (0.0, None);
        if !self.says_something {
            return best;
        }
        for (alias, norm_alias) in prepared {
            if self.normalized == *norm_alias {
                return (100.0, Some(alias));
            }
            if !self.shares_a_word(norm_alias) {
                continue;
            }
            let score = if self.short {
                fuzz::token_sort_ratio(&self.normalized, norm_alias)
            } else {
                fuzz::token_set_ratio(&self.normalized, norm_alias)
            };
            if score > best.0 {
                best = (score, Some(alias));
            }
        }
        best
    }

    /// Whether one of its `meaningful_words` is one of the alias's too.
    fn shares_a_word(&self, norm_alias: &str) -> bool {
        let mut previous = "";
        norm_alias.split_whitespace().any(|word| {
            let shared = self.named.iter().any(|named| named == word)
                && !(is_number(word) && SEASON_WORDS.contains(&previous));
            previous = word;
            shared
        })
    }
}

/// The words of a show's prepared aliases, to tell without parsing a title that
/// `ReleaseName::best_score` would score it 0.
pub(crate) struct AliasWords {
    /// None when an alias has no word of its own, so any title may score.
    words: Option<Vec<String>>,
}

impl AliasWords {
    pub(crate) fn new(prepared: &[(String, String)]) -> Self {
        let mut words: Option<Vec<String>> = Some(Vec::new());
        for (_, normalized) in prepared {
            let named = meaningful_words(normalized);
            if named.is_empty() {
                words = None;
            }
            if let Some(words) = &mut words {
                words.extend(named.into_iter().map(str::to_owned));
            }
        }
        if let Some(words) = &mut words {
            words.sort_unstable();
            words.dedup();
        }
        Self { words }
    }

    /// Whether the raw title has one of the words, in any form `normalize_title` turns into it.
    pub(crate) fn any_in(&self, raw_title: &str) -> bool {
        let Some(words) = &self.words else {
            return true;
        };
        let has = |word: &str| words.binary_search_by(|own| own.as_str().cmp(word)).is_ok();
        let text = raw_title.to_lowercase().replace(['’', '\''], "");
        if text.is_ascii() {
            return text
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| {
                    has(word)
                        || ROMAN_NUMERALS
                            .iter()
                            .any(|(roman, number)| *roman == word && has(number))
                });
        }
        // Where words end outside ASCII takes a pattern to tell, so a longer word counts too.
        words.iter().any(|word| text.contains(word.as_str()))
            || ROMAN_NUMERALS
                .iter()
                .any(|(roman, number)| text.contains(roman) && has(number))
            || (text.contains(['×', '✕']) && has("x"))
    }
}

/// The lines a release says it has ("720p" is 720, "4K" is 2160, "1280x720" is 720), or None when
/// it says nothing.
pub fn release_resolution(raw_title: &str) -> Option<i64> {
    let raw_title = plainly_written(raw_title);
    let raw_title = ascii_digits(&raw_title);
    if let Some(found) = RESOLUTION.find(&raw_title) {
        return Some(found.group(1).map_or(2160, number));
    }
    let frame = FRAME_SIZE.find(&raw_title)?;
    let width = number(frame.group(1)?);
    let height = number(frame.group(2)?);
    let full_frame = LINES_BY_WIDTH
        .iter()
        .find(|&&(wide, _)| width >= wide)
        .map_or(0, |&(_, lines)| lines);
    Some(height.max(full_frame))
}

/// Whether any of `RANGE_REGEXES` can match: a number, a sign that joins two, and another number,
/// each set apart by spaces at most, and an "E" or "EP" before the second.
fn has_range_mark(raw_title: &str) -> bool {
    let mut after_number = false;
    for (index, c) in raw_title.char_indices() {
        if is_digit(c) {
            after_number = true;
        } else if after_number && matches!(c, '-' | '~' | '+' | '&') {
            let rest = raw_title[index + 1..].trim_start_matches(|c: char| {
                c.is_whitespace() || matches!(c, 'e' | 'E' | 'p' | 'P')
            });
            if rest.starts_with(is_digit) {
                return true;
            }
            after_number = false;
        } else if !c.is_whitespace() {
            after_number = false;
        }
    }
    false
}

type RangeMatch<'h> = (usize, Match<'h>, (i64, i64));

/// The first range among `RANGE_REGEXES`, in their order, with the index of the regex that found
/// it and its first and last episode. "(2019-2021)" dates a release and is no range.
fn range_match(raw_title: &str) -> Option<RangeMatch<'_>> {
    if !has_range_mark(raw_title) {
        return None;
    }
    RANGE_REGEXES.iter().enumerate().find_map(|(index, regex)| {
        regex.find_iter(raw_title).find_map(|found| {
            let first = number(found.group(1)?);
            let last = number(found.group(2)?);
            (0 < first && first < last && !(first >= 1900 && last <= 2100)).then_some((
                index,
                found,
                (first, last),
            ))
        })
    })
}

/// The first and last episode a title names as a range, or None when it names none.
pub fn batch_range(raw_title: &str) -> Option<(i64, i64)> {
    range_match(&plainly_written(raw_title)).map(|(_, _, span)| span)
}

/// The two episodes of a double release ("- 01-02", "- 12 + 13"): one torrent of two episodes in
/// a row. None for anything else; a longer range, or one called a batch, is a batch.
pub fn episode_pair(raw_title: &str) -> Option<(i64, i64)> {
    if BATCH_REGEX.is_match(&plainly_written(raw_title)) {
        return None;
    }
    batch_range(raw_title).filter(|&span| is_pair(span))
}

fn is_pair((first, last): (i64, i64)) -> bool {
    last == first + 1
}

/// A double release's title with its range cut down to the first episode, so it reads like a
/// single one's.
fn first_of_pair(raw_title: &str, (index, found, _): &RangeMatch<'_>) -> String {
    if *index == BRACKETED_RANGE {
        return format!(
            "{} - {} {}",
            &raw_title[..found.start()],
            found.group(1).unwrap_or_default(),
            &raw_title[found.end()..]
        );
    }
    match (found.span(1), found.span(2)) {
        (Some((_, first_end)), Some((_, last_end))) => {
            format!("{}{}", &raw_title[..first_end], &raw_title[last_end..])
        }
        _ => raw_title.to_owned(),
    }
}

/// Whether the title is one file's: a special or a movie when it carries no episode number, never
/// a whole season.
pub fn is_single_file(raw_title: &str) -> bool {
    SINGLE_FILE.find_iter(raw_title.trim()).any(|found| {
        // Eight digits in brackets are a date.
        found
            .group(1)
            .is_none_or(|crc| crc.contains(|c: char| c.is_ascii_alphabetic()))
    })
}

/// The words of a normalized name that tell it apart: no digits and no filler words.
fn name_words(normalized: &str) -> HashSet<&str> {
    meaningful_words(normalized)
        .into_iter()
        .filter(|word| !is_number(word) && !NAME_FILLERS.contains(word))
        .collect()
}

/// Whether the name is one of the show's with its words spaced or ordered another way
/// ("Daiseijo" for "Dai Seijo").
fn spelled_like_a_name(name: &str, known_names: &[String]) -> bool {
    let unspaced = name.replace(' ', "");
    known_names.iter().any(|known| {
        let score = fuzz::token_sort_ratio(name, known)
            .max(fuzz::ratio(&unspaced, &known.replace(' ', "")));
        score >= SAME_NAME_SCORE
    })
}

/// Whether a release of the show's name is really another thing: a movie or special, a
/// " - subtitle" the show's titles lack, or another show that only shares a word and a season with
/// it ("Grand Blue S2" and "Blue Box Season 2") or whose name holds the show's ("Monster Musume no
/// Oishasan" and "Monster").
pub fn names_something_else(parsed: &ParsedRelease, aliases: &[impl AsRef<str>]) -> bool {
    let title = parsed.title.trim_matches([' ', '-']);
    let all_names = aliases
        .iter()
        .map(AsRef::as_ref)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    if OTHER_FORMAT
        .find_iter(title)
        .any(|word| !all_names.contains(&word.as_str().to_lowercase()))
    {
        return true;
    }

    let core = normalize_title(&SEASON_MARKERS.replace_all(title, " "));
    if !aliases.iter().any(|alias| {
        let alias_core = normalize_alias(&SEASON_MARKERS.replace_all(alias.as_ref(), " "));
        fuzz::token_set_ratio(&core, &alias_core) >= FUZZY_MATCH_THRESHOLD
    }) {
        return true;
    }

    let normalized = normalize_title(title);
    let named = name_words(&normalized);
    let known_names: Vec<String> = aliases
        .iter()
        .map(|alias| normalize_alias(alias.as_ref()))
        .collect();
    let known: Vec<HashSet<&str>> = known_names.iter().map(|name| name_words(name)).collect();
    // One of the show's names whole, going on with words none of its names has, is another show's
    // name, unless the words only differ in how one of the names is spelled.
    let has_other_words = named
        .iter()
        .any(|word| known.iter().all(|words| !words.contains(word)));
    if has_other_words
        && known
            .iter()
            .any(|words| !words.is_empty() && words.is_subset(&named))
        && !spelled_like_a_name(&normalized, &known_names)
    {
        return true;
    }
    // A subtitle that is part of one of the show's names ("Bleach - Sennen Kessen-hen" of "... -
    // Soukoku-tan") is its own.
    if !title.contains(" - ") || known.iter().any(|words| named.is_subset(words)) {
        return false;
    }
    !known_names
        .iter()
        .any(|name| fuzz::token_sort_ratio(&normalized, name) >= SAME_NAME_SCORE)
}

/// Whether a release names a season none of the show's names does ("Kingdom 5th Season" for
/// "Kingdom 6th Season"). A show whose names give no season, or a release that names none, never
/// conflicts.
pub fn season_conflict(raw_title: &str, aliases: &[impl AsRef<str>]) -> bool {
    let Some(named) = release_season(raw_title) else {
        return false;
    };
    let seasons: HashSet<i64> = aliases
        .iter()
        .filter_map(|alias| release_season(alias.as_ref()))
        .collect();
    !seasons.is_empty() && !seasons.contains(&named)
}

/// Whether a release holds a run of episodes in one torrent. A double episode (`episode_pair`) is
/// not one.
pub fn is_batch(raw_title: &str) -> bool {
    BATCH_REGEX.is_match(&plainly_written(raw_title))
        || batch_range(raw_title).is_some_and(|span| !is_pair(span))
}

/// The title without its batch markers and episode range, so it can be matched to a show like a
/// single release.
pub fn strip_batch(raw_title: &str) -> String {
    let mut text = BATCH_WORDS
        .replace_all(&plainly_written(raw_title), " ")
        .into_owned();
    for regex in RANGE_REGEXES.iter() {
        text = regex.replace_all(&text, " ").into_owned();
    }
    single_spaced(&text)
}

/// How well a release fits the preferred quality, lower is better: the preferred resolution
/// itself, then the closest one above it, then a release that names none. One below the
/// preference (which is never taken) ranks last of all.
pub fn resolution_rank(raw_title: &str, preferred: i64) -> i64 {
    match release_resolution(raw_title) {
        None => 10_000,
        Some(resolution) if resolution >= preferred => resolution.saturating_sub(preferred),
        Some(_) => 100_000,
    }
}

/// Whether a release may be taken: no batch, and no resolution below the minimum. A release that
/// names none is kept.
pub fn is_valid_release(raw_title: &str, min_resolution: i64) -> bool {
    !is_batch(raw_title)
        && release_resolution(raw_title).is_none_or(|resolution| resolution >= min_resolution)
}

/// The arc, cour or part marker of a text as a token that keeps split seasons apart ("stage1",
/// "stage2-3", "part7", "season4"), or None when it carries none.
pub fn extract_arc_qualifiers(text: &str) -> Option<String> {
    if text.is_empty() {
        return None;
    }
    let lowered = ascii_digits(text).to_lowercase();
    if let Some(stage) = STAGE.find(&lowered) {
        let numbers: Vec<&str> = DIGITS
            .find_iter(stage.as_str())
            .map(|found| found.as_str())
            .collect();
        return Some(format!("stage{}", numbers.join("-")));
    }
    if let Some(part) = PART.find(&lowered) {
        return Some(format!("part{}", part.group(1).unwrap_or_default()));
    }
    SEASON_NUMBER
        .find(&lowered)
        .map(|season| format!("season{}", season.group(1).unwrap_or_default()))
}

/// The title before its episode number ("S01E05" or " - 05"), or the whole title.
fn before_episode(raw_title: &str) -> &str {
    EPISODE_TOKEN
        .find(raw_title)
        .map_or(raw_title, |token| &raw_title[..token.start()])
}

/// The arc marker in a release's series name, ignoring what follows the episode number: episode
/// names, quality tags and alternate titles can mention a "Part 5" or "Part 1080p" that is not
/// the show's arc.
pub fn release_arc_qualifier(raw_title: &str) -> Option<String> {
    extract_arc_qualifiers(before_episode(&plainly_written(raw_title)))
}

/// The series name of a release: no leading group tag, nothing from the episode number on.
fn series_name_part(raw_title: &str) -> String {
    LEADING_GROUP
        .replace_all(before_episode(&plainly_written(raw_title)), "")
        .into_owned()
}

fn name_season(name: &str) -> Option<i64> {
    for pattern in SEASON_NAME_PATTERNS.iter() {
        if let Some(found) = pattern.find(name) {
            return found.group(1).map(number);
        }
    }
    let numeral = (TRAILING_ROMAN.find(name)?.group(1)?).to_lowercase();
    ROMAN_SEASONS
        .iter()
        .find(|(roman, _)| *roman == numeral)
        .map(|&(_, season)| season)
}

/// Avoid repeating an explicit season marker when the template supplies it.
pub fn without_season(title: &str) -> String {
    let name = SEASON_MARKERS.replace_all(title, "");
    let name = TRAILING_ROMAN.replace_all(&name, "");
    let name = name.trim_matches([' ', '-', ':']);
    if name.is_empty() {
        title.to_owned()
    } else {
        name.to_owned()
    }
}

/// The season a release names for itself, or None when it names none: from the series name in
/// front of the episode number ("Link Click S3", "Foo 2nd Season", "Mob Psycho 100 III"), then
/// from an "S03E05" tag.
pub fn release_season(raw_title: &str) -> Option<i64> {
    name_season(&series_name_part(raw_title)).or_else(|| {
        SEASON_TAG
            .find(&plainly_written(raw_title))
            .and_then(|tag| tag.group(1))
            .map(number)
    })
}

/// The arc marker a show's aliases insist on, if any. Only cour or stage and part markers count:
/// release groups often leave out a plain "Season N", but a bare title is ambiguous between the
/// arcs of a cour split.
pub fn alias_arc_requirement(aliases: &[impl AsRef<str>]) -> Option<String> {
    aliases
        .iter()
        .filter_map(|alias| extract_arc_qualifiers(alias.as_ref()))
        .find(|qualifier| qualifier.starts_with("stage") || qualifier.starts_with("part"))
}

fn arc_is_compatible(requirement: &str, qualifier: Option<&str>) -> bool {
    let Some(qualifier) = qualifier else {
        return false;
    };
    if requirement == qualifier {
        return true;
    }
    // "stage2-3" accepts a title that names either half of that cour pair.
    match (
        requirement.strip_prefix("stage"),
        qualifier.strip_prefix("stage"),
    ) {
        (Some(required), Some(named)) => {
            let required: HashSet<&str> = required.split('-').collect();
            named.split('-').any(|stage| required.contains(stage))
        }
        _ => false,
    }
}

/// The name with the season marker the release writes in its title ("Ao Ashi S2"), when `name`
/// lacks it.
fn season_kept_in_name(raw_title: &str, name: &str) -> Option<String> {
    let written = series_name_part(raw_title);
    if name_season(&written).is_none() || name_season(name).is_some() {
        return None;
    }
    let written = TRAILING_NAME_SEPARATORS
        .replace_all(&written, "")
        .trim()
        .to_owned();
    (!written.is_empty()).then_some(written)
}

/// `match_parsed` for a title not parsed yet, with the show's pattern as text (None builds it from
/// the aliases; text that does not compile matches nothing). The last item is the matched name.
pub fn match_release_to_show(
    raw_title: &str,
    aliases: &[impl AsRef<str>],
    test_pattern: Option<&str>,
    options: &MatchOptions<'_>,
) -> (bool, f64, String) {
    let built;
    let pattern = match test_pattern {
        Some(pattern) => pattern,
        None => {
            built = build_regex_pattern(aliases, None);
            &built
        }
    };
    let regex = Regex::new(pattern, Case::Insensitive).ok();
    let release = parse_release_title(raw_title);
    let (matched, score, name) = match_parsed(&release, aliases, regex.as_ref(), options);
    (matched, score, name.into_owned())
}

/// Whether a feed item or torrent is a release of the show, with its score and the matched name:
/// the part of the title the show's pattern found, else the parsed name, with the season marker
/// the title writes in it.
///
/// Batches and releases below the minimum resolution never match, nor, unless
/// `ignore_arc_marker`, a release without the arc marker the show's aliases insist on. Then the
/// show's pattern decides (None matches nothing), and failing that the fuzzy score of the parsed
/// name against `threshold`, when `allow_fuzzy`.
pub fn match_parsed<'a>(
    release: &'a ParsedRelease,
    aliases: &[impl AsRef<str>],
    pattern: Option<&Regex>,
    options: &MatchOptions<'_>,
) -> (bool, f64, Cow<'a, str>) {
    let requirement = (!options.ignore_arc_marker)
        .then(|| alias_arc_requirement(aliases))
        .flatten();
    let prepared_here;
    let prepared = match options.prepared_aliases {
        Some(prepared) => prepared,
        None => {
            prepared_here = prepare_aliases(aliases);
            &prepared_here
        }
    };
    let search = || pattern.and_then(|regex| regex.find(&release.raw_title));
    match_prepared(release, prepared, requirement.as_deref(), search, options)
}

/// `match_parsed` with what it reads off the aliases at hand: their prepared forms and the arc
/// marker to insist on. `search` looks for the show's pattern in the raw title.
pub(crate) fn match_prepared<'a>(
    release: &'a ParsedRelease,
    prepared: &[(String, String)],
    requirement: Option<&str>,
    search: impl FnOnce() -> Option<Match<'a>>,
    options: &MatchOptions<'_>,
) -> (bool, f64, Cow<'a, str>) {
    let raw_title = release.raw_title.as_str();
    let unchanged = || Cow::Borrowed(release.title.as_str());
    if release.batch
        || release_resolution(raw_title).is_some_and(|lines| lines < options.min_resolution)
    {
        return (false, 0.0, unchanged());
    }

    if requirement.is_some_and(|requirement| {
        let arc = release_arc_qualifier(raw_title);
        // Some first cours also have an official season-only alias. Require
        // that exact season and series name before accepting a missing part.
        if requirement == "part1"
            && arc.is_none()
            && let Some(season) = release.season
        {
            let name = normalize_title(&format!("{} season {season}", release.title));
            if prepared.iter().any(|(_, alias)| *alias == name) {
                return false;
            }
        }
        !arc_is_compatible(requirement, arc.as_deref())
    }) {
        return (false, 0.0, unchanged());
    }

    if let Some(found) = search() {
        let token = found.first_group().unwrap_or_else(|| found.as_str()).trim();
        let name = if token.is_empty() {
            release.title.as_str()
        } else {
            token
        };
        let name = season_kept_in_name(raw_title, name).map_or(Cow::Borrowed(name), Cow::Owned);
        return (true, 100.0, name);
    }

    if !options.allow_fuzzy {
        return (false, 0.0, unchanged());
    }
    let (score, _) = ReleaseName::new(&release.title).best_score(prepared);
    let is_match = score >= options.threshold;
    let name = if is_match {
        season_kept_in_name(raw_title, &release.title).map_or_else(unchanged, Cow::Owned)
    } else {
        unchanged()
    };
    (is_match, score, name)
}

/// A release name reduced to its words, so naming styles compare equal: a feed title ("Blue Box
/// S02E01 … H.264-VARYG (Ao no Hako …)") and the torrent's file name
/// ("Blue.Box.S02E01.….H.264-VARYG.mkv") name one release.
pub fn release_key(name: &str) -> String {
    let key = KEY_EXTENSION.replace_all(name.trim(), "");
    NOT_ALPHANUMERIC
        .replace_all(&key.to_lowercase(), " ")
        .trim()
        .to_owned()
}

/// Whether two names are one release: equal words, or one extends the other by whole words.
pub fn same_release(first: &str, second: &str) -> bool {
    let (a, b) = (release_key(first), release_key(second));
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let extends = |longer: &str, shorter: &str| {
        longer
            .strip_prefix(shorter)
            .is_some_and(|rest| rest.starts_with(' '))
    };
    a == b || extends(&a, &b) || extends(&b, &a)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scene_metadata_and_batch_numbers() {
        assert_eq!(
            extract_release_group_tag("Show S01E05 Desert-Born.mkv"),
            None
        );
        assert_eq!(media_tags("English Class - 12 [1080p].mkv").language, "");
        let scene = "Show.S06E03.The.Desert-Born.Outlaws.1080p.WEB-DL.DUAL.DDP5.1.H.264-VARYG.mkv";
        assert_eq!(extract_release_group_tag(scene).as_deref(), Some("VARYG"));
        assert_eq!(
            extract_release_group_tag(
                "Show S01E12 1080p AMZN WEB-DL DDP2.0 H.264-VARYG (Alternate title, Uncensored)"
            )
            .as_deref(),
            Some("VARYG")
        );
        assert_eq!(
            extract_release_group_tag(
                "Ranma 1-2 2024 S03E04 1080p NF WEB-DL DUAL H.264-VARYG (Ranma 1/2 (2024) 3rd Season, Dual-Audio, Multi-Subs)"
            ).as_deref(),
            Some("VARYG")
        );
        assert_eq!(
            extract_release_group_tag("Show.S06E03.The.Desert-Born.Outlaws.1080p.WEB-DL.mkv"),
            None
        );
        assert_eq!(
            media_tags(scene),
            MediaTags {
                codec: "H.264",
                audio: "DDP",
                language: "Dual".into(),
                media_source: "WEB-DL"
            }
        );
        assert_eq!(
            media_tags("[Grp] Show - 01 [JPN ENG] [BluRay x265 FLAC].mkv"),
            MediaTags {
                codec: "HEVC",
                audio: "FLAC",
                language: "JPN+ENG".into(),
                media_source: "BluRay"
            }
        );
        for name in [
            "02.mkv",
            "Show 3x02.mkv",
            "Show S03E02.mkv",
            "Episode 02.mkv",
        ] {
            assert_eq!(batch_file_episode(name), Some(2), "{name}");
        }
        for name in [
            "1080.mkv",
            "Show - 01-02.mkv",
            "NCOP 01.mkv",
            "Show - 12.5.mkv",
            "Show OVA 01.mkv",
        ] {
            assert_eq!(batch_file_episode(name), None, "{name}");
        }
    }

    #[test]
    fn every_regex_written_in_the_code_compiles() {
        let mut all = written_regexes();
        all.extend(RANGE_REGEXES.iter());
        all.extend(SEASON_NAME_PATTERNS.iter());
        assert!(all.iter().all(|regex| regex.compiled()));
    }

    #[test]
    fn a_number_in_an_episode_title_is_not_the_episode() {
        for (title, episode) in [
            ("[Group] Show - 03 - Dinner for 101 [1080p].mkv", 3),
            ("[Group] Show - 03 - Room 101.mkv", 3),
            // A number set apart like an episode's still counts, as does one after a name's.
            ("[Group] Show - 100 - The Movie - 05 [1080p].mkv", 5),
            ("[Group] Show - 2 - Arc E05 [1080p].mkv", 5),
            ("[Group] Show 2 - 05 [1080p].mkv", 5),
            ("[Group] Show 2 - Arc 05 [1080p].mkv", 5),
        ] {
            assert_eq!(parse_release_title(title).episode, Some(episode), "{title}");
        }
        let parsed = parse_release_title("[Group] Show - 03 - Dinner for 101 [1080p].mkv");
        assert_eq!(parsed.title, "Show");
    }

    #[test]
    fn names_written_with_underscores_or_only_brackets_read_like_plain_ones() {
        for (title, name, season, episode, version) in [
            (
                "[DB]Show Season 2_-_01_(Dual Audio_10bit_BD1080p_x265).mkv",
                "Show",
                Some(2),
                1,
                1,
            ),
            (
                "[A_B]_Show_III_-_05v2_[1080p].mkv",
                "Show III",
                Some(3),
                5,
                2,
            ),
            ("[Group]_Show_S02E05_[1080p].mkv", "Show", Some(2), 5, 1),
            ("[Group][Show][06][1080p].mkv", "Show", None, 6, 1),
            (
                "[Group][Show II][2026][06v2][1080p][HEVC]",
                "Show II",
                Some(2),
                6,
                2,
            ),
            ("[Group] [1080p] [Show] [12 END].mkv", "Show", None, 12, 1),
        ] {
            let parsed = parse_release_title(title);
            assert_eq!(parsed.title, name, "{title}");
            assert_eq!(parsed.episode, Some(episode), "{title}");
            assert_eq!(parsed.version, version, "{title}");
            assert_eq!(release_season(title), season, "{title}");
            assert_eq!(batch_file_episode(title), Some(episode), "{title}");
            assert_eq!(parsed.raw_title, title);
        }
        let group = parse_release_title("[A_B]_Show_-_05.mkv").release_group;
        assert_eq!(group.as_deref(), Some("A_B"));
    }

    #[test]
    fn an_underscore_in_a_name_stays() {
        for (title, name) in [
            ("[Group] Show SAC_2045 - 05 [1080p].mkv", "Show SAC_2045"),
            ("[Group] Show 1_2 (2024) - S03E11 [1080p]", "Show 1_2"),
        ] {
            assert_eq!(parse_release_title(title).title, name, "{title}");
        }
    }

    #[test]
    fn names_in_other_styles_keep_their_season_batch_and_resolution() {
        let show = ["Show Name"];
        let accepts = |title: &str, aliases: &[&str]| {
            let options = MatchOptions::default();
            match_release_to_show(title, aliases, None, &options).0
                && !season_conflict(title, aliases)
        };
        for title in [
            "[Group]_Show_Name_-_05_[1080p].mkv",
            "[Group][Show Name][05][1080p].mkv",
        ] {
            assert!(accepts(title, &show), "{title}");
        }
        for title in [
            "[Group]_Show_Name_-_05_480p.mkv",
            "[Group][Show Name][05][480p].mkv",
            "[Group]_Show_Name_01-12_[1080p]",
            "[Group][Show Name][01-12][1080p]",
        ] {
            assert!(!accepts(title, &show), "{title}");
        }
        for title in [
            "[Group]_Show_Name_S2_-_05_[1080p].mkv",
            "[Group][Show Name S2][05][1080p].mkv",
        ] {
            assert!(!accepts(title, &["Show Name Season 3"]), "{title}");
        }
        // Text outside the brackets, or no number, is no such name.
        for title in ["[Group][1080p] Show [05]", "[Group][Show][2026][1080p]"] {
            assert!(
                matches!(plainly_written(title), Cow::Borrowed(_)),
                "{title}"
            );
        }
    }

    #[test]
    fn a_scene_group_ending_in_a_symbol_is_removed_only_before_a_word() {
        assert_eq!(
            parse_release_title("Show -Foo!bar - 02 [Foo!]").title,
            "Show bar"
        );
        assert_eq!(
            parse_release_title("Show -Foo! bar - 02 [Foo!]").title,
            "Show -Foo! bar"
        );
    }

    #[test]
    fn an_empty_leading_bracket_ends_the_group_search() {
        for title in ["[] Show - 01", "[ ] Show - 01 [Group]"] {
            let parsed = parse_release_title(title);
            assert_eq!(parsed.release_group, None, "{title}");
            assert_eq!(parsed.title, "Show", "{title}");
            assert_eq!(parsed.episode, Some(1), "{title}");
        }
    }

    #[test]
    fn numbers_beyond_i64_saturate() {
        assert_eq!(
            extract_release_version("Show - 01v99999999999999999999"),
            i64::MAX
        );
        assert_eq!(
            extract_release_version("Show REPACK99999999999999999999 - 01"),
            i64::MAX
        );
        assert_eq!(resolution_rank("Show 1080p", i64::MIN), i64::MAX);
    }
}
