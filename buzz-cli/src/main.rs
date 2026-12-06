mod banner;
mod models;
mod theme;

use buzz_core::{
    compute_insights, policy::Config, record_routing_outcome, redact_messages, render_conversation,
    restore_text, select_model_with_task, sensitivity_forces_local, ChatTurn, Redaction,
    RouteProvider,
};
use clap::Parser;
use std::error::Error;
use std::io::Write;

use buzz_cli::providers::{
    BazaarLinkProvider, GeminiProvider, GroqProvider, HuggingFaceProvider, LocalProvider,
};
use buzz_core::{decide_route, InferenceProvider, ProviderResponse};

/// `caller` value for every audit entry buzz-cli itself writes — as
/// opposed to buzz-gateway's, which carry a real caller identity from
/// `X-Buzz-Client`/the request body (see buzz-gateway/src/caller.rs).
/// buzz-cli has no such concept (it's the single local user driving the
/// process directly), so a constant is the honest answer rather than
/// inventing per-call attribution that doesn't exist.
const CLI_CALLER: &str = "cli";

/// Per-call correlation ID for buzz-cli's own audit entries, mirroring
/// buzz-gateway's `chatcmpl-<uuid>` request IDs without pulling in the
/// `uuid` crate just for this — buzz-cli has no concurrent requests to
/// disambiguate (one process, one request in flight at a time), so
/// nanosecond-resolution uniqueness is already more than this needs.
fn generate_request_id() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("cli-{nanos}")
}

#[derive(Parser)]
#[command(
    name = "buzz",
    version = "0.1.0",
    about = "Multi-provider AI CLI with privacy-first local routing"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    prompt: Option<String>,

    #[arg(long)]
    setup: bool,

    #[arg(short, long)]
    provider: Option<String>,

    #[arg(long)]
    show_routing: bool,
}

#[derive(clap::Subcommand)]
enum Commands {
    /// Run buzz-gateway, the loopback-only OpenAI-compatible HTTP server
    /// (deck slide 02: "an IT team deploys it machine-wide" via
    /// `buzz-cli serve -port 8787`). See `run_serve` for why this execs a
    /// sibling binary instead of calling gateway code directly.
    Serve {
        /// buzz-gateway still hardcodes the 127.0.0.1 bind address itself
        /// (see buzz-gateway/src/main.rs) — only the port is configurable
        /// here.
        #[arg(short, long, default_value_t = 8787)]
        port: u16,
    },
    /// Compliance-report export/verify (deck slide 08: "sha256:
    /// 8f21…c04a — signed by fleet key #003"). Signed with an Ed25519
    /// keypair buzz-cli generates and persists itself on first use
    /// (~/.buzz/audit_signing.key / .pub) — see buzz-core/src/signing.rs
    /// for why this is net-new key material, not a reuse of any
    /// existing vault infrastructure.
    Audit {
        #[command(subcommand)]
        command: AuditCommands,
    },
    /// Download and manage local GGUF models — resumable downloads with
    /// SHA-256 recorded (and verified when a hash is pinned), replacing
    /// the manual `pip install huggingface_hub` + CLI dance onboarding
    /// previously required.
    Models {
        #[command(subcommand)]
        command: ModelsCommands,
    },
}

#[derive(clap::Subcommand)]
enum ModelsCommands {
    /// Show every model the downloader knows about.
    List,
    /// Download a catalog model into ~/.buzz/models (resumes an
    /// interrupted download instead of restarting it).
    Pull {
        /// Catalog name from `buzz models list` (e.g. qwen2.5-coder-1.5b).
        name: String,
        /// Also point your config's local model at the downloaded file.
        #[arg(long)]
        set: bool,
    },
}

#[derive(clap::Subcommand)]
enum AuditCommands {
    /// Summarize and sign every audit-log entry in [--from, --to]
    /// (inclusive UTC calendar days), after verifying the whole log's
    /// hash chain is intact. Refuses to sign if the chain is broken.
    Export {
        /// Start date, inclusive, UTC — YYYY-MM-DD.
        #[arg(long)]
        from: String,
        /// End date, inclusive, UTC — YYYY-MM-DD.
        #[arg(long)]
        to: String,
        /// Write the signed report here instead of stdout.
        #[arg(long)]
        out: Option<String>,
    },
    /// Check a report file's signature against its own contents —
    /// confirms it hasn't been edited since `export` signed it.
    Verify {
        /// Path to a report file produced by `audit export`.
        #[arg(long)]
        report: String,
        /// Public key to verify against (hex file). Defaults to
        /// ~/.buzz/audit_signing.pub — override this to check a report
        /// signed on a different machine/key.
        #[arg(long)]
        pubkey: Option<String>,
    },
    /// Tail the audit log — print each entry as it lands, until Ctrl+C.
    Live,
}

/// A configured key is required for every cloud provider; local needs none.
fn require_key<'a>(key: &'a str, key_name: &str) -> Result<&'a str, Box<dyn Error + Send + Sync>> {
    if key.trim().is_empty() {
        Err(
            format!("No API key configured ({key_name}). Run --setup or edit ~/.buzz/config.toml.")
                .into(),
        )
    } else {
        Ok(key)
    }
}

/// Pre-flight budget guard for a cloud call — reserved uniformly for every
/// cloud provider (including explicit /provider overrides, not just
/// auto-routed requests) so the budget can't be bypassed just by naming a
/// provider directly. Local is exempt inside `buzz_core::budget::reserve`.
///
/// Returns the reservation the caller must resolve exactly once —
/// `buzz_core::budget::commit` on success, `::release` on failure — so
/// the daily cap reflects in-flight requests, not just already-logged
/// ones (closes the check-then-act gap a plain read-only check leaves
/// open under concurrent callers).
fn reserve_budget(
    config: &Config,
    provider: RouteProvider,
    outgoing: &str,
) -> Result<Option<buzz_core::budget::Reservation>, Box<dyn Error + Send + Sync>> {
    let estimated = buzz_core::budget::estimate_cost(outgoing, provider);
    buzz_core::budget::reserve(config, provider, estimated).map_err(|e| e.to_string().into())
}

