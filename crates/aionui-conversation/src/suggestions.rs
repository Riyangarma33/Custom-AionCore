//! Memory-only recommendation cache. Tokens survive invalidation/eviction through a
//! process-wide monotonic allocator, preventing ABA publication by delayed requests.
use aionui_api_types::{ConversationSuggestionResponse, SuggestionOutcome, SuggestionProvenance};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

const TTL: Duration = Duration::from_secs(24 * 60 * 60);
const CAPACITY: usize = 10_000;

struct Entry {
    value: ConversationSuggestionResponse,
    created: Instant,
    touched: Instant,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<(String, String), Entry>,
    generation: u64,
}

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::default()));
static EPOCH: LazyLock<String> = LazyLock::new(aionui_common::generate_short_id);

impl Cache {
    fn next_generation(&mut self) -> u64 {
        self.generation = self.generation.checked_add(1).expect("suggestion generation exhausted");
        self.generation
    }

    fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, entry| now.duration_since(entry.created) < TTL);
        while self.entries.len() >= CAPACITY {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.touched)
                .map(|(key, _)| key.clone());
            if let Some(key) = oldest {
                self.entries.remove(&key);
            } else {
                break;
            }
        }
    }
}

pub(crate) fn invalidate(user_id: &str, conversation_id: &str) {
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    cache.entries.remove(&(user_id.to_owned(), conversation_id.to_owned()));
}

/// Hide during processing without destroying retained choices or changing their token.
/// Ordinary sends still invalidate at the send boundary; this is not eligibility.
pub(crate) fn suppressed(user_id: &str, conversation_id: &str) -> ConversationSuggestionResponse {
    let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = cache.entries.get(&(user_id.to_owned(), conversation_id.to_owned())) {
        let mut value = entry.value.clone();
        value.eligible = false;
        value.choices.clear();
        return value;
    }
    drop(cache);
    read(user_id, conversation_id, None)
}

pub(crate) fn read(
    user_id: &str,
    conversation_id: &str,
    source: Option<(&str, &str)>,
) -> ConversationSuggestionResponse {
    let mut cache = CACHE.lock().unwrap_or_else(|error| error.into_inner());
    let now = Instant::now();
    let key = (user_id.to_owned(), conversation_id.to_owned());
    if let Some(entry) = cache.entries.get_mut(&key)
        && now.duration_since(entry.created) < TTL
        && source.is_some_and(|(id, revision)| {
            entry.value.source_message_id.as_deref() == Some(id)
                && entry.value.source_revision.as_deref() == Some(revision)
        })
    {
        entry.touched = now;
        let mut value = entry.value.clone();
        value.cache_miss = false;
        return value;
    }
    cache.entries.remove(&key);
    cache.prune(now);
    let value = ConversationSuggestionResponse {
        conversation_id: conversation_id.to_owned(),
        epoch: EPOCH.clone(),
        source_message_id: source.map(|(id, _)| id.to_owned()),
        source_revision: source.map(|(_, revision)| revision.to_owned()),
        generation: cache.next_generation(),
        outcome: SuggestionOutcome::Unsupported,
        provenance: SuggestionProvenance::Fallback,
        choices: Vec::new(),
        eligible: source.is_some(),
        cache_miss: true,
        refreshing: false,
        retry: false,
    };
    if source.is_some() {
        cache.entries.insert(
            key,
            Entry {
                value: value.clone(),
                created: now,
                touched: now,
            },
        );
    }
    value
}

static FLIGHTS: LazyLock<Mutex<HashMap<(String, String), Instant>>> = LazyLock::new(|| Mutex::new(HashMap::new()));
static LIMITS: LazyLock<Mutex<HashMap<String, (Instant, u32)>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) struct Flight {
    key: (String, String),
    generation: u64,
}
impl Drop for Flight {
    fn drop(&mut self) {
        FLIGHTS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.key);
        let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.entries.get_mut(&self.key)
            && entry.value.generation == self.generation
            && entry.value.refreshing
        {
            entry.value.refreshing = false;
            entry.value.retry = true;
        }
    }
}

