//! Regular expressions over release titles.
//!
//! Patterns are compiled by `regex-automata`. Character classes, word boundaries and
//! case-insensitive matching use its Unicode rules.
//!
//! There is no look-around. What has to follow a match without being part of it goes in a last
//! group whose name starts with "after": the match ends where that group starts, and the next
//! search goes on from there.
//!
//! Patterns written in the code spell digits as `[0-9０-９]`, the ASCII and full-width digits
//! titles are numbered with. `\d` would take every script's digits, which makes each pattern that
//! uses it many times larger in memory.
//!
//! Offsets are byte offsets into the searched text.

use std::borrow::Cow;
use std::sync::{Mutex, PoisonError};

use regex_automata::meta;
use regex_automata::util::captures::Captures as Groups;
use regex_automata::util::iter::Searcher;
use regex_automata::util::prefilter::Prefilter;
use regex_automata::util::syntax;
use regex_automata::{Input, MatchKind, PatternID};

/// Whether letters match regardless of case.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Case {
    Sensitive,
    Insensitive,
}

/// Patterns written in the code, each compiled on first use. In tests, `written_regexes()` lists
/// them all, so a new pattern is always checked to compile.
///
/// `starting STARTS` names the characters every match starts with, for `Regex::literal_starting`.
macro_rules! regexes {
    ($($(#[$doc:meta])* $name:ident = $pattern:expr, $flags:ident $(starting $starts:ident)?;)*) => {
        $(
            $(#[$doc])*
            static $name: ::std::sync::LazyLock<$crate::rx::Regex> =
                ::std::sync::LazyLock::new(|| {
                    $crate::rx::regexes!(@new $pattern, $flags $(, $starts)?)
                });
        )*

        #[cfg(test)]
        fn written_regexes() -> Vec<&'static $crate::rx::Regex> {
            vec![$(&*$name),*]
        }
    };
    (@new $pattern:expr, $flags:ident) => {
        $crate::rx::Regex::literal($pattern, $crate::rx::Case::$flags)
    };
    (@new $pattern:expr, $flags:ident, $starts:ident) => {
        $crate::rx::Regex::literal_starting($pattern, $crate::rx::Case::$flags, $starts)
    };
}
pub(crate) use regexes;

/// A compiled pattern.
#[derive(Debug)]
pub struct Regex {
    /// None for a pattern written in the code that does not compile: it matches nothing.
    program: Option<Program>,
}

/// A pattern and the scratch space its searches run in. The engine's own pool would keep one per
/// thread; a search takes microseconds, so all threads take turns with one.
#[derive(Debug)]
struct Program {
    regex: meta::Regex,
    /// The groups that hold what follows a match.
    after: Box<[usize]>,
    scratch: Mutex<Option<Box<meta::Cache>>>,
}

impl Program {
    fn new(regex: meta::Regex) -> Self {
        let after = regex
            .group_info()
            .pattern_names(PatternID::ZERO)
            .enumerate()
            .filter(|(_, name)| name.is_some_and(|name| name.starts_with("after")))
            .map(|(index, _)| index)
            .collect();
        Self {
            regex,
            after,
            scratch: Mutex::new(None),
        }
    }

    fn with_scratch<R>(&self, search: impl FnOnce(&mut meta::Cache) -> R) -> R {
        let mut scratch = self.scratch.lock().unwrap_or_else(PoisonError::into_inner);
        search(scratch.get_or_insert_with(|| Box::new(self.regex.create_cache())))
    }

    fn is_match(&self, text: &str) -> bool {
        let input = Input::new(text).earliest(true);
        self.with_scratch(|scratch| self.regex.search_half_with(scratch, &input))
            .is_some()
    }

    /// Finds the first match in the input, with its groups, and returns where it is.
    fn search(&self, input: &Input<'_>, groups: &mut Groups) -> Option<regex_automata::Match> {
        self.with_scratch(|scratch| self.regex.search_captures_with(scratch, input, groups));
        let whole = groups.get_match()?;
        let after = self.after.iter().find_map(|&index| groups.get_group(index));
        let end = after.map_or(whole.end(), |after| after.start);
        Some(regex_automata::Match::new(
            whole.pattern(),
            whole.start()..end,
        ))
    }
}

impl Regex {
    /// A pattern compiled to search with as little memory as possible: without a lazily built
    /// automaton a search runs slower, and the reverse automaton it would search backwards with
    /// is not built either.
    pub fn new(pattern: &str, case: Case) -> Result<Self, Box<meta::BuildError>> {
        Self::build(pattern, case, None)
    }

    fn build(
        pattern: &str,
        case: Case,
        starts: Option<Prefilter>,
    ) -> Result<Self, Box<meta::BuildError>> {
        let mut config = meta::Config::new().hybrid(false).dfa(false).onepass(false);
        if starts.is_some() {
            config = config.prefilter(starts);
        }
        let regex = meta::Regex::builder()
            .configure(config)
            .syntax(syntax::Config::new().case_insensitive(case == Case::Insensitive))
            .build(pattern)?;
        Ok(Self {
            program: Some(Program::new(regex)),
        })
    }

    /// A pattern written in the code. The tests compile every one.
    pub(crate) fn literal(pattern: &str, case: Case) -> Self {
        Self::new(pattern, case).unwrap_or(Self { program: None })
    }

    /// `literal` for a pattern whose every match starts with one of `starts`, in either case: a
    /// search only looks where one of them is. "k" and "s" cannot be among them, since a pattern
    /// also takes letters outside ASCII for these two.
    pub(crate) fn literal_starting(pattern: &str, case: Case, starts: &str) -> Self {
        let starts = [starts.to_ascii_lowercase(), starts.to_ascii_uppercase()].concat();
        let starts: Vec<String> = starts.chars().map(String::from).collect();
        let starts = Prefilter::new(MatchKind::LeftmostFirst, &starts);
        Self::build(pattern, case, starts).unwrap_or(Self { program: None })
    }

    #[cfg(test)]
    pub(crate) fn compiled(&self) -> bool {
        self.program.is_some()
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.program
            .as_ref()
            .is_some_and(|program| program.is_match(text))
    }

    /// The first match.
    pub fn find<'h>(&self, text: &'h str) -> Option<Match<'h>> {
        let program = self.program.as_ref()?;
        let mut groups = program.regex.create_captures();
        let found = program.search(&Input::new(text), &mut groups)?;
        Some(Match::new(text, groups, found))
    }

    /// The matches from left to right.
    pub fn find_iter<'r, 'h: 'r>(&'r self, text: &'h str) -> impl Iterator<Item = Match<'h>> + 'r {
        self.program.iter().flat_map(move |program| {
            let mut searcher = Searcher::new(Input::new(text));
            let mut groups = program.regex.create_captures();
            std::iter::from_fn(move || {
                let found = searcher.advance(|input| Ok(program.search(input, &mut groups)))?;
                Some(Match::new(text, groups.clone(), found))
            })
        })
    }

    /// Every match replaced by `template`, in which `$1` and `${name}` insert a group (nothing for
    /// a group that did not take part) and `$$` a dollar sign.
    pub fn replace_all<'h>(&self, text: &'h str, template: &str) -> Cow<'h, str> {
        if template.contains('$') {
            self.replace_each(text, |found, out| found.expand(template, out))
        } else {
            self.replace_each(text, |_, out| out.push_str(template))
        }
    }

    /// Every match replaced by what `replace` returns for it.
    pub fn replace_all_with<'h>(
        &self,
        text: &'h str,
        mut replace: impl FnMut(&Match<'_>) -> String,
    ) -> Cow<'h, str> {
        self.replace_each(text, |found, out| out.push_str(&replace(found)))
    }

    fn replace_each<'h>(
        &self,
        text: &'h str,
        mut write: impl FnMut(&Match<'h>, &mut String),
    ) -> Cow<'h, str> {
        let mut matches = self.find_iter(text).peekable();
        if matches.peek().is_none() {
            return Cow::Borrowed(text);
        }
        let mut out = String::with_capacity(text.len());
        let mut last = 0;
        for found in matches {
            out.push_str(&text[last..found.start()]);
            write(&found, &mut out);
            last = found.end();
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }
}