/// Cache keys collapse case and whitespace so "hi?" and "hi ?" hit the same
/// entry — exact-string matching made the cache far less useful than the
/// README promises.
fn normalize_for_cache(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// FIFO cap on the session reply cache — unbounded growth was a slow leak
/// for long sessions.
const CACHE_MAX_ENTRIES: usize = 256;

/// Jaccard similarity above which a stored question counts as a semantic
/// cache hit. Deliberately strict: a false hit serves a WRONG answer for
/// free, which is worse than a miss that costs one generation.
const SIMILARITY_THRESHOLD: f64 = 0.9;

/// Set of character trigrams — the unit of the similarity metric below.
fn trigram_set(s: &str) -> std::collections::HashSet<String> {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() < 3 {
        return std::iter::once(s.to_string()).collect();
    }
    (0..chars.len() - 2)
        .map(|i| chars[i..i + 3].iter().collect())
        .collect()
}

/// Char-trigram Jaccard similarity in [0, 1] between two normalized
/// questions. Not embedding-grade, but dependency-free, fast at 256 keys,
/// and enough to catch paraphrases that differ by a word or two.
fn similarity(a: &str, b: &str) -> f64 {
    let (ta, tb) = (trigram_set(a), trigram_set(b));
    let inter = ta.intersection(&tb).count();
    let union = ta.len() + tb.len() - inter;
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

/// Exact match first, then the semantic layer: the most-similar stored key
/// at or above `SIMILARITY_THRESHOLD`. Returns the hit plus a human reason
/// ("repeated question" vs "similar question").
fn lookup_cache<'a>(
    cache: &'a std::collections::HashMap<String, (String, usize, f64)>,
    key: &str,
) -> Option<(&'a (String, usize, f64), &'static str)> {
    if let Some(hit) = cache.get(key) {
        return Some((hit, "repeated question"));
    }
    cache
        .iter()
        .filter(|(k, _)| similarity(k, key) >= SIMILARITY_THRESHOLD)
        .max_by(|a, b| similarity(a.0, key).total_cmp(&similarity(b.0, key)))
        .map(|(_, hit)| (hit, "similar question"))
}

/// First cloud provider (in fallback order) with an API key configured —
/// the candidate for refining a local draft. None → refine is silently
/// unavailable (nothing to suggest).
fn pick_refine_provider(config: &Config) -> Option<String> {
    config
        .routing
        .cloud_fallback_order
        .iter()
        .map(|p| p.trim().to_lowercase())
        .find(|p| match p.as_str() {
            "groq" => !config.providers.groq.is_empty(),
            "gemini" => !config.providers.gemini.is_empty(),
            "hf" | "huggingface" => !config.providers.hf.is_empty(),
            "bazaarlink" | "bz" => !config.providers.bazaarlink.is_empty(),
            _ => false,
        })
}

/// Single dispatch path for every provider, local or cloud — both TUI mode
/// (via `rt_handle.block_on`) and one-shot `--prompt` mode (via a direct
/// `.await`, already inside a runtime) call through here. Local is just
/// another `InferenceProvider` now, not a specially-cased branch: `local`
/// carries the persistent engine/KV-cache state across calls, while cloud
/// providers are cheap to construct fresh each time from the current config
/// (so a `/settings` key change takes effect on the very next message).
async fn dispatch_provider(
    provider: &str,
    messages: &[ChatTurn],
    config: &Config,
    local: &mut LocalProvider,
    mut on_token: impl FnMut(&str) -> bool + Send,
) -> Result<(ProviderResponse, Option<buzz_core::budget::Reservation>), Box<dyn Error + Send + Sync>>
{
    // Cost estimation and the sensitivity audit both need the full outgoing
    // payload — a cloud provider receives the whole conversation, not just
    // the latest message.
    let outgoing = render_conversation(messages);

    // Redact-and-restore: for cloud providers, typed sensitive entities are
    // replaced with placeholders ([EMAIL_1], [SSN_1], …) before anything
    // leaves the machine, and the real values are restored into the reply
    // locally. The mapping table never crosses the network boundary.
    let mut send: Vec<ChatTurn> = messages.to_vec();
    let mut mapping: Vec<Redaction> = Vec::new();
    if provider != "local" && config.routing.redact_before_cloud {
        if let Some(outcome) = redact_messages(messages) {
            send = outcome.messages;
            mapping = outcome.mapping;
            // \r\n (not println!) — in the TUI this prints while raw mode
            // is on for the abort watcher, and a bare \n would not return
            // the cursor to column 0.
            print!(
                "{}\r\n",
                theme::dim(&format!(
                    "[redacted] {} sensitive item(s) replaced with placeholders before sending to {provider}; restored locally after the reply",
                    outcome.redacted_count
                ))
            );
        }
    }

    match provider {
        "local" => local
            .generate(messages, &mut on_token)
            .await
            .map(|resp| (resp, None)),
        "groq" => {
            let key = require_key(&config.providers.groq, "groq_api_key")?;
            let reservation = reserve_budget(config, RouteProvider::Groq, &outgoing)?;
            match GroqProvider::new(key.to_string(), None)
                .generate(&send, &mut on_token)
                .await
            {
                Ok(resp) => Ok((restore(resp, &mapping), reservation)),
                Err(e) => {
                    buzz_core::budget::release(reservation);
                    Err(e)
                }
            }
        }
        "gemini" => {
            let key = require_key(&config.providers.gemini, "gemini_api_key")?;
            let reservation = reserve_budget(config, RouteProvider::Gemini, &outgoing)?;
            match GeminiProvider::new(key.to_string(), None)
                .generate(&send, &mut on_token)
                .await
            {
                Ok(resp) => Ok((restore(resp, &mapping), reservation)),
                Err(e) => {
                    buzz_core::budget::release(reservation);
                    Err(e)
                }
            }
        }

        "huggingface" | "hf" => {
            let key = require_key(&config.providers.hf, "hf_api_key")?;
            let reservation = reserve_budget(config, RouteProvider::HuggingFace, &outgoing)?;
            match HuggingFaceProvider::new(key.to_string(), None)
                .generate(&send, &mut on_token)
                .await
            {
                Ok(resp) => Ok((restore(resp, &mapping), reservation)),
                Err(e) => {
                    buzz_core::budget::release(reservation);
                    Err(e)
                }
            }
        }
        "bazaarlink" | "bz" => {
            let key = require_key(&config.providers.bazaarlink, "bazaarlink_api_key")?;
            let reservation = reserve_budget(config, RouteProvider::BazaarLink, &outgoing)?;
            match BazaarLinkProvider::new(key.to_string(), None)
                .generate(&send, &mut on_token)
                .await
            {
                Ok(resp) => Ok((restore(resp, &mapping), reservation)),
                Err(e) => {
                    buzz_core::budget::release(reservation);
                    Err(e)
                }
            }
        }
        other => Err(format!("Unknown provider: {other}").into()),
    }
}

/// Restore real values into a cloud reply using the redaction mapping.
/// No-op when nothing was redacted (empty mapping), so the local path and
/// unredacted cloud path pay nothing.
fn restore(resp: ProviderResponse, mapping: &[Redaction]) -> ProviderResponse {
    if mapping.is_empty() {
        return resp;
    }
    ProviderResponse {
        content: restore_text(&resp.content, mapping),
        ..resp
    }
}

/// Auto-routed dispatch: tries the router's chosen provider, then walks the
/// rest of `cloud_fallback_order` (previously only index [0] was ever
/// consulted — the rest of the list was decorative), then falls back to
/// local as a guaranteed last resort so an auto-routed request never just
/// fails outright. Returns the provider name that actually served the
/// response, which may differ from `initial`.
///
/// Not used for explicit `/provider <name>` overrides — a user who names a
/// provider directly gets exactly that provider (or a clear error), never a
/// silent substitute they didn't ask for.
async fn dispatch_with_fallback(
    initial: &str,
    fallback_order: &[String],
    messages: &[ChatTurn],
    config: &Config,
    local: &mut LocalProvider,
    mut on_token: impl FnMut(&str) -> bool + Send,
) -> (
    String,
    Result<
        (ProviderResponse, Option<buzz_core::budget::Reservation>),
        Box<dyn Error + Send + Sync>,
    >,
) {
    let mut attempts: Vec<String> = vec![initial.to_string()];
    for raw in fallback_order {
        let canonical = raw
            .trim()
            .to_lowercase()
            .parse::<RouteProvider>()
            .map(|p| p.as_str().to_string())
            .unwrap_or_else(|_| raw.trim().to_lowercase());
        if !attempts.contains(&canonical) {
            attempts.push(canonical);
        }
    }
    if !attempts.iter().any(|p| p == "local") {
        attempts.push("local".to_string());
    }

    let mut last_result = None;
    for provider in &attempts {
        let result = dispatch_provider(provider, messages, config, local, &mut on_token).await;
        let succeeded = result.is_ok();
        last_result = Some((provider.clone(), result));
        if succeeded {
            break;
        }
    }
    last_result.expect("attempts always has at least one entry (initial)")
}

/// Idempotent terminal restore. Safe to call multiple times; errors ignored.
fn restore_terminal() {
    let _ = crossterm::terminal::disable_raw_mode();
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::terminal::LeaveAlternateScreen,
        crossterm::event::DisableMouseCapture
    );
}

/// Restores the terminal on panic, not just on the happy-path teardown at
/// the end of run_tui_mode.
fn install_panic_restore() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal();
        prev(info);
    }));
}

/// Strip control chars from untrusted (model/provider) text before it hits
/// the terminal: keeps \n and \t, drops ESC and all other C0 + DEL.
fn sanitize_terminal_text(s: &str) -> String {
    s.chars()
        .filter(|&c| c == '\n' || c == '\t' || (c >= ' ' && c != '\u{7f}'))
        .collect()
}

