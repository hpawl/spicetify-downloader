// main.rs
use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use dialoguer::{Confirm, FuzzySelect, MultiSelect, theme::ColorfulTheme};
use dotenv::dotenv;
use futures::stream::{self, StreamExt};
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::StatusCode;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderValue};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::env;
use std::path::{Path, PathBuf}; // FIX: import Path for &Path usage
use std::sync::Arc;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufWriter}; // FIX: added BufWriter
use tokio::process::Command;
use tokio::sync::Mutex;

// ---------- Tunables ----------
const REPO_CONCURRENCY: usize = 16;
const DOWNLOAD_CONCURRENCY: usize = 8;
const SELECTED_CACHE_FILENAME: &str = "downloader-selected.json";

// ---------- CLI definition ----------
#[derive(Parser)]
#[command(
    name = "spicetify-downloader",
    about = "Optimized Spicetify extension manager"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Interactive run: build catalog, pick extensions, download and register
    Run,
    /// One-shot update: check cached selection and update changed extensions
    Update,
    /// Uninstall extensions (interactive or pass filenames)
    Uninstall {
        /// Filenames to uninstall (optional). If omitted, interactive prompt will appear.
        filenames: Vec<String>,
    },
    /// Regenerate catalog JSON only
    Catalog,
}

// ---------- GitHub API response structures ----------
#[derive(Debug, Deserialize)]
struct SearchResponse {
    items: Vec<RepoItem>,
}

#[derive(Debug, Deserialize, Clone)]
struct RepoItem {
    full_name: String,
    html_url: String,
    description: Option<String>,
    stargazers_count: u32,
    updated_at: String,
    default_branch: String,
}

// ---------- Manifest structures ----------
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Manifest {
    Single(ManifestEntry),
    Multiple(Vec<ManifestEntry>),
}

#[derive(Debug, Deserialize, Clone)]
struct ManifestEntry {
    name: Option<String>,
    description: Option<String>,
    version: Option<String>,
    main: Option<String>,
}

// ---------- Our unified Extension struct ----------
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Extension {
    name: String,
    description: String,
    version: String,
    main: Option<String>,
    main_url: String,
    repo_url: String,
    stars: u32,
    updated_at: String,
}

// ---------- State for change detection ----------
#[derive(Debug, Default, Serialize, Deserialize, Clone)]
struct DownloadState {
    files: HashMap<String, FileInfo>, // key = main_url
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct FileInfo {
    hash: String,
    version: String,
}

// FIX: Cache now stores version alongside URL so `update` doesn't lose version info
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CacheEntry {
    main_url: String,
    version: String,
}

// ---------- Helper: fetch manifest.json from a repo ----------
async fn fetch_manifest(
    client: &reqwest::Client,
    full_name: &str,
    branch: &str,
) -> Result<Option<Manifest>> {
    let url = format!(
        "https://raw.githubusercontent.com/{}/{}/manifest.json",
        full_name, branch
    );
    let response = client.get(&url).send().await?;
    if response.status() == StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Ok(None);
    }
    match response.json::<Manifest>().await {
        Ok(m) => Ok(Some(m)),
        Err(_) => Ok(None),
    }
}

// ---------- Convert a repo + optional manifest into one or more Extensions ----------
fn repo_to_extensions(repo: RepoItem, manifest: Option<Manifest>) -> Vec<Extension> {
    let repo_url = repo.html_url.clone();
    let stars = repo.stargazers_count;
    let updated_at = repo.updated_at[..10].to_string(); // YYYY-MM-DD
    let branch = repo.default_branch.clone();
    let repo_desc = repo
        .description
        .clone()
        .unwrap_or_else(|| "No description".to_string());

    match manifest {
        Some(Manifest::Single(entry)) => {
            vec![build_extension(
                entry, &repo, repo_desc, stars, updated_at, branch,
            )]
        }
        Some(Manifest::Multiple(entries)) => entries
            .into_iter()
            .map(|e| {
                build_extension(
                    e,
                    &repo,
                    repo_desc.clone(),
                    stars,
                    updated_at.clone(),
                    branch.clone(),
                )
            })
            .collect(),
        None => vec![Extension {
            name: repo
                .full_name
                .split('/')
                .last()
                .unwrap_or("unknown")
                .to_string(),
            description: repo_desc,
            version: "?".to_string(),
            main: None,
            main_url: format!("https://github.com/{}", repo.full_name),
            repo_url,
            stars,
            updated_at,
        }],
    }
}

