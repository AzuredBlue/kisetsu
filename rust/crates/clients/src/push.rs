//! Notifications sent to a service the user reads on another device: ntfy, Telegram, Discord or
//! any address that takes a JSON POST.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::fetch::retry_after;
use crate::locked;
use crate::net::{Failure, classify};
use crate::traffic::{self, Outcome};
use crate::url;

/// What the messages are counted as in the request counts.
const PUSH: &str = "Notification";
const TELEGRAM: &str = "https://api.telegram.org";
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_ANSWER_BYTES: u64 = 1024 * 1024;
/// The waits before a message that did not get through is sent again.
const RETRY_WAITS: [Duration; 2] = [Duration::from_secs(5), Duration::from_secs(30)];
/// The longest wait a service may ask for.
const MAX_WAIT: f64 = 120.0;
/// Discord refuses a longer title.
const DISCORD_TITLE: usize = 256;
/// Discord refuses a field over 1024 characters, the marks around the name included.
const DISCORD_RELEASE: usize = 900;
/// How much of a service's own explanation is shown.
const REASON_LENGTH: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Service {
    Ntfy,
    Telegram,
    Discord,
    Webhook,
}

impl Service {
    pub fn from_name(name: &str) -> Option<Self> {
        match name {
            "ntfy" => Some(Self::Ntfy),
            "telegram" => Some(Self::Telegram),
            "discord" => Some(Self::Discord),
            "webhook" => Some(Self::Webhook),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Ntfy => "ntfy",
            Self::Telegram => "telegram",
            Self::Discord => "discord",
            Self::Webhook => "webhook",
        }
    }
}

/// Where messages go. Not `Debug`: the address and the token are secrets.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub service: Service,
    /// The ntfy topic, the Discord webhook or the webhook; blank for Telegram.
    #[serde(default)]
    pub address: String,
    /// The Telegram bot's token, or the access token of an ntfy server that asks for one.
    #[serde(default)]
    pub token: String,
    /// The Telegram chat.
    #[serde(default)]
    pub chat: String,
}

/// Splits a topic's address into its server and its name.
fn ntfy_topic(address: &str) -> Option<(&str, &str)> {
    let (server, topic) = address.trim_end_matches('/').rsplit_once('/')?;
    (url::hostname(server).is_some() && !topic.is_empty()).then_some((server, topic))
}

impl Target {
    /// What is wrong with it, for the user, before anything is sent.
    pub fn problem(&self) -> Option<&'static str> {
        let parts = url::split(&self.address);
        let web =
            matches!(parts.scheme, "http" | "https") && url::hostname(&self.address).is_some();
        match self.service {
            Service::Ntfy if !web || ntfy_topic(&self.address).is_none() => {
                Some("Enter the address of an ntfy topic, such as https://ntfy.sh/my-secret-topic.")
            }
            Service::Telegram if !is_bot_token(&self.token) => {
                Some("Enter the token @BotFather gave your bot, such as 123456:ABC-DEF.")
            }
            Service::Telegram if self.chat.is_empty() => {
                Some("Enter a chat ID, or press Find my chat.")
            }
            Service::Discord if !web || !parts.path.contains("/api/webhooks/") => Some(
                "Enter a Discord webhook address, which starts with https://discord.com/api/webhooks/.",
            ),
            Service::Webhook if !web => {
                Some("Enter an address that starts with http:// or https://.")
            }
            _ => None,
        }
    }
}

/// The token is part of the address asked, so nothing else may get into it.
fn is_bot_token(token: &str) -> bool {
    token.split_once(':').is_some_and(|(id, secret)| {
        !id.is_empty()
            && id.bytes().all(|byte| byte.is_ascii_digit())
            && !secret.is_empty()
            && secret
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    })
}

/// What a message tells, which gives it its emoji and its colour.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Done,
    Warning,
    Failed,
}

