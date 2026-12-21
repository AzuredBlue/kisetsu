use super::*;

fn parse(body: &str) -> Vec<FeedArticle> {
    parse_feed(body.as_bytes(), None).unwrap()
}

fn at(text: &str) -> Option<Timestamp> {
    Some(text.parse().unwrap())
}

#[test]
fn a_nekobt_title_loses_its_tags_and_keeps_the_hash() {
    let items = parse(include_str!("fixtures/nekobt.xml"));
    assert_eq!(items.len(), 2);
    let first = &items[0];
    assert_eq!(
        first.title,
        "[Knight-Subs] Bleach Thousand-Year Blood War - E50 - Death & Strawberry (1080p CR WEB-DL Dual-Audio DDP2.0 AAC H.264).mkv"
    );
    assert!(
        first
            .torrent_url
            .starts_with("magnet:?xt=urn:btih:dfbba418")
    );
    assert_eq!(
        first.info_hash.as_deref(),
        Some("dfbba418a61f19dd9ea39922c293538882cd8a3e")
    );
    assert_eq!(first.guid, "https://nekobt.to/torrents/15454815315724");
    assert_eq!(first.published_at, at("2026-11-30T17:32:52Z"));
    assert!(items[1].title.ends_with("(Multi-Audio, Multi-Subs)"));
}

#[test]
fn only_a_trailing_tags_block_is_dropped() {
    assert_eq!(
        without_site_tags("[G] Show - 01v2 (1080p) {Tags:L0;V9;C1;}"),
        "[G] Show - 01v2 (1080p)"
    );
    assert_eq!(
        without_site_tags("[G] Show {Tags:x} - 01"),
        "[G] Show {Tags:x} - 01"
    );
    assert_eq!(without_site_tags("[G] Show - 01 {x}"), "[G] Show - 01 {x}");
}

#[test]
fn a_tokyotosho_item_takes_the_hash_of_the_magnet_in_its_description() {
    let items = parse(include_str!("fixtures/tokyotosho.xml"));
    assert_eq!(items.len(), 2);
    assert_eq!(
        items[0].torrent_url,
        "https://nyaa.si/download/2192129.torrent"
    );
    assert_eq!(
        items[0].info_hash.as_deref(),
        Some("4028b68012c9711abf5a39ca918e0d5ef5ef0fd0")
    );
    assert_eq!(
        items[0].guid,
        "https://www.tokyotosho.info/details.php?id=2156175"
    );
    assert_eq!(items[0].published_at, at("2026-11-30T18:16:47Z"));
}

#[test]
fn an_animetosho_item_downloads_its_enclosure_and_takes_the_description_magnet() {
    let items = parse(include_str!("fixtures/animetosho.xml"));
    assert_eq!(items.len(), 2);
    assert!(
        items[0]
            .torrent_url
            .starts_with("https://storage.animetosho.net/legacy_tosho/storage/torrents/a41/")
    );
    assert_eq!(
        items[0].info_hash.as_deref(),
        Some("a416557ff9ed6202375e0cc5138981d1b55f48f4")
    );
}

#[test]
fn a_description_naming_two_torrents_gives_no_hash() {
    let one = "magnet:?xt=urn:btih:a416557ff9ed6202375e0cc5138981d1b55f48f4";
    let other = "magnet:?xt=urn:btih:007776183f3ebd3ab698fc6a1e14e6c6f4484e9d";
    assert_eq!(
        single_magnet_hash(&format!(
            "<a href=\"{one}&amp;dn=x\">A</a> <a href=\"{one}\">B</a>"
        ))
        .as_deref(),
        Some("a416557ff9ed6202375e0cc5138981d1b55f48f4")
    );
    assert_eq!(
        single_magnet_hash(&format!(
            "<a href=\"{one}\">A</a> <a href=\"{other}\">B</a>"
        )),
        None
    );
    assert_eq!(single_magnet_hash("no links"), None);
}

#[test]
fn a_jackett_item_takes_the_hash_of_its_torznab_attribute() {
    let body = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><title>Jackett</title>
<item>
  <title>[SubsPlease] Show - 03 (1080p) [ABCDEF01].mkv</title>
  <guid>https://nyaa.si/view/1</guid>
  <link>http://127.0.0.1:9117/dl/nyaasi/?jackett_apikey=k&amp;path=p&amp;file=Show</link>
  <pubDate>Sun, 29 Nov 2026 10:00:00 +0000</pubDate>
  <enclosure url="http://127.0.0.1:9117/dl/nyaasi/?jackett_apikey=k&amp;path=p&amp;file=Show" length="1" type="application/x-bittorrent" />
  <torznab:attr name="seeders" value="10" />
  <torznab:attr name="infohash" value="D368B295B076D01B0309059FF4BBF32D978DF2A2" />
</item></channel></rss>"#;
    let items = parse(body);
    assert_eq!(items.len(), 1);
    assert_eq!(
        items[0].torrent_url,
        "http://127.0.0.1:9117/dl/nyaasi/?jackett_apikey=k&path=p&file=Show"
    );
    assert_eq!(
        items[0].info_hash.as_deref(),
        Some("d368b295b076d01b0309059ff4bbf32d978df2a2")
    );
}