fn main() -> Result<(), Box<dyn Error>> {
    banner::print_banner();
    let cli = Cli::parse();

    match cli.command {
        Some(Commands::Serve { port }) => return run_serve(port),
        Some(Commands::Audit { command }) => return run_audit_command(command),
        Some(Commands::Models { command }) => return run_models_command(command),
        None => {}
    }

    if cli.setup {
        return run_setup_wizard();
    }

    if let Some(prompt) = cli.prompt {
        let rt = tokio::runtime::Runtime::new()?;
        return rt.block_on(run_smart_cli(&prompt, cli.show_routing));
    }

    let provider = select_provider_name(&cli.provider);
    run_tui_mode(&provider, cli.show_routing)
}

/// `buzz-cli serve` — makes the deck's literal example command
/// (`buzz-cli serve -port 8787`) a real, working invocation instead of
/// something only reachable via `cargo run --bin buzz-gateway`.
///
/// This execs the `buzz-gateway` binary Cargo already builds as a
/// sibling of `buzz-cli` in the same target directory, rather than
/// calling gateway startup code directly — buzz-gateway's own Cargo.toml
/// already depends on buzz-cli (for its provider clients:
/// `buzz_cli::providers::{Groq,Gemini,...}Provider`), so buzz-cli
/// depending back on buzz-gateway would be a circular crate dependency.
/// Shelling out to the sibling binary is the straightforward way around
/// that without restructuring either crate.
///
/// On Unix this uses `exec`, which replaces this process's image outright
/// instead of spawning a child and waiting on it — same PID, no wrapper
/// process left babysitting a subprocess. That matters under systemd:
/// the unit's `Restart=on-failure` (see buzz-gateway/dist/) needs to
/// observe buzz-gateway's own exit status directly, not buzz-cli's.
fn run_serve(port: u16) -> Result<(), Box<dyn Error>> {
    let current_exe = std::env::current_exe()?;
    let gateway_bin = current_exe
        .parent()
        .ok_or("could not determine buzz-cli's own directory")?
        .join("buzz-gateway");

    if !gateway_bin.is_file() {
        return Err(format!(
            "buzz-gateway binary not found at {} — build it alongside buzz-cli \
             (`cargo build --release` from the workspace root builds both)",
            gateway_bin.display()
        )
        .into());
    }

    // buzz-gateway's own bind address (127.0.0.1) is intentionally
    // hardcoded and not configurable (see its main.rs) — only the port
    // is threaded through here, via the same env var buzz-gateway reads
    // directly when run standalone.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Only returns if exec itself fails (binary not executable, bad
        // format, etc.) — on success this process becomes buzz-gateway.
        let err = std::process::Command::new(&gateway_bin)
            .env("BUZZ_GATEWAY_PORT", port.to_string())
            .exec();
        Err(format!("failed to exec {}: {err}", gateway_bin.display()).into())
    }

    #[cfg(not(unix))]
    {
        let status = std::process::Command::new(&gateway_bin)
            .env("BUZZ_GATEWAY_PORT", port.to_string())
            .status()?;
        std::process::exit(status.code().unwrap_or(1));
    }
}

fn run_audit_command(command: AuditCommands) -> Result<(), Box<dyn Error>> {
    match command {
        AuditCommands::Export { from, to, out } => run_audit_export(&from, &to, out.as_deref()),
        AuditCommands::Verify { report, pubkey } => run_audit_verify(&report, pubkey.as_deref()),
        AuditCommands::Live => run_audit_live(),
    }
}

fn run_models_command(command: ModelsCommands) -> Result<(), Box<dyn Error>> {
    match command {
        ModelsCommands::List => {
            println!("Models available via `buzz models pull <name>`:");
            for m in models::CATALOG {
                println!("  {:<22} {} ({})", m.name, m.repo, m.file);
            }
            Ok(())
        }
        ModelsCommands::Pull { name, set } => {
            let rt = tokio::runtime::Runtime::new()?;
            rt.block_on(run_models_pull(&name, set))
        }
    }
}

async fn run_models_pull(name: &str, set: bool) -> Result<(), Box<dyn Error>> {
    let entry = models::lookup(name).ok_or_else(|| {
        format!("unknown model {name:?} — run `buzz models list` for the catalog")
    })?;
    println!("Pulling {} ({} / {})", entry.name, entry.repo, entry.file);
    let dest = models_dir();
    let (path, hash) = models::pull(entry, &dest)
        .await
        .map_err(|e| -> Box<dyn Error> { format!("download failed: {e}").into() })?;
    match entry.pinned_sha256 {
        Some(_) => println!("SHA-256 verified: {hash} (pinned)"),
        None => println!(
            "SHA-256 (not pre-pinned — recorded in {}.sha256): {hash}",
            entry.file
        ),
    }
    println!("Saved to {}", path.display());

    if set {
        let mut config = get_config().unwrap_or_default();
        config.local.model_path = path.to_string_lossy().to_string();
        if let Some(stem) = path.file_stem() {
            config.local.model_name = stem.to_string_lossy().to_string();
        }
        save_config(&config)?;
        println!(
            "Config updated: local model is now {}",
            config.local.model_path
        );
    }
    Ok(())
}

fn models_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(".buzz").join("models")
}

/// `buzz audit live` — tail the audit log through the same locked reader
/// every other consumer uses, printing each new entry as it lands.
fn run_audit_live() -> Result<(), Box<dyn Error>> {
    let config = get_config().unwrap_or_default();
    println!(
        "Tailing {} — new entries appear as they land. Ctrl+C to stop.",
        config.audit.log_path
    );
    let mut seen = buzz_core::audit::read_entries(&config.audit).len();
    loop {
        std::thread::sleep(std::time::Duration::from_millis(500));
        let entries = buzz_core::audit::read_entries(&config.audit);
        while seen < entries.len() {
            print_audit_entry(&entries[seen]);
            seen += 1;
        }
    }
}

fn print_audit_entry(entry: &buzz_core::audit::AuditEntry) {
    let ts = entry.timestamp;
    println!(
        "[{:>4}] {} | {} | in:{} out:{} | ${:.6}{}{}",
        buzz_core::audit::relative_time(buzz_core::audit::now_unix(), ts),
        entry.provider,
        entry.reason,
        entry.input_tokens,
        entry.output_tokens,
        entry.cost_usd,
        if entry.sensitivity_forced_local {
            " | FORCED LOCAL"
        } else {
            ""
        },
        if entry.budget_rejected {
            " | BUDGET REJECTED"
        } else {
            ""
        },
    );
}

/// UTC midnight of `s` (`YYYY-MM-DD`), as a unix timestamp — the
/// inclusive start of an `--from` date.
fn parse_date_start(s: &str) -> Result<u64, Box<dyn Error>> {
    let date = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|e| format!("invalid date {s:?} (expected YYYY-MM-DD): {e}"))?;
    Ok(date
        .and_hms_opt(0, 0, 0)
        .expect("00:00:00 is always a valid time")
        .and_utc()
        .timestamp() as u64)
}

/// UTC 23:59:59 of `s` (`YYYY-MM-DD`), as a unix timestamp — the
/// inclusive end of a `--to` date, so `--from 2026-01-01 --to
/// 2026-01-01` covers that whole day rather than zero seconds of it.
fn parse_date_end(s: &str) -> Result<u64, Box<dyn Error>> {
    let date = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|e| format!("invalid date {s:?} (expected YYYY-MM-DD): {e}"))?;
    Ok(date
        .and_hms_opt(23, 59, 59)
        .expect("23:59:59 is always a valid time")
        .and_utc()
        .timestamp() as u64)
}

fn run_audit_export(from: &str, to: &str, out: Option<&str>) -> Result<(), Box<dyn Error>> {
    let config = get_config().unwrap_or_default();
    let from_ts = parse_date_start(from)?;
    let to_ts = parse_date_end(to)?;
    if to_ts < from_ts {
        return Err(format!("--to {to} is before --from {from}").into());
    }

    let key_path = buzz_core::signing::default_key_path();
    let pubkey_path = buzz_core::signing::default_pubkey_path();
    // Generates the keypair on first use, exactly like the gateway's own
    // bearer token — see buzz-core/src/signing.rs's module doc for why
    // this is net-new key material, not a reuse of existing infra.
    let signing_key = buzz_core::signing::load_or_generate_key_pair(&key_path, &pubkey_path)?;

    let report = buzz_core::compliance::export(&config.audit, from_ts, to_ts, &signing_key)?;
    let json = serde_json::to_string_pretty(&report)?;

    match out {
        Some(path) => {
            std::fs::write(path, &json)?;
            eprintln!("wrote {path}");
        }
        None => println!("{json}"),
    }
    eprintln!(
        "signed by {} — public key at {}",
        report.signed_by_key_id,
        pubkey_path.display()
    );
    Ok(())
}

