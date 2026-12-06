use lazy_static::lazy_static;
use regex::Regex;

lazy_static! {
    static ref SSN_REGEX: Regex = Regex::new(r"\b\d{3}-\d{2}-\d{4}\b").unwrap();
    static ref EMAIL_REGEX: Regex = Regex::new(r"\b[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Z|a-z]{2,}\b").unwrap();
    // A phone-shaped 10-digit run that is NOT embedded in a longer digit
    // run — without the surrounding non-digit guards, any 10 consecutive
    // digits (part of a credit card, an order number, a timestamp) matched.
    // Capture group 1 isolates the digits-only phone number — the match
    // itself includes the surrounding non-digit guards.
    static ref PHONE_REGEX: Regex = Regex::new(r"(?:\A|\D)(\d{3}[-.]?\d{3}[-.]?\d{4})(?:\D|\z)").unwrap();
    // 16-digit card shape (Visa/MC/Discover) and Amex's 4-6-5 shape.
    // Regex match alone is NOT enough — every candidate is Luhn-validated
    // below, which rejects the vast majority of ordinary 16-digit numbers.
    static ref CREDIT_CARD_REGEX: Regex =
        Regex::new(r"\b(?:\d{4}[- ]?){3}\d{4}\b|\b\d{4}[- ]\d{6}[- ]\d{5}\b").unwrap();
    // Tokens with recognizable vendor prefixes — the highest-precision
    // signal available. An unprefixed rule alone (the old behavior)
    // flagged URLs, branch names, and model names constantly.
    static ref VENDOR_KEY_REGEX: Regex = Regex::new(concat!(
        r"\b(?:",
        r"sk-[A-Za-z0-9_-]{16,}|",          // OpenAI-shaped
        r"sk-ant-[A-Za-z0-9_-]{16,}|",      // Anthropic
        r"ghp_[A-Za-z0-9]{20,}|",           // GitHub PAT
        r"gho_[A-Za-z0-9]{20,}|",
        r"ghu_[A-Za-z0-9]{20,}|",
        r"ghs_[A-Za-z0-9]{20,}|",
        r"github_pat_[A-Za-z0-9_]{20,}|",   // fine-grained GitHub PAT
        r"glpat-[A-Za-z0-9_-]{16,}|",       // GitLab
        r"xox[baprs]-[A-Za-z0-9-]{16,}|",   // Slack
        r"AKIA[0-9A-Z]{16}|",               // AWS access key
        r"AIza[0-9A-Za-z_-]{30,}|",         // Google API key
        r"npm_[A-Za-z0-9]{30,}|",           // npm token
        r"eyJ[A-Za-z0-9_-]{20,}\.[A-Za-z0-9_-]{10,}", // JWT
        r")"
    )).unwrap();
    // Unprefixed opaque runs — a 24+ char run of token-alphabet characters.
    // Every run is classified by `looks_like_opaque_secret` (character-class
    // mix + entropy) before counting as a secret; the raw match is far too
    // loose on its own.
    static ref OPAQUE_RUN_REGEX: Regex = Regex::new(r"[A-Za-z0-9_-]{24,}").unwrap();
    // Full-form IPv6 addresses.
    static ref IPV6_REGEX: Regex = Regex::new(r"\b(?:[A-Fa-f0-9]{1,4}:){7}[A-Fa-f0-9]{1,4}\b").unwrap();
    // IPv4 addresses.
    static ref IP_REGEX: Regex = Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").unwrap();
}

/// Shannon entropy in bits per character — how unpredictable the run is.
/// Random token material lands in the 4.5-6+ range; English words, URL
/// slugs, and camel-case model names land well below that.
fn shannon_entropy(s: &str) -> f64 {
    let mut counts = [0u32; 256];
    for b in s.bytes() {
        counts[b as usize] += 1;
    }
    let n = s.len() as f64;
    if n == 0.0 {
        return 0.0;
    }
    counts
        .iter()
        .filter(|&&c| c > 0)
        .map(|&c| {
            let p = c as f64 / n;
            -p * p.log2()
        })
        .sum()
}

/// Classification for a 24+ char run that carries no vendor prefix.
/// Requires a genuine mix of character classes AND high entropy, so
/// lowercase branch names, camel-case identifiers without digits, and
/// letter runs don't trip it.
fn looks_like_opaque_secret(run: &str) -> bool {
    let has_upper = run.chars().any(|c| c.is_ascii_uppercase());
    let has_lower = run.chars().any(|c| c.is_ascii_lowercase());
    let has_digit = run.chars().any(|c| c.is_ascii_digit());
    has_upper && has_lower && has_digit && shannon_entropy(run) >= 4.3
}

fn contains_unprefixed_secret(text: &str) -> bool {
    OPAQUE_RUN_REGEX
        .find_iter(text)
        .any(|m| looks_like_opaque_secret(m.as_str()))
}