pub(crate) fn begin(
    user: &str,
    conversation: &str,
    expected: &ConversationSuggestionResponse,
) -> Result<(Flight, ConversationSuggestionResponse), crate::ConversationError> {
    let key = (user.to_owned(), conversation.to_owned());
    let mut flights = FLIGHTS.lock().unwrap_or_else(|e| e.into_inner());
    if flights.contains_key(&key) {
        return Err(crate::ConversationError::Busy {
            reason: "SUGGESTIONS_IN_FLIGHT".into(),
        });
    }
    let now = Instant::now();
    let mut limits = LIMITS.lock().unwrap_or_else(|e| e.into_inner());
    limits.retain(|_, (start, _)| now.duration_since(*start) < Duration::from_secs(600));
    if limits.len() >= CAPACITY && !limits.contains_key(user) {
        return Err(crate::ConversationError::RateLimited);
    }
    let limit = limits.entry(user.to_owned()).or_insert((now, 0));
    if limit.1 >= 10 {
        return Err(crate::ConversationError::RateLimited);
    }
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let generation = cache.next_generation();
    let entry = cache
        .entries
        .get_mut(&key)
        .filter(|entry| {
            entry.value.generation == expected.generation
                && entry.value.epoch == expected.epoch
                && entry.value.source_message_id == expected.source_message_id
                && entry.value.source_revision == expected.source_revision
        })
        .ok_or_else(|| crate::ConversationError::Busy {
            reason: "SUGGESTIONS_STALE".into(),
        })?;
    limit.1 += 1;
    entry.value.generation = generation;
    entry.value.refreshing = true;
    entry.value.cache_miss = false;
    let value = entry.value.clone();
    flights.insert(key.clone(), now);
    Ok((Flight { key, generation }, value))
}

pub(crate) fn publish(
    user: &str,
    conversation: &str,
    generation: u64,
    result: Result<Vec<String>, &'static str>,
) -> Option<ConversationSuggestionResponse> {
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let settled_generation = cache.next_generation();
    let entry = cache.entries.get_mut(&(user.to_owned(), conversation.to_owned()))?;
    if entry.value.generation != generation {
        return None;
    }
    // Settlement is a new version too: delayed loading reads/events must not
    // overwrite a completed set with the same request generation.
    entry.value.generation = settled_generation;
    entry.value.refreshing = false;
    entry.value.retry = result.is_err();
    match result {
        Ok(choices) => {
            entry.value.outcome = if choices.is_empty() {
                SuggestionOutcome::None
            } else {
                SuggestionOutcome::Ready
            };
            entry.value.provenance = SuggestionProvenance::Model;
            entry.value.choices = choices;
        }
        Err(_) if entry.value.outcome != SuggestionOutcome::Ready && entry.value.outcome != SuggestionOutcome::None => {
            entry.value.outcome = SuggestionOutcome::Failed;
        }
        Err(_) => {}
    }
    Some(entry.value.clone())
}

/// Resolve only completed native informational command pairs. A marker without its
/// adjacent matching user row needs an older page; every other boundary stops us.
pub(crate) fn source_index(messages: &[aionui_db::models::MessageRow], native: bool) -> Result<Option<usize>, ()> {
    let mut index = messages.len();
    while index > 0 {
        index -= 1;
        let row = &messages[index];
        let value: serde_json::Value = serde_json::from_str(&row.content).unwrap_or_default();
        if row.hidden || row.position.as_deref() != Some("left") || row.status.as_deref() != Some("finish") {
            return Ok(None);
        }
        if row.r#type == "tips" && value["type"] == "success" {
            if native && value["code"] == "aionrs.context.report" {
                let Some(request) = value["params"]["request"].as_str() else {
                    return Ok(None);
                };
                if !matches!(request, "/context" | "/context all") {
                    return Ok(None);
                }
                if index == 0 {
                    return Err(());
                }
                let user = &messages[index - 1];
                let content: serde_json::Value = serde_json::from_str(&user.content).unwrap_or_default();
                if user.hidden
                    || user.r#type != "text"
                    || user.position.as_deref() != Some("right")
                    || user.status.as_deref() != Some("finish")
                    || content["content"].as_str().map(str::trim) != Some(request)
                    || row.backend_turn_id.is_none()
                    || user.backend_turn_id != row.backend_turn_id
                    || value["params"]["turn_id"].as_str() != row.backend_turn_id.as_deref()
                {
                    return Ok(None);
                }
                index -= 1;
            }
            continue;
        }
        return Ok(
            (row.r#type == "text" && value["content"].as_str().is_some_and(|text| !text.trim().is_empty()))
                .then_some(index),
        );
    }
    Err(())
}

