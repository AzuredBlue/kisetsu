//! Nyaa's RSS repeats its first page even with p=2. The dated website listings
//! carry the same release IDs, download links, hashes and trust markers.
use crate::fetch::{Fetcher, RequestKind};
use crate::rss::{FeedArticle, FeedFetchError, normalize_info_hash};
use crate::url;
use jiff::Timestamp;

/// The English-translated anime listing, which a combined feed reads.
pub const BASE: &str = "https://nyaa.si/?page=rss&c=1_2&f=0";
pub const PAGE_SIZE: usize = 75;
/// Nyaa refuses every page after this one.
pub(crate) const LAST_PAGE: usize = 100;

pub fn supported(address: &str) -> bool {
    address.starts_with("https://nyaa.si/?")
        && !address.contains('#')
        && crate::sites::site_of(address) == Some(crate::sites::Site::Nyaa)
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

#[cfg(test)]
mod tests {
    use super::*;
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
        let result = crate::listing_pages::Pages::Nyaa.extend(
            &mut items,
            None,
            |page| {
                fetched.push(page);
                Ok((70..145).map(make).collect())
            },
            |_| false,
        );
        assert_eq!(result, Ok(()));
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
        let result = crate::listing_pages::Pages::Nyaa.extend(
            &mut items,
            Some(("0", LAST_PAGE - 1)),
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

        // The page an earlier read reached has moved down as far as its newest listing did.
        let mut items: Vec<_> = (0..PAGE_SIZE).map(article).collect();
        let mut fetched = Vec::new();
        let result = crate::listing_pages::Pages::Nyaa.extend(
            &mut items,
            Some(("160", 24)),
            |page| {
                fetched.push(page);
                Ok(((page - 1) * PAGE_SIZE..page * PAGE_SIZE)
                    .map(article)
                    .collect())
            },
            |new| new.iter().any(|a| a.guid == "2000"),
        );
        assert_eq!(result, Ok(()));
        assert_eq!(fetched, [2, 3, 26, 27]);
    }
}
