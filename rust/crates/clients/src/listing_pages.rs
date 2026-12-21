//! Bounded catch-up for indexers that serve older listings in publication order.
use std::collections::HashSet;

use crate::{
    nyaa,
    rss::{FeedArticle, FeedFetchError},
    sites::{self, Site},
    url,
};

const MAX_PAGES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pages {
    Nyaa,
    Torznab(usize),
}

impl Pages {
    pub fn for_url(address: &str) -> Option<Self> {
        if nyaa::supported(address) {
            let sorted = url::parse_qsl(url::split(address).query)
                .iter()
                .any(|(key, _)| matches!(key.as_str(), "s" | "o"));
            return (!sorted).then_some(Self::Nyaa);
        }
        if sites::site_of(address) != Some(Site::Torznab) || address.contains('#') {
            return None;
        }
        let mut limit = None;
        for (key, value) in url::parse_qsl(url::split(address).query) {
            match key.as_str() {
                "t" if !matches!(value.as_str(), "search" | "tvsearch") => return None,
                "limit" if limit.is_none() => limit = Some(value.parse::<usize>().ok()?),
                "offset" if value != "0" => return None,
                "limit" | "sort" | "order" | "sig" | "signature" => return None,
                _ => {}
            }
        }
        // Other Torznab servers choose their own default page size.
        let size = limit
            .or_else(|| (url::hostname(address).as_deref() == Some("nekobt.to")).then_some(50))?;
        (1..=1000).contains(&size).then_some(Self::Torznab(size))
    }

    pub fn size(self) -> usize {
        match self {
            Self::Nyaa => nyaa::PAGE_SIZE,
            Self::Torznab(size) => size,
        }
    }

    pub fn address(self, address: &str, page: usize) -> String {
        match self {
            Self::Nyaa => nyaa::page_url(address, page),
            Self::Torznab(size) => {
                let mut pairs = url::parse_qsl(url::split(address).query);
                pairs.retain(|(key, _)| key != "offset");
                pairs.push((
                    "offset".into(),
                    page.saturating_sub(1).saturating_mul(size).to_string(),
                ));
                format!(
                    "{}?{}",
                    address.split('?').next().unwrap_or_default(),
                    url::urlencode(&pairs)
                )
            }
        }
    }

    /// Adds older pages to `items`, the first page, until `enough`, which sees each listing once,
    /// is satisfied or the site has no more. The pages received before a failure are kept.
    ///
    /// `resume` is the newest listing of an earlier read and the page it reached. The pages
    /// between the two are not read again.
    pub fn extend(
        self,
        items: &mut Vec<FeedArticle>,
        mut resume: Option<(&str, usize)>,
        mut page: impl FnMut(usize) -> Result<Vec<FeedArticle>, FeedFetchError>,
        mut enough: impl FnMut(&[FeedArticle]) -> bool,
    ) -> Result<(), String> {
        let site = match self {
            Self::Nyaa => "Nyaa",
            Self::Torznab(_) => "Torznab",
        };
        if enough(items) || items.len() < self.size() {
            return Ok(());
        }
        let mut seen: HashSet<_> = items.iter().map(|a| a.guid.clone()).collect();
        let mut number = 2;
        for _ in 1..MAX_PAGES {
            if let Some((_, reached)) = resume.take_if(|(head, _)| seen.contains(*head)) {
                number += reached.saturating_sub(2);
            }
            if self == Self::Nyaa && number > nyaa::LAST_PAGE {
                return Ok(());
            }
            let older = page(number).map_err(|e| format!("{site} page {number}: {e}"))?;
            let last = older.len() < self.size();
            let before = items.len();
            items.extend(older.into_iter().filter(|a| seen.insert(a.guid.clone())));
            // A page with nothing new comes from a site that lists no further, or ignores the
            // offset.
            if last || items.len() == before || enough(&items[before..]) {
                return Ok(());
            }
            number += 1;
        }
        Err(format!("{site} history reached the {MAX_PAGES}-page limit"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn offsets_preserve_query_and_overwrite_the_initial_offset() {
        let base = "https://nekobt.to/api/torznab/api?t=search&offset=0&cat=5070&q=Blue+Box";
        let pages = Pages::for_url(base).unwrap();
        assert_eq!(pages.size(), 50);
        assert_eq!(
            pages.address(base, 3),
            "https://nekobt.to/api/torznab/api?t=search&cat=5070&q=Blue+Box&offset=100"
        );
        let custom = "http://localhost:9696/1/api?t=tvsearch&apikey=a%2Bb&limit=25";
        let pages = Pages::for_url(custom).unwrap();
        assert_eq!(pages.address(custom, 2), format!("{custom}&offset=25"));
        assert_eq!(Pages::for_url("https://example.test/api?t=search"), None);
        let nyaa = "https://nyaa.si/?page=rss&c=1_2";
        assert_eq!(Pages::for_url(nyaa), Some(Pages::Nyaa));
        assert_eq!(Pages::for_url(&format!("{nyaa}&s=seeders&o=desc")), None);
        for query in ["limit=0", "offset=10", "sort=seeders", "limit=5&limit=50"] {
            assert_eq!(
                Pages::for_url(&format!(
                    "https://nekobt.to/api/torznab/api?t=search&{query}"
                )),
                None
            );
        }
    }
}