fn build_extension(
    entry: ManifestEntry,
    repo: &RepoItem,
    repo_desc: String,
    stars: u32,
    updated_at: String,
    branch: String,
) -> Extension {
    let name = entry.name.clone().unwrap_or_else(|| {
        repo.full_name
            .split('/')
            .last()
            .unwrap_or("unknown")
            .to_string()
    });
    let description = entry.description.clone().unwrap_or(repo_desc);
    let version = entry.version.clone().unwrap_or_else(|| "?".to_string());
    let main = entry.main.clone();

    let main_url = if let Some(main_path) = entry.main {
        if main_path.starts_with("http") {
            main_path
        } else {
            let normalized = main_path.replace('\\', "/");
            let normalized = normalized.strip_prefix("./").unwrap_or(&normalized);
            let normalized = normalized.strip_prefix('/').unwrap_or(normalized);
            format!(
                "https://raw.githubusercontent.com/{}/{}/{}",
                repo.full_name, branch, normalized
            )
        }
    } else {
        format!("https://github.com/{}", repo.full_name)
    };

    Extension {
        name,
        description,
        version,
        main,
        main_url,
        repo_url: repo.html_url.clone(),
        stars,
        updated_at,
    }
}

// ---------- Streamed file hashing (for existing files) ----------
// FIX: &PathBuf -> &Path (accepts more types, strictly better)
async fn stream_file_hash(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path).await?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 8 * 1024];
    loop {
        let n = file.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

// FIX: &PathBuf -> &Path + BufWriter for batched writes
async fn download_file_stream(client: &reqwest::Client, url: &str, dest: &Path) -> Result<String> {
    let resp = client.get(url).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("HTTP {}", resp.status());
    }

    let total_size = resp.content_length().unwrap_or(0);
    let pb = ProgressBar::new(total_size);
    pb.set_style(
        ProgressStyle::default_bar()
            .template("{msg} [{bar:40.cyan/blue}] {bytes}/{total_bytes} ({eta})")?
            .progress_chars("##-"),
    );

    let filename = dest.file_name().unwrap().to_string_lossy();
    pb.set_message(format!("Downloading {}", filename));

    // FIX: BufWriter batches small chunk writes instead of hitting the OS each time
    let file = fs::File::create(dest).await?;
    let mut file = BufWriter::new(file);
    let mut hasher = Sha256::new();
    let mut stream = resp.bytes_stream();

    while let Some(chunk) = stream.next().await {
        let chunk = chunk?;
        hasher.update(&chunk);
        file.write_all(&chunk).await?;
        pb.inc(chunk.len() as u64);
    }

    // Flush BufWriter before finishing
    file.flush().await?;

    pb.finish_with_message(format!("✅ {}", filename));
    Ok(format!("{:x}", hasher.finalize()))
}

// ---------- Register extension with spicetify (runs external command) ----------
async fn register_extension_with_spicetify(filenames: &[String]) -> Result<()> {
    if filenames.is_empty() {
        return Ok(());
    }

    let extensions_list = filenames.join("|");
    let mut cmd = Command::new("spicetify");
    cmd.arg("config").arg("extensions").arg(&extensions_list);

    println!(
        "Running: spicetify config extensions \"{}\"",
        extensions_list
    );
    let output = cmd.output().await?;

    println!("Exit status: {}", output.status);
    if !output.stdout.is_empty() {
        println!("stdout:\n{}", String::from_utf8_lossy(&output.stdout));
    }
    if !output.stderr.is_empty() {
        eprintln!("stderr:\n{}", String::from_utf8_lossy(&output.stderr));
    }

    if !output.status.success() {
        anyhow::bail!("spicetify config failed");
    }

    println!("✅ spicetify config updated");
    Ok(())
}

