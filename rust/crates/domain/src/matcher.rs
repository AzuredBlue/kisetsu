//! Deciding which feed titles belong to a show.
//!
//! Two levels share this module so a release can never be stored but never grabbed, or the
//! reverse. The broad level (`broad_match`) decides what is kept from a feed at all. The
//! decision level (`decide`) is what grabbing and discovery use: it enforces a cour or stage
//! marker the show's aliases insist on, and on a feed the show is locked to it narrows to the
//! name and season that feed has been delivering.

use std::borrow::Cow;
use std::cell::LazyCell;
use std::collections::HashSet;
use std::fmt::Write as _;
use std::sync::Arc;

use sha1_smol::Sha1;

use crate::parsing::{
    AliasWords, FUZZY_MATCH_THRESHOLD, MatchOptions, ParsedRelease, ReleaseName,
    alias_arc_requirement, match_prepared, meaningful_words, normalize_title, prepare_aliases,
    release_arc_qualifier, release_resolution, release_season,
};
use crate::patterns::{alias_texts, fold_case, learned_text, show_match_patterns};
use crate::rx::{Case, Match, Regex};

/// A name pattern kept with the text it was compiled from.
///
/// Text that does not compile matches nothing. Clones share the compiled pattern.
#[derive(Clone, Debug)]
pub struct Pattern {
    text: String,
    regex: Option<Arc<Regex>>,
    /// Texts of which a title has one, in its folded form, when the pattern matches it.
    needed: Arc<[String]>,
}

/// A title patterns are tried on, with its `fold_case` form.
struct Title<'a> {
    text: &'a str,
    folded: String,
}

impl<'a> Title<'a> {
    fn new(text: &'a str) -> Self {
        Self {
            text,
            folded: fold_case(text),
        }
    }
}

impl Pattern {
    pub fn new(text: impl Into<String>) -> Self {
        Self::needing(text.into(), vec![String::new()])
    }

    /// A pattern that only matches titles with one of the `needed` texts.
    fn needing(text: String, needed: Vec<String>) -> Self {
        let regex = Regex::new(&text, Case::Insensitive).ok().map(Arc::new);
        Self {
            text,
            regex,
            needed: needed.into(),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// The pattern, when the title has a text it needs.
    fn regex_for(&self, title: &Title<'_>) -> Option<&Regex> {
        self.regex
            .as_deref()
            .filter(|_| self.needed.iter().any(|text| title.folded.contains(text)))
    }

    fn find<'h>(&self, title: &Title<'h>) -> Option<Match<'h>> {
        self.regex_for(title)?.find(title.text)
    }

    fn is_match(&self, title: &Title<'_>) -> bool {
        self.regex_for(title)
            .is_some_and(|regex| regex.is_match(title.text))
    }
}

/// How to tell a show's releases from other titles. It owns its compiled patterns, so it is
/// built once for a show and used for every title; clones share them.
#[derive(Clone, Debug)]
pub struct Matcher {
    pub aliases: Vec<String>,
    pub prepared: Vec<(String, String)>,
    /// The seasons the aliases name.
    pub seasons: Vec<i64>,
    /// The arc marker the aliases insist on (`alias_arc_requirement`).
    pub arc: Option<String>,
    pub pattern: Pattern,
    pub learned_pattern: Option<Pattern>,
    /// On a locked feed: only the learned name matches, and the season must agree.
    pub strict: bool,
    pub season_known: bool,
    pub season: Option<i64>,
    /// Releases marked below this resolution are never the show's (the user's setting).
    pub min_resolution: i64,
}

pub fn build_matcher(
    aliases: &[String],
    learned_name: Option<&str>,
    min_resolution: i64,
) -> Matcher {
    let (pattern, learned_pattern) = show_match_patterns(aliases, learned_name);
    let mut needed = alias_texts(aliases);
    let learned_pattern = learned_pattern.map(|pattern| {
        let text = learned_text(learned_name.unwrap_or_default());
        needed.push(text.clone());
        Pattern::needing(pattern, vec![text])
    });
    Matcher {
        aliases: aliases.to_vec(),
        prepared: prepare_aliases(aliases),
        seasons: aliases
            .iter()
            .filter_map(|alias| release_season(alias))
            .collect(),
        arc: alias_arc_requirement(aliases),
        pattern: Pattern::needing(pattern, needed),
        learned_pattern,
        strict: false,
        season_known: false,
        season: None,
        min_resolution,
    }
}

