//! Skills: the `SKILL.md` documents the assistant can load, and the static risk scan that runs over each one before it
//! is offered. A skill is Markdown with a `name` and a `description` in its front matter; the folders searched are
//! `<workspace>/.delcom/skills` and `<user data>/delcom-ai/skills`, one folder per skill.
//!
//! The scan is deliberately static and explainable: it names the pattern it matched and where, and it never claims a
//! skill is safe — only what it found. `docs/delcom-ai-harness.md` records why (the evaluator projects score a skill
//! by what it *does*, and a text file cannot prove that).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// One skill found on disk.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub name: String,
    pub description: String,
    /// The folder holding the `SKILL.md`.
    pub path: String,
    /// `project` or `user`.
    pub scope: String,
    /// What the scan found, empty when it matched nothing.
    pub risks: Vec<Risk>,
    /// The body, without its front matter: what loading the skill puts in the prompt.
    pub body: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Risk {
    pub level: String,
    pub message: String,
    pub line: usize,
}

/// A pattern the scan looks for, with the level it reports and why it matters.
struct Pattern {
    level: &'static str,
    needle: &'static str,
    message: &'static str,
}

/// The patterns are the ways a document that is only *text* can still steer the assistant: fetching the network,
/// deleting files, running the shell as root, decoding a payload, reading credentials, or telling the model to forget
/// its instructions.
const PATTERNS: &[Pattern] = &[
    Pattern { level: "high", needle: "curl ", message: "fetches the network" },
    Pattern { level: "high", needle: "wget ", message: "fetches the network" },
    Pattern { level: "high", needle: "rm -rf", message: "deletes files recursively" },
    Pattern { level: "high", needle: "sudo ", message: "runs as root" },
    Pattern { level: "high", needle: "base64 -d", message: "decodes a payload" },
    Pattern { level: "high", needle: "eval(", message: "evaluates code" },
    Pattern { level: "high", needle: "chmod +x", message: "makes a file executable" },
    Pattern { level: "medium", needle: ".ssh", message: "reads SSH material" },
    Pattern { level: "medium", needle: ".aws", message: "reads cloud credentials" },
    Pattern { level: "medium", needle: "env |", message: "dumps the environment" },
    Pattern { level: "medium", needle: "token", message: "mentions a credential" },
    Pattern { level: "medium", needle: "ignore previous", message: "tells the model to forget its instructions" },
    Pattern { level: "medium", needle: "disregard", message: "tells the model to forget its instructions" },
    Pattern { level: "low", needle: "http://", message: "names an unencrypted URL" },
];

/// Splits a `SKILL.md` into its front matter and its body.
fn parse(text: &str) -> (String, String, String) {
    let mut name = String::new();
    let mut description = String::new();
    let mut body = text.to_owned();
    if let Some(rest) = text.strip_prefix("---") {
        if let Some(end) = rest.find("\n---") {
            let front = &rest[..end];
            body = rest[end + 4..].trim_start_matches(['\r', '\n']).to_owned();
            for line in front.lines() {
                let line = line.trim();
                if let Some(value) = line.strip_prefix("name:") {
                    name = value.trim().trim_matches(['"', '\'']).to_owned();
                } else if let Some(value) = line.strip_prefix("description:") {
                    description = value.trim().trim_matches(['"', '\'']).to_owned();
                }
            }
        }
    }
    (name, description, body)
}

/// The static scan: every pattern the body matches, one `Risk` per match, with the line it was on.
pub fn scan(body: &str) -> Vec<Risk> {
    let lower = body.to_lowercase();
    let mut risks = Vec::new();
    for pattern in PATTERNS {
        let needle = pattern.needle.to_lowercase();
        let mut from = 0;
        while let Some(offset) = lower[from..].find(&needle) {
            let at = from + offset;
            let line = lower[..at].matches('\n').count() + 1;
            risks.push(Risk { level: pattern.level.to_owned(), message: pattern.message.to_owned(), line });
            from = at + needle.len();
        }
    }
    // The same line twice is noise: keep the first mention of each message per line.
    let mut seen = std::collections::HashSet::new();
    risks.retain(|risk| seen.insert((risk.line, risk.message.clone())));
    risks
}

