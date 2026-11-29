use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};

static CWD_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();
static ENCODED_CACHE: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

pub fn resolve_project_name(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return "unknown".to_string();
    }
    let cache = CWD_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(found) = guard.get(trimmed)
    {
        return found.clone();
    }

    let path = Path::new(trimmed);
    let fallback = path
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("unknown")
        .to_string();

    let resolved = if path.is_dir() {
        resolve_git_worktree_root(path).unwrap_or_else(|| fallback.clone())
    } else {
        fallback
    };

    if let Ok(mut guard) = cache.lock() {
        if guard.len() >= 2048 {
            guard.clear();
        }
        guard.insert(trimmed.to_string(), resolved.clone());
    }
    resolved
}

fn resolve_git_worktree_root(dir: &Path) -> Option<String> {
    let out = Command::new("git")
        .args(["-C", &dir.to_string_lossy(), "worktree", "list", "--porcelain"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let first = stdout.lines().next()?;
    let main_path = first.strip_prefix("worktree ")?.trim();
    let name = Path::new(main_path).file_name()?.to_str()?;
    let stripped = name.strip_suffix(".git").unwrap_or(name);
    if stripped.is_empty() {
        None
    } else {
        Some(stripped.to_string())
    }
}

pub fn project_from_claude_encoded_path(jsonl_path: &Path, projects_dir: &Path) -> String {
    let Ok(rel) = jsonl_path.strip_prefix(projects_dir) else {
        return "unknown".to_string();
    };
    let Some(first_comp) = rel.components().next().and_then(|c| c.as_os_str().to_str()) else {
        return "unknown".to_string();
    };

    let cache = ENCODED_CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(found) = guard.get(first_comp)
    {
        return found.clone();
    }

    let truncated = first_comp.len() > 200;
    let slice: String = first_comp.chars().take(200).collect();
    let encoded = encode_claude_segment(&slice);
    let trimmed = encoded.trim_start_matches('-');
    if trimmed.is_empty() {
        return "unknown".to_string();
    }

    let root = PathBuf::from("/");
    if !truncated && !trimmed.contains("--") {
        let direct = trimmed.split('-').fold(root.clone(), |acc, p| acc.join(p));
        if direct.is_dir()
            && let Some(name) = direct.file_name().and_then(|n| n.to_str())
        {
            let ans = name.to_string();
            if let Ok(mut guard) = cache.lock() {
                guard.insert(first_comp.to_string(), ans.clone());
            }
            return ans;
        }
    }

    if let Some(found_dir) = walk_encoded_dir(&root, trimmed, truncated, 0)
        && let Some(name) = found_dir.file_name().and_then(|n| n.to_str())
    {
        let ans = name.to_string();
        if let Ok(mut guard) = cache.lock() {
            guard.insert(first_comp.to_string(), ans.clone());
        }
        return ans;
    }

    trimmed
        .rsplit('-')
        .find(|seg| !seg.is_empty())
        .unwrap_or("unknown")
        .to_string()
}

fn encode_claude_segment(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if (ch as u32) > 0xFFFF {
            out.push_str("--");
        } else {
            out.push('-');
        }
    }
    out
}

fn walk_encoded_dir(current: &Path, encoded: &str, truncated: bool, depth: usize) -> Option<PathBuf> {
    if depth > 14 {
        return None;
    }
    let rd = fs::read_dir(current).ok()?;
    let mut entries: Vec<_> = rd.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let fname = entry.file_name();
        let Some(name_str) = fname.to_str() else {
            continue;
        };
        let enc_name = encode_claude_segment(name_str);
        let is_last = encoded == enc_name || (truncated && enc_name.starts_with(encoded));
        let prefix = format!("{}-", enc_name);
        if !is_last && !encoded.starts_with(&prefix) {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if !ft.is_dir() {
            continue;
        }
        let next_path = entry.path();
        if is_last {
            return Some(next_path);
        }
        let rest = &encoded[prefix.len()..];
        if !rest.is_empty()
            && let Some(res) = walk_encoded_dir(&next_path, rest, truncated, depth + 1)
        {
            return Some(res);
        }
    }
    None
}
