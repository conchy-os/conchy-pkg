//! Rolling-release news parsing and read-state persistence (`conchy-os/news/*.md`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

/// A single rolling-release news announcement loaded from a Markdown file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsItem {
    pub id: String,
    pub date: String,
    pub title: String,
    #[serde(default)]
    pub requires_action: bool,
    pub body: String,
}

/// Persisted set of news item IDs that the user has read or acknowledged.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewsState {
    #[serde(default)]
    pub read: BTreeSet<String>,
}

impl NewsState {
    /// Loads read-news state from disk, returning an empty state if the file does not exist.
    pub fn load(path: &Path) -> Result<Self> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)
            .with_context(|| format!("failed to read news state '{}'", path.display()))?;
        let state: Self = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in news state '{}'", path.display()))?;
        Ok(state)
    }

    /// Saves read-news state to disk, creating parent directories if needed.
    pub fn save(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create news state dir '{}'", parent.display())
            })?;
        }
        let serialized = serde_json::to_string_pretty(self)?;
        fs::write(path, format!("{serialized}\n"))
            .with_context(|| format!("failed to write news state '{}'", path.display()))?;
        Ok(())
    }

    /// Marks the given news IDs as read.
    pub fn mark_read<I, S>(&mut self, ids: I)
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        for id in ids {
            self.read.insert(id.into());
        }
    }

    /// Returns `true` if the given news item ID has already been marked as read.
    pub fn is_read(&self, id: &str) -> bool {
        self.read.contains(id)
    }
}

/// Returns the default directories searched for rolling-release news Markdown files.
pub fn default_news_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Ok(env_dir) = std::env::var("CONCHY_NEWS_DIR")
        && !env_dir.trim().is_empty()
    {
        dirs.push(PathBuf::from(env_dir));
    }
    dirs.push(PathBuf::from("/usr/share/conchy/news"));
    dirs.push(PathBuf::from("/var/cache/conchy/news"));
    dirs
}

/// Resolves the default path for storing acknowledged news item IDs.
pub fn default_state_path(is_root: bool) -> PathBuf {
    if let Ok(env_path) = std::env::var("CONCHY_NEWS_STATE")
        && !env_path.trim().is_empty()
    {
        return PathBuf::from(env_path);
    }
    if is_root {
        return PathBuf::from("/var/lib/conchy/read-news.json");
    }
    if let Ok(xdg_state) = std::env::var("XDG_STATE_HOME")
        && !xdg_state.trim().is_empty()
    {
        return PathBuf::from(xdg_state).join("conchy/read-news.json");
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| "/tmp".into());
    PathBuf::from(home).join(".local/state/conchy/read-news.json")
}

/// Parses a single Markdown news document with YAML-like frontmatter.
pub fn parse_news_markdown(id: &str, raw: &str) -> NewsItem {
    let normalized = raw.replace("\r\n", "\n");
    let mut title: Option<String> = None;
    let mut date: Option<String> = None;
    let mut requires_action = false;
    let body;

    if let Some(rest) = normalized.strip_prefix("---\n")
        && let Some(end_idx) = rest.find("\n---")
    {
        let frontmatter = &rest[..end_idx];
        let after = &rest[end_idx + 4..];
        body = after.trim_start_matches('\n').trim().to_string();

        for line in frontmatter.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, val)) = trimmed.split_once(':') {
                let k = key.trim();
                let v = strip_quotes(val.trim());
                match k {
                    "title" => title = Some(v.to_string()),
                    "date" => date = Some(v.to_string()),
                    "requires_action" => {
                        requires_action =
                            matches!(v.to_ascii_lowercase().as_str(), "true" | "yes" | "1");
                    }
                    _ => {}
                }
            }
        }
    } else {
        body = normalized.trim().to_string();
    }

    let resolved_date = date.unwrap_or_else(|| infer_date_from_id(id).unwrap_or_default());
    let resolved_title = title.unwrap_or_else(|| {
        body.lines()
            .find_map(|l| l.trim().strip_prefix("# ").map(str::to_string))
            .unwrap_or_else(|| id.to_string())
    });

    NewsItem {
        id: id.to_string(),
        date: resolved_date,
        title: resolved_title,
        requires_action,
        body,
    }
}

/// Loads all Markdown news files from the given directories, deduplicated by stem ID.
///
/// Earlier directories take precedence. Results are sorted newest-first (`date` desc, `id` desc).
pub fn load_news_from_dirs(dirs: &[PathBuf]) -> Result<Vec<NewsItem>> {
    let mut by_id: BTreeMap<String, NewsItem> = BTreeMap::new();

    for dir in dirs {
        if !dir.is_dir() {
            continue;
        }
        let entries = fs::read_dir(dir)
            .with_context(|| format!("failed to read news directory '{}'", dir.display()))?;
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
                continue;
            };
            if !ext.eq_ignore_ascii_case("md") {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if stem.eq_ignore_ascii_case("readme") {
                continue;
            }
            if by_id.contains_key(stem) {
                continue;
            }
            let raw = fs::read_to_string(&path)
                .with_context(|| format!("failed to read news file '{}'", path.display()))?;
            let item = parse_news_markdown(stem, &raw);
            by_id.insert(stem.to_string(), item);
        }
    }

    let mut items: Vec<NewsItem> = by_id.into_values().collect();
    items.sort_by(|a, b| b.date.cmp(&a.date).then_with(|| b.id.cmp(&a.id)));
    Ok(items)
}

/// Filters `items` to only those not present in `state.read`.
pub fn filter_unread(items: &[NewsItem], state: &NewsState) -> Vec<NewsItem> {
    items
        .iter()
        .filter(|item| !state.is_read(&item.id))
        .cloned()
        .collect()
}

/// Returns the subset of unread news items that require manual user action.
pub fn blocking_news(unread: &[NewsItem]) -> Vec<&NewsItem> {
    unread.iter().filter(|item| item.requires_action).collect()
}

fn strip_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn infer_date_from_id(id: &str) -> Option<String> {
    if id.len() >= 10 {
        let prefix = &id[..10];
        let bytes = prefix.as_bytes();
        if bytes[4] == b'-'
            && bytes[7] == b'-'
            && bytes[0..4].iter().all(u8::is_ascii_digit)
            && bytes[5..7].iter().all(u8::is_ascii_digit)
            && bytes[8..10].iter().all(u8::is_ascii_digit)
        {
            return Some(prefix.to_string());
        }
    }
    None
}