// ---------- Interactive selection helper ----------
async fn interactive_select(extensions: &[Extension]) -> Result<Vec<usize>> {
    let theme = ColorfulTheme::default();
    let mut selected = Vec::new();
    let mut remaining_indices: Vec<usize> = (0..extensions.len()).collect();

    loop {
        let labels: Vec<String> = remaining_indices
            .iter()
            .map(|&i| {
                let e = &extensions[i];
                // FIX: use .chars().take() to avoid panicking on multibyte/emoji characters
                let desc = if e.description.chars().count() > 80 {
                    let truncated: String = e.description.chars().take(77).collect();
                    format!("{}...", truncated)
                } else {
                    e.description.clone()
                };
                format!("{} — {} (⭐ {})", e.name, desc, e.stars)
            })
            .collect();

        let mut choices = labels.clone();
        choices.push("Done selecting".to_string());

        let choices_len = choices.len();

        let pick = tokio::task::spawn_blocking(move || {
            let theme = ColorfulTheme::default();
            FuzzySelect::with_theme(&theme)
                .with_prompt(
                    "Search and pick one item (type to filter). Choose 'Done selecting' when finished.",
                )
                .items(&choices)
                .default(0)
                .interact()
        })
        .await??;

        if pick == choices_len - 1 {
            break;
        }

        let chosen_idx = remaining_indices[pick];
        selected.push(chosen_idx);
        remaining_indices.retain(|&x| x != chosen_idx);

        let cont = Confirm::with_theme(&theme)
            .with_prompt("Add more? (Yes to continue selecting)")
            .default(true)
            .interact()?;
        if !cont || remaining_indices.is_empty() {
            break;
        }
    }

    // FIX: removed dead dedup block — remaining_indices.retain() already
    // guarantees no duplicates can exist in `selected`.
    Ok(selected)
}

// ---------- Selected cache helpers ----------
// FIX: cache now stores CacheEntry (url + version) instead of bare URLs
fn selected_cache_path(home: &Path) -> PathBuf {
    home.join(".config")
        .join("spicetify")
        .join(SELECTED_CACHE_FILENAME)
}

async fn write_selected_cache(home: &Path, entries: &[CacheEntry]) -> Result<()> {
    let path = selected_cache_path(home);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).await?;
    }
    let json = serde_json::to_string_pretty(entries)?;
    fs::write(&path, json).await?;
    Ok(())
}

async fn read_selected_cache(home: &Path) -> Result<Vec<CacheEntry>> {
    let path = selected_cache_path(home);
    if !path.exists() {
        return Ok(Vec::new());
    }
    let data = fs::read_to_string(&path).await?;
    let v: Vec<CacheEntry> = serde_json::from_str(&data)?;
    Ok(v)
}

// ---------- One-shot update task ----------
// FIX: takes Vec<CacheEntry> so version is preserved in state after update
async fn spawn_keep_updated_task_once(
    client: Arc<reqwest::Client>,
    selected_entries: Vec<CacheEntry>,
    ext_dir: PathBuf,
    state_arc: Arc<Mutex<DownloadState>>,
    new_state_arc: Arc<Mutex<DownloadState>>,
) -> Result<()> {
    // FIX: removed pointless `let client = client.clone()` — already owned
    stream::iter(selected_entries.into_iter())
        .map(|entry| {
            let client = client.clone();
            let ext_dir = ext_dir.clone();
            let state_arc = state_arc.clone();
            let new_state_arc = new_state_arc.clone();
            tokio::spawn(async move {
                if !entry
                    .main_url
                    .starts_with("https://raw.githubusercontent.com")
                {
                    return None::<()>;
                }
                let filename = entry.main_url.split('/').last().unwrap_or("unknown.js");
                let dest = ext_dir.join(filename);

                if dest.exists() {
                    // Drop lock before any await point to avoid holding across awaits
                    let cached_info = {
                        let state = state_arc.lock().await;
                        state.files.get(&entry.main_url).cloned()
                    };

                    if let Ok(current_hash) = stream_file_hash(&dest).await {
                        if let Some(info) = cached_info {
                            if info.hash == current_hash {
                                println!("[Up-to-date] {}", filename);
                                let mut new_state = new_state_arc.lock().await;
                                new_state.files.insert(entry.main_url.clone(), info);
                                return Some(());
                            }
                        }
                    } else {
                        eprintln!("Could not hash existing file {}", filename);
                    }
                }

                println!("[Downloading] {}", filename);
                match download_file_stream(&client, &entry.main_url, &dest).await {
                    Ok(hash) => {
                        let mut new_state = new_state_arc.lock().await;
                        // FIX: use actual version from cache entry instead of hardcoded "?"
                        new_state.files.insert(
                            entry.main_url.clone(),
                            FileInfo {
                                hash,
                                version: entry.version.clone(),
                            },
                        );
                        println!("[Saved] {}", filename);
                        Some(())
                    }
                    Err(e) => {
                        eprintln!("[Failed] {}: {}", entry.main_url, e);
                        None
                    }
                }
            })
        })
        .buffer_unordered(DOWNLOAD_CONCURRENCY)
        .for_each(|_| async {})
        .await;
    Ok(())
}

