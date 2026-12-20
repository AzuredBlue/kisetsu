//! Optional episode titles. Never infer an episode by the order of streaming links.
use super::*;
use std::collections::BTreeMap;

fn key(id: i64) -> String {
    format!("stream-titles:{id}")
}

pub fn due(ctx: &Context<'_>) -> Result<Vec<i64>> {
    let default = template(ctx)?;
    let mut ids = Vec::new();
    for show in Show::select(ctx.conn, "ORDER BY id", [])? {
        let rules = rules(ctx, &show)?;
        let pattern = if rules.template.is_empty() {
            &default
        } else {
            &rules.template
        };
        if !pattern.contains("{title}") {
            continue;
        }
        let at = get_state(ctx.conn, &format!("{}:at", key(show.anilist_id)), "0")?
            .parse::<i64>()
            .unwrap_or_default();
        if ctx.now.as_second().saturating_sub(at) >= 21600 {
            ids.push(show.anilist_id)
        }
    }
    Ok(ids)
}

fn parse(line: &str) -> Option<(i64, String)> {
    let line = line.trim();
    let prefix = line.split_whitespace().next()?;
    if !prefix.eq_ignore_ascii_case("episode") && !prefix.eq_ignore_ascii_case("ep") {
        return None;
    }
    let rest = line[prefix.len()..].trim_start();
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    let number = rest[..n].parse().ok()?;
    let title = rest[n..]
        .trim_start()
        .strip_prefix(['-', ':', '–', '—'])?
        .trim();
    (number > 0 && !title.is_empty() && !title.chars().any(char::is_control))
        .then(|| (number, title.to_owned()))
}

pub fn store(ctx: &Context<'_>, id: i64, lines: &[String]) -> Result<()> {
    let mut titles = BTreeMap::new();
    let mut conflicts = HashSet::new();
    for (number, title) in lines.iter().filter_map(|s| parse(s)) {
        if titles.get(&number).is_some_and(|s| s != &title) {
            conflicts.insert(number);
        }
        titles.insert(number, title);
    }
    titles.retain(|number, _| !conflicts.contains(number));
    set_state(ctx.conn, &key(id), &serde_json::json!(titles).to_string())?;
    set_state(
        ctx.conn,
        &format!("{}:at", key(id)),
        &ctx.now.as_second().to_string(),
    )
}

pub(super) fn lookup(ctx: &Context<'_>, id: i64, number: i64) -> Result<String> {
    let titles = get_state(ctx.conn, &key(id), "{}")?;
    Ok(serde_json::from_str::<BTreeMap<i64, String>>(&titles)
        .unwrap_or_default()
        .remove(&number)
        .unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_explicit_numbered_titles() {
        assert_eq!(parse("Episode 12 - Hello"), Some((12, "Hello".into())));
        assert_eq!(parse("Episode 12.5 - Recap"), None);
        assert_eq!(parse("Special 1 - Extras"), None);
    }
}
