//! Nyaa's RSS repeats its first page even with p=2. The dated website listings
//! carry the same release IDs, download links, hashes and trust markers.
use crate::fetch::{Fetcher, RequestKind};
use crate::rss::{FeedArticle, FeedFetchError, normalize_info_hash};
use crate::url;
use jiff::Timestamp;

pub const PAGE_SIZE: usize = 75;
pub const MAX_PAGES: usize = 24;
/// Nyaa refuses every page after this one.
const LAST_PAGE: usize = 100;

pub fn supported(address: &str) -> bool {
    address.starts_with("https://nyaa.si/?")
        && !address.contains('#')
        && crate::sites::site_of(address) == Some(crate::sites::Site::Nyaa)
}

/// The subset of RSS filters that can be reviewed as literal profile terms.
/// An uploader is an account, so the caller must confirm a replacement group.
#[derive(Default, Debug)]
pub struct Filters {
    pub uploader: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub trusted: bool,
}

pub fn filters(address: &str) -> Option<Filters> {
    if !supported(address) {
        return None;
    }
    let mut seen = std::collections::HashSet::new();
    let mut filters = Filters::default();
    for (key, value) in url::parse_qsl(url::split(address).query) {
        if !seen.insert(key.clone()) {
            return None;
        }
        match (key.as_str(), value.as_str()) {
            ("page", "rss") | ("c", "0_0" | "1_0" | "1_2") | ("f", "0") => {}
            ("f", "2") => filters.trusted = true,
            ("u", name)
                if !name.is_empty()
                    && name
                        .chars()
                        .all(|c| c.is_alphanumeric() || "._-".contains(c)) =>
            {
                filters.uploader = Some(value)
            }
            ("q", query) => {
                for part in query.split_whitespace() {
                    let term = part.strip_prefix('-').unwrap_or(part);
                    if term.is_empty()
                        || term.starts_with('-')
                        || !term
                            .chars()
                            .all(|c| c.is_alphanumeric() || "._-".contains(c))
                    {
                        return None;
                    }
                    if part == term {
                        filters.include.push(term.into());
                    } else {
                        filters.exclude.push(term.into());
                    }
                }
            }
            _ => return None,
        }
    }
    Some(filters)
}

pub fn page_url(address: &str, page: usize) -> String {
    let mut pairs = url::parse_qsl(url::split(address).query);
    pairs.retain(|(name, _)| name != "page" && name != "p");
    pairs.push(("p".to_owned(), page.to_string()));
    format!("https://nyaa.si/?{}", url::urlencode(&pairs))
}

pub fn fetch_page(
    fetcher: &Fetcher,
    address: &str,
    page: usize,
) -> Result<Vec<FeedArticle>, FeedFetchError> {
    let bytes = fetcher.fetch_bytes(&page_url(address, page), RequestKind::Search)?;
    parse_page(&String::from_utf8_lossy(&bytes))
}

fn field<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    text.split_once(prefix)?
        .1
        .split_once('"')
        .map(|(value, _)| value)
}

fn listing(row: &str) -> Option<FeedArticle> {
    // Ignore comment links. Build both URLs from the same numeric ID.
    let link = row.split("<a href=\"/view/").skip(1).find(|a| {
        a.split_once('"')
            .is_some_and(|(id, _)| !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit()))
    })?;
    let (id, attrs) = link.split_once('"')?;
    let title = quick_xml::escape::unescape(field(attrs.split_once('>')?.0, "title=\"")?)
        .ok()?
        .into_owned();
    if title.is_empty() || !row.contains(&format!("href=\"/download/{id}.torrent\"")) {
        return None;
    }
    let hash = row
        .split_once("magnet:?xt=urn:btih:")?
        .1
        .split(['&', '"'])
        .next()?;
    let published = field(row, "data-timestamp=\"")?.parse().ok()?;
    Some(FeedArticle {
        trusted: row.starts_with("success\""),
        guid: format!("https://nyaa.si/view/{id}"),
        title,
        torrent_url: format!("https://nyaa.si/download/{id}.torrent"),
        published_at: Some(Timestamp::from_second(published).ok()?),
        info_hash: Some(normalize_info_hash(hash)?),
    })
}

fn parse_page(html: &str) -> Result<Vec<FeedArticle>, FeedFetchError> {
    let invalid = || FeedFetchError::NotRss("unrecognized Nyaa results".into());
    let mut items = Vec::new();
    for row in html.split("<tr class=\"").skip(1) {
        let row = row.split_once("</tr>").ok_or_else(invalid)?.0;
        items.push(listing(row).ok_or_else(invalid)?);
    }
    if items.is_empty() && !html.contains("No results found") && !html.contains("No results.") {
        return Err(invalid());
    }
    Ok(items)
}