impl Kind {
    fn emoji(self) -> &'static str {
        match self {
            Self::Done => "✅",
            Self::Warning => "⚠️",
            Self::Failed => "❌",
        }
    }

    /// The colour along the side of a Discord message.
    fn color(self) -> u32 {
        match self {
            Self::Done => 0x43_A0_47,
            Self::Warning => 0xFF_B3_00,
            Self::Failed => 0xE5_39_35,
        }
    }
}

/// A message ready to send.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    pub kind: Kind,
    /// The show, or what else it is about.
    pub title: String,
    /// The episodes of the show.
    pub episode: Option<String>,
    /// What happened, in a few words.
    pub status: String,
    /// More about it, or what to do.
    pub note: Option<String>,
    /// The name of the release.
    pub release: Option<String>,
    /// The address of the show's cover.
    pub image: Option<String>,
    /// The address of the show's banner.
    pub banner: Option<String>,
}

impl Message {
    /// The title and the episode on one line.
    pub fn heading(&self) -> String {
        match &self.episode {
            Some(episode) => format!("{} - {episode}", self.title),
            None => self.title.clone(),
        }
    }

    /// What happened and the note on one line.
    pub fn text(&self) -> String {
        match &self.note {
            Some(note) => format!("{}. {note}", self.status),
            None => self.status.clone(),
        }
    }

    /// The message in Telegram's HTML: blocks with an empty line between them.
    fn telegram(&self) -> String {
        let mut about = format!("<b>{}</b>", escape_html(&self.title));
        if let Some(episode) = &self.episode {
            about += &format!("\n{}", escape_html(episode));
        }
        let mut blocks = vec![
            format!("{} <b>{}</b>", self.kind.emoji(), escape_html(&self.status)),
            about,
        ];
        if let Some(release) = &self.release {
            blocks.push(format!(
                "<b>Release</b>\n<code>{}</code>",
                escape_html(release)
            ));
        }
        if let Some(note) = &self.note {
            blocks.push(format!("<i>{}</i>", escape_html(note)));
        }
        blocks.join("\n\n")
    }

    /// The message as a Discord embed.
    fn discord(&self) -> Value {
        let title: String = self.title.chars().take(DISCORD_TITLE).collect();
        let episode = self.episode.as_ref().map(|name| format!("**{name}**"));
        let blocks: Vec<String> = episode.into_iter().chain(self.note.clone()).collect();
        let mut embed = json!({
            "author": {"name": format!("{} {}", self.kind.emoji(), self.status)},
            "title": title,
            "description": blocks.join("\n\n"),
            "color": self.kind.color(),
            "footer": {"text": "Kisetsu"},
            "timestamp": Timestamp::now().to_string(),
        });
        if let Some(release) = &self.release {
            // A backtick would end the code block.
            let name: String = release
                .replace('`', "'")
                .chars()
                .take(DISCORD_RELEASE)
                .collect();
            embed["fields"] = json!([{"name": "Release", "value": format!("```\n{name}\n```")}]);
        }
        if let Some(image) = &self.image {
            embed["thumbnail"] = json!({"url": image});
        }
        if let Some(banner) = &self.banner {
            embed["image"] = json!({"url": banner});
        }
        embed
    }
}

/// Text that goes into a message Telegram reads as HTML.
fn escape_html(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// Why a message did not get through. It never holds the address or the token.
#[derive(Debug, Clone, PartialEq, thiserror::Error)]
#[error("{text}")]
pub struct PushError {
    pub text: String,
    /// Whether sending it again may help.
    transient: bool,
    /// The seconds the service asked to wait.
    wait: Option<f64>,
}

/// A Telegram chat the bot was written to from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    pub id: String,
    pub name: String,
}

/// How the last message went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Last {
    pub at: Timestamp,
    pub error: Option<String>,
}

