//! Everything the jobs ask of the outside world: the feeds and the sites behind them, SubsPlease's
//! schedule, AniList and the cover images.

use std::collections::HashSet;
use std::path::PathBuf;

use jiff::Timestamp;
use kisetsu_clients::anilist::{AniListClient, AniListError, ListEntry, Schedules};
use kisetsu_clients::fetch::{Fetcher, RequestKind};
use kisetsu_clients::palette::{self, Hues, ImageError, WebImages};
use kisetsu_clients::rss::{FeedArticle, FeedFetchError};
use kisetsu_clients::sites;
use kisetsu_services::backfill::Searcher;

/// The outside world, as far as the jobs go. Jobs ask it from several threads at once.
pub trait Remote: Send + Sync {
    fn listing_page(
        &self,
        pages: kisetsu_clients::listing_pages::Pages,
        address: &str,
        page: usize,
    ) -> Result<Vec<FeedArticle>, FeedFetchError>;

    /// The items a feed lists now.
    fn fetch_feed(&self, url: &str) -> Result<Vec<FeedArticle>, FeedFetchError>;

    /// The feed's releases of `term` on its site; `None` when this kind of feed cannot be searched.
    fn search(
        &self,
        feed_url: &str,
        term: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<FeedArticle>>, FeedFetchError>;

    /// The `.torrent` file at `url`.
    fn torrent_file(&self, url: &str) -> Result<Vec<u8>, FeedFetchError>;

    /// The titles SubsPlease airs this week; `None` when its answer lists none.
    fn subsplease_schedule(&self) -> Result<Option<Vec<String>>, FeedFetchError>;

    /// The colours of a show's banner, or of its cover when the banner has none.
    fn hues(&self, banner: &str, cover: &str) -> Result<Option<Hues>, ImageError>;

    /// The entries of the user's AniList list the sync acts on. With `reuse_within`, a list
    /// fetched less than that many seconds ago is taken instead of a new request.
    fn seasonal(
        &self,
        username: &str,
        monitored: &HashSet<i64>,
        reuse_within: Option<f64>,
    ) -> Result<Vec<ListEntry>, AniListError>;

    fn episode_titles(&self, _ids: &[i64]) -> Result<Vec<(i64, Vec<String>)>, AniListError> {
        Ok(Vec::new())
    }

    /// Whether AniList knows the user. The list it read is kept for [`Self::user_list`], and for a
    /// sync that follows soon.
    fn user_exists(&self, username: &str) -> Result<bool, AniListError>;

    /// The user's list as last read.
    fn user_list(&self) -> Vec<ListEntry>;

    /// When [`Self::user_list`] was read.
    fn user_list_at(&self) -> Option<Timestamp>;

    /// The epoch second until which AniList is not asked, when it asked for a pause.
    fn anilist_blocked_until(&self) -> Option<f64>;

    /// The air times of the shows from `since` on.
    fn upcoming_schedules(
        &self,
        media_ids: &[i64],
        since: Timestamp,
    ) -> Result<Schedules, AniListError>;

    /// The whole air schedule of each show.
    fn media_schedules(&self, media_ids: &[i64]) -> Result<Schedules, AniListError>;

    /// Whether this machine is online, so a failed request is the site's own failure.
    fn online(&self) -> bool {
        true
    }
}

/// The real sites, over the network. One of these serves every job, since the pacing of requests
/// to a host is only kept by the client that makes them.
pub struct WebRemote {
    fetcher: Fetcher,
    images: WebImages,
    anilist: AniListClient,
}

impl WebRemote {
    /// `list_cache` is where the user's AniList list is kept between runs.
    pub fn new(list_cache: PathBuf) -> Self {
        Self {
            fetcher: Fetcher::default(),
            images: WebImages::default(),
            anilist: AniListClient::new(Some(list_cache)),
        }
    }
}

impl Remote for WebRemote {
    fn listing_page(
        &self,
        pages: kisetsu_clients::listing_pages::Pages,
        address: &str,
        page: usize,
    ) -> Result<Vec<FeedArticle>, FeedFetchError> {
        match pages {
            kisetsu_clients::listing_pages::Pages::Nyaa => {
                kisetsu_clients::nyaa::fetch_page(&self.fetcher, address, page)
            }
            _ => self.fetcher.fetch_feed(&pages.address(address, page)),
        }
    }

    fn fetch_feed(&self, url: &str) -> Result<Vec<FeedArticle>, FeedFetchError> {
        self.fetcher.fetch_feed(url)
    }

    fn search(
        &self,
        feed_url: &str,
        term: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<FeedArticle>>, FeedFetchError> {
        sites::search_feed(&self.fetcher, feed_url, term, now)
    }

    fn torrent_file(&self, url: &str) -> Result<Vec<u8>, FeedFetchError> {
        self.fetcher.fetch_bytes(url, RequestKind::TorrentFile)
    }

    fn subsplease_schedule(&self) -> Result<Option<Vec<String>>, FeedFetchError> {
        sites::subsplease_schedule(&self.fetcher)
    }

    fn hues(&self, banner: &str, cover: &str) -> Result<Option<Hues>, ImageError> {
        palette::fetch_hues(&self.images, banner, cover)
    }

    fn seasonal(
        &self,
        username: &str,
        monitored: &HashSet<i64>,
        reuse_within: Option<f64>,
    ) -> Result<Vec<ListEntry>, AniListError> {
        self.anilist
            .fetch_user_seasonal_anime(username, monitored, reuse_within)
    }

    fn episode_titles(&self, ids: &[i64]) -> Result<Vec<(i64, Vec<String>)>, AniListError> {
        self.anilist.episode_titles(ids)
    }

    fn user_exists(&self, username: &str) -> Result<bool, AniListError> {
        self.anilist.user_exists(username)
    }

    fn user_list(&self) -> Vec<ListEntry> {
        self.anilist.user_list()
    }

    fn user_list_at(&self) -> Option<Timestamp> {
        self.anilist.user_list_at()
    }

    fn anilist_blocked_until(&self) -> Option<f64> {
        self.anilist.rate_limit_status().blocked_until
    }

    fn upcoming_schedules(
        &self,
        media_ids: &[i64],
        since: Timestamp,
    ) -> Result<Schedules, AniListError> {
        self.anilist
            .fetch_upcoming_airing_schedules(media_ids, since)
    }

    fn media_schedules(&self, media_ids: &[i64]) -> Result<Schedules, AniListError> {
        self.anilist.fetch_media_airing_schedules(media_ids)
    }

    fn online(&self) -> bool {
        kisetsu_clients::online()
    }
}

/// A remote's search, as the past-release search asks for it.
pub(crate) struct RemoteSearch<'a>(pub &'a dyn Remote);

impl Searcher for RemoteSearch<'_> {
    fn listing_page(
        &self,
        pages: kisetsu_clients::listing_pages::Pages,
        address: &str,
        page: usize,
    ) -> Result<Vec<FeedArticle>, FeedFetchError> {
        self.0.listing_page(pages, address, page)
    }

    fn search(
        &self,
        feed_url: &str,
        term: &str,
        now: Timestamp,
    ) -> Result<Option<Vec<FeedArticle>>, FeedFetchError> {
        self.0.search(feed_url, term, now)
    }
}
