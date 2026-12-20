//! Discovery and inspection of installed agent skills (especially `lumireel-video` and its
//! companion skills like `lumireel-dialogue`, `lumireel-strip`, `lumireel-publish`).

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    process::Command,
    time::SystemTime,
};

use crate::config::Services;

/// Metadata parsed from an installed skill directory containing `SKILL.md`.
#[derive(Clone, Debug, PartialEq)]
pub struct SkillInfo {
    pub name: String,
    pub description: String,
    /// Canonical directory holding `SKILL.md`.
    pub path: PathBuf,
    /// Where it was discovered (e.g. `~/.agents/skills`, `~/.claude/skills`).
    pub sources: Vec<String>,
    /// Genre titles parsed from `references/genres.md`, when present.
    pub genres: Vec<String>,
    /// Script file names found under `scripts/`.
    pub scripts: Vec<String>,
    /// Last modification time of `SKILL.md`.
    pub modified: Option<SystemTime>,
    /// Optional git short commit hash if the skill lives in a git checkout.
    pub git_rev: Option<String>,
}

impl SkillInfo {
    pub fn is_video_skill(&self) -> bool {
        self.name == "lumireel-video" || self.name == "lumireel-video-skill"
    }

    pub fn is_publish_skill(&self) -> bool {
        self.name == "lumireel-publish"
    }

    pub fn is_ecosystem(&self) -> bool {
        self.name.starts_with("lumireel-")
            || matches!(self.name.as_str(), "ego-browser" | "sculta")
    }
}

/// Snapshot of installed skills and local environment readiness for automated video production.
#[derive(Clone, Debug, Default)]
pub struct SkillInventory {
    pub video_skill: Option<SkillInfo>,
    pub publish_skill: Option<SkillInfo>,
    pub ego_browser: Option<SkillInfo>,
    /// Other lumireel ecosystem skills (`lumireel-dialogue`, `lumireel-strip`, `sculta`, ...).
    pub companions: Vec<SkillInfo>,
    /// Non-lumireel skills discovered in the same directories.
    pub others: Vec<SkillInfo>,
    pub ffmpeg_ok: bool,
    pub ffprobe_ok: bool,
    pub speech_ready: bool,
    pub image_ready: bool,
    pub video_ready: bool,
    pub scanned_roots: Vec<PathBuf>,
}

impl SkillInventory {
    /// Scan all default skill roots for the current user and check local tools/services.
    pub fn scan(services: &Services) -> Self {
        let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
        let mut inventory = Self::scan_roots(&default_skill_roots(&home), services);
        inventory.ffmpeg_ok = command_available("ffmpeg", &["-version"]);
        inventory.ffprobe_ok = command_available("ffprobe", &["-version"]);
        inventory
    }

    /// Scan an explicit list of `(label, directory)` roots (used directly by tests).
    pub fn scan_roots(roots: &[(String, PathBuf)], services: &Services) -> Self {
        let mut by_canonical: Vec<(PathBuf, SkillInfo)> = Vec::new();
        let mut scanned_roots = Vec::new();

        for (label, root) in roots {
            if !root.is_dir() {
                continue;
            }
            scanned_roots.push(root.clone());
            let Ok(entries) = fs::read_dir(root) else {
                continue;
            };
            for entry in entries.flatten() {
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let skill_md = dir.join("SKILL.md");
                if !skill_md.is_file() {
                    continue;
                }
                let canonical = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
                if let Some((_, existing)) = by_canonical.iter_mut().find(|(c, _)| c == &canonical)
                {
                    if !existing.sources.contains(label) {
                        existing.sources.push(label.clone());
                    }
                    continue;
                }
                if let Some(info) = read_skill(&canonical, label) {
                    by_canonical.push((canonical, info));
                }
            }
        }

        let mut video_skill = None;
        let mut publish_skill = None;
        let mut ego_browser = None;
        let mut companions = Vec::new();
        let mut others = Vec::new();

        for (_, info) in by_canonical {
            if info.is_video_skill() && video_skill.is_none() {
                video_skill = Some(info);
            } else if info.is_publish_skill() && publish_skill.is_none() {
                publish_skill = Some(info);
            } else if info.name == "ego-browser" && ego_browser.is_none() {
                ego_browser = Some(info);
            } else if info.is_ecosystem() {
                companions.push(info);
            } else {
                others.push(info);
            }
        }
        companions.sort_by(|a, b| a.name.cmp(&b.name));
        others.sort_by(|a, b| a.name.cmp(&b.name));

        Self {
            video_skill,
            publish_skill,
            ego_browser,
            companions,
            others,
            ffmpeg_ok: false,
            ffprobe_ok: false,
            speech_ready: !services.speech.is_empty(),
            image_ready: !services.image.is_empty(),
            video_ready: !services.video.is_empty(),
            scanned_roots,
        }
    }