// ---------- Uninstall helper ----------
async fn uninstall_files(home: &Path, filenames: &[String]) -> Result<()> {
    let ext_dir = home.join(".config").join("spicetify").join("Extensions");
    for f in filenames {
        let path = ext_dir.join(f);
        if path.exists() {
            fs::remove_file(&path).await?;
            println!("Removed {}", f);
        } else {
            println!("File not found: {}", f);
        }
    }

    // FIX: updated to use CacheEntry
    let mut cached = read_selected_cache(home).await.unwrap_or_default();
    cached.retain(|entry| {
        let fname = entry.main_url.split('/').last().unwrap_or("");
        !filenames.iter().any(|r| r == fname)
    });
    write_selected_cache(home, &cached).await?;

    let mut remaining_files: Vec<String> = Vec::new();
    let mut dir = match fs::read_dir(&ext_dir).await {
        Ok(d) => d,
        Err(e) => {
            eprintln!("Could not read extensions dir {}: {}", ext_dir.display(), e);
            register_extension_with_spicetify(&[]).await?;
            return Ok(());
        }
    };

    while let Some(entry) = dir.next_entry().await? {
        if let Ok(name) = entry.file_name().into_string() {
            remaining_files.push(name);
        }
    }

    if !remaining_files.is_empty() {
        register_extension_with_spicetify(&remaining_files).await?;
    } else {
        register_extension_with_spicetify(&[]).await?;
    }

    Ok(())
}

// ---------- Catalog generation ----------
async fn build_catalog(client: Arc<reqwest::Client>) -> Result<Vec<Extension>> {
    println!("Fetching repositories...");
    let mut all_repos = Vec::new();
    let mut page = 1;
    let per_page = 100;

    loop {
        println!("  Page {}...", page);
        let url = format!(
            "https://api.github.com/search/repositories?q=topic:spicetify-extensions&per_page={}&page={}&sort=stars&order=desc",
            per_page, page
        );
        let response = client.get(&url).send().await?;
        if !response.status().is_success() {
            break;
        }
        let search_response: SearchResponse = response.json().await?;
        if search_response.items.is_empty() {
            break;
        }
        all_repos.extend(search_response.items);
        page += 1;
        tokio::time::sleep(tokio::time::Duration::from_millis(300)).await;
    }
    println!("Found {} repositories.", all_repos.len());

    println!("Processing repositories (parallel)...");
    let exts_vec: Vec<Extension> = stream::iter(all_repos.into_iter())
        .map(|repo| {
            let client = client.clone();
            tokio::spawn(async move {
                let manifest = fetch_manifest(&client, &repo.full_name, &repo.default_branch)
                    .await
                    .ok()
                    .flatten();
                repo_to_extensions(repo, manifest)
            })
        })
        .buffer_unordered(REPO_CONCURRENCY)
        .filter_map(|res| async move {
            match res {
                Ok(exts) => Some(exts),
                Err(e) => {
                    eprintln!("Repo task failed: {}", e);
                    None
                }
            }
        })
        .flat_map(|v| stream::iter(v))
        .collect()
        .await;

    Ok(exts_vec)
}