/// Luhn checksum — a 16-digit number that fails it is almost never a card.
fn luhn_valid(digits: &[u8]) -> bool {
    if digits.len() < 13 || digits.len() > 19 {
        return false;
    }
    let mut sum = 0u32;
    for (i, d) in digits.iter().rev().enumerate() {
        let mut d = *d as u32;
        if i % 2 == 1 {
            d *= 2;
            if d > 9 {
                d -= 9;
            }
        }
        sum += d;
    }
    sum.is_multiple_of(10)
}

fn contains_credit_card(text: &str) -> bool {
    CREDIT_CARD_REGEX.find_iter(text).any(|m| {
        let digits: Vec<u8> = m
            .as_str()
            .chars()
            .filter_map(|c| c.to_digit(10).map(|d| d as u8))
            .collect();
        luhn_valid(&digits)
    })
}

pub fn scan_text(text: &str) -> bool {
    let (detected, _) = analyze_privacy(text);
    detected
}

pub fn contains_pii(text: &str) -> bool {
    SSN_REGEX.is_match(text)
        || EMAIL_REGEX.is_match(text)
        || PHONE_REGEX.is_match(text)
        || contains_credit_card(text)
        || VENDOR_KEY_REGEX.is_match(text)
        || contains_unprefixed_secret(text)
        || IP_REGEX.is_match(text)
        || IPV6_REGEX.is_match(text)
}

pub fn contains_sensitive_keywords(text: &str) -> bool {
    let lower = text.to_lowercase();
    let keywords = [
        "password",
        "secret",
        "api_key",
        "apikey",
        "credential",
        "private key",
        "bank account",
        "social security",
        "ssn",
        "confidential",
        "proprietary",
        "classified",
    ];
    keywords.iter().any(|k| lower.contains(k))
}

pub fn analyze_privacy(text: &str) -> (bool, Vec<String>) {
    let mut flags = Vec::new();

    if SSN_REGEX.is_match(text) {
        flags.push("SSN pattern detected".to_string());
    }
    if EMAIL_REGEX.is_match(text) {
        flags.push("Email address detected".to_string());
    }
    if PHONE_REGEX.is_match(text) {
        flags.push("Phone number detected".to_string());
    }
    if contains_credit_card(text) {
        flags.push("Credit card pattern detected".to_string());
    }
    if VENDOR_KEY_REGEX.is_match(text) {
        flags.push("API key or token detected (known vendor prefix)".to_string());
    }
    if contains_unprefixed_secret(text) {
        flags.push("Possible API key or token detected".to_string());
    }
    if IP_REGEX.is_match(text) || IPV6_REGEX.is_match(text) {
        flags.push("IP address detected".to_string());
    }
    if contains_sensitive_keywords(text) {
        flags.push("Sensitive keywords present".to_string());
    }

    (!flags.is_empty(), flags)
}

pub fn get_privacy_report(text: &str) -> String {
    let (detected, flags) = analyze_privacy(text);
    if !detected {
        return "No sensitive content detected".to_string();
    }
    format!(
        "Privacy alerts:\n{}",
        flags
            .iter()
            .map(|f| format!("  • {}", f))
            .collect::<Vec<_>>()
            .join("\n")
    )
}

/// The kinds of sensitive content that redact-and-restore can safely
/// pseudonymize: each has a typed placeholder and a regex-anchored span.
/// Keyword-level sensitivity is deliberately absent — free-text signals
/// ("my password is …") can't be pseudonymized without guessing at where
/// the secret ends, so those messages keep going fully local.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntityType {
    Ssn,
    Email,
    Phone,
    CreditCard,
    ApiKey,
    Ip,
}

impl EntityType {
    pub fn placeholder_tag(self) -> &'static str {
        match self {
            EntityType::Ssn => "SSN",
            EntityType::Email => "EMAIL",
            EntityType::Phone => "PHONE",
            EntityType::CreditCard => "CARD",
            EntityType::ApiKey => "API_KEY",
            EntityType::Ip => "IP",
        }
    }
}

/// All typed entity spans in `text` as (start, end, kind), byte offsets,
/// non-overlapping, longest match wins. This is the detection layer
/// redact-and-restore builds on — the same detectors `scan_text` uses,
/// but with positions instead of just a boolean.
pub fn entity_matches(text: &str) -> Vec<(usize, usize, EntityType)> {
    let mut spans: Vec<(usize, usize, EntityType)> = Vec::new();

    for m in SSN_REGEX.find_iter(text) {
        spans.push((m.start(), m.end(), EntityType::Ssn));
    }
    for m in EMAIL_REGEX.find_iter(text) {
        spans.push((m.start(), m.end(), EntityType::Email));
    }
    for m in PHONE_REGEX.captures_iter(text) {
        if let Some(g) = m.get(1) {
            spans.push((g.start(), g.end(), EntityType::Phone));
        }
    }
    for m in CREDIT_CARD_REGEX.find_iter(text) {
        let digits: Vec<u8> = m
            .as_str()
            .chars()
            .filter_map(|c| c.to_digit(10).map(|d| d as u8))
            .collect();
        if luhn_valid(&digits) {
            spans.push((m.start(), m.end(), EntityType::CreditCard));
        }
    }
    for m in VENDOR_KEY_REGEX.find_iter(text) {
        spans.push((m.start(), m.end(), EntityType::ApiKey));
    }
    for m in IPV6_REGEX.find_iter(text) {
        spans.push((m.start(), m.end(), EntityType::Ip));
    }
    for m in IP_REGEX.find_iter(text) {
        spans.push((m.start(), m.end(), EntityType::Ip));
    }

    // Longest match wins on overlap: sort by start, then longest first,
    // and keep a match only if it starts at or after the previous keeper's
    // end.
    spans.sort_by_key(|s| (s.0, std::cmp::Reverse(s.1)));
    let mut out = Vec::with_capacity(spans.len());
    let mut last_end = 0usize;
    for (start, end, kind) in spans {
        if start < last_end {
            continue;
        }
        out.push((start, end, kind));
        last_end = end;
    }
    out
}