fn run_audit_verify(report_path: &str, pubkey_path: Option<&str>) -> Result<(), Box<dyn Error>> {
    let report_json = std::fs::read_to_string(report_path)
        .map_err(|e| format!("could not read {report_path}: {e}"))?;
    let report: buzz_core::compliance::ComplianceReport = serde_json::from_str(&report_json)
        .map_err(|e| format!("{report_path} is not a valid compliance report: {e}"))?;

    let pubkey_path = pubkey_path
        .map(std::path::PathBuf::from)
        .unwrap_or_else(buzz_core::signing::default_pubkey_path);
    let verifying_key = buzz_core::signing::load_verifying_key(&pubkey_path)?;

    match buzz_core::compliance::verify(&report, &verifying_key)? {
        true => {
            println!(
                "VALID — signature matches this report's contents (signed by {})",
                report.signed_by_key_id
            );
            Ok(())
        }
        false => {
            eprintln!("INVALID — signature does not match this report's contents (edited after signing, or wrong public key)");
            std::process::exit(1);
        }
    }
}

fn run_setup_wizard() -> Result<(), Box<dyn Error>> {
    println!("\n{}", "=".repeat(50));
    println!("  Buzz CLI Setup");
    println!("{}", "=".repeat(50));

    let mut config = Config::default();

    print!("\nGroq API key (Enter to skip): ");
    std::io::stdout().flush()?;
    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    config.providers.groq = input.trim().to_string();

    print!("Gemini API key (Enter to skip): ");
    input.clear();
    std::io::stdout().flush()?;
    std::io::stdin().read_line(&mut input)?;
    config.providers.gemini = input.trim().to_string();

    print!("HuggingFace API key (Enter to skip): ");
    input.clear();
    std::io::stdout().flush()?;
    std::io::stdin().read_line(&mut input)?;
    config.providers.hf = input.trim().to_string();

    print!("\nDaily budget USD (default $5.00): ");
    input.clear();
    std::io::stdout().flush()?;
    std::io::stdin().read_line(&mut input)?;
    config.cost.daily_budget_usd = input.trim().parse().unwrap_or(5.0);

    save_config(&config)?;

    println!(
        "\n  {}",
        theme::green("Config saved to ~/.buzz/config.toml")
    );
    println!("  Run: buzz-cli\n");

    Ok(())
}

async fn run_smart_cli(prompt: &str, show_routing: bool) -> Result<(), Box<dyn Error>> {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let path = std::path::PathBuf::from(format!("{}/.buzz/config.toml", home));
    let core_config = buzz_core::Config::load_from_file(&path).unwrap_or_default();

    let route = decide_route(prompt, &core_config.routing);

    if show_routing {
        let bar = "-".repeat(50);
        println!("\n  Smart Router Decision");
        println!("{}", bar);
        println!("  Provider: {:?}", route.provider);
        println!("  Confidence: {:.2}", route.confidence);
        println!("  Reason: {}", route.reason);
        println!("{}", bar);
    } else {
        // Always show at least this much — matching the TUI, which prints
        // "[provider] reason" on every turn with no flag needed. Without
        // this, one-shot mode gives zero visibility into why a prompt went
        // local vs. cloud unless you remember to pass --show-routing.
        println!(
            "{}",
            theme::dim(&format!("[{}] {}", route.provider.as_str(), route.reason))
        );
    }

    let bar = "-".repeat(50);
    println!("\n  Executing Request");
    println!("{}", bar);

    let mut local = LocalProvider::new(
        core_config.local.model_path.clone(),
        core_config.local.max_context_size,
    );
    let mut streamed_anything = false;
    let messages = [ChatTurn::user(prompt)];
    let (served_by, result) = dispatch_with_fallback(
        route.provider.as_str(),
        &core_config.routing.cloud_fallback_order,
        &messages,
        &core_config,
        &mut local,
        |piece| {
            streamed_anything = true;
            print!("{piece}");
            let _ = std::io::stdout().flush();
            true
        },
    )
    .await;
    if served_by != route.provider.as_str() {
        println!(
            "\n{}",
            theme::yellow(&format!(
                "[fallback] {served_by} (originally routed to {})",
                route.provider.as_str()
            ))
        );
    }

    match result {
        Ok((resp, reservation)) => {
            // Providers that stream (local always; Groq/Gemini as of this
            // session) already printed their content incrementally via
            // on_token — printing resp.content here too would duplicate it.
            // Only providers that don't stream (currently HuggingFace)
            // need it printed after the fact.
            if !streamed_anything {
                println!("{}", resp.content);
            }
            println!();
            println!("{}", bar);
            let served_provider = served_by.parse::<RouteProvider>().unwrap_or(route.provider);
            let cost =
                buzz_core::calculate_cost(resp.input_tokens, resp.output_tokens, served_provider);
            let (_, privacy_flags) = buzz_core::analyze_privacy(prompt);
            // Shared with decide_route and the gateway — one definition of
            // "this had to stay local because of sensitivity", so audit
            // numbers agree with routing behavior everywhere.
            let sensitivity_forced_local =
                buzz_core::sensitivity_forces_local(prompt, &core_config.routing);
            buzz_core::budget::commit(
                reservation,
                &core_config,
                CLI_CALLER,
                &generate_request_id(),
                &served_by,
                &route.reason,
                &privacy_flags,
                resp.input_tokens,
                resp.output_tokens,
                cost,
                sensitivity_forced_local,
            );
            println!(
                "  Tokens: {} | Cost: ${:.6} | {:.1} tok/s | {:.2}s",
                resp.input_tokens + resp.output_tokens,
                cost,
                resp.tokens_per_second(),
                resp.elapsed_ms / 1000.0
            );
        }
        Err(e) => {
            eprintln!("\n  {}", theme::red(&format!("Error: {}", e)));
            std::process::exit(1);
        }
    }

    println!();
    Ok(())
}

