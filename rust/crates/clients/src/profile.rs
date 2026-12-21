//! Nyaa profiles are local URL fragments. Only the base and uploader queries go on the wire.
use crate::{
    rss::{FeedArticle, FeedFetchError},
    url,
};
use kisetsu_domain::parsing::{extract_release_group_tag, release_resolution};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

pub const BASE: &str = "https://nyaa.si/?page=rss&c=1_2&f=0";
pub const MARK: &str = "#kisetsu-profile=";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub uploader: String,
    pub group: String,
    pub include: String,
    pub exclude: String,
    pub resolution: u32,
}

impl Rule {
    fn valid(&self) -> bool {
        !self.uploader.is_empty()
            && self.uploader.len() <= 64
            && self
                .uploader
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"_-.".contains(&c))
            && !self.group.trim().is_empty()
            && self.group.len() <= 80
            && self.include.len() <= 256
            && self.exclude.len() <= 256
            && matches!(self.resolution, 0 | 480 | 720 | 1080 | 2160)
    }

    pub fn matches(&self, title: &str) -> bool {
        let lower = title.to_lowercase();
        let contains = |term: &str| lower.contains(&term.trim().to_lowercase());
        extract_release_group_tag(title).is_some_and(|g| g.eq_ignore_ascii_case(self.group.trim()))
            && (self.resolution == 0 || release_resolution(title) == Some(self.resolution.into()))
            && self.include.split(',').all(contains)
            && !self
                .exclude
                .split(',')
                .filter(|s| !s.trim().is_empty())
                .any(contains)
    }
}

pub fn rules(address: &str) -> Result<Option<Vec<Rule>>, FeedFetchError> {
    let Some((base, raw)) = address.split_once(MARK) else {
        return Ok(None);
    };
    let invalid = || FeedFetchError::InvalidXml("Invalid legacy feed filters".into());
    let rules: Vec<Rule> = serde_json::from_str(&url::unquote(raw)).map_err(|_| invalid())?;
    if base != BASE || !(1..=24).contains(&rules.len()) || !rules.iter().all(Rule::valid) {
        return Err(invalid());
    }
    Ok(Some(rules))
}

pub fn rank(guid: &str) -> Option<usize> {
    guid.strip_prefix("nyaa-rule:")?
        .split_once(':')?
        .0
        .parse()
        .ok()
}

fn canonical(item: &FeedArticle) -> bool {
    let Some(id) = item.guid.strip_prefix("https://nyaa.si/view/") else {
        return false;
    };
    !id.is_empty()
        && id.bytes().all(|c| c.is_ascii_digit())
        && item.torrent_url == format!("https://nyaa.si/download/{id}.torrent")
        && item
            .info_hash
            .as_ref()
            .is_some_and(|h| h.len() == 40 && h.bytes().all(|c| c.is_ascii_hexdigit()))
}

/// A tag is only a hint. Require the exact same listing in the account-scoped response.
pub fn verified(
    rules: &[Rule],
    base: &str,
    mut read: impl FnMut(&str) -> Result<Vec<FeedArticle>, FeedFetchError>,
) -> Result<Vec<FeedArticle>, FeedFetchError> {
    let mut accounts = HashMap::new();
    let mut accepted = Vec::new();
    for mut item in read(base)?.into_iter().filter(canonical) {
        for (index, rule) in rules
            .iter()
            .enumerate()
            .filter(|(_, r)| r.matches(&item.title))
        {
            let listings = match accounts.entry(&rule.uploader) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(read(&format!("{base}&u={}", rule.uploader))?)
                }
            };
            if listings.contains(&item) {
                item.guid = format!("nyaa-rule:{index}:{}", item.guid);
                accepted.push(item);
                break;
            }
        }
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rss::parse_feed;

    fn rule() -> Rule {
        Rule {
            uploader: "Erai-raws".into(),
            group: "Erai-raws".into(),
            resolution: 1080,
            include: "WEBRip, HEVC".into(),
            exclude: "REPACK, Dual-Audio".into(),
        }
    }

    #[test]
    fn copied_tags_changed_hash_and_offsite_links_do_not_pass() {
        let listing = FeedArticle {
            trusted: false,
            title: "[Erai-raws] Show - 01 [1080p WEBRip HEVC]".into(),
            guid: "https://nyaa.si/view/123".into(),
            torrent_url: "https://nyaa.si/download/123.torrent".into(),
            published_at: None,
            info_hash: Some("a".repeat(40)),
        };
        let mut copied = listing.clone();
        copied.info_hash = Some("b".repeat(40));
        let mut offsite = listing.clone();
        offsite.torrent_url = "https://example.org/file".into();
        let mut calls = 0;
        let found = verified(&[rule()], BASE, |address| {
            calls += 1;
            if address == BASE {
                return Ok(vec![copied.clone(), offsite.clone(), listing.clone()]);
            }
            assert_eq!(address, format!("{BASE}&u=Erai-raws"));
            Ok(vec![listing.clone(), offsite.clone()])
        })
        .unwrap();
        assert_eq!(calls, 2);
        assert_eq!(found.len(), 1);
        assert_eq!(rank(&found[0].guid), Some(0));
        assert_eq!(found[0].info_hash, listing.info_hash);
        assert!(
            verified(&[rule()], BASE, |address| if address == BASE {
                Ok(vec![listing.clone()])
            } else {
                Ok(vec![])
            })
            .unwrap()
            .is_empty()
        );
    }

    #[test]
    fn exact_group_filters_and_validated_accounts() {
        let r = rule();
        assert!(r.matches("[Erai-raws] Show [HEVC 1080p WEBRip]"));
        for title in [
            "[Erai-raws2] Show [HEVC 1080p WEBRip]",
            "[Erai-raws] Show [HEVC 720p WEBRip]",
            "[Erai-raws] Show [HEVC 1080p WEBRip] REPACK",
            "[Erai-raws] Show [1080p WEBRip]",
        ] {
            assert!(!r.matches(title));
        }
        let mut invalid = r.clone();
        invalid.uploader = "x&u=y".into();
        assert!(!invalid.valid());
        assert!(rules(&format!("{BASE}{MARK}%5B%5D")).is_err());
    }

    #[test]
    #[ignore = "requires two captured RSS files from the same poll"]
    fn captured_nyaa() {
        let read = |key| parse_feed(&std::fs::read(std::env::var(key).unwrap()).unwrap(), None);
        let all = read("NYAA_BASE").unwrap();
        let account = read("NYAA_ACCOUNT").unwrap();
        let found = verified(&[rule()], BASE, |address| {
            Ok(if address == BASE {
                all.clone()
            } else {
                account.clone()
            })
        })
        .unwrap();
        println!(
            "{} listings, {} verified for Erai-raws 1080p HEVC WEBRip",
            all.len(),
            found.len()
        );
        assert!(!found.is_empty());
    }
}
