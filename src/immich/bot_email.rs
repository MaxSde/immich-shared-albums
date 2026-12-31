/** immich/bot_email.rs — readable bot addresses and email suppression. See docs/local-immich-api.md. */
use crate::config::{is_utility_email, FRIENDLY_UTILITY_DOMAIN_SUFFIX};
use crate::immich::client::{Auth, Client};
use crate::state::State;
use crate::store::Contributor;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::{Duration, Instant};

const MAX_NAME_LEN: usize = 48;
const MAX_ALIAS_ATTEMPTS: u32 = 1000;
const ALIAS_RECHECK: Duration = Duration::from_secs(60);

pub(crate) static EMAIL_UPDATES: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
type AliasChecks = HashMap<String, (String, Instant)>;
static LAST_CHECK: std::sync::LazyLock<std::sync::Mutex<AliasChecks>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));

fn ascii_label(input: &str, fallback: &str) -> String {
    let mut label = String::new();
    for letter in input.chars().flat_map(char::to_lowercase) {
        let translated = match letter {
            'ä' => "ae",
            'ö' => "oe",
            'ü' => "ue",
            'ß' => "ss",
            _ => "",
        };
        if !translated.is_empty() {
            label.push_str(translated);
        } else if letter.is_ascii_alphanumeric() {
            label.push(letter);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
        if label.len() >= MAX_NAME_LEN {
            label.truncate(MAX_NAME_LEN);
            break;
        }
    }
    let label = label.trim_end_matches('-');
    if label.is_empty() {
        fallback.to_owned()
    } else {
        label.to_owned()
    }
}

fn friendly_parts(name: &str, server: &str) -> (String, String) {
    (
        ascii_label(name, "user"),
        format!(
            "{}{FRIENDLY_UTILITY_DOMAIN_SUFFIX}",
            ascii_label(server, "server")
        ),
    )
}

fn available_address(
    local: &str,
    domain: &str,
    user_id: &str,
    current: &str,
    users: &[Value],
) -> Option<String> {
    let occupied = |candidate: &str| {
        users.iter().any(|user| {
            user.get("id").and_then(Value::as_str) != Some(user_id)
                && user
                    .get("email")
                    .and_then(Value::as_str)
                    .is_some_and(|email| email.eq_ignore_ascii_case(candidate))
        })
    };
    let candidate = |number| {
        if number == 1 {
            format!("{local}@{domain}")
        } else {
            format!("{local}-{number}@{domain}")
        }
    };
    // Keep a previously allocated suffix even if a shorter address has become free.
    if let Some((current_local, current_domain)) = current.rsplit_once('@') {
        let same_numbered_name = current_local
            .strip_prefix(local)
            .and_then(|suffix| suffix.strip_prefix('-'))
            .and_then(|suffix| suffix.parse::<u32>().ok())
            .is_some_and(|number| {
                (2..=MAX_ALIAS_ATTEMPTS).contains(&number) && current == candidate(number)
            });
        if current_domain == domain
            && (current_local == local || same_numbered_name)
            && !occupied(current)
        {
            return Some(current.to_owned());
        }
    }
    (1..=MAX_ALIAS_ATTEMPTS)
        .map(candidate)
        .find(|email| !occupied(email))
}

fn is_active_utility(user: &Value, id: &str) -> bool {
    user.get("id").and_then(Value::as_str) == Some(id)
        && user.get("isAdmin").and_then(Value::as_bool) == Some(false)
        && user.get("deletedAt").is_none_or(Value::is_null)
        && is_utility_email(user.get("email").and_then(Value::as_str))
}

async fn get_utility_user(client: &Client, id: &str) -> Result<Value, String> {
    let user = client
        .get(&format!("/admin/users/{id}"), &Auth::Admin)
        .await
        .map_err(|error| error.message())?
        .ok_or_else(|| "Immich returned no user".to_string())?;
    if !is_active_utility(&user, id) {
        return Err("not an active, non-admin bot account".to_string());
    }
    Ok(user)
}

pub async fn disable_notifications(client: &Client, id: &str) -> Result<(), String> {
    get_utility_user(client, id).await?;
    let path = format!("/admin/users/{id}/preferences");
    let preferences = client
        .get(&path, &Auth::Admin)
        .await
        .map_err(|error| error.message())?;
    if preferences
        .as_ref()
        .and_then(|value| value.pointer("/emailNotifications/enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        return Ok(());
    }
    let updated = client
        .json(
            reqwest::Method::PUT,
            &path,
            &Auth::Admin,
            Some(&json!({ "emailNotifications": { "enabled": false } })),
        )
        .await
        .map_err(|error| error.message())?;
    if updated
        .as_ref()
        .and_then(|value| value.pointer("/emailNotifications/enabled"))
        .and_then(Value::as_bool)
        == Some(false)
    {
        Ok(())
    } else {
        Err("Immich did not confirm email notifications are disabled".to_string())
    }
}

pub async fn disable_existing_bot_notifications(state: &State, client: &Client) {
    let contributors: Vec<Contributor> = state
        .collections()
        .contributors
        .values()
        .filter(|contributor| !contributor.user_id.is_empty() && !contributor.api_key.is_empty())
        .cloned()
        .collect();
    for contributor in contributors {
        if let Err(error) = disable_notifications(client, &contributor.user_id).await {
            crate::log!("could not disable existing bot email notifications: {error}");
        }
    }
}

pub async fn sync_friendly_address(
    state: &State,
    client: &Client,
    contributor: &Contributor,
    name: &str,
    server: &str,
) {
    if contributor.user_id.is_empty() || contributor.api_key.is_empty() {
        return;
    }
    let (local, domain) = friendly_parts(name, server);
    let target = format!("{local}@{domain}");
    let id = &contributor.user_id;
    let _email_update = EMAIL_UPDATES.lock().await;
    {
        let mut last_check = LAST_CHECK.lock().unwrap();
        if last_check
            .get(id)
            .is_some_and(|(previous, at)| previous == &target && at.elapsed() < ALIAS_RECHECK)
        {
            return;
        }
        last_check.insert(id.clone(), (target, Instant::now()));
    }
    if let Err(error) = update_friendly_address(state, client, contributor, &local, &domain).await {
        crate::log!("could not set readable bot email: {error}");
    }
}

async fn update_friendly_address(
    state: &State,
    client: &Client,
    contributor: &Contributor,
    local: &str,
    domain: &str,
) -> Result<(), String> {
    let id = &contributor.user_id;
    let mapped = state
        .collections()
        .contributors
        .values()
        .any(|known| known.user_id == *id && known.api_key == contributor.api_key);
    if !mapped {
        return Err("bot account is no longer mapped".to_string());
    }
    disable_notifications(client, id).await?;
    let users = client
        .get("/admin/users?withDeleted=true", &Auth::Admin)
        .await
        .map_err(|error| error.message())?;
    let Some(Value::Array(users)) = users else {
        return Err("Immich did not return the account list".to_string());
    };
    let current = users
        .iter()
        .find(|user| is_active_utility(user, id))
        .and_then(|user| user.get("email").and_then(Value::as_str))
        .ok_or_else(|| "mapped bot is missing or not a utility account".to_string())?;
    let email = available_address(local, domain, id, current, &users)
        .ok_or_else(|| "no unused bot email address found".to_string())?;
    if email != current {
        // Persist the immutable id/key BEFORE changing the canonical recovery email.
        state.save().map_err(|error| error.to_string())?;
        client
            .json(
                reqwest::Method::PUT,
                &format!("/admin/users/{id}"),
                &Auth::Admin,
                Some(&json!({ "email": email })),
            )
            .await
            .map_err(|error| error.message())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_become_bounded_ascii_email_labels() {
        assert_eq!(
            friendly_parts("Mäx Muster", "Test Server"),
            ("maex-muster".into(), "test-server.isa-bot".into())
        );
        assert_eq!(ascii_label("🚀", "user"), "user");
        assert_eq!(ascii_label(&"x".repeat(100), "user").len(), MAX_NAME_LEN);
    }

    #[test]
    fn address_conflicts_never_adopt_another_account_even_if_deleted() {
        let users = [
            json!({"id":"other", "email":"max@test.isa-bot", "deletedAt":"deleted"}),
            json!({"id":"human", "email":"MAX-2@test.isa-bot"}),
        ];
        assert_eq!(
            available_address("max", "test.isa-bot", "mine", "old", &users).as_deref(),
            Some("max-3@test.isa-bot")
        );
    }

    #[test]
    fn an_existing_numbered_address_is_preserved() {
        assert_eq!(
            available_address("max", "test.isa-bot", "mine", "max-2@test.isa-bot", &[])
                .as_deref(),
            Some("max-2@test.isa-bot")
        );
    }

    #[test]
    fn a_human_or_admin_is_never_a_rename_target() {
        assert!(!is_active_utility(
            &json!({"id":"mine", "email":"x@example.com", "isAdmin":false}),
            "mine"
        ));
        assert!(!is_active_utility(
            &json!({"id":"mine", "email":"x@test.isa-bot", "isAdmin":true}),
            "mine"
        ));
        assert!(!is_active_utility(
            &json!({"id":"other", "email":"x@test.isa-bot", "isAdmin":false}),
            "mine"
        ));
        assert!(is_active_utility(
            &json!({"id":"mine", "email":"x@test.isa-bot", "isAdmin":false}),
            "mine"
        ));
    }
}