#[test]
fn an_atom_entry_downloads_its_torrent_link() {
    let body = r#"<?xml version="1.0" encoding="utf-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <title>Releases</title>
  <entry>
    <title>[Group] Show - 04 (1080p).mkv</title>
    <id>urn:release:4</id>
    <link rel="alternate" href="https://example.test/view/4"/>
    <link rel="enclosure" type="application/x-bittorrent" href="https://example.test/4.torrent"/>
    <updated>2026-11-29T12:00:00+01:00</updated>
  </entry>
  <entry>
    <title>[Group] Show - 05 (1080p).mkv</title>
    <link href="magnet:?xt=urn:btih:2a8d44ea1a7c3a653c29cdbffd512ba7ae27fd26&amp;dn=Show"/>
    <published>2026-11-30T12:00:00Z</published>
    <updated>2026-11-30T13:00:00Z</updated>
  </entry>
  <entry><title>No link</title></entry>
</feed>"#;
    let items = parse(body);
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].torrent_url, "https://example.test/4.torrent");
    assert_eq!(items[0].guid, "urn:release:4");
    assert_eq!(items[0].published_at, at("2026-11-29T11:00:00Z"));
    assert_eq!(items[0].info_hash, None);
    assert_eq!(
        items[1].info_hash.as_deref(),
        Some("2a8d44ea1a7c3a653c29cdbffd512ba7ae27fd26")
    );
    assert_eq!(items[1].guid, items[1].torrent_url);
    assert_eq!(items[1].published_at, at("2026-11-30T12:00:00Z"));
}

#[test]
fn feeds_with_a_magnet_or_torrent_enclosure_read_every_item() {
    let dmhy = parse(include_str!("fixtures/dmhy.xml"));
    assert_eq!(dmhy.len(), 2);
    assert_eq!(
        dmhy[0].info_hash.as_deref(),
        Some("484352b1b89bb3af94b96df4432ad42759f701ce")
    );
    assert_eq!(dmhy[0].published_at, at("2026-11-30T15:50:31Z"));
    let acgrip = parse(include_str!("fixtures/acgrip.xml"));
    assert_eq!(acgrip.len(), 2);
    assert_eq!(acgrip[0].torrent_url, "https://acg.rip/t/368925.torrent");
    assert_eq!(acgrip[0].published_at, at("2026-11-30T18:10:48Z"));
}

#[test]
fn an_answer_that_is_no_feed_is_refused() {
    assert_eq!(
        parse_feed(b"<caps><server/></caps>", None),
        Err(FeedFetchError::NotRss("caps".to_owned()))
    );
}

#[test]
fn only_explicit_listing_metadata_grants_trust() {
    for (metadata, expected) in [
        ("<site:trusted>Yes</site:trusted>", true),
        (r#"<torznab:attr name="tag" value="trusted"/>"#, true),
        (r#"<torznab:attr name="trusted" value="1"/>"#, true),
        (r#"<torznab:attr name="tag" value="freeleech"/>"#, false),
        ("<trusted>No</trusted><trusted>Yes</trusted>", false),
        ("<trusted>untrusted</trusted>", false),
        ("", false),
    ] {
        let xml = format!(
            r#"<rss xmlns:site="urn:site" xmlns:torznab="urn:torznab"><channel><item>
            <title>[Trusted] Show 01</title><link>https://example.test/a</link>
            <description>trusted</description>{metadata}</item></channel></rss>"#
        );
        assert_eq!(parse(&xml)[0].trusted, expected, "{metadata}");
    }
}

#[test]
#[ignore = "requires a captured feed"]
fn count_explicit_trust_markers() {
    let xml = std::fs::read(std::env::var("RSS_CAPTURE").unwrap()).unwrap();
    let items = parse_feed(&xml, None).unwrap();
    let trusted = items.iter().filter(|item| item.trusted).count();
    println!("{trusted} trusted out of {} listings", items.len());
    assert_eq!(
        trusted,
        std::env::var("EXPECTED_TRUSTED")
            .unwrap()
            .parse::<usize>()
            .unwrap()
    );
}
