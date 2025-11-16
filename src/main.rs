use anyhow::{bail, Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use tempfile::NamedTempFile;

const CHANNEL_URL: &str = "https://www.youtube.com/channel/UCnKJ-ERcOd3wTpG7gA5OI_g/";

/// Simple transcript/metadata grabber helper around yt-dlp.
///
/// Example:
///   tg update ids
#[derive(Parser, Debug)]
#[command(name = "tg", version, about)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Sync IDs from channel and fetch metadata for missing ones
    Update {
        #[command(subcommand)]
        target: UpdateTarget,
    },
}

#[derive(Subcommand, Debug)]
enum UpdateTarget {
    /// Update IDs from the hardcoded channel
    Ids,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct VideoMetaRow {
    id: String,
    /// Absolute path to the .info.json (empty if not yet fetched or failed)
    metadata_path: String,
    /// RFC3339 timestamp of last attempt (empty if never tried)
    last_metadata_attempt: String,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Commands::Update { target } => match target {
            UpdateTarget::Ids => update_ids_flow(),
        },
    }
}

fn update_ids_flow() -> Result<()> {
    let base_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let data_dir = base_dir.join("data");
    let meta_dir = data_dir.join("meta");
    fs::create_dir_all(&meta_dir).context("creating meta directory")?;
    fs::create_dir_all(&data_dir).context("creating data directory")?;

    let db_path = data_dir.join("main.csv");

    println!("Using database: {}", db_path.display());
    println!("Metadata directory: {}", meta_dir.display());

    // 1. Fetch latest IDs from the channel using yt-dlp
    let ids_from_channel = fetch_channel_ids(CHANNEL_URL)?;
    println!("Found {} IDs from channel", ids_from_channel.len());

    // 2. Load existing CSV
    let mut rows = load_db(&db_path)?;
    println!("Loaded {} rows from DB", rows.len());

    // 3. Merge: ensure we have a row for every ID
    let mut map: HashMap<String, VideoMetaRow> = HashMap::new();
    for row in rows.drain(..) {
        map.insert(row.id.clone(), row);
    }

    for id in &ids_from_channel {
        map.entry(id.clone()).or_insert(VideoMetaRow {
            id: id.clone(),
            metadata_path: String::new(),
            last_metadata_attempt: String::new(),
        });
    }

    println!("DB now tracks {} IDs", map.len());

    // 4. Determine which IDs still need metadata
    //    Here: any row with empty metadata_path is considered "needs metadata".
    let mut ids_to_download: Vec<String> = map
        .values()
        .filter(|row| row.metadata_path.is_empty())
        .map(|row| row.id.clone())
        .collect();

    ids_to_download.sort();
    ids_to_download.dedup();

    if ids_to_download.is_empty() {
        println!("No IDs need metadata; nothing to do.");
        // Still save DB in case new rows were added
        let mut out_rows: Vec<VideoMetaRow> = map.into_values().collect();
        out_rows.sort_by(|a, b| a.id.cmp(&b.id));
        save_db(&db_path, &out_rows)?;
        return Ok(());
    }

    println!(
        "{} IDs need metadata (.info.json/comments/thumbnail).",
        ids_to_download.len()
    );

    // 5. Run yt-dlp on a temp batch file with those IDs
    run_metadata_download(&ids_to_download, &meta_dir)?;

    // 6. Update DB with new metadata_path + last_metadata_attempt
    let now = Utc::now().to_rfc3339();

    for id in &ids_to_download {
        if let Some(row) = map.get_mut(id) {
            row.last_metadata_attempt = now.clone();

            let info_path = meta_dir.join(format!("{id}.info.json"));
            if info_path.is_file() {
                row.metadata_path = info_path.to_string_lossy().into_owned();
            } else {
                // If the file doesn't exist, keep metadata_path empty, but we still
                // record last_metadata_attempt so we know we've tried.
                eprintln!(
                    "Warning: expected info.json not found for id {} at {}",
                    id,
                    info_path.display()
                );
            }
        }
    }

    // 7. Save DB back to CSV
    let mut out_rows: Vec<VideoMetaRow> = map.into_values().collect();
    out_rows.sort_by(|a, b| a.id.cmp(&b.id));
    save_db(&db_path, &out_rows)?;

    println!("Database updated.");
    Ok(())
}

/// Call yt-dlp to get all IDs from the given channel.
fn fetch_channel_ids(channel_url: &str) -> Result<HashSet<String>> {
    let output = Command::new("yt-dlp")
        .args([
            "--flat-playlist",
            "--print",
            "%(id)s",
            channel_url,
        ])
        .output()
        .context("failed to run yt-dlp to fetch channel IDs")?;

    if !output.status.success() {
        bail!(
            "yt-dlp failed when fetching IDs (status: {}):\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        );
    }

    let stdout = String::from_utf8(output.stdout).context("stdout not valid UTF-8")?;
    let ids: HashSet<String> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|s| s.to_string())
        .collect();

    Ok(ids)
}

/// Run yt-dlp to fetch metadata for the given IDs into `meta_dir`.
///
/// We use:
///   - --write-comments
///   - --write-info-json
///   - --write-thumbnail
///   - --skip-download
///   - -o "%(id)s.%(ext)s"
///
/// so that for each ID, the info.json ends up at:
///   meta_dir / "<ID>.info.json"
fn run_metadata_download(ids: &[String], meta_dir: &Path) -> Result<()> {
    if ids.is_empty() {
        return Ok(());
    }

    // Write a temporary batch file with full YouTube URLs.
    let mut batch = NamedTempFile::new().context("creating temp batch file")?;
    for id in ids {
        writeln!(batch, "https://www.youtube.com/watch?v={}", id)
            .with_context(|| format!("writing id {id} to batch file"))?;
    }
    let batch_path = batch.into_temp_path();
    let batch_str = batch_path.to_string_lossy().to_string();

    println!(
        "Running yt-dlp for {} IDs using batch file {}",
        ids.len(),
        batch_str
    );

    let status = Command::new("yt-dlp")
        .arg("--write-comments")
        .arg("--write-info-json")
        .arg("--write-thumbnail")
        .arg("--skip-download")
        // .arg("--quiet")
        .arg("--progress")
        .arg("--retries")
        .arg("10")
        .arg("--retry-sleep")
        .arg("5")
        .arg("--batch-file")
        .arg(&batch_str)
        .arg("--paths")
        .arg(meta_dir)
        // Use a simple template so we can compute metadata_path reliably.
        .arg("-o")
        .arg("%(id)s.%(ext)s")
        .status()
        .context("failed to run yt-dlp for metadata")?;

    if !status.success() {
        eprintln!("yt-dlp exited with status: {}", status);
        // We don't bail immediately so we can still update last_metadata_attempt,
        // but callers should check logs.
    }

    Ok(())
}

fn load_db(path: &Path) -> Result<Vec<VideoMetaRow>> {
    if !path.exists() {
        return Ok(Vec::new());
    }

    let mut rdr = csv::Reader::from_path(path).context("opening CSV DB")?;
    let mut rows = Vec::new();

    for result in rdr.deserialize() {
        let row: VideoMetaRow = result.context("parsing CSV row")?;
        rows.push(row);
    }

    Ok(rows)
}

fn save_db(path: &Path, rows: &[VideoMetaRow]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("creating parent dirs for DB")?;
    }

    let mut wtr = csv::Writer::from_path(path).context("opening CSV DB for writing")?;
    for row in rows {
        wtr.serialize(row).context("writing CSV row")?;
    }
    wtr.flush().context("flushing CSV DB")?;
    Ok(())
}