/// `matcher` narrowed to what a show's locked feed has delivered.
///
/// Only the learned name matches, and a release must name the same season as the releases
/// already downloaded from the feed (or none, when they name none).
pub fn narrow_to_feed(
    matcher: Matcher,
    learned_name: Option<&str>,
    held_titles: &[impl AsRef<str>],
) -> Matcher {
    if matcher.learned_pattern.is_none() {
        return matcher;
    }
    let mut named: HashSet<i64> = held_titles
        .iter()
        .filter_map(|title| release_season(title.as_ref()))
        .collect();
    named.extend(release_season(learned_name.unwrap_or_default()));
    match named.len() {
        0 => Matcher {
            strict: true,
            season_known: !held_titles.is_empty(),
            ..matcher
        },
        1 => Matcher {
            strict: true,
            season_known: true,
            season: named.into_iter().next(),
            ..matcher
        },
        _ => Matcher {
            strict: true,
            ..matcher
        },
    }
}

/// Whether the release names a season the show's names don't. The feed's own naming (the
/// learned name) is trusted.
fn other_season(matcher: &Matcher, release: &ParsedRelease, title: &Title<'_>) -> bool {
    !matcher.seasons.is_empty()
        && release
            .named_season
            .is_some_and(|season| !matcher.seasons.contains(&season))
        && !names_learned(matcher, title)
}

/// Whether the title has the learned name.
fn names_learned(matcher: &Matcher, title: &Title<'_>) -> bool {
    matcher
        .learned_pattern
        .as_ref()
        .is_some_and(|learned| learned.is_match(title))
}

/// Whether the title could be one of the show's releases; the arc marker is not enforced.
pub fn broad_match(matcher: &Matcher, release: &ParsedRelease) -> bool {
    broad_filter(release)(matcher)
}

/// Ingest tries every show against one release. Check its quality and normalize its name
/// once, and only look for a season conflict when the name actually matches.
fn broad_filter(release: &ParsedRelease) -> impl Fn(&Matcher) -> bool {
    let title = Title::new(&release.raw_title);
    let resolution = LazyCell::new(|| release_resolution(&release.raw_title));
    let name = LazyCell::new(|| ReleaseName::new(&release.title));
    move |matcher| {
        !release.batch
            && resolution.is_none_or(|lines| lines >= matcher.min_resolution)
            // `is_match` uses more scratch memory when workers share these patterns.
            && (matcher.pattern.find(&title).is_some()
                || name.best_score(&matcher.prepared).0 >= FUZZY_MATCH_THRESHOLD)
            && !other_season(matcher, release, &title)
    }
}

/// Tells the titles `broad_match` may accept from those not worth parsing for it.
pub struct Shortlist<'m> {
    matcher: &'m Matcher,
    words: AliasWords,
}

impl<'m> Shortlist<'m> {
    pub fn new(matcher: &'m Matcher) -> Self {
        Self {
            matcher,
            words: AliasWords::new(&matcher.prepared),
        }
    }

    /// Whether the title has a text the show's pattern needs or a word of its names.
    pub fn has(&self, raw_title: &str) -> bool {
        self.matcher
            .pattern
            .regex_for(&Title::new(raw_title))
            .is_some()
            || self.words.any_in(raw_title)
    }
}

/// Whether the title is one of the show's releases, with the name it matched (see `match_parsed`).
pub fn decide<'a>(
    matcher: &Matcher,
    release: &'a ParsedRelease,
    unmarked_ok: bool,
) -> (bool, Cow<'a, str>) {
    let title = Title::new(&release.raw_title);
    // A title in the learned name that carries no arc marker shows that the group does not
    // label this show's cour, so there is nothing to compare with the aliases' marker. A
    // title with a marker of its own is still checked.
    let requirement = matcher.arc.as_deref().filter(|_| {
        release_arc_qualifier(title.text).is_some()
            || !(unmarked_ok || names_learned(matcher, &title))
    });
    let pattern = if matcher.strict {
        matcher.learned_pattern.as_ref()
    } else {
        Some(&matcher.pattern)
    };
    let options = MatchOptions {
        allow_fuzzy: !matcher.strict,
        min_resolution: matcher.min_resolution,
        ..MatchOptions::default()
    };
    let search = || pattern.and_then(|pattern| pattern.find(&title));
    let (matched, _, name) =
        match_prepared(release, &matcher.prepared, requirement, search, &options);
    if matched && matcher.season_known && release.named_season != matcher.season {
        return (false, name);
    }
    if matched && !matcher.strict && other_season(matcher, release, &title) {
        return (false, name);
    }
    (matched, name)
}