/// Sends messages, and remembers how the last one went.
pub struct Pusher {
    agent: ureq::Agent,
    telegram: String,
    waits: [Duration; 2],
    last: Mutex<Option<Last>>,
    changed: Box<dyn Fn() + Send + Sync>,
}

impl Pusher {
    /// `changed` is called after every message, from the thread that sent it.
    pub fn new(changed: Box<dyn Fn() + Send + Sync>) -> Self {
        let agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            // A redirected POST would arrive as an empty GET.
            .max_redirects(0)
            .max_redirects_will_error(false)
            .max_idle_connections(0)
            .timeout_connect(Some(TIMEOUT))
            .timeout_per_read(Some(TIMEOUT))
            .build()
            .new_agent();
        Self {
            agent,
            telegram: TELEGRAM.to_owned(),
            waits: RETRY_WAITS,
            last: Mutex::new(None),
            changed,
        }
    }

    pub fn last(&self) -> Option<Last> {
        locked(&self.last).clone()
    }

    /// Sends from a background thread and returns at once.
    pub fn push(self: &Arc<Self>, target: Target, message: Message) {
        let pusher = Arc::clone(self);
        let spawned = std::thread::Builder::new()
            .name("push".into())
            .spawn(move || pusher.deliver(&target, &message));
        if let Err(error) = spawned {
            tracing::warn!("Notification not sent: {error}");
        }
    }

    /// Sends, trying again when that may help.
    fn deliver(&self, target: &Target, message: &Message) {
        let mut waits = self.waits.iter();
        let result = loop {
            let error = match self.post(target, message) {
                Ok(()) => break Ok(()),
                Err(error) => error,
            };
            let Some(wait) = waits.next().filter(|_| error.transient) else {
                break Err(error);
            };
            let asked = Duration::try_from_secs_f64(error.wait.unwrap_or(0.0).min(MAX_WAIT));
            std::thread::sleep(asked.unwrap_or_default().max(*wait));
        };
        if let Err(error) = &result {
            tracing::warn!("Notification not sent: {error}");
        }
        self.remember(&result);
    }

    /// Sends once and says how it went, for a target the user is trying out: a failure is only
    /// returned.
    pub fn send(&self, target: &Target, message: &Message) -> Result<(), PushError> {
        self.post(target, message)?;
        self.remember(&Ok(()));
        Ok(())
    }

    /// Forgets how the last message went, as another target is set.
    pub fn forget(&self) {
        *locked(&self.last) = None;
    }

    fn remember(&self, result: &Result<(), PushError>) {
        *locked(&self.last) = Some(Last {
            at: Timestamp::now(),
            error: result.as_ref().err().map(|error| error.text.clone()),
        });
        (self.changed)();
    }

    fn post(&self, target: &Target, message: &Message) -> Result<(), PushError> {
        let (address, body) = self.request(target, message);
        let bearer = Some(&target.token)
            .filter(|token| target.service == Service::Ntfy && !token.is_empty());
        self.ask(target.service, &address, bearer.map(String::as_str), &body)
            .map(drop)
    }

    /// The address a message is posted to and its body.
    fn request(&self, target: &Target, message: &Message) -> (String, Value) {
        let image = &message.image;
        match target.service {
            Service::Ntfy => {
                // As JSON it goes to the server's root, and the topic is part of the message.
                let (server, topic) = ntfy_topic(&target.address).unwrap_or_default();
                let text = message.text();
                let mut out = json!({
                    "topic": topic,
                    "title": format!("{} {}", message.kind.emoji(), message.title),
                    "message": match &message.episode {
                        Some(episode) => format!("{episode} · {text}"),
                        None => text,
                    },
                });
                if let Some(image) = image {
                    out["icon"] = json!(image);
                }
                (format!("{server}/"), out)
            }
            Service::Telegram => {
                let mut out = json!({
                    "chat_id": target.chat,
                    "text": message.telegram(),
                    "parse_mode": "HTML",
                });
                if let Some(image) = image {
                    // Sent as a photo, a cover Telegram cannot fetch would cost the message.
                    out["link_preview_options"] =
                        json!({"url": image, "prefer_large_media": true, "show_above_text": true});
                } else {
                    // A name with a dot in it would be shown as a link to a site.
                    out["link_preview_options"] = json!({"is_disabled": true});
                }
                (
                    format!("{}/bot{}/sendMessage", self.telegram, target.token),
                    out,
                )
            }
            Service::Discord => (
                target.address.clone(),
                json!({"embeds": [message.discord()]}),
            ),
            Service::Webhook => (
                target.address.clone(),
                json!({"title": message.heading(), "message": message.text(), "image": image}),
            ),
        }
    }