/// Keep the pages already received on a network failure. A repeated page is
/// not proof that we reached the end of the archive.
pub fn extend(
    items: &mut Vec<FeedArticle>,
    first_page: usize,
    mut page: impl FnMut(usize) -> Result<Vec<FeedArticle>, FeedFetchError>,
    mut enough: impl FnMut(&[FeedArticle]) -> bool,
) -> Result<(), String> {
    if items.len() < PAGE_SIZE || enough(items) {
        return Ok(());
    }
    let mut seen: std::collections::HashSet<_> = items.iter().map(|a| a.guid.clone()).collect();
    for number in first_page..first_page.saturating_add(MAX_PAGES - 1) {
        if number > LAST_PAGE {
            return Ok(());
        }
        let older = page(number).map_err(|e| format!("Nyaa page {number}: {e}"))?;
        let last = older.len() < PAGE_SIZE;
        let before = items.len();
        items.extend(older.into_iter().filter(|a| seen.insert(a.guid.clone())));
        if last || enough(items) {
            return Ok(());
        }
        if items.len() == before {
            return Err(format!("Nyaa repeated page {number}"));
        }
    }
    Err(format!("Nyaa history reached the {MAX_PAGES}-page limit"))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_only_translates_literal_searches() {
        let base = "https://nyaa.si/?page=rss";
        let f = filters(&format!("{base}&u=team&f=2&c=1_2&q=NF+1080p%20-HEVC")).unwrap();
        assert_eq!(f.uploader.as_deref(), Some("team"));
        assert_eq!(f.include, ["NF", "1080p"]);
        assert_eq!(f.exclude, ["HEVC"]);
        assert!(f.trusted);
        for query in [
            "q=A%7CB",
            "q=--term",
            "q=A&q=B",
            "f=1",
            "c=2_0",
            "p=2",
            "u=one&u=two",
        ] {
            assert!(filters(&format!("{base}&{query}")).is_none());
        }
    }

    #[test]
    fn listing_uses_the_release_link_and_keeps_search_filters() {
        assert_eq!(
            page_url("https://nyaa.si/?page=rss&c=1_2&q=Blue+Box&p=1", 2),
            "https://nyaa.si/?c=1_2&q=Blue+Box&p=2"
        );
        let row = r#"<tr class="success"><td><a href="/view/12#comments">2</a><a href="/view/12" title="A &amp; B">A &amp; B</a></td><td><a href="/download/12.torrent"></a><a href="magnet:?xt=urn:btih:0123456789012345678901234567890123456789&amp;dn=a"></a></td><td data-timestamp="1797783768"></td></tr>"#;
        let items = parse_page(row).unwrap();
        assert_eq!(items[0].title, "A & B");
        assert!(items[0].trusted);
        assert!(parse_page(&row.replace("12.torrent", "99.torrent")).is_err());
        assert!(parse_page("<html>challenge</html>").is_err());
    }
    #[test]
    fn repeated_pages_stop_and_overlaps_do_not_duplicate_listings() {
        let make = |n: usize| FeedArticle {
            title: format!("Title {n}"),
            guid: n.to_string(),
            trusted: false,
            info_hash: None,
            torrent_url: String::new(),
            published_at: None,
        };
        let mut items: Vec<_> = (0..PAGE_SIZE).map(make).collect();
        let mut fetched = Vec::new();
        let result = extend(
            &mut items,
            2,
            |page| {
                fetched.push(page);
                Ok((70..145).map(make).collect())
            },
            |_| false,
        );
        assert!(result.unwrap_err().contains("repeated"));
        assert_eq!(fetched, [2, 3]);
        assert_eq!(items.len(), 145);
    }

    #[test]
    fn the_last_page_nyaa_serves_ends_the_history() {
        let article = |n: usize| FeedArticle {
            title: format!("Title {n}"),
            guid: n.to_string(),
            trusted: false,
            info_hash: None,
            torrent_url: String::new(),
            published_at: None,
        };
        let mut items: Vec<_> = (0..PAGE_SIZE).map(article).collect();
        let mut fetched = Vec::new();
        let result = extend(
            &mut items,
            LAST_PAGE - 1,
            |page| {
                fetched.push(page);
                Ok((page * PAGE_SIZE..(page + 1) * PAGE_SIZE)
                    .map(article)
                    .collect())
            },
            |_| false,
        );
        assert_eq!(result, Ok(()));
        assert_eq!(fetched, [LAST_PAGE - 1, LAST_PAGE]);
    }

    #[test]
    #[ignore = "requires 1.xml and numbered HTML results in NYAA_WEEK"]
    fn captured_week() {
        let dir = std::path::PathBuf::from(std::env::var("NYAA_WEEK").unwrap());
        let mut items =
            crate::rss::parse_feed(&std::fs::read(dir.join("1.xml")).unwrap(), None).unwrap();
        let start = items[0]
            .published_at
            .unwrap()
            .checked_sub(jiff::SignedDuration::from_hours(168))
            .unwrap();
        let mut pages = 1;
        extend(
            &mut items,
            2,
            |number| {
                pages = number;
                parse_page(&std::fs::read_to_string(dir.join(format!("{number}.html"))).unwrap())
            },
            |all| all.iter().any(|a| a.published_at.unwrap() <= start),
        )
        .unwrap();
        assert!(items.last().unwrap().published_at.unwrap() <= start);
        let count = items
            .iter()
            .filter(|a| a.published_at.unwrap() >= start)
            .count();
        eprintln!(
            "{} pages, {} distinct listings, {} in seven days, {} outside RSS",
            pages,
            items.len(),
            count,
            count - PAGE_SIZE
        );
        assert!(count > PAGE_SIZE);
    }
}