/// Whether a title matches on its own or needs its publish date to identify the cour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DatedMatch {
    Title,
    Schedule,
    Rejected,
}

/// Decides whether a release matches, allowing its publish date to identify the cour.
///
/// A show whose aliases name an arc ("2nd & 3rd STAGE") refuses releases that carry no arc
/// marker, but groups usually do not write one for a split entry. A release published right
/// after one of this show's own scheduled air times is on its schedule, which the numbering
/// cannot tell us but the date can; `on_schedule(raw_episode)` says so, and the release is
/// then accepted without the marker. A release that names a different arc, has no date or
/// falls outside the schedule stays refused.
pub fn decide_dated(
    matcher: &Matcher,
    release: &ParsedRelease,
    mut on_schedule: impl FnMut(i64) -> bool,
) -> DatedMatch {
    if decide(matcher, release, false).0 {
        return DatedMatch::Title;
    }
    let on_its_schedule = release.episode.filter(|&raw| raw > 0).is_some_and(|raw| {
        matcher.arc.is_some()
            && release_arc_qualifier(&release.raw_title).is_none()
            && on_schedule(raw)
    });
    if on_its_schedule && decide(matcher, release, true).0 {
        DatedMatch::Schedule
    } else {
        DatedMatch::Rejected
    }
}

/// Changes whenever a show is added or removed, or its aliases or learned name change.
///
/// It is stored, so it must not change between runs: a SHA-1 of the entries as JSON text.
pub fn signature<'a>(
    entries: impl IntoIterator<Item = (i64, &'a [String], &'a str)>,
    extra: &str,
) -> String {
    let mut rows: Vec<_> = entries.into_iter().collect();
    rows.sort_unstable();
    let mut json = String::from("[[");
    for (index, (show_id, aliases, learned)) in rows.into_iter().enumerate() {
        if index > 0 {
            json.push_str(", ");
        }
        // Writing into a String cannot fail.
        let _ = write!(json, "[{show_id}, [");
        for (index, alias) in aliases.iter().enumerate() {
            if index > 0 {
                json.push_str(", ");
            }
            push_json_string(&mut json, alias);
        }
        json.push_str("], ");
        push_json_string(&mut json, learned);
        json.push(']');
    }
    json.push_str("], ");
    push_json_string(&mut json, extra);
    json.push(']');
    Sha1::from(json).digest().to_string()
}

/// Appends `text` as a JSON string; non-ASCII characters stay as they are.
fn push_json_string(json: &mut String, text: &str) {
    json.push('"');
    for character in text.chars() {
        match character {
            '"' => json.push_str("\\\""),
            '\\' => json.push_str("\\\\"),
            '\n' => json.push_str("\\n"),
            '\r' => json.push_str("\\r"),
            '\t' => json.push_str("\\t"),
            '\u{8}' => json.push_str("\\b"),
            '\u{c}' => json.push_str("\\f"),
            control if control < ' ' => {
                // Writing into a String cannot fail.
                let _ = write!(json, "\\u{:04x}", u32::from(control));
            }
            other => json.push(other),
        }
    }
    json.push('"');
}

/// The ids of the shows a title belongs to, in the order of `matchers`; with `only`, just those.
pub fn matching_show_ids(
    matchers: &[(i64, Matcher)],
    release: &ParsedRelease,
    only: Option<&[i64]>,
) -> Vec<i64> {
    let matches = broad_filter(release);
    let matched = matchers
        .iter()
        .filter(|(_, matcher)| matches(matcher))
        .map(|(show_id, matcher)| (*show_id, matcher))
        .collect();
    most_plainly_named(matched, release)
        .into_iter()
        .map(|(show_id, _)| show_id)
        .filter(|show_id| only.is_none_or(|only| only.contains(show_id)))
        .collect()
}

/// Of several shows one title matched, those it names most plainly: the ones of its season,
/// then the closest names.
pub fn most_plainly_named<'a>(
    matched: Vec<(i64, &'a Matcher)>,
    release: &ParsedRelease,
) -> Vec<(i64, &'a Matcher)> {
    let matched = if matched.len() > 1 {
        of_the_named_season(matched, release)
    } else {
        matched
    };
    if matched.len() > 1
        && let Some(arc) = release_arc_qualifier(&release.raw_title)
    {
        let named: Vec<_> = matched
            .iter()
            .copied()
            .filter(|(_, matcher)| matcher.arc.as_ref() == Some(&arc))
            .collect();
        if !named.is_empty() {
            return closest_names(named, release);
        }
    }
    if matched.len() > 1 {
        closest_names(matched, release)
    } else {
        matched
    }
}