    /// All discovered skills in display order (primary video skill, publish skill, companions, others).
    pub fn all_skills(&self) -> Vec<&SkillInfo> {
        let mut out = Vec::new();
        if let Some(s) = &self.video_skill {
            out.push(s);
        }
        if let Some(s) = &self.publish_skill {
            out.push(s);
        }
        if let Some(s) = &self.ego_browser {
            out.push(s);
        }
        out.extend(self.companions.iter());
        out.extend(self.others.iter());
        out
    }

    /// Names of video-making skills available for tasks (`lumireel-video` first).
    pub fn video_skill_names(&self) -> Vec<String> {
        let mut names = Vec::new();
        if let Some(s) = &self.video_skill {
            names.push(s.name.clone());
        } else {
            names.push("lumireel-video".to_string());
        }
        for skill in &self.companions {
            if skill.name.starts_with("lumireel-") && !skill.is_publish_skill() {
                names.push(skill.name.clone());
            }
        }
        names
    }
}

/// Standard directories where supported coding agents install skills.
pub fn default_skill_roots(home: &Path) -> Vec<(String, PathBuf)> {
    let candidates = [
        ("~/.agents/skills", home.join(".agents").join("skills")),
        ("~/.claude/skills", home.join(".claude").join("skills")),
        ("~/.codex/skills", home.join(".codex").join("skills")),
        (
            "~/.pi/agent/skills",
            home.join(".pi").join("agent").join("skills"),
        ),
        (
            "~/.config/opencode/skills",
            home.join(".config").join("opencode").join("skills"),
        ),
        (
            "~/.gemini/antigravity-cli/skills",
            home.join(".gemini").join("antigravity-cli").join("skills"),
        ),
    ];
    let mut seen = HashSet::new();
    candidates
        .into_iter()
        .filter(|(_, path)| seen.insert(path.clone()))
        .map(|(label, path)| (label.to_string(), path))
        .collect()
}

fn read_skill(dir: &Path, source: &str) -> Option<SkillInfo> {
    let skill_md = dir.join("SKILL.md");
    let text = fs::read_to_string(&skill_md).ok()?;
    let (fm_name, fm_desc) = parse_frontmatter(&text);
    let fallback_name = dir
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let name = fm_name.filter(|s| !s.is_empty()).unwrap_or(fallback_name);
    let description = fm_desc.unwrap_or_default();

    let genres = parse_genres(&dir.join("references").join("genres.md"));
    let scripts = list_scripts(&dir.join("scripts"));
    let modified = skill_md.metadata().and_then(|m| m.modified()).ok();
    let git_rev = git_short_rev(dir);

    Some(SkillInfo {
        name,
        description,
        path: dir.to_path_buf(),
        sources: vec![source.to_string()],
        genres,
        scripts,
        modified,
        git_rev,
    })
}

/// Extract `name` and `description` from a YAML frontmatter block delimited by `---`.
pub fn parse_frontmatter(text: &str) -> (Option<String>, Option<String>) {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return (None, None);
    };
    if first.trim() != "---" {
        return (None, None);
    }

    let mut name = None;
    let mut description = None;
    let mut active_multiline: Option<&str> = None;
    let mut multiline_buf = Vec::new();

    for line in lines {
        if line.trim() == "---" {
            break;
        }
        if let Some(key) = active_multiline {
            if line.starts_with(' ') || line.starts_with('\t') || line.trim().is_empty() {
                multiline_buf.push(line.trim());
                continue;
            }
            let joined = multiline_buf.join(" ").trim().to_string();
            if key == "description" {
                description = Some(joined);
            } else if key == "name" {
                name = Some(joined);
            }
            active_multiline = None;
            multiline_buf.clear();
        }
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        if matches!(key, "name" | "description") {
            if matches!(val, "|" | ">" | "|-" | ">-") {
                active_multiline = Some(key);
                multiline_buf.clear();
            } else {
                let unquoted = strip_quotes(val);
                if key == "name" {
                    name = Some(unquoted);
                } else {
                    description = Some(unquoted);
                }
            }
        }
    }

    if let Some(key) = active_multiline {
        let joined = multiline_buf.join(" ").trim().to_string();
        if key == "description" {
            description = Some(joined);
        } else if key == "name" {
            name = Some(joined);
        }
    }
    (name, description)
}

fn strip_quotes(val: &str) -> String {
    let trimmed = val.trim();
    if trimmed.len() >= 2
        && ((trimmed.starts_with('"') && trimmed.ends_with('"'))
            || (trimmed.starts_with('\'') && trimmed.ends_with('\'')))
    {
        trimmed[1..trimmed.len() - 1].to_string()
    } else {
        trimmed.to_string()
    }
}

