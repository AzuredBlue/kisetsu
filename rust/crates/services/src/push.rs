//! Which service notifications are also sent to. It is kept out of backups, as what it holds lets
//! anyone send messages, or read them.

use kisetsu_clients::push::{Service, Target};
use kisetsu_db::rusqlite::Connection;

use crate::context::{get_state, set_state};
use crate::error::{Error, Result};

/// The state row that holds the target, as JSON; blank when there is none.
pub const TARGET_KEY: &str = "push_target";
/// The service name that stands for none.
const OFF: &str = "off";

pub fn target(conn: &Connection) -> Result<Option<Target>> {
    Ok(serde_json::from_str(&get_state(conn, TARGET_KEY, "")?).ok())
}

pub fn set_target(conn: &Connection, target: Option<&Target>) -> Result<()> {
    let text = target.map_or_else(String::new, |target| serde_json::json!(target).to_string());
    set_state(conn, TARGET_KEY, &text)
}

/// What the user entered; a field left out stays as it is saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Change {
    pub service: Option<String>,
    pub address: Option<String>,
    pub token: Option<String>,
    pub chat: Option<String>,
}

impl Change {
    pub fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    /// The target with this change made. A blank field keeps what is saved for the same service,
    /// but a saved ntfy token never goes to an address it was not saved for.
    pub fn apply(&self, saved: Option<Target>) -> Result<Option<Target>> {
        let service = match self.service.as_deref() {
            Some(OFF) => return Ok(None),
            Some(name) => Service::from_name(name)
                .ok_or_else(|| Error::Invalid("Unknown notification service.".to_owned()))?,
            None => match &saved {
                Some(saved) => saved.service,
                None => return Ok(None),
            },
        };
        let given = |value: &Option<String>| {
            value
                .as_deref()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        let mut target = saved
            .filter(|saved| saved.service == service)
            .unwrap_or(Target {
                service,
                address: String::new(),
                token: String::new(),
                chat: String::new(),
            });
        if let Some(address) = given(&self.address) {
            if address != target.address {
                target.token.clear();
            }
            target.address = address;
        }
        if let Some(token) = given(&self.token) {
            target.token = token;
        }
        if let Some(chat) = given(&self.chat) {
            target.chat = chat;
        }
        match target.problem() {
            Some(problem) => Err(Error::Invalid(problem.to_owned())),
            None => Ok(Some(target)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn change(service: Option<&str>, address: &str, token: &str) -> Change {
        Change {
            service: service.map(str::to_owned),
            address: Some(address.to_owned()),
            token: Some(token.to_owned()),
            chat: None,
        }
    }

    #[test]
    fn blank_fields_keep_what_is_saved_but_a_token_stays_with_its_address() {
        let conn = kisetsu_db::store::open_in_memory().unwrap();
        assert!(target(&conn).unwrap().is_none());
        let saved = change(Some("ntfy"), " https://a/topic ", "tk")
            .apply(None)
            .unwrap();
        set_target(&conn, saved.as_ref()).unwrap();
        let read = || target(&conn).unwrap();
        assert!(read() == saved);
        assert!(change(None, "", "").apply(read()).unwrap() == saved);
        let moved = change(None, "https://b/topic", "").apply(read()).unwrap();
        assert_eq!(moved.unwrap().token, "");
        // Another service starts from nothing.
        assert!(change(Some("webhook"), "", "").apply(read()).is_err());
        assert!(change(Some("off"), "", "").apply(read()).unwrap().is_none());
        assert!(change(Some("pager"), "", "").apply(read()).is_err());
        set_target(&conn, None).unwrap();
        assert!(read().is_none());
    }
}