/// Of several shows one title matched, those whose name adds the fewest words the title lacks.
///
/// "Boku no Hero Academia - 160" fits "Boku no Hero Academia: FINAL SEASON" (only season words
/// added) better than "Vigilante: Boku no Hero Academia Illegals", which names a different
/// show. Equally close shows all stay.
fn closest_names<'a>(
    matched: Vec<(i64, &'a Matcher)>,
    release: &ParsedRelease,
) -> Vec<(i64, &'a Matcher)> {
    let normalized = normalize_title(&release.title);
    let words: HashSet<&str> = normalized.split_whitespace().collect();
    if words.is_empty() {
        return matched;
    }
    let extra = |matcher: &Matcher| {
        matcher
            .prepared
            .iter()
            .map(|(_, normalized)| {
                meaningful_words(normalized)
                    .difference(&words)
                    .filter(|word| !word.chars().all(char::is_numeric))
                    .count()
            })
            .min()
            .unwrap_or(0)
    };
    let distances: Vec<usize> = matched.iter().map(|(_, matcher)| extra(matcher)).collect();
    let best = distances.iter().copied().min();
    matched
        .into_iter()
        .zip(distances)
        .filter(|&(_, distance)| Some(distance) == best)
        .map(|(show, _)| show)
        .collect()
}

