# Kisetsu

Kisetsu downloads your seasonal anime for you. It reads your AniList, checks your RSS feeds for new episodes and sends them to qBittorrent.

It's a small program written in Rust that runs in the background on Windows or Linux. You control it from your browser at `http://localhost:8085`.

<div align="center">

| Dashboard | Editing |
|:---:|:---:|
| ![Dashboard](docs/images/main.png) | ![Edit](docs/images/edit.png) |
| Settings | Calendar |
| ![Settings](docs/images/settings.png) | ![Calendar](docs/images/calendar.png) |
</div>

## What it does

- Follows the Watching and Planning lists of your AniList account.
- Downloads each new episode from the release groups you like, in the order you like them.
- Swaps a release for its v2 when one comes out.
- Renames the files, if you want.
- Shows a calendar of what airs when.
- Notifies you when an episode is downloaded, or when something goes wrong: on the desktop, and on your phone through ntfy, Telegram or Discord.
- Backs up your settings, shows, feeds and history every day, or to one file so you can move to another PC.

## Installation

### Download it

Get the file for your system from the [latest release](https://github.com/AzuredBlue/kisetsu/releases/latest):

- Windows: `kisetsu-<version>-x86_64-pc-windows-msvc.exe`
- Linux: `kisetsu-<version>-x86_64-unknown-linux-gnu`

That one file is the whole app. Put it in its own folder and run it. On Linux, run `chmod +x` on it first.

### Or build it yourself

You need [Rust](https://rustup.rs) 1.90 or newer.

```bash
git clone https://github.com/AzuredBlue/kisetsu.git
cd kisetsu/rust
cargo build --release
./target/release/kisetsu
```

## Getting started

1. In qBittorrent, turn on the Web UI (Options, Web UI).
2. Run Kisetsu and open `http://localhost:8085`.
3. Follow the setup. It asks for your qBittorrent login, your RSS feeds, the release groups you prefer and your AniList username.

After that, new episodes download as they come out. To have Kisetsu always running, turn on **Start with Windows** in **Settings**, or use a systemd service on Linux.

Only your own PC can open the page. To open it from other devices at home, run `kisetsu --host 0.0.0.0`. There is no login, so anyone on your network can use it.

## Feeds and profiles

A **feed** is where Kisetsu looks for episodes. A **profile** decides which ones it takes.

You usually need just one feed, as long as it carries all the groups you like. Kisetsu reads RSS feeds and Torznab feeds, such as the ones from Jackett or Prowlarr.

A profile is a list of rules, best first. For example:

1. SubsPlease
2. Erai-raws, without HEVC
3. Any group

If SubsPlease releases the episode, Kisetsu takes it right away. If only Erai-raws has it, Kisetsu gives SubsPlease five minutes to show up, then takes the Erai-raws one. You can change how long it waits in the profile.

After its first download, a show sticks to that rule and feed, so the rest of the season comes from the same place. To let it choose again, open the show and press **Unlock** under **Profile**.

Each rule can check:

- **Release group**: the group's name, without brackets. Separate several with commas.
- **Feed**: one feed, or any of them.
- **Title has all of / any of / none of**: words to look for in the title, such as `WEB`, `HEVC` or `REPACK`.
- **Trusted only**: skips every release the feed doesn't mark as trusted, even if a later rule would take it. Some feeds never mark any.

Leave a field empty and it isn't checked. Press **Preview** to see which releases a profile would take. It doesn't download anything.

You can have several profiles. New shows get the default one, and you can pick another when you add a show or on its page.

## How downloading works

- **Checking feeds**: when an episode airs, Kisetsu looks for it every 5 minutes for a day, or until it finds it. The rest of the time it checks once an hour or less. You can change this under **Settings → Advanced**.
- **v2 releases**: the old version is only deleted once the new one has finished downloading.
- **Missed episodes**: if an episode never appears, it's marked as missed. Press **Search older** on the show to look for it. If it turns up later, it's still downloaded.
- **After being offline**: if the feed has older pages, Kisetsu reads them to catch up on what it missed. Not every feed has them.
- **qBittorrent's RSS**: Kisetsu doesn't use it, so you don't need to set it up. If you already have feeds there, **Import from qBittorrent** copies them.

## Renaming files

Turn on **Rename files** in **Settings**. The default format is `{name} {season} - {episode}`, which gives you `Blue Box S02 - 03.mkv`. There are ready-made formats for Plex and Jellyfin, and each show can have its own.

If you change your mind, turn it off and the files get their original names back.

<details>
<summary>Everything you can use in a filename</summary>

The format needs `{episode}` or `{source}`. The rest is optional.

| Token | What it becomes |
| --- | --- |
| `{name}` | The show's name |
| `{season}` | The season, such as S02 |
| `{episode}` | The episode number, such as 03 |
| `{episode:1}`, `{episode:02}`, `{episode:03}` | The episode number with at least 1, 2 or 3 digits |
| `{source}` | The episode number the release itself uses |
| `{title}` | The episode's title, if AniList has it |
| `{group}` | The release group |
| `{resolution}` | Such as 1080p |
| `{version}` | v2 or later, empty for the first version |
| `{codec}`, `{audio}` | Such as HEVC and AAC |
| `{language}` | Such as JPN+ENG, Dual or Multi |
| `{media_source}` | Such as WEB-DL or BluRay |
| `{year}` | The year the show airs |
| `{anilist}` | The show's AniList ID |

</details>

## Notifications on your phone

In **Settings**, under **Notifications**, open **Phone**, choose a service in **Send to** and press **Send test**:

- **ntfy**: install the [ntfy](https://ntfy.sh) app and subscribe to a topic with a name nobody can guess, as anyone who knows it can read it. Enter its address, such as `https://ntfy.sh/my-secret-topic`.
- **Telegram**: create a bot with [@BotFather](https://t.me/BotFather) and enter its token. Send your bot any message, then press **Find my chat**.
- **Discord**: in the channel's settings, under **Integrations**, create a webhook and enter its URL.
- **Webhook**: any address that takes a JSON `POST`, such as Home Assistant or n8n. It gets `title`, `message` and `image` (the show's cover, or `null`).

These addresses and tokens are not in backups.

## Updating

Kisetsu looks for a new version once a day. When there is one, an **Update** button appears at the top of **Settings**. If it can't update itself, for example because it can't write to its own folder, close it and replace the file with the new one.

If you built it from a git clone, press **Update from git** in **Settings**. It pulls the latest commits of your branch, builds them and restarts. Or do it yourself:

```bash
git pull
cd rust && cargo build --release
```

Your data is kept. If an update changes the database, Kisetsu first saves a copy next to it. Older versions can't open a database that a newer one has changed.

The database is in `%APPDATA%\kisetsu` on Windows and `~/.config/kisetsu` on Linux. Automatic backups go to the `backups` folder next to it, unless you choose another one in **Settings**. The qBittorrent password is never in a backup.

## Command line

| Command | What it does |
|:---|:---|
| `kisetsu --port 9000` | Uses another port. The default is 8085. |
| `kisetsu --host 0.0.0.0` | Lets other devices on your network open it. |
| `kisetsu --no-tray` | Runs without the tray icon. |
| `kisetsu --sandbox` | Starts a separate copy on port 8086 to try things out. It only pretends to download, and forgets everything when you close it. |

If you're working on the web UI, set `KISETSU_STATIC_DIR` to `kisetsu/web/static` in your checkout. Changes then show up without a rebuild.
