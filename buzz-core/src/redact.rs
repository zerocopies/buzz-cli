//! Redact-and-restore cloud routing — the escape hatch from the binary
//! "sensitive message → forced entirely local" choice.
//!
//! Flow: detect typed entities (email, SSN, phone, card, key, IP) →
//! replace each with a placeholder (`[EMAIL_1]`, `[SSN_1]`, …) → send the
//! placeholder text to the cloud provider → string-replace the
//! placeholders back with the real values in the response, locally. The
//! mapping table never leaves the machine. The model sees a structurally
//! intact prompt ("email me at [EMAIL_1]") and answers in placeholder
//! terms, which get rehydrated before anything is displayed.
//!
//! What this deliberately does NOT do: redact keyword-level signals. A
//! message that merely says "password" carries no entity to replace, so
//! keyword-flagged messages still force local (see
//! `decision::sensitivity_forces_local`). Redaction applies only to the
//! typed-entity set from `privacy::entity_matches`.

use crate::core::privacy::entity_matches;
use crate::provider::ChatTurn;

/// One entity's placeholder ↔ original binding. Lives only in the calling
/// process for the duration of the request; never persisted, never logged,
/// never sent anywhere.
#[derive(Debug, Clone, PartialEq)]
pub struct Redaction {
    pub placeholder: String,
    pub original: String,
}

/// The result of redacting a conversation before a cloud call.
#[derive(Debug, Clone)]
pub struct RedactionOutcome {
    /// The redacted copies — same order and count as the input messages.
    pub messages: Vec<ChatTurn>,
    /// Unique placeholder bindings for the whole request. The same value
    /// appearing in two turns maps to the same placeholder, so the model
    /// sees a consistent story and restoration stays unambiguous.
    pub mapping: Vec<Redaction>,
    /// Total number of entity occurrences replaced (may exceed
    /// `mapping.len()` when one value appears several times).
    pub redacted_count: usize,
}

/// `None` when nothing in the conversation is redactable — the caller then
/// sends the messages untouched (or forces local on keyword signals).
pub fn redact_messages(messages: &[ChatTurn]) -> Option<RedactionOutcome> {
    let mut mapping: Vec<Redaction> = Vec::new();
    let mut redacted_count = 0usize;
    let mut out = Vec::with_capacity(messages.len());

    for turn in messages {
        let spans = entity_matches(&turn.content);
        if spans.is_empty() {
            out.push(turn.clone());
            continue;
        }

        let mut redacted = turn.content.clone();
        // Replace right-to-left so earlier spans' byte offsets stay valid.
        for (start, end, kind) in spans.iter().rev() {
            let original = turn.content[*start..*end].to_string();
            let placeholder = match mapping.iter().find(|r| r.original == original) {
                Some(existing) => existing.placeholder.clone(),
                None => {
                    let tag = kind.placeholder_tag();
                    let next = mapping
                        .iter()
                        .filter(|r| r.placeholder.starts_with(&format!("[{tag}_")))
                        .count()
                        + 1;
                    let placeholder = format!("[{tag}_{next}]");
                    mapping.push(Redaction {
                        placeholder: placeholder.clone(),
                        original,
                    });
                    placeholder
                }
            };
            redacted.replace_range(*start..*end, &placeholder);
            redacted_count += 1;
        }

        out.push(ChatTurn {
            role: turn.role.clone(),
            content: redacted,
        });
    }

    if redacted_count == 0 {
        return None;
    }
    Some(RedactionOutcome {
        messages: out,
        mapping,
        redacted_count,
    })
}

