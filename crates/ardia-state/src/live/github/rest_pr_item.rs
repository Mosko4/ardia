use serde_json::{Value, json};

use super::{LiveItem, pr_item, text};

pub fn rest_pr_item(raw: &Value) -> Option<LiveItem> {
    let id = text(raw, "node_id").filter(|id| !id.is_empty())?;
    if text(raw, "state") != Some("open") || !raw.get("pull_request")?.is_object() {
        return None;
    }
    let repo = url::Url::parse(text(raw, "repository_url")?).ok()?;
    let mut segments = repo.path_segments()?;
    let (Some("repos"), Some(owner), Some(name), None) = (
        segments.next(),
        segments.next(),
        segments.next(),
        segments.next(),
    ) else {
        return None;
    };
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    pr_item(
        &json!({
            "id": id,
            "number": raw.get("number")?.as_u64().filter(|n| *n > 0)?,
            "title": text(raw, "title")?,
            "url": text(raw, "html_url").filter(|url| !url.is_empty())?,
            "updatedAt": raw.get("updated_at"),
            "isDraft": raw.get("draft"),
            "repository": {"nameWithOwner": format!("{owner}/{name}")},
            "author": {
                "login": raw.pointer("/user/login"),
                "avatarUrl": raw.pointer("/user/avatar_url"),
            },
            "comments": {"totalCount": raw.get("comments")},
        }),
        None,
    )
}