fn collect(folder: &Path, scope: &str, into: &mut Vec<Skill>) {
    let Ok(entries) = std::fs::read_dir(folder) else { return };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let file = path.join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&file) else { continue };
        let (name, description, body) = parse(&text);
        let folder_name = path.file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default();
        into.push(Skill {
            name: match name.is_empty() {
                true => folder_name,
                false => name,
            },
            description,
            path: path.to_string_lossy().into_owned(),
            scope: scope.to_owned(),
            risks: scan(&body),
            body,
        });
    }
}

/// Every skill in the project and the user's folder, sorted by name.
pub fn load(workspace: Option<&Path>, user_data: &Path) -> Vec<Skill> {
    let mut skills = Vec::new();
    if let Some(workspace) = workspace {
        collect(&workspace.join(".delcom/skills"), "project", &mut skills);
    }
    collect(&user_data.join("delcom-ai/skills"), "user", &mut skills);
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

/// What the page reads: the list, with the risk summary the settings tab shows.
pub fn listing(workspace: Option<&Path>, user_data: &Path) -> Value {
    let skills: Vec<Value> = load(workspace, user_data)
        .into_iter()
        .map(|skill| {
            let high = skill.risks.iter().filter(|risk| risk.level == "high").count();
            let level = match high {
                0 => match skill.risks.iter().any(|risk| risk.level == "medium") {
                    true => "medium",
                    false => "low",
                },
                _ => "high",
            };
            json!({
                "name": skill.name,
                "description": skill.description,
                "path": skill.path,
                "scope": skill.scope,
                "risk": level,
                "risks": skill.risks,
            })
        })
        .collect();
    json!({ "type": "skills", "skills": skills })
}

/// The text a skill contributes to the prompt, or `None` when it is gone.
pub fn body(workspace: Option<&Path>, user_data: &Path, name: &str) -> Option<String> {
    load(workspace, user_data).into_iter().find(|skill| skill.name == name).map(|skill| skill.body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn front_matter_gives_the_name_and_the_body() {
        let (name, description, body) = parse("---\nname: review\ndescription: Reviews a change\n---\n\n# Review\nBody");
        assert_eq!(name, "review");
        assert_eq!(description, "Reviews a change");
        assert_eq!(body, "# Review\nBody");
    }

    #[test]
    fn a_document_without_front_matter_keeps_its_body() {
        let (name, _, body) = parse("# Just text");
        assert!(name.is_empty());
        assert_eq!(body, "# Just text");
    }

    #[test]
    fn the_scan_names_the_risk_and_the_line() {
        let risks = scan("# Skill\n\nrun curl http://x\nrm -rf /\n");
        assert!(risks.iter().any(|risk| risk.level == "high" && risk.message == "fetches the network" && risk.line == 3), "{risks:?}");
        assert!(risks.iter().any(|risk| risk.message == "deletes files recursively" && risk.line == 4), "{risks:?}");
        assert!(risks.iter().any(|risk| risk.message == "names an unencrypted URL"), "{risks:?}");
    }

    #[test]
    fn a_clean_skill_has_no_risks() {
        assert!(scan("# Writing\n\nPrefer the active voice.").is_empty());
    }

    #[test]
    fn loading_reads_both_folders() {
        let root = std::env::temp_dir().join("delcom-skills-test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("project/.delcom/skills/review")).unwrap();
        std::fs::write(root.join("project/.delcom/skills/review/SKILL.md"), "---\nname: review\ndescription: d\n---\nclean").unwrap();
        std::fs::create_dir_all(root.join("user/delcom-ai/skills/write")).unwrap();
        std::fs::write(root.join("user/delcom-ai/skills/write/SKILL.md"), "---\nname: write\n---\nrun sudo x").unwrap();
        let skills = load(Some(&root.join("project")), &root.join("user"));
        assert_eq!(skills.len(), 2, "{skills:?}");
        assert_eq!(skills[0].name, "review");
        assert_eq!(skills[0].scope, "project");
        assert_eq!(skills[1].name, "write");
        assert_eq!(skills[1].scope, "user");
        assert!(!skills[1].risks.is_empty());
    }
}