    /// Posts JSON and returns the answer's body.
    fn ask(
        &self,
        service: Service,
        address: &str,
        bearer: Option<&str>,
        body: &Value,
    ) -> Result<Vec<u8>, PushError> {
        let host = traffic::host_of(address);
        // The transport's own words can hold the address, so they are not repeated.
        let unanswered = |error: &ureq::Error| {
            traffic::record(PUSH, &host, Outcome::Error);
            let what = match classify(error) {
                Failure::Timeout => "did not answer in time",
                Failure::HostNotFound => "could not be found",
                Failure::Tls(_) => "has no valid certificate",
                Failure::Refused | Failure::Other(_) => "could not be reached",
            };
            PushError {
                text: format!("{host} {what}."),
                transient: true,
                wait: None,
            }
        };
        let mut request = self
            .agent
            .post(address)
            .header("Content-Type", "application/json");
        if let Some(token) = bearer {
            request = request.header("Authorization", format!("Bearer {token}"));
        }
        let response = request
            .send(body.to_string().as_bytes())
            .map_err(|error| unanswered(&error))?;
        let status = response.status().as_u16();
        let asked = response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok())
            .map(|value| retry_after(Some(value), 0.0, Timestamp::now()));
        let answer = response
            .into_body()
            .with_config()
            .limit(MAX_ANSWER_BYTES)
            .read_to_vec();
        if (200..300).contains(&status) {
            traffic::record(PUSH, &host, Outcome::Ok);
            return Ok(answer.unwrap_or_default());
        }
        traffic::record(PUSH, &host, Outcome::of_status(status));
        let answer: Value = serde_json::from_slice(&answer.unwrap_or_default()).unwrap_or_default();
        let reason = match service {
            Service::Ntfy => &answer["error"],
            Service::Telegram => &answer["description"],
            Service::Discord => &answer["message"],
            Service::Webhook => &Value::Null,
        };
        let reason: String = reason
            .as_str()
            .unwrap_or_default()
            .chars()
            .take(REASON_LENGTH)
            .collect();
        Err(PushError {
            text: if reason.is_empty() {
                format!("{host} answered HTTP {status}.")
            } else {
                format!("{host} answered HTTP {status}: {reason}")
            },
            transient: status == 429 || status >= 500,
            wait: asked.or_else(|| answer["parameters"]["retry_after"].as_f64()),
        })
    }

    /// The chat the bot was last written to from; `None` when nobody has lately.
    pub fn find_chat(&self, token: &str) -> Result<Option<Chat>, PushError> {
        let refused = |text: &str| PushError {
            text: text.to_owned(),
            transient: false,
            wait: None,
        };
        if !is_bot_token(token) {
            return Err(refused("Enter your bot's token first."));
        }
        let answer = self.ask(
            Service::Telegram,
            &format!("{}/bot{token}/getUpdates", self.telegram),
            None,
            &json!({}),
        )?;
        let answer: Value = serde_json::from_slice(&answer)
            .map_err(|_| refused("Telegram's answer could not be read."))?;
        let updates = answer["result"].as_array().cloned().unwrap_or_default();
        Ok(updates.iter().rev().find_map(|update| {
            let chat = ["message", "channel_post", "my_chat_member"]
                .iter()
                .map(|kind| &update[*kind]["chat"])
                .find(|chat| chat.is_object())?;
            let name = ["title", "first_name", "username"]
                .iter()
                .find_map(|key| chat[*key].as_str())
                .unwrap_or("your chat");
            Some(Chat {
                id: chat["id"].as_i64()?.to_string(),
                name: name.to_owned(),
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};

    use super::*;

    /// Serves the answers in turn, one a connection; gives the head and the body of each request.
    fn serve(answers: Vec<(u16, &'static str)>) -> (String, Receiver<(String, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (seen, requests) = channel();
        std::thread::spawn(move || {
            for (status, answer) in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut head = String::new();
                while reader.read_line(&mut head).unwrap() > 2 {}
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_lowercase()
                            .strip_prefix("content-length:")?
                            .trim()
                            .parse()
                            .ok()
                    })
                    .unwrap();
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                )
                .unwrap();
                seen.send((head, serde_json::from_slice(&body).unwrap()))
                    .unwrap();
            }
        });
        (base, requests)
    }

    fn pusher(telegram: &str) -> Pusher {
        Pusher {
            telegram: telegram.to_owned(),
            waits: [Duration::ZERO; 2],
            ..Pusher::new(Box::new(|| {}))
        }
    }

    fn target(service: Service, address: &str, token: &str, chat: &str) -> Target {
        Target {
            service,
            address: address.to_owned(),
            token: token.to_owned(),
            chat: chat.to_owned(),
        }
    }

    fn message() -> Message {
        Message {
            kind: Kind::Done,
            title: "Shōw <3".to_owned(),
            episode: Some("Episode 3".to_owned()),
            status: "Download finished".to_owned(),
            note: Some("A <note>".to_owned()),
            release: Some("[Sub] `Show` & 03.mkv".to_owned()),
            image: Some("https://img/x.jpg".to_owned()),
            banner: Some("https://img/b.jpg".to_owned()),
        }
    }

    #[test]
    fn each_service_gets_its_own_format() {
        let (base, requests) = serve(vec![(200, "{}"), (200, "{}"), (204, ""), (200, "ok")]);
        let pusher = pusher(&base);
        let sent = |target: Target| {
            pusher.send(&target, &message()).unwrap();
            let (head, body) = requests.recv().unwrap();
            (head.lines().next().unwrap().to_owned(), head, body)
        };
        let (line, head, body) = sent(target(Service::Ntfy, &format!("{base}/topic"), "tk_1", ""));
        assert_eq!(line, "POST / HTTP/1.1");
        assert!(head.to_lowercase().contains("authorization: bearer tk_1"));
        assert_eq!(
            body,
            json!({"topic": "topic", "title": "✅ Shōw <3", "message": "Episode 3 · Download finished. A <note>", "icon": "https://img/x.jpg"})
        );
        let (line, head, body) = sent(target(Service::Telegram, "", "1:a", "-42"));
        assert_eq!(line, "POST /bot1:a/sendMessage HTTP/1.1");
        assert!(!head.to_lowercase().contains("authorization"));
        assert_eq!(
            body,
            json!({
                "chat_id": "-42",
                "text": "✅ <b>Download finished</b>\n\n<b>Shōw &lt;3</b>\nEpisode 3\n\n<b>Release</b>\n<code>[Sub] `Show` &amp; 03.mkv</code>\n\n<i>A &lt;note&gt;</i>",
                "parse_mode": "HTML",
                "link_preview_options": {"url": "https://img/x.jpg", "prefer_large_media": true, "show_above_text": true},
            })
        );
        let hook = format!("{base}/api/webhooks/1/x");
        let (line, _, mut body) = sent(target(Service::Discord, &hook, "", ""));
        assert!(body["embeds"][0]["timestamp"].take().is_string());
        assert_eq!(line, "POST /api/webhooks/1/x HTTP/1.1");
        assert_eq!(
            body,
            json!({"embeds": [{
                "author": {"name": "✅ Download finished"},
                "title": "Shōw <3",
                "description": "**Episode 3**\n\nA <note>",
                "color": 0x43_A0_47,
                "fields": [{"name": "Release", "value": "```\n[Sub] 'Show' & 03.mkv\n```"}],
                "thumbnail": {"url": "https://img/x.jpg"},
                "image": {"url": "https://img/b.jpg"},
                "footer": {"text": "Kisetsu"},
                "timestamp": null,
            }]})
        );
        let (_, _, body) = sent(target(Service::Webhook, &format!("{base}/hook"), "", ""));
        assert_eq!(
            body,
            json!({"title": "Shōw <3 - Episode 3", "message": "Download finished. A <note>", "image": "https://img/x.jpg"})
        );
        assert_eq!(pusher.last().unwrap().error, None);
    }

    #[test]
    fn a_message_is_sent_again_only_when_that_may_help() {
        let (base, requests) = serve(vec![
            (503, ""),
            (429, r#"{"parameters":{"retry_after":0}}"#),
            (200, "{}"),
            (401, r#"{"description":"Unauthorized"}"#),
        ]);
        let pusher = pusher(&base);
        let telegram = target(Service::Telegram, "", "1:secret", "2");
        pusher.deliver(&telegram, &message());
        assert_eq!(requests.iter().take(3).count(), 3);
        assert_eq!(pusher.last().unwrap().error, None);
        pusher.deliver(&telegram, &message());
        let error = pusher.last().unwrap().error.unwrap();
        assert_eq!(error, "127.0.0.1 answered HTTP 401: Unauthorized");
        // Nothing listens any more, and the reason must not name the address with its token.
        pusher.deliver(&telegram, &message());
        let error = pusher.last().unwrap().error.unwrap();
        assert!(!error.contains("secret"), "{error}");
    }

    #[test]
    fn the_chat_is_the_one_written_from_last() {
        let (base, _requests) = serve(vec![
            (
                200,
                r#"{"ok":true,"result":[{"message":{"chat":{"id":1,"first_name":"A"}}},{"message":{"chat":{"id":-100,"title":"Anime"}}},{"poll":{}}]}"#,
            ),
            (200, r#"{"ok":true,"result":[]}"#),
        ]);
        let pusher = pusher(&base);
        let chat = pusher.find_chat("1:a").unwrap().unwrap();
        assert_eq!((chat.id.as_str(), chat.name.as_str()), ("-100", "Anime"));
        assert_eq!(pusher.find_chat("1:a").unwrap(), None);
        assert!(pusher.find_chat("1:a/../x").is_err());
    }

    #[test]
    fn an_address_that_cannot_work_is_refused() {
        let ok = |service, address: &str, token: &str, chat: &str| {
            target(service, address, token, chat).problem().is_none()
        };
        assert!(ok(Service::Ntfy, "https://ntfy.sh/topic", "", ""));
        assert!(ok(Service::Ntfy, "http://nas:8080/topic/", "", ""));
        assert!(!ok(Service::Ntfy, "https://ntfy.sh/", "", ""));
        assert!(!ok(Service::Ntfy, "topic", "", ""));
        assert!(ok(Service::Telegram, "", "12:Ab-_", "5"));
        assert!(!ok(Service::Telegram, "", "12:Ab", ""));
        assert!(!ok(Service::Telegram, "", "12:a/b", "5"));
        assert!(ok(
            Service::Discord,
            "https://discord.com/api/webhooks/1/x",
            "",
            ""
        ));
        assert!(!ok(
            Service::Discord,
            "https://discord.com/channels/1",
            "",
            ""
        ));
        assert!(ok(Service::Webhook, "http://nas/hook", "", ""));
        assert!(!ok(Service::Webhook, "ftp://nas/hook", "", ""));
    }
}