/// Of several shows one title matched, those whose aliases name the season the title names,
/// when any do.
///
/// "Foo 2nd Season - 01" matches both "Foo" and "Foo 2nd Season"; it belongs to the second
/// only. Without a show that names the season the title's own claim is not trusted (a long
/// show's aliases often omit it), and nothing is dropped.
fn of_the_named_season<'a>(
    matched: Vec<(i64, &'a Matcher)>,
    release: &ParsedRelease,
) -> Vec<(i64, &'a Matcher)> {
    let Some(season) = release.named_season else {
        return matched;
    };
    let naming: Vec<_> = matched
        .iter()
        .filter(|(_, matcher)| matcher.seasons.contains(&season))
        .copied()
        .collect();
    if naming.is_empty() { matched } else { naming }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parsing::parse_release_title;

    #[test]
    fn signature_escapes_control_characters_and_keeps_other_text() {
        let tricky = vec![
            "a\"b\\c\n\r\t\u{8}\u{c}\u{1}\u{1f}\u{7f}".to_owned(),
            "é 日本 \u{2028} 😀".to_owned(),
        ];
        let plain = vec!["z".to_owned()];
        let hash = signature(
            [(2, tricky.as_slice(), "l\0"), (1, plain.as_slice(), "")],
            "x\"",
        );
        assert_eq!(hash, "b726788fcff0ee89f94b17a6932b9b31d10b2dd3");
    }

    #[test]
    fn the_matched_name_is_the_learned_one_wherever_an_alias_starts_too() {
        let aliases = ["Blue Box".to_owned(), "The Blue Box Story".to_owned()];
        let matcher = build_matcher(&aliases, Some("Blue Box (TV)"), 0);
        let name = |title: &str| {
            let release = parse_release_title(title);
            let (matched, name) = decide(&matcher, &release, false);
            (matched, name.into_owned())
        };
        for title in [
            "Blue Box (TV) - 01 [1080p]",
            "[Group] Blue Box (TV) - 01 [1080p]",
            "[G]Blue.Box.(TV).-.01.[1080p]",
        ] {
            let (matched, found) = name(title);
            assert!(matched, "{title}");
            assert!(found.ends_with("(TV)"), "{title}: {found}");
        }
        assert_eq!(
            name("[Group] Blue Box - 01 [1080p]"),
            (true, "Blue Box".to_owned())
        );
        assert_eq!(
            name("[Group] The Blue Box Story - 01 [1080p]"),
            (true, "The Blue Box Story".to_owned())
        );
    }

    #[test]
    fn a_learned_name_one_character_into_an_alias_gives_way_to_it() {
        let matcher = build_matcher(&["A Show Name".to_owned()], Some("Show Name"), 0);
        let release = parse_release_title("[Group] A Show Name - 01 [1080p]");
        assert_eq!(decide(&matcher, &release, false).1, "A Show Name");
    }

    #[test]
    fn names_end_where_their_season_or_word_does() {
        let found = |alias: &str, title: &str| {
            let matcher = build_matcher(&[alias.to_owned()], None, 0);
            matcher.pattern.is_match(&Title::new(title))
        };
        assert!(found("Foo 3", "[G] Foo 3 - 01"));
        assert!(found("Foo Season 3", "[G] Foo S03E01"));
        assert!(!found("Foo Season 3", "[G] Foo S030E01"));
        assert!(found("Foo 3", "Foo 3"));
        assert!(!found("Foo 3", "[G] Foo 30 - 01"));
        assert!(found("Foo II", "[G] Foo II"));
        assert!(!found("Foo II", "[G] Foo III - 01"));
        assert!(found("SBR", "SBR - 01"));
        assert!(!found("SBR", "[G] SBRX - 01"));
        assert!(!found("SBR", "[G] XSBR - 01"));
    }

    #[test]
    fn feed_matches_keep_the_right_season_and_respect_each_resolution() {
        let shows = [
            (1, build_matcher(&["Blue Box".to_owned()], None, 720)),
            (
                2,
                build_matcher(&["Blue Box Season 2".to_owned()], None, 1080),
            ),
            (3, build_matcher(&["Blue Lock".to_owned()], None, 720)),
        ];
        for (title, ids) in [
            ("[G] Blue Box S02E03v2 [1080p]", vec![2]),
            ("[G] Grand Blue S02E03 [1080p]", vec![]),
            (
                "Grand Blue S02 [2025] COMPLETE 1080p BDRip x265 FLAC 2.0 Kira [SEV]",
                vec![],
            ),
            ("[G] Blue Box - ０３ [720p]", vec![1]),
            ("[G] Blue Lock - 03 [1080p]", vec![3]),
            ("[G] Blue Box - 01 [480p]", vec![]),
            ("[G] Blue Box [01-18 Fin][4K]", vec![]),
        ] {
            let release = parse_release_title(title);
            assert_eq!(matching_show_ids(&shows, &release, None), ids, "{title}");
        }
    }

    #[test]
    fn a_locked_feed_accepts_its_learned_name_and_season_only() {
        let learned = Some("Ao no Hako");
        let matcher = narrow_to_feed(
            build_matcher(&["Blue Box".to_owned()], learned, 1080),
            learned,
            &["[G] Ao no Hako S02E01"],
        );
        for (title, accepted) in [
            ("[G] Ao.no.Hako S０２E０２v２ [1080p]", true),
            ("[G] Ao no Hako S01E02 [1080p]", false),
            ("[G] Blue Box S02E02 [1080p]", false),
        ] {
            let release = parse_release_title(title);
            assert!(broad_match(&matcher, &release), "{title}");
            assert_eq!(decide(&matcher, &release, false).0, accepted, "{title}");
        }
    }

    #[test]
    fn a_split_entry_accepts_either_named_stage_or_an_unmarked_release_on_schedule() {
        let aliases = ["Racing 2nd & 3rd STAGE".to_owned(), "Racing".to_owned()];
        let matcher = build_matcher(&aliases, None, 1080);
        for (title, matched) in [
            ("Racing 1st Stage - 01", DatedMatch::Rejected),
            ("Racing 2nd Stage - 01", DatedMatch::Title),
            ("Racing ３rd Stage - 01", DatedMatch::Title),
            ("Racing - 01", DatedMatch::Schedule),
        ] {
            let release = parse_release_title(title);
            assert!(broad_match(&matcher, &release), "{title}");
            assert_eq!(
                decide(&matcher, &release, false).0,
                matched == DatedMatch::Title,
                "{title}"
            );
            assert_eq!(
                decide_dated(&matcher, &release, |_| true),
                matched,
                "{title}"
            );
        }
    }

    #[test]
    fn full_width_digits_count_the_same_for_parts_versions_and_quality() {
        let matcher = build_matcher(&["The Last Stage Part 2".to_owned()], None, 1080);
        let release = parse_release_title("The Last Stage Part ２ - ０３v２ [１０８０p]");
        assert_eq!(release.episode, Some(3));
        assert_eq!(release.version, 2);
        assert!(broad_match(&matcher, &release));
        assert!(decide(&matcher, &release, false).0);
        let wrong = parse_release_title("The Last Stage Part １ - ０３ [1080p]");
        assert!(!decide(&matcher, &wrong, false).0);
        let low = parse_release_title("The Last Stage Part 2 - 03 [７２０p]");
        assert!(!broad_match(&matcher, &low));
        assert!(!decide(&matcher, &low, false).0);
    }
}