fn run_tui_mode(_default_provider: &str, _show_routing: bool) -> Result<(), Box<dyn Error>> {
    install_panic_restore();

    let mut config = get_config().unwrap_or_default();
    println!(
        "{} — type a message, /settings, /provider <name>, /privacy <text>, /audit, /insights, /reset, or /quit\n",
        theme::bold("Buzz")
    );

    let mut local = LocalProvider::new(
        config.local.model_path.clone(),
        config.local.max_context_size,
    );
    let mut provider_override: Option<String> = None;
    let mut total_tokens: u64 = 0;
    let mut total_spend: f64 = 0.0;
    let mut total_elapsed_ms: f64 = 0.0;
    // Exact-match reply cache for this session: repeating the same question
    // returns the earlier answer instantly instead of re-generating (or
    // re-paying for) it. Keys are normalized (case + whitespace) and the
    // cache is FIFO-capped.
    let mut cache: std::collections::HashMap<String, (String, usize, f64)> =
        std::collections::HashMap::new();
    let mut cache_order: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    // Conversation memory: every user message and assistant reply, oldest
    // first. Cloud providers are stateless, so each dispatch sends the
    // whole conversation; the local engine keeps its own KV cache and only
    // consumes the last message (see LocalProvider::generate).
    let mut history: Vec<ChatTurn> = Vec::new();

    let rt = tokio::runtime::Runtime::new()?;
    let rt_handle = rt.handle().clone();

    loop {
        print!("{} ", theme::cyan(">"));
        std::io::stdout().flush()?;
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line)? == 0 {
            break;
        }
        let input = line.trim().to_string();
        if input.is_empty() {
            continue;
        }

        if input == "/quit" || input == "/exit" {
            break;
        }
        if input == "/reset" {
            local.reset();
            total_tokens = 0;
            total_spend = 0.0;
            total_elapsed_ms = 0.0;
            cache.clear();
            cache_order.clear();
            history.clear();
            println!("Conversation reset.\n");
            continue;
        }
        if let Some(text) = input.strip_prefix("/privacy ") {
            println!("{}\n", buzz_core::get_privacy_report(text.trim()));
            continue;
        }
        if input == "/privacy" {
            println!("Usage: /privacy <text> — show what Buzz's sensitivity scan flags in a message, without sending anything anywhere.\n");
            continue;
        }
        if input == "/stats" {
            let avg_speed = if total_elapsed_ms > 0.0 {
                total_tokens as f64 / (total_elapsed_ms / 1000.0)
            } else {
                0.0
            };
            println!(
                "Stats: {total_tokens} tokens | ${total_spend:.6} spent | {:.2}s total time | {avg_speed:.1} tok/s avg\n",
                total_elapsed_ms / 1000.0
            );
            continue;
        }
        if input == "/audit" {
            print_audit(&config.audit);
            continue;
        }
        if input == "/insights" {
            // Adaptive-router view: the routing outcomes buzz already writes
            // to the audit log, finally surfaced as numbers a user can act
            // on (local-vs-cloud split, real savings, forced-local rate).
            let entries = buzz_core::audit::read_entries(&config.audit);
            let insights = compute_insights(&entries, buzz_core::audit::now_unix());
            println!(
                "Insights — computed from {} audit entries\n  Requests: {} total | {} local | {} cloud\n  Spend: ${:.6} actual | ${:.6} saved by routing local instead of cloud\n  Forced local by sensitivity: {} | Budget rejections: {}\n  Today (UTC): {} requests | ${:.6} spent\n",
                entries.len(),
                insights.total_requests,
                insights.local_requests,
                insights.cloud_requests,
                insights.spend,
                insights.saved_vs_all_cloud,
                insights.forced_local,
                insights.budget_rejected,
                insights.today_requests,
                insights.today_spend
            );
            continue;
        }
        if input == "/settings" || input == "/setup" {
            let cur = get_config().unwrap_or_default();
            println!(
                "Settings — groq: {} | gemini: {} | hf: {} | model: {} | daily budget: ${:.2} | max per-request: ${:.2}",
                mask_secret(&cur.providers.groq),
                mask_secret(&cur.providers.gemini), mask_secret(&cur.providers.hf),
                cur.local.model_path, cur.cost.daily_budget_usd, cur.cost.max_per_request_usd
            );
            println!("Change with: /settings <groq|gemini|hf|bazaarlink|model|budget|maxrequest> <value>\n");
            continue;
        }
        if let Some(rest) = input.strip_prefix("/settings ") {
            let parts: Vec<&str> = rest.splitn(2, char::is_whitespace).collect();
            if parts.len() < 2 {
                println!("Usage: /settings <groq|gemini|hf|bazaarlink|model|budget|maxrequest> <value>\n");
                continue;
            }
            let key = parts[0].to_lowercase();
            let value = parts[1].trim();
            let mut cur = get_config().unwrap_or_default();
            let result: Result<String, String> = match key.as_str() {
                "groq" => {
                    cur.providers.groq = value.to_string();
                    Ok("groq key updated".to_string())
                }
                "gemini" => {
                    cur.providers.gemini = value.to_string();
                    Ok("gemini key updated".to_string())
                }
                "hf" | "huggingface" => {
                    cur.providers.hf = value.to_string();
                    Ok("huggingface key updated".to_string())
                }
                "bazaarlink" | "bz" => {
                    cur.providers.bazaarlink = value.to_string();
                    Ok("bazaarlink key updated".to_string())
                }
                "model" => {
                    cur.local.model_path = value.to_string();
                    Ok(format!("local model path set to: {value}"))
                }
                "budget" => match value.parse::<f64>() {
                    Ok(n) => {
                        cur.cost.daily_budget_usd = n;
                        Ok(format!("daily budget set to ${n:.2}"))
                    }
                    Err(_) => Err(format!("invalid budget value: {value}")),
                },
                "maxrequest" | "max_request" | "max-request" => match value.parse::<f64>() {
                    Ok(n) => {
                        cur.cost.max_per_request_usd = n;
                        Ok(format!("max per-request cost set to ${n:.2}"))
                    }
                    Err(_) => Err(format!("invalid value: {value}")),
                },
                other => Err(format!(
                    "Unknown setting: {other}. Use groq|gemini|hf|bazaarlink|model|budget|maxrequest"
                )),
            };
            match result {
                Ok(msg) => match save_config(&cur) {
                    Ok(_) => {
                        // Apply immediately — without this, a changed key/budget/model
                        // only takes effect after restarting the session.
                        local.set_model(cur.local.model_path.clone(), cur.local.max_context_size);
                        config = cur;
                        println!("{}\n", theme::green(&msg))
                    }
                    Err(e) => {
                        println!("{}\n", theme::red(&format!("Failed to save settings: {e}")))
                    }
                },
                Err(e) => println!("{}\n", theme::red(&e)),
            }
            continue;
        }
        if let Some(rest) = input.strip_prefix("/provider ") {
            let new_p = rest.trim().to_lowercase();
            match new_p.parse::<RouteProvider>() {
                Ok(route_provider) => {
                    let picked = route_provider.as_str().to_string();
                    provider_override = Some(picked.clone());
                    println!("Next message only will use: {picked} (auto-routing resumes after)\n");
                }
                Err(_) => {
                    println!(
                        "{}\n",
                        theme::yellow(&format!(
                            "Unknown provider: {rest}. Use groq|gemini|hf|bazaarlink|local"
                        ))
                    )
                }
            }
            continue;
        }
        if input == "/provider" {
            println!("1. local");
            println!("2. cloud");
            println!("3. add new (set a key for an unconfigured provider)");
            print!("{} ", theme::cyan(">"));
            std::io::stdout().flush()?;
            let mut choice = String::new();
            if std::io::stdin().read_line(&mut choice)? == 0 {
                continue;
            }
            match choice.trim() {
                "1" => {
                    let models = list_local_models(&config.local.model_path);
                    if models.is_empty() {
                        println!("No .gguf files found next to {}\n", config.local.model_path);
                        continue;
                    }
                    for (i, m) in models.iter().enumerate() {
                        let current = m.to_str() == Some(config.local.model_path.as_str());
                        println!(
                            "  {}. {}{}",
                            i + 1,
                            m.file_name().unwrap_or_default().to_string_lossy(),
                            if current { "  (current)" } else { "" }
                        );
                    }
                    print!("{} ", theme::cyan(">"));
                    std::io::stdout().flush()?;
                    let mut pick = String::new();
                    if std::io::stdin().read_line(&mut pick)? == 0 {
                        continue;
                    }
                    match pick.trim().parse::<usize>() {
                        Ok(n) if n >= 1 && n <= models.len() => {
                            let chosen = &models[n - 1];
                            let mut cur = get_config().unwrap_or_default();
                            cur.local.model_path = chosen.to_string_lossy().to_string();
                            if let Some(stem) = chosen.file_stem() {
                                cur.local.model_name = stem.to_string_lossy().to_string();
                            }
                            match save_config(&cur) {
                                Ok(_) => {
                                    local.set_model(
                                        cur.local.model_path.clone(),
                                        cur.local.max_context_size,
                                    );
                                    println!(
                                        "{}\n",
                                        theme::green(&format!(
                                            "Local model switched to: {}",
                                            cur.local.model_path
                                        ))
                                    );
                                    config = cur;
                                }
                                Err(e) => println!(
                                    "{}\n",
                                    theme::red(&format!("Failed to save settings: {e}"))
                                ),
                            }
                        }
                        _ => println!("{}\n", theme::yellow("Cancelled — no valid selection.")),
                    }
                }
                "2" => {
                    println!("  1. groq        — {}", mask_secret(&config.providers.groq));
                    println!(
                        "  2. gemini      — {}",
                        mask_secret(&config.providers.gemini)
                    );
                    println!("  3. huggingface — {}", mask_secret(&config.providers.hf));
                    print!("{} ", theme::cyan(">"));
                    std::io::stdout().flush()?;
                    let mut pick = String::new();
                    if std::io::stdin().read_line(&mut pick)? == 0 {
                        continue;
                    }
                    let picked = match pick.trim() {
                        "1" => Some("groq"),
                        "2" => Some("gemini"),
                        "3" => Some("huggingface"),
                        "4" => Some("bazaarlink"),
                        _ => None,
                    };
                    match picked {
                        Some(p) => {
                            provider_override = Some(p.to_string());
                            println!(
                                "Next message only will use: {p} (auto-routing resumes after)\n"
                            );
                        }
                        None => println!("{}\n", theme::yellow("Cancelled — no valid selection.")),
                    }
                }
                "3" => {
                    print!("Provider to add a key for (groq|gemini|hf|bazaarlink): ");
                    std::io::stdout().flush()?;
                    let mut name = String::new();
                    if std::io::stdin().read_line(&mut name)? == 0 {
                        continue;
                    }
                    let name = name.trim().to_lowercase();
                    if !matches!(
                        name.as_str(),
                        "groq" | "gemini" | "hf" | "huggingface" | "bazaarlink" | "bz"
                    ) {
                        println!(
                            "{}\n",
                            theme::yellow(&format!(
                                "Unknown provider: {name}. Use groq|gemini|hf|bazaarlink"
                            ))
                        );
                        continue;
                    }
                    print!("API key for {name}: ");
                    std::io::stdout().flush()?;
                    let mut key = String::new();
                    if std::io::stdin().read_line(&mut key)? == 0 {
                        continue;
                    }
                    let key = key.trim().to_string();
                    let mut cur = get_config().unwrap_or_default();
                    match name.as_str() {
                        "groq" => cur.providers.groq = key,
                        "gemini" => cur.providers.gemini = key,
                        "bazaarlink" | "bz" => cur.providers.bazaarlink = key,
                        _ => cur.providers.hf = key,
                    }
                    match save_config(&cur) {
                        Ok(_) => {
                            config = cur;
                            println!("{}\n", theme::green(&format!("{name} key saved.")));
                        }
                        Err(e) => {
                            println!("{}\n", theme::red(&format!("Failed to save settings: {e}")))
                        }
                    }
                }
                other => println!("{}\n", theme::yellow(&format!("Unknown option: {other}"))),
            }
            continue;
        }

        if let Some(((cached_reply, cached_tokens, _), hit_reason)) =
            lookup_cache(&cache, &normalize_for_cache(&input))
        {
            println!("[cached] {hit_reason} — reusing earlier answer, no cost");
            println!("{cached_reply}");
            println!();
            println!("({cached_tokens} tokens · $0.000000 this reply — served from cache · {total_tokens} tokens · ${total_spend:.6} total)\n");
            history.push(ChatTurn::user(input.clone()));
            history.push(ChatTurn::assistant(cached_reply.clone()));
            continue;
        }
        // Task classification and smart routing decision
        let route_v2 = select_model_with_task(&input, config.routing.smart_routing);

        // Cloud providers are stateless, so every dispatch now sends the
        // WHOLE conversation. The current message alone may scan clean, but
        // an earlier turn that was forced local (or contains something
        // sensitive) must never ride along to a cloud provider just because
        // today's message is innocuous — so the sensitivity check covers the
        // full outgoing payload, not just the latest input.
        history.push(ChatTurn::user(input.clone()));
        // One shared definition of "sensitive" (decide_route, gateway, and
        // this check all call the same function), evaluated over the full
        // outgoing payload — an earlier turn that was forced local (or
        // contains something sensitive) must never ride along to a cloud
        // provider just because today's message is innocuous.
        let outgoing_sensitive =
            sensitivity_forces_local(&render_conversation(&history), &config.routing);
        let input_sensitive = sensitivity_forces_local(&input, &config.routing);

        let (provider, route_reason, is_override) = if let Some(p) = provider_override.take() {
            let r = format!("manual override: /provider {p}");
            (p, r, true)
        } else if outgoing_sensitive && !input_sensitive {
            (
                "local".to_string(),
                "earlier conversation contains sensitive content — keeping it local".to_string(),
                false,
            )
        } else {
            let route = decide_route(&input, &config.routing);
            (route.provider.as_str().to_string(), route.reason, false)
        };
        println!("{}", theme::dim(&format!("[{provider}] {route_reason}")));

        let mut out = std::io::stdout();
        let mut streamed_anything = false;
        // Mid-stream abort: raw mode is enabled only for the duration of
        // generation, and a watcher thread polls crossterm events (ESC or
        // Ctrl+C) setting a flag the on_token closure checks on every
        // token. Providers that stream per-token (local always; Groq and
        // Gemini as of this session) honor the flag and keep what already
        // streamed. If raw mode can't be enabled (piped input), generation
        // simply runs un-abortable, exactly as before.
        let raw_mode_ok = crossterm::terminal::enable_raw_mode().is_ok();
        let abort_flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let abort_check = abort_flag.clone();
        let stop_watcher = abort_flag.clone();
        let watcher_set = abort_flag.clone();
        let done_flag = abort_flag.clone();
        let watcher = if raw_mode_ok {
            Some(std::thread::spawn(move || {
                loop {
                    if done_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        break;
                    }
                    if let Ok(true) = crossterm::event::poll(std::time::Duration::from_millis(100))
                    {
                        if let Ok(crossterm::event::Event::Key(key)) = crossterm::event::read() {
                            let press = key.kind == crossterm::event::KeyEventKind::Press;
                            let esc = press && key.code == crossterm::event::KeyCode::Esc;
                            let ctrl_c = press
                                && key.code == crossterm::event::KeyCode::Char('c')
                                && key
                                    .modifiers
                                    .contains(crossterm::event::KeyModifiers::CONTROL);
                            if esc || ctrl_c {
                                watcher_set.store(true, std::sync::atomic::Ordering::Relaxed);
                                break;
                            }
                        }
                    }
                }
                let _ = crossterm::terminal::disable_raw_mode();
            }))
        } else {
            None
        };
        let on_token = |piece: &str| {
            if abort_check.load(std::sync::atomic::Ordering::Relaxed) {
                return false;
            }
            streamed_anything = true;
            // In raw mode the terminal does not translate \n into CRLF,
            // so streamed newlines must be expanded by hand.
            let piece = if raw_mode_ok {
                piece.replace('\n', "\r\n")
            } else {
                piece.to_string()
            };
            print!("{piece}");
            let _ = out.flush();
            !abort_check.load(std::sync::atomic::Ordering::Relaxed)
        };
        // An explicit /provider override gets exactly that provider (or a
        // clear error) — never a silent substitute. Auto-routing gets the
        // full fallback chain.
        // Track timing for adaptive routing metrics
        let start = std::time::Instant::now();
        let (served_by, result) = if is_override {
            let r = rt_handle.block_on(dispatch_provider(
                &provider, &history, &config, &mut local, on_token,
            ));
            (provider.clone(), r)
        } else {
            rt_handle.block_on(dispatch_with_fallback(
                &provider,
                &config.routing.cloud_fallback_order,
                &history,
                &config,
                &mut local,
                on_token,
            ))
        };
        let latency_ms = start.elapsed().as_millis() as u64;

        // Stop the ESC watcher (it disables raw mode on its way out), then
        // check whether it fired.
        stop_watcher.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(w) = watcher {
            let _ = w.join();
        }
        let was_aborted = abort_flag.load(std::sync::atomic::Ordering::Relaxed);
        if was_aborted {
            println!(
                "\n{}",
                theme::yellow("[aborted] generation stopped — partial reply kept")
            );
        }

        // Record outcome for future routing decisions (only for auto-routed requests)
        if !is_override {
            record_routing_outcome(
                &route_v2.model_name,
                result.is_ok() && !was_aborted,
                latency_ms,
            );
        }

        if served_by != provider {
            println!(
                "\n{}",
                theme::yellow(&format!(
                    "[fallback] {served_by} (originally routed to {provider})"
                ))
            );
        }

        match result {
            Ok((resp, reservation)) => {
                // Providers that stream (local always; Groq/Gemini as of
                // this session) already printed their content incrementally
                // via on_token — printing resp.content here too would
                // duplicate it. Only providers that don't stream (currently
                // HuggingFace) need it printed after the fact.
                if !streamed_anything {
                    println!("{}", sanitize_terminal_text(&resp.content));
                }
                println!();
                let served_provider: RouteProvider = served_by
                    .parse()
                    .expect("served_by always comes from RouteProvider::as_str() or validated /provider input");
                let cost = buzz_core::calculate_cost(
                    resp.input_tokens,
                    resp.output_tokens,
                    served_provider,
                );
                let tokens = resp.input_tokens + resp.output_tokens;
                total_tokens += tokens;
                total_spend += cost;
                total_elapsed_ms += resp.elapsed_ms;
                let (_, privacy_flags) = buzz_core::analyze_privacy(&input);
                let sensitivity_forced_local = outgoing_sensitive;
                buzz_core::budget::commit(
                    reservation,
                    &config,
                    CLI_CALLER,
                    &generate_request_id(),
                    &served_by,
                    &route_reason,
                    &privacy_flags,
                    resp.input_tokens,
                    resp.output_tokens,
                    cost,
                    sensitivity_forced_local,
                );
                let speed = resp.tokens_per_second();
                let secs = resp.elapsed_ms / 1000.0;
                println!(
                    "({tokens} tokens · ${cost:.6} this reply · {speed:.1} tok/s · {secs:.2}s · {total_tokens} tokens · ${total_spend:.6} total)\n"
                );
                let reply = sanitize_terminal_text(&resp.content);
                let cache_key = normalize_for_cache(&input);
                // An aborted reply is partial — caching it would serve a
                // truncated answer to the next similar question.
                if !was_aborted {
                    if !cache.contains_key(&cache_key) {
                        if cache_order.len() >= CACHE_MAX_ENTRIES {
                            if let Some(oldest) = cache_order.pop_front() {
                                cache.remove(&oldest);
                            }
                        }
                        cache_order.push_back(cache_key.clone());
                    }
                    cache.insert(cache_key.clone(), (reply.clone(), tokens as usize, cost));
                }
                history.push(ChatTurn::assistant(reply));

                // Local-draft → cloud-refine: a successful local answer can
                // be upgraded with one keypress. The user sees exactly what
                // would leave (the conversation so far) and decides per
                // turn — the local draft stays the fallback if refine
                // fails or is declined.
                if served_by == "local" && !was_aborted {
                    if let Some(refine_name) = pick_refine_provider(&config) {
                        print!(
                            "{} ",
                            theme::cyan(&format!("Refine this answer with {refine_name}? [y/N] "))
                        );
                        std::io::stdout().flush()?;
                        let mut answer = String::new();
                        if std::io::stdin().read_line(&mut answer)? > 0
                            && answer.trim().eq_ignore_ascii_case("y")
                        {
                            let mut refine_msgs = history.clone();
                            refine_msgs.push(ChatTurn::user(
                                "Refine and improve your previous answer. Keep every fact; output only the improved answer.",
                            ));
                            let mut streamed_refine = false;
                            let refine_result = rt_handle.block_on(dispatch_provider(
                                &refine_name,
                                &refine_msgs,
                                &config,
                                &mut local,
                                |piece| {
                                    streamed_refine = true;
                                    print!("{piece}");
                                    let _ = std::io::stdout().flush();
                                    true
                                },
                            ));
                            match refine_result {
                                Ok((refined, reservation)) => {
                                    if !streamed_refine {
                                        println!("{}", sanitize_terminal_text(&refined.content));
                                    }
                                    println!();
                                    let served_provider: RouteProvider =
                                        refine_name.parse().unwrap_or(RouteProvider::Groq);
                                    let cost = buzz_core::calculate_cost(
                                        refined.input_tokens,
                                        refined.output_tokens,
                                        served_provider,
                                    );
                                    let (_, privacy_flags) = buzz_core::analyze_privacy(&input);
                                    buzz_core::budget::commit(
                                        reservation,
                                        &config,
                                        CLI_CALLER,
                                        &generate_request_id(),
                                        &refine_name,
                                        "local draft refined with cloud",
                                        &privacy_flags,
                                        refined.input_tokens,
                                        refined.output_tokens,
                                        cost,
                                        false,
                                    );
                                    let refined_reply = sanitize_terminal_text(&refined.content);
                                    let refine_tokens =
                                        (refined.input_tokens + refined.output_tokens) as usize;
                                    history.pop();
                                    history.push(ChatTurn::assistant(refined_reply.clone()));
                                    total_tokens += refine_tokens as u64;
                                    total_spend += cost;
                                    cache.insert(cache_key, (refined_reply, refine_tokens, cost));
                                    println!(
                                        "{}",
                                        theme::green(&format!(
                                            "[refined] answer upgraded with {refine_name} (${cost:.6})"
                                        ))
                                    );
                                }
                                Err(e) => {
                                    println!(
                                        "{}",
                                        theme::yellow(&format!(
                                            "[refine] {refine_name} failed ({e}) — keeping the local draft"
                                        ))
                                    );
                                }
                            }
                        }
                    }
                }
            }
            Err(e) => {
                println!(
                    "{}\n",
                    theme::red(&format!(
                        "Error: {}",
                        sanitize_terminal_text(&format!("{e}"))
                    ))
                );
            }
        }
    }

    println!("\n  {}", theme::bold("Buzz — Session Summary"));
    println!(
        "  Tokens: {total_tokens} | Spent: ${total_spend:.6} | Time: {:.2}s\n",
        total_elapsed_ms / 1000.0
    );

    Ok(())
}

