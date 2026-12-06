pub mod audit;
pub mod budget;
pub mod compliance;
pub mod core;
pub mod insights;
pub mod policy;
pub mod provider;
pub mod redact;
pub mod routing;
pub mod signing;

pub use core::cost::{calculate_cost, get_pricing};
pub use core::decision::{
    analyze_complexity, decide_route, sensitivity_forces_local, Route, RouteProvider,
};
pub use core::privacy::{
    analyze_privacy, contains_pii, entity_matches, get_privacy_report, has_redactable_entities,
    scan_text, EntityType,
};
pub use insights::{compute as compute_insights, Insights};
pub use policy::Config;
pub use provider::{render_conversation, ChatTurn, InferenceProvider, ProviderResponse};
pub use redact::{redact_messages, restore_text, Redaction, RedactionOutcome};
pub use routing::{record_routing_outcome, select_model_with_task, RoutingDecision};
