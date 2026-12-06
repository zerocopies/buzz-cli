//! Session/insights analytics computed from the audit log — the data
//! `record_routing_outcome` already writes, finally surfaced. Pure
//! computation over `AuditEntry`s so it's unit-testable without any I/O.

use crate::audit::AuditEntry;
use crate::core::cost::calculate_cost;
use crate::core::decision::RouteProvider;

const SECONDS_PER_DAY: u64 = 86_400;

/// Aggregated routing facts for one audit log.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Insights {
    /// Every entry that represents a request that actually ran (excludes
    /// budget rejections, which never spent anything).
    pub total_requests: u64,
    pub local_requests: u64,
    pub cloud_requests: u64,
    /// Actual spend recorded in the log (local entries cost $0).
    pub spend: f64,
    /// What the local-routed requests WOULD have cost at the reference
    /// cloud provider's rate (Groq) — i.e. the savings from routing them
    /// local. The honest comparison baseline: Groq is the default first
    /// fallback in a fresh config.
    pub saved_vs_all_cloud: f64,
    /// Requests the sensitivity check forced to local (the
    /// redact-and-restore path is not "forced" — see
    /// `decision::sensitivity_forces_local`).
    pub forced_local: u64,
    /// Requests rejected by the budget cap before running.
    pub budget_rejected: u64,
    /// Requests since UTC midnight of `now_ts`.
    pub today_requests: u64,
    pub today_spend: f64,
}

pub fn compute(entries: &[AuditEntry], now_ts: u64) -> Insights {
    let today_start = now_ts - (now_ts % SECONDS_PER_DAY);
    let mut out = Insights::default();

    for entry in entries {
        if entry.budget_rejected {
            out.budget_rejected += 1;
            continue;
        }

        out.total_requests += 1;
        out.spend += entry.cost_usd;
        if entry.timestamp >= today_start {
            out.today_requests += 1;
            out.today_spend += entry.cost_usd;
        }

        if entry.provider == "local" {
            out.local_requests += 1;
            if entry.sensitivity_forced_local {
                out.forced_local += 1;
            }
            out.saved_vs_all_cloud +=
                calculate_cost(entry.input_tokens, entry.output_tokens, RouteProvider::Groq);
        } else {
            out.cloud_requests += 1;
        }
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(provider: &str, in_tok: u64, out_tok: u64, cost: f64, ts: u64) -> AuditEntry {
        AuditEntry {
            timestamp: ts,
            provider: provider.to_string(),
            reason: "test".to_string(),
            privacy_flags: vec![],
            input_tokens: in_tok,
            output_tokens: out_tok,
            cost_usd: cost,
            prev_hash: String::new(),
            caller: "cli".to_string(),
            request_id: String::new(),
            budget_rejected: false,
            sensitivity_forced_local: false,
        }
    }

    #[test]
    fn computes_local_cloud_split_and_savings() {
        let now = 1_800_000_000;
        let entries = vec![
            entry("local", 100, 200, 0.0, now - 10),
            entry("groq", 100, 200, 0.0005, now - 9),
            entry("local", 1000, 2000, 0.0, now - 8),
        ];
        let ins = compute(&entries, now);

        assert_eq!(ins.total_requests, 3);
        assert_eq!(ins.local_requests, 2);
        assert_eq!(ins.cloud_requests, 1);
        assert!((ins.spend - 0.0005).abs() < 1e-9);
        // Each local entry scored at Groq's rate for its own tokens.
        let expect: f64 = calculate_cost(100, 200, RouteProvider::Groq)
            + calculate_cost(1000, 2000, RouteProvider::Groq);
        assert!((ins.saved_vs_all_cloud - expect).abs() < 1e-9);
        assert!(ins.saved_vs_all_cloud > 0.0);
    }

    #[test]
    fn rejections_count_separately_and_spend_nothing() {
        let now = 1_800_000_000;
        let mut rejected = entry("n/a", 0, 0, 0.0, now - 5);
        rejected.budget_rejected = true;
        let ins = compute(&[rejected, entry("local", 10, 10, 0.0, now - 4)], now);
        assert_eq!(ins.budget_rejected, 1);
        assert_eq!(ins.total_requests, 1);
    }

    #[test]
    fn forced_local_counts_only_when_flagged() {
        let now = 1_800_000_000;
        let mut forced = entry("local", 10, 10, 0.0, now - 3);
        forced.sensitivity_forced_local = true;
        let ins = compute(&[forced, entry("local", 10, 10, 0.0, now - 2)], now);
        assert_eq!(ins.forced_local, 1);
    }

    #[test]
    fn today_window_excludes_yesterday() {
        let now = 1_800_000_000;
        let today_midnight = now - (now % SECONDS_PER_DAY);
        let entries = vec![
            entry("local", 10, 10, 0.0, today_midnight - 1),
            entry("local", 10, 10, 0.25, today_midnight),
            entry("local", 10, 10, 0.5, now),
        ];
        let ins = compute(&entries, now);
        assert_eq!(ins.today_requests, 2);
        assert!((ins.today_spend - 0.75).abs() < 1e-9);
        assert_eq!(ins.total_requests, 3);
    }
}