/// True when `text` contains at least one typed, redactable entity — the
/// precondition for the redact-and-restore route.
pub fn has_redactable_entities(text: &str) -> bool {
    !entity_matches(text).is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_ssn() {
        assert!(scan_text("my ssn is 123-45-6789"));
    }

    #[test]
    fn detects_email() {
        assert!(scan_text("reach me at jane.doe@example.com"));
    }

    #[test]
    fn detects_phone() {
        assert!(scan_text("call 555-123-4567"));
        assert!(scan_text("call 555.123.4567"));
        assert!(scan_text("call 5551234567"));
    }

    #[test]
    fn ten_digit_runs_embedded_in_longer_numbers_are_not_phones() {
        // 16 consecutive digits — the phone pattern must not fire inside it.
        assert!(!PHONE_REGEX.is_match("order id 1234567890123456 please"));
    }

    #[test]
    fn detects_credit_card() {
        assert!(scan_text("card: 4111 1111 1111 1111"));
        assert!(scan_text("card: 4111-1111-1111-1111"));
        // Amex test number
        assert!(scan_text("card: 3782 822463 10005"));
    }

    #[test]
    fn luhn_failing_digit_runs_are_not_credit_cards() {
        // Correct 16-digit shape, fails Luhn — an ordinary number.
        assert!(!contains_credit_card("card: 4111 1111 1111 1112"));
    }

    #[test]
    fn detects_vendor_prefixed_tokens() {
        assert!(scan_text(
            "here's the token: sk-proj-aZ90bQeR7tLm3xVn2kPq8sYw"
        ));
        assert!(scan_text("token ghp_0123456789abcdef0123456789abcdef0123"));
        assert!(scan_text("key AKIAIOSFODNN7EXAMPLE"));
        assert!(scan_text("key AIzaSyA1234567890abcdefghijklmnopqrstuv"));
        assert!(scan_text(
            "jwt eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9P"
        ));
    }

    #[test]
    fn detects_high_entropy_unprefixed_secrets() {
        assert!(scan_text("export TOKEN=xJ2fK9pQ7wR4tY6uI8oP1aS3dF5gH0jL"));
    }

    #[test]
    fn detects_ip_address() {
        assert!(scan_text("connect to 192.168.1.42"));
        assert!(scan_text(
            "connect to 2001:0db8:85a3:0000:0000:8a2e:0370:7334"
        ));
    }

    #[test]
    fn detects_sensitive_keywords() {
        assert!(scan_text("here is the password for the account"));
        assert!(scan_text("this document is confidential"));
    }

    #[test]
    fn generic_words_are_not_sensitive_keywords() {
        assert!(!contains_sensitive_keywords(
            "how much internal memory does this phone have"
        ));
    }

    #[test]
    fn plain_text_is_not_flagged() {
        assert!(!scan_text("what's a good recipe for banana bread?"));
        assert!(!scan_text("explain how quicksort works"));
    }

    #[test]
    fn short_alphanumeric_words_are_not_flagged_as_keys() {
        assert!(!scan_text("the meeting is at 10am on tuesday"));
    }

    #[test]
    fn everyday_long_tokens_are_not_flagged_as_keys() {
        // URL slug / branch name shapes: lowercase (no class mix) or low
        // entropy — the old bare [A-Za-z0-9_-]{24,} rule flagged these.
        assert!(!scan_text("see docs/my-awesome-repository-branch-name"));
        assert!(!scan_text("run the abcdefghijklmnopqrstuvwxyz123456 test"));
        assert!(!scan_text("check 2001:db8::1 and example.com/path"));
    }

    #[test]
    fn analyze_privacy_reports_specific_flags() {
        let (detected, flags) = analyze_privacy("my email is a@b.com");
        assert!(detected);
        assert!(flags.iter().any(|f| f.contains("Email")));
    }

    #[test]
    fn entropy_distinguishes_random_from_wordlike() {
        assert!(shannon_entropy("xJ2fK9pQ7wR4tY6uI8oP1aS3dF5gH0jL") >= 4.3);
        assert!(shannon_entropy("conversationmemoryroutingprovider") < 4.3);
    }
}