pub(crate) fn build_context(messages: &[aionui_db::models::MessageRow]) -> String {
    let text_rows: Vec<_> = messages
        .iter()
        .filter(|row| !row.hidden && row.r#type == "text")
        .filter_map(|row| {
            serde_json::from_str::<serde_json::Value>(&row.content)
                .ok()
                .and_then(|value| value["content"].as_str().map(|text| (row, text.to_owned())))
        })
        .collect();
    let Some((_, latest)) = text_rows.last() else {
        return String::new();
    };
    let answer: String = latest.chars().take(4000).collect();
    let mut budget = 4000 - answer.chars().count();
    let mut lines = Vec::new();
    for (row, text) in text_rows.iter().rev().skip(1).take(6) {
        let line = format!(
            "{}: {}\n",
            if row.position.as_deref() == Some("right") {
                "User"
            } else {
                "Assistant"
            },
            text.chars().take(150).collect::<String>()
        );
        if line.chars().count() > budget {
            break;
        }
        budget -= line.chars().count();
        lines.push(line);
    }
    lines.reverse();
    format!("{}{}", lines.concat(), answer)
}

/// Validate labels after parsing, never executing or interpreting their contents.
pub(crate) fn validate_choices(choices: Vec<String>) -> Result<Vec<String>, &'static str> {
    let mut result = Vec::new();
    for choice in choices {
        let label = choice.trim();
        if label.is_empty() || label.chars().count() > 80 || label.chars().any(char::is_control) {
            return Err("invalid suggestion label");
        }
        if result
            .iter()
            .any(|existing: &String| existing.to_lowercase() == label.to_lowercase())
        {
            return Err("duplicate suggestion label");
        }
        if result.len() < 4 {
            result.push(label.to_owned());
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(id: &str, text: &str, right: bool) -> aionui_db::models::MessageRow {
        aionui_db::models::MessageRow {
            id: id.into(),
            conversation_id: "context-test".into(),
            msg_id: None,
            r#type: "text".into(),
            content: serde_json::json!({"content": text}).to_string(),
            position: Some(if right { "right" } else { "left" }.into()),
            status: Some("finish".into()),
            hidden: false,
            created_at: 1,
            backend_turn_id: None,
        }
    }

    #[test]
    fn context_reports_require_native_identity_and_matching_user_message() {
        let answer = row("answer", "Prior answer", false);
        let mut user = row("command", "/context all", true);
        user.backend_turn_id = Some("turn".into());
        let mut report = row("report", "localized report", false);
        report.r#type = "tips".into();
        report.backend_turn_id = Some("turn".into());
        report.content = serde_json::json!({"type":"success", "code":"aionrs.context.report",
            "params":{"request":"/context all", "turn_id":"turn"}})
        .to_string();
        let mut rows = vec![answer, user, report];
        assert_eq!(source_index(&rows, true), Ok(Some(0)));
        assert_eq!(source_index(&rows, false), Ok(None));
        assert_eq!(source_index(&rows[2..], true), Err(()));
        assert_eq!(build_context(&rows[..=0]), "Prior answer");
        rows[1].backend_turn_id = Some("wrong-turn".into());
        assert_eq!(source_index(&rows, true), Ok(None));
        rows[1].backend_turn_id = Some("turn".into());
        for boundary in ["tool_call", "thinking", "error", "text"] {
            let mut blocked = rows.clone();
            blocked.push(row("boundary", "stop", true));
            blocked.last_mut().unwrap().r#type = boundary.into();
            assert_eq!(source_index(&blocked, true), Ok(None));
        }
        rows[1].hidden = true;
        assert_eq!(source_index(&rows, true), Ok(None));
    }

    #[test]
    fn temporary_suppression_retains_choices_and_source_token() {
        let initial = read("context-cache", "conv", Some(("answer", "rev")));
        let (_flight, running) = begin("context-cache", "conv", &initial).unwrap();
        let ready = publish(
            "context-cache",
            "conv",
            running.generation,
            Ok(vec!["Explain more".into()]),
        )
        .unwrap();
        for _ in 0..3 {
            let hidden = suppressed("context-cache", "conv");
            assert!(!hidden.eligible);
            assert!(hidden.choices.is_empty());
        }
        let restored = read("context-cache", "conv", Some(("answer", "rev")));
        assert_eq!(ready.generation, restored.generation);
        assert_eq!(ready.choices, restored.choices);
        assert_eq!(ready.source_revision, restored.source_revision);
        invalidate("context-cache", "conv");
        assert!(publish("context-cache", "conv", running.generation, Ok(vec![])).is_none());
    }

    #[test]
    fn multilingual_labels_are_bounded_by_characters_not_bytes() {
        assert_eq!(validate_choices(vec!["界".repeat(80)]).unwrap()[0].chars().count(), 80);
        assert_eq!(validate_choices(vec!["界".repeat(81)]), Err("invalid suggestion label"));
    }

    #[test]
    fn rejects_blank_duplicate_and_control_labels() {
        for choices in [
            vec![" ".into()],
            vec!["Example".into(), "example".into()],
            vec!["a\nb".into()],
        ] {
            assert!(validate_choices(choices).is_err());
        }
    }

    #[test]
    fn choices_are_plain_text_and_capped() {
        assert_eq!(
            validate_choices(vec!["<script>".into(), "b".into(), "c".into(), "d".into(), "e".into()]).unwrap(),
            vec!["<script>", "b", "c", "d"]
        );
        assert!(validate_choices(Vec::new()).unwrap().is_empty());
    }

    #[test]
    fn invalidation_does_not_reuse_generation() {
        let first = read("cache-test", "conv", Some(("msg", "revision")));
        invalidate("cache-test", "conv");
        let second = read("cache-test", "conv", Some(("msg", "revision")));
        assert!(second.generation > first.generation);
    }

    #[test]
    fn cached_reads_and_owner_isolation() {
        let first = read("owner-a", "shared-id", Some(("msg", "revision")));
        let reopened = read("owner-a", "shared-id", Some(("msg", "revision")));
        let other = read("owner-b", "shared-id", Some(("msg", "revision")));
        assert_eq!(first.generation, reopened.generation);
        assert!(!reopened.cache_miss);
        assert_ne!(first.generation, other.generation);
    }

    #[test]
    fn refresh_is_single_flight_and_failure_preserves_ready_choices() {
        let current = read("flight-test", "c", Some(("m", "r")));
        let (flight, running) = begin("flight-test", "c", &current).unwrap();
        assert!(
            matches!(begin("flight-test", "c", &current), Err(crate::ConversationError::Busy { reason }) if reason == "SUGGESTIONS_IN_FLIGHT")
        );
        let ready = publish("flight-test", "c", running.generation, Ok(vec!["Useful reply".into()])).unwrap();
        assert!(ready.generation > running.generation);
        assert!(
            publish(
                "flight-test",
                "c",
                running.generation,
                Ok(vec!["duplicate old event".into()])
            )
            .is_none()
        );
        drop(flight);
        let (flight, running) = begin("flight-test", "c", &ready).unwrap();
        let failed = publish("flight-test", "c", running.generation, Err("timeout")).unwrap();
        assert_eq!(failed.choices, vec!["Useful reply"]);
        assert_eq!(failed.outcome, SuggestionOutcome::Ready);
        assert!(failed.retry);
        drop(flight);
    }

    #[test]
    fn invalidated_refresh_cannot_repopulate_recreated_source() {
        let current = read("race-test", "c", Some(("m", "r")));
        let (flight, running) = begin("race-test", "c", &current).unwrap();
        invalidate("race-test", "c");
        let next = read("race-test", "c", Some(("m", "r")));
        assert!(publish("race-test", "c", running.generation, Ok(vec!["stale".into()])).is_none());
        drop(flight);
        assert_eq!(read("race-test", "c", Some(("m", "r"))).generation, next.generation);
    }

    #[test]
    fn none_survives_reopen_and_request_cancellation_releases_loading() {
        let current = read("none-test", "c", Some(("m", "r")));
        let (flight, running) = begin("none-test", "c", &current).unwrap();
        publish("none-test", "c", running.generation, Ok(vec![])).unwrap();
        drop(flight);
        let reopened = read("none-test", "c", Some(("m", "r")));
        assert_eq!(reopened.outcome, SuggestionOutcome::None);
        let (flight, _) = begin("none-test", "c", &reopened).unwrap();
        drop(flight);
        let cancelled = read("none-test", "c", Some(("m", "r")));
        assert!(!cancelled.refreshing);
        assert_eq!(cancelled.outcome, SuggestionOutcome::None);
    }

    #[test]
    fn rate_limit_is_per_user_across_conversations() {
        for index in 0..10 {
            let conversation = format!("rate-{index}");
            let current = read("rate-test", &conversation, Some(("m", "r")));
            let (flight, _) = begin("rate-test", &conversation, &current).unwrap();
            drop(flight);
        }
        let current = read("rate-test", "eleventh", Some(("m", "r")));
        assert!(matches!(
            begin("rate-test", "eleventh", &current),
            Err(crate::ConversationError::RateLimited)
        ));
        let other = read("rate-other", "eleventh", Some(("m", "r")));
        assert!(begin("rate-other", "eleventh", &other).is_ok());
    }

    #[test]
    fn context_is_character_bounded_and_keeps_the_latest_answer() {
        let messages: Vec<_> = (0..12)
            .map(|index| aionui_db::models::MessageRow {
                id: index.to_string(),
                conversation_id: "c".into(),
                msg_id: None,
                r#type: "text".into(),
                content: serde_json::json!({"content": format!("{index}:{}", "界".repeat(200))}).to_string(),
                position: Some(if index % 2 == 0 { "right" } else { "left" }.into()),
                status: Some("finish".into()),
                hidden: false,
                created_at: index,
                backend_turn_id: None,
            })
            .collect();
        let context = build_context(&messages);
        assert!(context.chars().count() <= 4000);
        assert!(!context.contains("4:"));
        assert!(context.contains("5:"));
        assert!(context.ends_with(&format!("11:{}", "界".repeat(200))));
        let mut oversized = messages.last().unwrap().clone();
        oversized.content = serde_json::json!({"content":"界".repeat(5000)}).to_string();
        assert_eq!(build_context(&[oversized]).chars().count(), 4000);
    }

    #[test]
    fn count_eviction_selects_the_least_recently_read_entry() {
        let mut cache = Cache::default();
        let now = Instant::now();
        let value = read("lru-test", "c", Some(("m", "r")));
        for index in 0..CAPACITY {
            cache.entries.insert(
                ("u".into(), index.to_string()),
                Entry {
                    value: value.clone(),
                    created: now,
                    touched: if index == 0 { now - Duration::from_secs(1) } else { now },
                },
            );
        }
        cache.prune(now);
        assert_eq!(cache.entries.len(), CAPACITY - 1);
        assert!(!cache.entries.contains_key(&("u".into(), "0".into())));
    }

    #[test]
    fn expiry_removes_old_entries() {
        let mut cache = Cache::default();
        let value = read("ttl-test", "conv", Some(("msg", "revision")));
        let now = Instant::now();
        cache.entries.insert(
            ("u".into(), "c".into()),
            Entry {
                value,
                created: now - TTL,
                touched: now,
            },
        );
        cache.prune(now);
        assert!(cache.entries.is_empty());
    }
}