/// Rehydrate placeholders in a model response. Longest placeholders are
/// replaced first so `[SSN_10]` can never be partially eaten by `[SSN_1]`.
pub fn restore_text(text: &str, mapping: &[Redaction]) -> String {
    let mut out = text.to_string();
    let mut sorted: Vec<&Redaction> = mapping.iter().collect();
    sorted.sort_by_key(|r| std::cmp::Reverse(r.placeholder.len()));
    for r in sorted {
        out = out.replace(&r.placeholder, &r.original);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn redact_one(text: &str) -> (String, Vec<Redaction>) {
        let outcome = redact_messages(&[ChatTurn::user(text)]).expect("expected redaction");
        (outcome.messages[0].content.clone(), outcome.mapping)
    }

    #[test]
    fn redacts_each_entity_type_with_typed_placeholders() {
        let (text, _) = redact_one("mail bob@example.com, ssn 123-45-6789, ip 192.168.1.42");
        assert!(text.contains("[EMAIL_1]"), "{text}");
        assert!(text.contains("[SSN_1]"), "{text}");
        assert!(text.contains("[IP_1]"), "{text}");
    }

    #[test]
    fn credit_card_becomes_card_placeholder_not_phone() {
        let (text, mapping) = redact_one("card 4111 1111 1111 1111");
        assert!(text.contains("[CARD_1]"), "{text}");
        assert!(!text.contains("[PHONE_"), "{text}");
        assert_eq!(mapping.len(), 1);
    }

    #[test]
    fn same_value_maps_to_the_same_placeholder() {
        let outcome =
            redact_messages(&[ChatTurn::user("a@b.com then a@b.com again")]).expect("redaction");
        let count = outcome.redacted_count;
        assert_eq!(count, 2);
        assert_eq!(outcome.mapping.len(), 1);
        assert!(outcome.messages[0].content.matches("[EMAIL_1]").count() == 2);
    }

    #[test]
    fn distinct_values_get_distinct_placeholders() {
        let (text, mapping) = redact_one("x@y.com and z@w.com");
        assert!(text.contains("[EMAIL_1]"));
        assert!(text.contains("[EMAIL_2]"));
        assert_eq!(mapping.len(), 2);
    }

    #[test]
    fn keyword_only_messages_are_not_redactable() {
        assert!(redact_messages(&[ChatTurn::user("what does password hashing mean")]).is_none());
        assert!(redact_messages(&[ChatTurn::user("explain quicksort")]).is_none());
    }

    #[test]
    fn restore_round_trips_the_original_values() {
        let original = "mail bob@example.com about 123-45-6789";
        let outcome = redact_messages(&[ChatTurn::user(original.to_string())]).expect("redaction");
        let redacted = &outcome.messages[0].content;
        assert_ne!(redacted, original);
        assert_eq!(restore_text(redacted, &outcome.mapping), original);
    }

    #[test]
    fn restore_replaces_longer_placeholders_first() {
        let mapping = vec![
            Redaction {
                placeholder: "[SSN_1]".to_string(),
                original: "111-22-3333".to_string(),
            },
            Redaction {
                placeholder: "[SSN_10]".to_string(),
                original: "999-88-7777".to_string(),
            },
        ];
        let restored = restore_text("a [SSN_10] b [SSN_1] c", &mapping);
        assert_eq!(restored, "a 999-88-7777 b 111-22-3333 c");
    }

    #[test]
    fn vendor_prefixed_keys_are_redacted() {
        let (text, _) = redact_one("use token ghp_0123456789abcdef0123456789abcdef0123");
        assert!(text.contains("[API_KEY_1]"), "{text}");
    }

    #[test]
    fn multi_turn_conversation_redacts_consistently() {
        let convo = vec![
            ChatTurn::user("my email is a@b.com"),
            ChatTurn::assistant("noted"),
            ChatTurn::user("also ping 10.0.0.1"),
        ];
        let outcome = redact_messages(&convo).expect("redaction");
        assert_eq!(outcome.messages.len(), 3);
        assert!(outcome.messages[0].content.contains("[EMAIL_1]"));
        assert_eq!(outcome.messages[1].content, "noted");
        assert!(outcome.messages[2].content.contains("[IP_1]"));
    }
}
