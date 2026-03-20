# spicetify-downloader

[![forthebadge made-with-rust](http://ForTheBadge.com/images/badges/made-with-rust.svg)](https://www.rust-lang.org/)

[![Maintenance](https://img.shields.io/badge/Maintained%3F-yes-green.svg)](https://github.com/hpawl/spicetify-downloader/graphs/commit-activity)
[![GitHub license](https://img.shields.io/github/license/hpawl/spicetify-downloader)](https://github.com/hpawl/spicetify-downloader/blob/main/LICENSE)
[![made-with-rust](https://img.shields.io/badge/Made%20with-Rust-1f425f.svg)](https://www.rust-lang.org/)
[![Built for Spicetify](https://img.shields.io/badge/Built%20for-Spicetify-1DB954?logo=spotify&logoColor=white)](https://spicetify.app/)

> A fast, interactive CLI tool for discovering, downloading, and managing [Spicetify](https://spicetify.app/) extensions — straight from GitHub, no browser required.
> Made because I was frustrated with how "closed" Spicetify marketplace felt.

---

## Features

- **Auto-discovers extensions** by scraping repos tagged `spicetify-extensions` on GitHub
- **Fuzzy search** — filter through hundreds of extensions by name or description in real time
- **Smart updates** — SHA-256 hash comparison means only actually-cha`nged files get re-downloaded
- **Concurrent downloads** — fetches up to 8 files in parallel
- **Version tracking** — persists extension versions across updates so nothing gets silently wiped
- **One-command uninstall** — interactive picker or pass filenames directly

---

## AI Disclaimer

This was my **first Rust project**, and I used [Claude](https://claude.ai) and [Deepseek](https://deepseek.com) to help build and debug it. The logic, idea, and direction are mine, as well as most of the code, the AI helped me get the Rust right and catch bugs I wouldn't have caught as a beginner.

I'm being upfront about it because I think that's the honest thing to do. If you want to fork it, improve it, tear it apart, or use it as a reference, go for it, no strings attached.

---

## Requirements

- [Rust](https://rustup.rs/) (stable)
- [Spicetify](https://spicetify.app/docs/getting-started) installed and in your `PATH`
- Linux or macOS (Windows support not tested, paths are Unix-style)
- **ONLY TESTED FOR ARCH LINUX**

---

## Building

```bash
git clone https://github.com/hpawl/spicetify-downloader
cd spicetify-downloader
cargo build --release
```

The binary lands at `./target/release/spicetify-downloader`.

---

## Setup (Optional but Recommended)

Without a GitHub token you'll hit the API rate limit fast (60 req/hr unauthenticated vs 5,000/hr authenticated).

Create a `.env` file in the project root:

```env
GITHUB_TOKEN=your_token_here
```

Generate a token at [github.com/settings/tokens](https://github.com/settings/tokens) — no special scopes needed, public repos only.

---

## Usage

```
spicetify-downloader <COMMAND>
```

| Command | What it does |
|---|---|
| `run` | Full flow: builds catalog → fuzzy-pick extensions → download → register with Spicetify |
| `update` | Re-downloads your previously selected extensions if they've changed |
| `catalog` | Rebuilds and saves the extension catalog JSON without downloading anything |
| `uninstall [filenames...]` | Removes extensions. No args = interactive picker. |

After any `run`, `update`, or `uninstall`, apply changes in Spotify:

```bash
spicetify apply
```

---

## How It Works

1. Queries the GitHub Search API for repos tagged `spicetify-extensions`
2. Fetches each repo's `manifest.json` in parallel (up to 16 concurrent) to extract name, description, version, and the main JS file path
3. Presents results in a fuzzy-searchable interactive list
4. Downloads selected `.js` files into `~/.config/spicetify/Extensions/`
5. Runs `spicetify config extensions <files>` to register them
6. Saves a local state file (`~/spicetify-state.json`) with SHA-256 hashes and versions so future `update` runs only touch what's actually changed

---

## Files Written

| Path | Purpose |
|---|---|
| `~/spicetify-downloader/spicetify-catalog.json` | Full extension catalog from last `run` or `catalog` |
| `~/spicetify-downloader/spicetify-state.json` | Hash + version state for installed extensions |
| `~/.config/spicetify/downloader-selected.json` | Your cached extension selection for `update` |
| `~/.config/spicetify/Extensions/*.js` | The actual extension files |