/// One match and its groups.
#[derive(Debug)]
pub struct Match<'h> {
    text: &'h str,
    groups: Groups,
    start: usize,
    end: usize,
}

impl<'h> Match<'h> {
    fn new(text: &'h str, groups: Groups, found: regex_automata::Match) -> Self {
        Self {
            text,
            groups,
            start: found.start(),
            end: found.end(),
        }
    }

    fn expand(&self, template: &str, out: &mut String) {
        self.groups
            .interpolate_string_into(self.text, template, out);
    }

    pub fn start(&self) -> usize {
        self.start
    }

    pub fn end(&self) -> usize {
        self.end
    }

    pub fn as_str(&self) -> &'h str {
        &self.text[self.start..self.end]
    }

    /// A group by number; None when it did not take part in the match.
    pub fn group(&self, index: usize) -> Option<&'h str> {
        self.groups.get_group(index).map(|span| &self.text[span])
    }

    /// The first numbered group that took part in the match.
    pub fn first_group(&self) -> Option<&'h str> {
        self.groups
            .iter()
            .skip(1)
            .flatten()
            .next()
            .map(|span| &self.text[span])
    }

    /// A group by name.
    pub fn name(&self, name: &str) -> Option<&'h str> {
        self.groups
            .get_group_by_name(name)
            .map(|span| &self.text[span])
    }

    /// The start and end of a group, or None when it did not take part in the match.
    pub fn span(&self, index: usize) -> Option<(usize, usize)> {
        self.groups
            .get_group(index)
            .map(|span| (span.start, span.end))
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "tests build fixed values")]
mod tests {
    use super::*;

