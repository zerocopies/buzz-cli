//! `buzz models pull <name>` — resumable, checksum-reporting model
//! downloader. Kills the biggest onboarding gap: previously you needed
//! `pip install huggingface_hub` plus a manual copy into ~/.buzz/models.
//!
//! Resume: partial downloads live at `<file>.part`; a retry sends a
//! `Range: bytes=<len>-` header and continues from wherever the server
//! left off (a full 200 restarts if the server ignores ranges).
//!
//! Checksums: entries with a pinned SHA-256 are verified before the file
//! is accepted. Catalog entries without a pin report the computed hash and
//! write a `<file>.sha256` sidecar so a later pull of the same model can
//! be diffed — the pin list is meant to grow, not be skipped.

use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub struct ModelEntry {
    pub name: &'static str,
    pub repo: &'static str,
    pub file: &'static str,
    /// Pinned SHA-256 of the file, when verified. `None` means the hash is
    /// computed and reported at download time, not pre-verified.
    pub pinned_sha256: Option<&'static str>,
}

pub const CATALOG: &[ModelEntry] = &[
    ModelEntry {
        name: "qwen2.5-coder-1.5b",
        repo: "Qwen/Qwen2.5-Coder-1.5B-Instruct-GGUF",
        file: "qwen2.5-coder-1.5b-instruct-q4_k_m.gguf",
        pinned_sha256: None,
    },
    ModelEntry {
        name: "qwen2.5-1.5b",
        repo: "Qwen/Qwen2.5-1.5B-Instruct-GGUF",
        file: "qwen2.5-1.5b-instruct-q4_k_m.gguf",
        pinned_sha256: None,
    },
    ModelEntry {
        name: "llama3.2-3b",
        repo: "bartowski/Llama-3.2-3B-Instruct-GGUF",
        file: "Llama-3.2-3B-Instruct-Q4_K_M.gguf",
        pinned_sha256: None,
    },
    ModelEntry {
        name: "llama3.1-8b",
        repo: "bartowski/Meta-Llama-3.1-8B-Instruct-GGUF",
        file: "Meta-Llama-3.1-8B-Instruct-Q4_K_M.gguf",
        pinned_sha256: None,
    },
];

pub fn lookup(name: &str) -> Option<&'static ModelEntry> {
    let name = name.trim().to_lowercase();
    CATALOG.iter().find(|m| m.name == name)
}

pub fn resolve_url(entry: &ModelEntry) -> String {
    format!(
        "https://huggingface.co/{}/resolve/main/{}",
        entry.repo, entry.file
    )
}

/// Downloads (or resumes) `entry` into `dest_dir`, returning the final file
/// path and its SHA-256 (hex).
pub async fn pull(
    entry: &'static ModelEntry,
    dest_dir: &Path,
) -> Result<(PathBuf, String), Box<dyn std::error::Error + Send + Sync>> {
    std::fs::create_dir_all(dest_dir)?;
    let final_path = dest_dir.join(entry.file);
    let part_path = dest_dir.join(format!("{}.part", entry.file));

    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        // No total timeout: a 1-5GB download over a slow line is legitimate.
        .build()?;

    let resume_from = std::fs::metadata(&part_path).map(|m| m.len()).unwrap_or(0);
    let mut request = client.get(resolve_url(entry));
    if resume_from > 0 {
        request = request.header("Range", format!("bytes={resume_from}-"));
    }
    let mut response = request.send().await?;

    let resumed = resume_from > 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
    let mut file = if resumed {
        println!("  resuming from {} bytes", resume_from);
        std::fs::OpenOptions::new().append(true).open(&part_path)?
    } else {
        if resume_from > 0 {
            println!("  server ignored the range request — restarting from scratch");
        }
        std::fs::File::create(&part_path)?
    };

    let total: Option<u64> = if resumed {
        response
            .headers()
            .get(reqwest::header::CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit('/').next()?.parse().ok())
    } else {
        response.content_length()
    };

    let mut hasher = Sha256::new();
    if resumed {
        // The hash must cover the whole file, including the part already
        // on disk from the previous attempt.
        let existing = std::fs::read(&part_path)?;
        hasher.update(&existing);
    }

    let mut downloaded: u64 = 0;
    let mut next_report: u64 = 0;
    const REPORT_EVERY: u64 = 8 * 1024 * 1024;
    while let Some(chunk) = response.chunk().await? {
        hasher.update(&chunk);
        file.write_all(&chunk)?;
        downloaded += chunk.len() as u64;
        if downloaded >= next_report {
            next_report = downloaded + REPORT_EVERY;
            match total {
                Some(t) => print!(
                    "\r  {:.1} / {:.1} MB ({:.0}%)   ",
                    downloaded as f64 / 1_048_576.0,
                    t as f64 / 1_048_576.0,
                    100.0 * downloaded as f64 / t.max(1) as f64
                ),
                None => print!("\r  {:.1} MB   ", downloaded as f64 / 1_048_576.0),
            }
            let _ = std::io::stdout().flush();
        }
    }
    println!();

    let hash = format!("{:x}", hasher.finalize());

    if let Some(pinned) = entry.pinned_sha256 {
        if !hash.eq_ignore_ascii_case(pinned) {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "SHA-256 mismatch: expected {pinned}, got {hash} — download deleted"
            )
            .into());
        }
    } else {
        let sidecar = dest_dir.join(format!("{}.sha256", entry.file));
        let _ = std::fs::write(&sidecar, format!("{hash}\n"));
    }

    std::fs::rename(&part_path, &final_path)?;

    Ok((final_path, hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_names_resolve() {
        for entry in CATALOG {
            assert_eq!(
                lookup(entry.name),
                Some(entry),
                "{} should resolve",
                entry.name
            );
        }
        assert!(lookup("nope").is_none());
        assert_eq!(lookup("  Qwen2.5-Coder-1.5B "), Some(&CATALOG[0]));
    }

    #[test]
    fn urls_point_at_hf_resolve_endpoints() {
        let entry = lookup("qwen2.5-coder-1.5b").unwrap();
        assert_eq!(
            resolve_url(entry),
            "https://huggingface.co/Qwen/Qwen2.5-Coder-1.5B-Instruct-GGUF/resolve/main/qwen2.5-coder-1.5b-instruct-q4_k_m.gguf"
        );
    }
}
