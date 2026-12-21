//! Convert compatible searches to a single feed on the same indexer.
use crate::{
    nyaa,
    sites::{self, Site},
    url,
};

/// The subset of RSS filters that can be reviewed as literal profile terms.
/// An uploader is an account, so the caller must confirm a replacement group.
#[derive(Default, Debug)]
pub struct Filters {
    pub uploader: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub trusted: bool,
}

fn nyaa_filters(address: &str) -> Option<Filters> {
    if !nyaa::supported(address) {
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
                literal_terms(&mut filters, query)?;
            }
            _ => return None,
        }
    }
    Some(filters)
}

fn literal_terms(filters: &mut Filters, query: &str) -> Option<()> {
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
    Some(())
}

/// The address may contain credentials. Only the label belongs in the review dialog.
pub struct SharedFeed {
    pub address: String,
    pub label: String,
    pub filters: Filters,
}

pub fn shared_feed(address: &str) -> Option<SharedFeed> {
    let site = sites::site_of(address)?;
    let param = match site {
        Site::Nyaa => {
            return Some(SharedFeed {
                address: nyaa::BASE.into(),
                label: "Nyaa".into(),
                filters: nyaa_filters(address)?,
            });
        }
        Site::TokyoTosho => "terms",
        Site::Torznab | Site::AnimeTosho => "q",
        // A SubsPlease resolution feed cannot be expanded to all resolutions.
        Site::SubsPlease => return None,
    };
    let parts = url::split(address);
    if !matches!(parts.scheme, "http" | "https") || address.contains('#') {
        return None;
    }
    let mut filters = Filters::default();
    let mut seen = std::collections::HashSet::new();
    let mut kept = Vec::new();
    for (key, value) in url::parse_qsl(parts.query) {
        if !seen.insert(key.clone()) || key.contains('�') || value.contains('�') {
            return None;
        }
        if key == param {
            literal_terms(&mut filters, &value)?;
        } else {
            // Search mode, category, credentials and indexer options must all agree.
            match key.as_str() {
                "t" if site == Site::Torznab
                    && !matches!(value.as_str(), "search" | "tvsearch") =>
                {
                    return None;
                }
                "offset" if value != "0" => return None,
                "page" | "p" | "signature" | "sig" => return None,
                _ => kept.push((key, value)),
            }
        }
    }
    kept.sort();
    let mut target = address.split('?').next()?.to_owned();
    if !kept.is_empty() {
        target.push('?');
        target.push_str(&url::urlencode(&kept));
    }
    let label = match url::hostname(address)?.as_str() {
        "nekobt.to" => "nekoBT".into(),
        "feed.animetosho.net" => "Anime Tosho".into(),
        _ if site == Site::TokyoTosho => "Tokyo Toshokan".into(),
        host => format!("Torznab ({host})"),
    };
    Some(SharedFeed {
        address: target,
        label,
        filters,
    })
}

pub fn is_shared_listing(address: &str) -> bool {
    shared_feed(address).is_some_and(|SharedFeed { filters, .. }| {
        filters.uploader.is_none() && filters.include.is_empty() && filters.exclude.is_empty()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn migration_only_translates_literal_searches() {
        let base = "https://nyaa.si/?page=rss";
        let f = nyaa_filters(&format!("{base}&u=team&f=2&c=1_2&q=NF+1080p%20-HEVC")).unwrap();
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
            assert!(nyaa_filters(&format!("{base}&{query}")).is_none());
        }
    }

    #[test]
    fn shared_feeds_keep_their_own_site_and_fixed_parameters() {
        assert!(is_shared_listing("https://nyaa.si/?page=rss&c=1_2"));
        assert!(!is_shared_listing("https://nyaa.si/?page=rss&u=team"));
        for (base, query) in [
            ("https://nekobt.to/api/torznab/api?t=search", "&q="),
            (
                "http://localhost:9117/api/v2.0/indexers/name/results/torznab/api?apikey=a%2Bb&t=search",
                "&q=",
            ),
            ("http://localhost:9696/3/api?cat=5070&t=tvsearch", "&q="),
            ("https://www.tokyotosho.info/rss.php?filter=1", "&terms="),
            ("https://feed.animetosho.net/rss2", "?q="),
        ] {
            let address = format!("{base}{query}Team+1080p+-HEVC");
            let shared = shared_feed(&address).unwrap();
            assert_eq!(shared.address, base);
            assert_eq!(shared.filters.include, ["Team", "1080p"]);
            assert_eq!(shared.filters.exclude, ["HEVC"]);
            assert!(is_shared_listing(base));
            assert!(!is_shared_listing(&address));
        }
        for address in [
            "https://example.test/api?t=caps",
            "https://example.test/api?t=get&id=1",
            "https://example.test/api?t=search&q=One&q=Two",
            "https://example.test/api?t=search&offset=50",
            "https://example.test/rss?q=Test",
            "https://subsplease.org/rss/?r=1080",
        ] {
            assert!(shared_feed(address).is_none());
        }
    }
}