// ---------- Main ----------
#[tokio::main]
async fn main() -> Result<()> {
    dotenv().ok();
    let cli = Cli::parse();

    let token = env::var("GITHUB_TOKEN").ok();
    let mut headers = HeaderMap::new();
    if let Some(t) = token {
        let auth_value = format!("token {}", t);
        let mut auth_header = HeaderValue::from_str(&auth_value).expect("Invalid token format");
        auth_header.set_sensitive(true);
        headers.insert(AUTHORIZATION, auth_header);
    }
    let client = reqwest::Client::builder()
        .user_agent("spicetify-downloader")
        .default_headers(headers)
        .build()?;
    let client_arc = Arc::new(client);

    let home = dirs::home_dir().context("Could not find home directory")?;

    match cli.command {
        Commands::Catalog => {
            let exts = build_catalog(client_arc.clone()).await?;
            let catalog_path = home
                .join("spicetify-downloader")
                .join("spicetify-catalog.json");

            let json = serde_json::to_string_pretty(&exts)?;
            fs::write(&catalog_path, json).await?;
            println!("Catalog saved to {}", catalog_path.display());
            Ok(())
        }

        Commands::Run => {
            let exts = build_catalog(client_arc.clone()).await?;
            let catalog_path = home
                .join("spicetify-downloader")
                .join("spicetify-catalog.json");
            let json = serde_json::to_string_pretty(&exts)?;
            fs::write(&catalog_path, json).await?;
            println!("Catalog saved to {}", catalog_path.display());

            let selected_indices = interactive_select(&exts).await?;
            if selected_indices.is_empty() {
                println!("No extensions selected. Exiting.");
                return Ok(());
            }
            let selected_exts: Vec<Extension> = selected_indices
                .into_iter()
                .map(|i| exts[i].clone())
                .collect();

            // Build url -> version map for cache
            let version_map: HashMap<String, String> = selected_exts
                .iter()
                .map(|e| (e.main_url.clone(), e.version.clone()))
                .collect();

            let ext_dir = home.join(".config").join("spicetify").join("Extensions");
            fs::create_dir_all(&ext_dir).await?;
            println!("Extensions will be saved to: {}", ext_dir.display());

            let state_path = home
                .join("spicetify-downloader")
                .join("spicetify-state.json");
            let state: DownloadState = if state_path.exists() {
                let data = fs::read_to_string(&state_path).await?;
                serde_json::from_str(&data)?
            } else {
                DownloadState::default()
            };
            let state_arc = Arc::new(Mutex::new(state));
            let new_state_arc = Arc::new(Mutex::new(DownloadState::default()));

            println!("Downloading selected extensions...");

            let selected_main_urls: Vec<String> = stream::iter(selected_exts.clone().into_iter())
                .map(|ext| {
                    let client = client_arc.clone();
                    let ext_dir = ext_dir.clone();
                    let state_arc = state_arc.clone();
                    let new_state_arc = new_state_arc.clone();
                    tokio::spawn(async move {
                        if !ext
                            .main_url
                            .starts_with("https://raw.githubusercontent.com")
                        {
                            println!("Skipping (no raw URL): {}", ext.name);
                            return None::<String>;
                        }
                        let filename = ext.main_url.split('/').last().unwrap_or("unknown.js");
                        let dest = ext_dir.join(filename);

                        if dest.exists() {
                            // Drop lock before any await point
                            let cached_info = {
                                let state = state_arc.lock().await;
                                state.files.get(&ext.main_url).cloned()
                            };

                            match stream_file_hash(&dest).await {
                                Ok(current_hash) => {
                                    if let Some(info) = cached_info {
                                        if info.hash == current_hash {
                                            println!("[Up-to-date] {}", ext.name);
                                            let mut new_state = new_state_arc.lock().await;
                                            new_state.files.insert(ext.main_url.clone(), info);
                                            return Some(ext.main_url.clone());
                                        }
                                    }
                                }
                                Err(e) => {
                                    eprintln!("Could not hash existing file {}: {}", filename, e);
                                }
                            }
                        }

                        println!("[Downloading] {}", ext.name);
                        match download_file_stream(&client, &ext.main_url, &dest).await {
                            Ok(hash) => {
                                let mut new_state = new_state_arc.lock().await;
                                new_state.files.insert(
                                    ext.main_url.clone(),
                                    FileInfo {
                                        hash,
                                        version: ext.version.clone(),
                                    },
                                );
                                println!("[Saved] {}", ext.name);
                                Some(ext.main_url.clone())
                            }
                            Err(e) => {
                                eprintln!("[Failed] {}: {}", ext.name, e);
                                None
                            }
                        }
                    })
                })
                .buffer_unordered(DOWNLOAD_CONCURRENCY)
                .filter_map(|r| async move { r.ok().flatten() })
                .collect::<Vec<String>>()
                .await;

            // FIX: write CacheEntry (url + version) instead of bare URLs
            let cache_entries: Vec<CacheEntry> = selected_main_urls
                .iter()
                .map(|url| CacheEntry {
                    main_url: url.clone(),
                    version: version_map
                        .get(url)
                        .cloned()
                        .unwrap_or_else(|| "?".to_string()),
                })
                .collect();
            write_selected_cache(&home, &cache_entries).await?;

            {
                let new_state_guard = new_state_arc.lock().await;
                let new_state_clone = new_state_guard.clone();
                let new_json = serde_json::to_string_pretty(&new_state_clone)?;
                fs::write(
                    &home
                        .join("spicetify-downloader")
                        .join("spicetify-state.json"),
                    new_json,
                )
                .await?;
            }
            println!("State saved.");

            let filenames: Vec<String> = selected_main_urls
                .iter()
                .map(|url| url.split('/').last().unwrap_or("unknown.js").to_string())
                .collect();
            if !filenames.is_empty() {
                register_extension_with_spicetify(&filenames).await?;
                println!("Registered {} extensions with spicetify.", filenames.len());
            }

            println!(
                "\nDone. When you're ready, run `spicetify apply` to reload extensions in Spotify."
            );
            Ok(())
        }

        Commands::Update => {
            let cached = read_selected_cache(&home).await?;
            if cached.is_empty() {
                println!("No cached selection found. Run `run` to select extensions first.");
                return Ok(());
            }
            println!("Updating {} cached extensions...", cached.len());

            let ext_dir = home.join(".config").join("spicetify").join("Extensions");
            fs::create_dir_all(&ext_dir).await?;
            let state_path = home
                .join("spicetify-downloader")
                .join("spicetify-state.json");
            let state: DownloadState = if state_path.exists() {
                let data = fs::read_to_string(&state_path).await?;
                serde_json::from_str(&data)?
            } else {
                DownloadState::default()
            };
            let state_arc = Arc::new(Mutex::new(state));
            let new_state_arc = Arc::new(Mutex::new(DownloadState::default()));

            spawn_keep_updated_task_once(
                client_arc.clone(),
                cached,
                ext_dir,
                state_arc,
                new_state_arc.clone(),
            )
            .await?;

            {
                let new_state_guard = new_state_arc.lock().await;
                let new_state_clone = new_state_guard.clone();
                let new_json = serde_json::to_string_pretty(&new_state_clone)?;
                fs::write(
                    &home
                        .join("spicetify-downloader")
                        .join("spicetify-state.json"),
                    new_json,
                )
                .await?;
            }
            println!("Update complete. Run `spicetify apply` when ready.");
            Ok(())
        }

        Commands::Uninstall { filenames } => {
            let ext_dir = home.join(".config").join("spicetify").join("Extensions");
            fs::create_dir_all(&ext_dir).await?;
            let mut to_remove: Vec<String> = filenames;

            if to_remove.is_empty() {
                let mut files = Vec::new();
                let mut dir = fs::read_dir(&ext_dir).await?;
                while let Some(entry) = dir.next_entry().await? {
                    if let Ok(name) = entry.file_name().into_string() {
                        files.push(name);
                    }
                }
                if files.is_empty() {
                    println!("No installed extensions found in {}", ext_dir.display());
                    return Ok(());
                }

                let files_for_block = files.clone();
                let chosen = tokio::task::spawn_blocking(move || {
                    MultiSelect::with_theme(&ColorfulTheme::default())
                        .with_prompt("Select installed files to uninstall")
                        .items(&files_for_block)
                        .interact()
                })
                .await??;

                for idx in chosen {
                    to_remove.push(files[idx].clone());
                }
            }

            if to_remove.is_empty() {
                println!("Nothing to uninstall.");
                return Ok(());
            }

            println!("Will uninstall: {:?}", to_remove);
            if !Confirm::with_theme(&ColorfulTheme::default())
                .with_prompt("Proceed?")
                .default(false)
                .interact()?
            {
                println!("Aborted.");
                return Ok(());
            }

            uninstall_files(&home, &to_remove).await?;
            println!("Uninstall complete. Run `spicetify apply` to apply changes.");
            Ok(())
        }
    }
}