fn select_provider_name(override_opt: &Option<String>) -> String {
    override_opt
        .as_ref()
        .map(|s| s.to_lowercase())
        .or_else(|| std::env::var("PROVIDER").ok())
        .unwrap_or_else(|| "groq".to_string())
}

fn mask_secret(s: &str) -> String {
    if s.is_empty() {
        "(not set)".to_string()
    } else {
        format!("set ({} chars)", s.len())
    }
}

/// Prints the audit trail as an actual feature — a summary plus the most
/// recent requests — instead of it only existing as a JSONL file you'd
/// have to know to go find and grep yourself.
fn print_audit(config: &buzz_core::policy::AuditConfig) {
    if !config.enabled {
        println!("Audit logging is disabled (audit.enabled = false in config.toml).\n");
        return;
    }
    let summary = buzz_core::audit::summarize(config);
    if summary.total_requests == 0 {
        println!("No audit entries yet — logged at {}\n", config.log_path);
        return;
    }
    let now = buzz_core::audit::now_unix();
    let span = match (summary.earliest_timestamp, summary.latest_timestamp) {
        (Some(earliest), Some(latest)) => format!(
            "{} — {}",
            buzz_core::audit::relative_time(now, earliest),
            buzz_core::audit::relative_time(now, latest)
        ),
        _ => "unknown".to_string(),
    };
    println!("Audit — {} requests ({})", summary.total_requests, span);
    println!(
        "  Local: {} | Cloud: {} | Sensitive-flagged: {} | Total spend: ${:.6}",
        summary.local_count, summary.cloud_count, summary.sensitive_count, summary.total_cost
    );
    println!("  Log: {}", config.log_path);
    match buzz_core::audit::verify_chain(config) {
        buzz_core::audit::ChainStatus::Verified {
            chained_count,
            legacy_count,
        } => {
            if legacy_count > 0 {
                println!(
                    "  {}",
                    theme::green(&format!(
                        "Integrity: OK — {chained_count} hash-chained entries intact ({legacy_count} older entries predate chaining, unverifiable)"
                    ))
                );
            } else {
                println!(
                    "  {}",
                    theme::green(&format!(
                        "Integrity: OK — all {chained_count} entries hash-chained and intact"
                    ))
                );
            }
        }
        buzz_core::audit::ChainStatus::Broken { at_line, reason } => {
            println!(
                "  {}",
                theme::red(&format!("Integrity: BROKEN — entry {at_line}: {reason}"))
            );
        }
        buzz_core::audit::ChainStatus::Empty => {}
    }
    println!("\n  Recent:");
    for entry in buzz_core::audit::recent(config, 10) {
        let when = buzz_core::audit::relative_time(now, entry.timestamp);
        let flags = if entry.privacy_flags.is_empty() {
            String::new()
        } else {
            format!(" [{}]", entry.privacy_flags.join(", "))
        };
        println!(
            "    {:<8} [{:<10}] {} — ${:.6}{}",
            when, entry.provider, entry.reason, entry.cost_usd, flags
        );
    }
    println!();
}

