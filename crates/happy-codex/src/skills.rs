//! `codexSkills.ts`: Codex skills (`SKILL.md` dirs) exposed as slash commands.

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const SKILL_FILE: &str = "SKILL.md";
const MAX_SKILL_SCAN_DEPTH: usize = 10;

fn walk(dir: &Path, depth: usize, resolve: &dyn Fn(&Path) -> Option<String>, out: &mut HashSet<String>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        // Dirent semantics: symlinks are neither files nor directories.
        let Ok(ft) = e.file_type() else { continue };
        let p = e.path();
        if ft.is_file() && e.file_name() == SKILL_FILE {
            if let Some(c) = resolve(&p) {
                out.insert(c);
            }
            continue;
        }
        if ft.is_dir() && depth < MAX_SKILL_SCAN_DEPTH {
            walk(&p, depth + 1, resolve, out);
        }
    }
}

fn parent_directory_skill_name(skill_file: &Path) -> Option<String> {
    let name = skill_file.parent()?.file_name()?.to_string_lossy().into_owned();
    (!name.is_empty()).then_some(name)
}

fn plugin_skill_name(root: &Path, skill_file: &Path) -> Option<String> {
    let rel = skill_file.strip_prefix(root).ok()?;
    let parts: Vec<String> = rel.components().map(|c| c.as_os_str().to_string_lossy().into_owned()).collect();
    let plugin = parts.get(1).filter(|p| !p.is_empty());
    let skill = parts.iter().position(|p| p == "skills").and_then(|i| parts.get(i + 1)).filter(|s| !s.is_empty());
    match (plugin, skill) {
        (Some(p), Some(s)) => Some(format!("{p}:{s}")),
        _ => parent_directory_skill_name(skill_file),
    }
}

fn expand_home(p: &str, home: &Path) -> PathBuf {
    if p == "~" {
        return home.to_path_buf();
    }
    match p.strip_prefix("~/") {
        Some(rest) => home.join(rest),
        None => PathBuf::from(p),
    }
}

/// Primary-strength approximation of ICU root collation (`String.prototype.localeCompare`):
/// whitespace, then punctuation/symbols in CLDR order, digits, letters case-insensitively;
/// ties broken lowercase-first, then by code point.
pub fn locale_compare(a: &str, b: &str) -> Ordering {
    const PUNCT: &str = "_-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    fn key(c: char) -> (u8, u32) {
        if c.is_whitespace() {
            return (0, c as u32);
        }
        if let Some(i) = PUNCT.find(c) {
            return (1, i as u32);
        }
        if c.is_ascii_digit() {
            return (2, c as u32);
        }
        if c.is_alphabetic() {
            return (3, c.to_lowercase().next().unwrap_or(c) as u32);
        }
        (1, 100 + c as u32)
    }
    let primary = a.chars().map(key).cmp(b.chars().map(key));
    primary.then_with(|| {
        let case = |s: &str| s.chars().map(|c| u8::from(c.is_uppercase())).collect::<Vec<_>>();
        case(a).cmp(&case(b))
    })
    .then_with(|| a.cmp(b))
}

/// `discoverCodexSkillCommands({cwd, codexHome, homeDir})`.
pub fn discover_codex_skill_commands(cwd: &Path, codex_home: Option<&str>, home: &Path) -> Vec<String> {
    let codex_home = match codex_home {
        Some(h) => h.to_owned(),
        None => std::env::var("CODEX_HOME").unwrap_or_else(|_| "~/.codex".into()),
    };
    let codex_home = expand_home(&codex_home, home);
    let mut out = HashSet::new();
    walk(&cwd.join(".agents").join("skills"), 0, &parent_directory_skill_name, &mut out);
    walk(&codex_home.join("skills"), 0, &parent_directory_skill_name, &mut out);
    let plugins = codex_home.join("plugins").join("cache");
    let root = plugins.clone();
    walk(&plugins, 0, &move |p| plugin_skill_name(&root, p), &mut out);
    let mut v: Vec<String> = out.into_iter().collect();
    v.sort_by(|a, b| locale_compare(a, b));
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_and_dedupes() {
        let t = tempfile::tempdir().unwrap();
        let (cwd, home) = (t.path().join("proj"), t.path().join("home"));
        let mk = |p: PathBuf| {
            std::fs::create_dir_all(&p).unwrap();
            std::fs::write(p.join("SKILL.md"), "x").unwrap();
        };
        mk(cwd.join(".agents/skills/project-skill"));
        mk(home.join(".codex/skills/user-skill"));
        mk(home.join(".codex/skills/.system/system-skill"));
        mk(home.join(".codex/skills/dup"));
        mk(cwd.join(".agents/skills/dup"));
        mk(home.join(".codex/plugins/cache/market/my-plugin/1.0.0/skills/plug-skill"));
        let got = discover_codex_skill_commands(&cwd, Some("~/.codex"), &home);
        assert_eq!(got, ["dup", "my-plugin:plug-skill", "project-skill", "system-skill", "user-skill"]);
    }

    #[test]
    fn collation() {
        let mut v = vec!["b", "A", "a", "_x", "a-b", "a:b", "ab", "1z", "Z"];
        v.sort_by(|a, b| locale_compare(a, b));
        assert_eq!(v, ["_x", "1z", "a", "A", "a-b", "a:b", "ab", "b", "Z"]);
    }
}