    fn regex(pattern: &str) -> Regex {
        Regex::new(pattern, Case::Sensitive).unwrap()
    }

    #[test]
    fn replace_all_expands_groups_and_borrows_when_nothing_matches() {
        let swapped = regex(r"(\w+)-(\w+)").replace_all("ab-cd ef-gh", "$2-$1");
        assert_eq!(swapped, "cd-ab gh-ef");
        let untouched = regex("x").replace_all("abc", "y");
        assert!(matches!(untouched, Cow::Borrowed("abc")));
        let upper =
            regex("[a-z]+").replace_all_with("ab-cd", |found| found.as_str().to_uppercase());
        assert_eq!(upper, "AB-CD");
    }

    #[test]
    fn a_match_ends_before_what_follows_it() {
        let numbers = regex(r"(?:^|\s)(?P<n>\d+)(?P<after>\s|$)");
        let found: Vec<_> = numbers.find_iter("12 345 6x 7").collect();
        let texts: Vec<_> = found.iter().map(Match::as_str).collect();
        assert_eq!(texts, ["12", " 345", " 7"]);
        assert_eq!(found[1].name("n"), Some("345"));
        assert_eq!(found[1].span(1), Some((3, 6)));
        assert_eq!(numbers.replace_all("12 345 6x", "-"), "-- 6x");
    }

    #[test]
    fn invalid_patterns_do_not_compile() {
        for pattern in ["(a", "a)", "[z-a]", r"a(?=b)"] {
            assert!(Regex::new(pattern, Case::Sensitive).is_err(), "{pattern}");
        }
    }

    #[test]
    fn case_insensitive_matching_folds_non_ascii_letters() {
        let caseless = Regex::new("é", Case::Insensitive).unwrap();
        assert!(caseless.is_match("É"));
        assert!(!regex("é").is_match("É"));
    }
}