/// GGUF model files sitting next to the currently configured model, sorted
/// by filename. This is the browsable list `/provider` offers instead of
/// requiring the full path via `/settings model <path>`.
fn list_local_models(current_model_path: &str) -> Vec<std::path::PathBuf> {
    let dir = std::path::Path::new(current_model_path)
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut models: Vec<std::path::PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|ext| ext.to_str()) == Some("gguf"))
        .collect();
    models.sort();
    models
}

fn save_config(config: &Config) -> Result<(), Box<dyn Error>> {
    // Always round-trip through serde (Config::save_to_file), never hand-build
    // the TOML text — a hand-rolled writer here previously dropped fields
    // (max_context_size, max_per_request_usd, log_path) that strict parsing
    // then required, which is exactly what caused the local-model-path bug.
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let path = std::path::PathBuf::from(format!("{}/.buzz/config.toml", home));
    config.save_to_file(&path)
}

fn get_config() -> Result<Config, Box<dyn Error>> {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    let path = std::path::PathBuf::from(format!("{}/.buzz/config.toml", home));
    match Config::load_from_file(&path) {
        Ok(cfg) => Ok(cfg),
        Err(e) => {
            eprintln!(
                "[buzz] warning: could not load config ({}): {}",
                path.display(),
                e
            );
            Ok(Config::default())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn similarity_is_one_for_identical_and_low_for_unrelated() {
        let a = normalize_for_cache("how do I sort a vector in rust?");
        let same = normalize_for_cache("How do I sort a vector in Rust?");
        assert_eq!(similarity(&a, &same), 1.0);
        let unrelated = normalize_for_cache("write a python web scraper");
        assert!(similarity(&a, &unrelated) < 0.3);
    }

    #[test]
    fn lookup_cache_matches_exact_then_similar() {
        let mut cache = std::collections::HashMap::new();
        let key = normalize_for_cache("what is the capital of france");
        cache.insert(key.clone(), ("Paris".to_string(), 1, 0.0));

        let (hit, reason) = lookup_cache(&cache, &key).expect("exact hit");
        assert_eq!(hit.0, "Paris");
        assert_eq!(reason, "repeated question");

        let paraphrase = normalize_for_cache("what is the capital of france?");
        let (hit, reason) = lookup_cache(&cache, &paraphrase).expect("similar hit");
        assert_eq!(hit.0, "Paris");
        assert_eq!(reason, "similar question");

        let unrelated = normalize_for_cache("explain quantum tunneling in detail");
        assert!(lookup_cache(&cache, &unrelated).is_none());
    }

    #[test]
    fn pick_refine_provider_skips_providers_without_keys() {
        let mut config = Config::default();
        config.routing.cloud_fallback_order = vec!["gemini".to_string(), "groq".to_string()];
        config.providers.gemini = String::new();
        config.providers.groq = "gsk_test".to_string();
        assert_eq!(pick_refine_provider(&config).as_deref(), Some("groq"));
        config.providers.groq = String::new();
        assert_eq!(pick_refine_provider(&config), None);
    }

    #[test]
    fn mask_secret_reports_presence_without_leaking_value() {
        assert_eq!(mask_secret(""), "(not set)");
        let masked = mask_secret("sk-supersecret");
        assert_eq!(masked, "set (14 chars)");
        assert!(!masked.contains("supersecret"));
    }

    #[test]
    fn list_local_models_finds_only_gguf_files_sorted() {
        let dir = std::env::temp_dir().join(format!(
            "buzz-model-list-test-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("z-model.gguf"), b"").unwrap();
        std::fs::write(dir.join("a-model.gguf"), b"").unwrap();
        std::fs::write(dir.join("readme.txt"), b"").unwrap();

        let current = dir.join("z-model.gguf");
        let models = list_local_models(current.to_str().unwrap());

        assert_eq!(models.len(), 2);
        assert!(models[0].to_string_lossy().contains("a-model.gguf"));
        assert!(models[1].to_string_lossy().contains("z-model.gguf"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_local_models_empty_dir_returns_empty() {
        let dir = std::env::temp_dir().join(format!(
            "buzz-model-list-empty-test-{:?}",
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let current = dir.join("nonexistent.gguf");
        let models = list_local_models(current.to_str().unwrap());
        assert!(models.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn require_key_rejects_empty_string() {
        let err = require_key("", "groq_api_key").unwrap_err();
        assert!(err.to_string().contains("No API key configured"));
        assert!(err.to_string().contains("groq_api_key"));
    }

    #[test]
    fn require_key_rejects_whitespace_only() {
        assert!(require_key("   ", "gemini_api_key").is_err());
    }

    #[test]
    fn require_key_accepts_and_returns_a_real_key() {
        let key = require_key("sk-real-value", "hf_api_key").unwrap();
        assert_eq!(key, "sk-real-value");
    }

    #[test]
    fn sanitize_terminal_text_keeps_newlines_and_tabs() {
        let out = sanitize_terminal_text("line one\nline\ttwo");
        assert_eq!(out, "line one\nline\ttwo");
    }

    #[test]
    fn sanitize_terminal_text_strips_escape_and_control_chars() {
        let out = sanitize_terminal_text("hello\x1b[31mworld\x07");
        assert_eq!(out, "hello[31mworld");
    }

    #[test]
    fn sanitize_terminal_text_leaves_plain_text_untouched() {
        let out = sanitize_terminal_text("The capital of France is Paris.");
        assert_eq!(out, "The capital of France is Paris.");
    }

    #[test]
    fn select_provider_name_uses_override_when_present() {
        let picked = select_provider_name(&Some("Gemini".to_string()));
        assert_eq!(picked, "gemini");
    }

    #[test]
    fn select_provider_name_falls_back_to_groq_when_nothing_set() {
        let prior = std::env::var("PROVIDER").ok();
        std::env::remove_var("PROVIDER");
        let picked = select_provider_name(&None);
        assert_eq!(picked, "groq");
        if let Some(v) = prior {
            std::env::set_var("PROVIDER", v);
        }
    }

    #[test]
    fn reserve_budget_allows_local_regardless_of_config() {
        let mut config = Config::default();
        config.cost.max_per_request_usd = 0.0;
        config.cost.daily_budget_usd = 0.0;
        let reservation = reserve_budget(&config, RouteProvider::Local, "anything at all")
            .expect("local is always exempt");
        assert!(reservation.is_none());
    }

    #[test]
    fn reserve_budget_blocks_when_per_request_limit_is_effectively_zero() {
        let mut config = Config::default();
        config.cost.max_per_request_usd = 0.0;
        let result = reserve_budget(&config, RouteProvider::Groq, "a normal length prompt");
        assert!(result.is_err());
        assert!(!result.unwrap_err().to_string().is_empty());
    }

    #[test]
    fn reserve_budget_allows_a_normal_prompt_under_default_limits() {
        let mut config = Config::default();
        // A dedicated temp path so this doesn't reserve against (and leak
        // an unreleased hold on) the real ~/.buzz/audit.jsonl.
        config.audit.log_path = std::env::temp_dir()
            .join(format!(
                "buzz-cli-reserve-budget-test-{:?}.jsonl",
                std::thread::current().id()
            ))
            .to_string_lossy()
            .to_string();
        let reservation = reserve_budget(&config, RouteProvider::Groq, "hi")
            .expect("a cheap prompt under default limits should reserve fine");
        assert!(reservation.is_some());
        buzz_core::budget::release(reservation);
    }
}