/// Extract top-level genre headings (`## 1. ...` or `## ...`) from `references/genres.md`.
fn parse_genres(path: &Path) -> Vec<String> {
    let Ok(text) = fs::read_to_string(path) else {
        return Vec::new();
    };
    let mut genres = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(heading) = trimmed.strip_prefix("## ") {
            let heading = heading.trim();
            // Strip leading numbering like `1. ` or `§1 `.
            let cleaned = heading
                .trim_start_matches('§')
                .trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == '、')
                .trim();
            if !cleaned.is_empty() && !cleaned.starts_with("Finding") {
                genres.push(cleaned.to_string());
            }
        }
    }
    genres
}

fn list_scripts(dir: &Path) -> Vec<String> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = entries
        .flatten()
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|name| !name.starts_with('.'))
        .collect();
    out.sort();
    out
}

fn git_short_rev(dir: &Path) -> Option<String> {
    // Only probe when a `.git` folder exists in or above the skill directory.
    let mut cur = Some(dir);
    let mut has_git = false;
    while let Some(p) = cur {
        if p.join(".git").exists() {
            has_git = true;
            break;
        }
        cur = p.parent();
    }
    if !has_git {
        return None;
    }
    let output = Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(dir)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let rev = String::from_utf8_lossy(&output.stdout).trim().to_string();
    (!rev.is_empty()).then_some(rev)
}

/// Primary directory where agent skills are installed by default.
pub fn primary_install_dir() -> PathBuf {
    let home = dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"));
    home.join(".agents").join("skills")
}

fn command_available(bin: &str, args: &[&str]) -> bool {
    Command::new(bin)
        .args(args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_inline_and_multiline_frontmatter() {
        let md = "---\nname: lumireel-video\ndescription: \"Plan and make short videos\"\n---\n# Body\n";
        let (name, desc) = parse_frontmatter(md);
        assert_eq!(name.as_deref(), Some("lumireel-video"));
        assert_eq!(desc.as_deref(), Some("Plan and make short videos"));

        let multi = "---\nname: demo\ndescription: >\n  Line one\n  line two.\n---\n";
        let (name, desc) = parse_frontmatter(multi);
        assert_eq!(name.as_deref(), Some("demo"));
        assert_eq!(desc.as_deref(), Some("Line one line two."));
    }

    #[test]
    fn scans_and_classifies_skills_without_duplicates() {
        let root = std::env::temp_dir().join(format!("lumireel-skills-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let skills_a = root.join("a");
        let vid = skills_a.join("lumireel-video");
        fs::create_dir_all(vid.join("references")).unwrap();
        fs::create_dir_all(vid.join("scripts")).unwrap();
        fs::write(
            vid.join("SKILL.md"),
            "---\nname: lumireel-video\ndescription: Make short videos\n---\n",
        )
        .unwrap();
        fs::write(
            vid.join("references/genres.md"),
            "# Genres\n## 1. 泛知识科普\n## 2. 剧集/电影解说\n",
        )
        .unwrap();
        fs::write(vid.join("scripts/find_media.py"), "#!/usr/bin/env python3\n").unwrap();

        let pub_dir = skills_a.join("lumireel-publish");
        fs::create_dir_all(&pub_dir).unwrap();
        fs::write(
            pub_dir.join("SKILL.md"),
            "---\nname: lumireel-publish\ndescription: Publish videos\n---\n",
        )
        .unwrap();

        let dlg_dir = skills_a.join("lumireel-dialogue");
        fs::create_dir_all(&dlg_dir).unwrap();
        fs::write(
            dlg_dir.join("SKILL.md"),
            "---\nname: lumireel-dialogue\ndescription: Two-person dialogue\n---\n",
        )
        .unwrap();

        let inv = SkillInventory::scan_roots(
            &[
                ("~/.agents/skills".into(), skills_a.clone()),
                ("~/.claude/skills".into(), skills_a.clone()),
            ],
            &Services::default(),
        );
        let video = inv.video_skill.as_ref().expect("video skill");
        assert_eq!(video.name, "lumireel-video");
        assert_eq!(video.sources.len(), 2);
        assert_eq!(video.genres, vec!["泛知识科普", "剧集/电影解说"]);
        assert_eq!(video.scripts, vec!["find_media.py"]);
        assert!(inv.publish_skill.is_some());
        assert_eq!(inv.companions.len(), 1);
        assert_eq!(inv.companions[0].name, "lumireel-dialogue");

        let _ = fs::remove_dir_all(&root);
    }
}
