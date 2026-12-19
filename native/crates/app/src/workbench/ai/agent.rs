//! The agent half of the chat: the project the conversation is about, the tools the model may call, and what each
//! permission lets it do. The loop that drives them lives in `mod.rs`; this file only reads, writes, lists, searches
//! and runs, inside the workspace root and nowhere else.

use std::path::{Component, Path, PathBuf};
use std::process::Command;

use serde_json::{Value, json};

/// What the user lets the assistant do in the project. Read is on from the start, write is on, execution is not: a
/// command runs code, so it stays off until the user turns it on.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Permissions {
    pub read: bool,
    pub write: bool,
    pub execute: bool,
}

impl Default for Permissions {
    fn default() -> Self {
        Permissions { read: true, write: true, execute: false }
    }
}

impl Permissions {
    pub fn any(&self) -> bool {
        self.read || self.write || self.execute
    }

    /// The sentence the assistant reads about what it may do.
    pub fn describe(&self) -> String {
        let allow = |allowed: bool, what: &str| if allowed { format!("{what}: allowed") } else { format!("{what}: NOT allowed, do not ask") };
        format!("{}\n{}\n{}", allow(self.read, "read files"), allow(self.write, "write files"), allow(self.execute, "run commands"))
    }
}

use serde::{Deserialize, Serialize};

/// The tool definitions sent with each request: only what the permissions allow.
pub fn tools_schema(permissions: Permissions) -> Value {
    let mut tools = Vec::new();
    if permissions.read {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "read_file",
                "description": "Read a file of the project. Give a path relative to the project root.",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "list_files",
                "description": "List a directory of the project (one level), with a slash after directories.",
                "parameters": { "type": "object", "properties": { "path": { "type": "string", "description": "relative path, empty for the root" } }, "required": [] }
            }
        }));
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "search",
                "description": "Search the project's text files for a substring, returning matching lines as path:line: text.",
                "parameters": { "type": "object", "properties": { "query": { "type": "string" } }, "required": ["query"] }
            }
        }));
    }
    if permissions.write {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "write_file",
                "description": "Write a file of the project, replacing it. Creates the folders it needs.",
                "parameters": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" } }, "required": ["path", "content"] }
            }
        }));
        // The task list of the work in progress, the way a harness keeps its plan visible.
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "update_todos",
                "description": "Replace this work's task list: one entry per task with its content and status (pending, in_progress, completed). Use it to plan and to report progress.",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "todos": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "content": { "type": "string" },
                                    "status": { "type": "string", "enum": ["pending", "in_progress", "completed"] }
                                },
                                "required": ["content", "status"]
                            }
                        }
                    },
                    "required": ["todos"]
                }
            }
        }));
    }
    if permissions.execute {
        tools.push(json!({
            "type": "function",
            "function": {
                "name": "run_command",
                "description": "Run a shell command in the project root and return its output.",
                "parameters": { "type": "object", "properties": { "command": { "type": "string" } }, "required": ["command"] }
            }
        }));
    }
    Value::Array(tools)
}

/// What the model asked for, resolved against the workspace root. A path that leaves the root is refused.
pub fn execute(name: &str, arguments: &str, root: &Path, permissions: Permissions) -> String {
    let args: Value = serde_json::from_str(arguments).unwrap_or_else(|_| json!({}));
    let relative = |key: &str| args[key].as_str().unwrap_or_default().to_owned();
    match name {
        "read_file" if permissions.read => match resolve(root, &relative("path")) {
            Some(path) => match std::fs::read_to_string(&path) {
                // A file too large for the window is cut, not refused: the model can ask for another file.
                Ok(text) => truncate(text, 40_000),
                Err(error) => format!("could not read {}: {error}", relative("path")),
            },
            None => "refused: the path is outside the project".to_owned(),
        },
        "list_files" if permissions.read => match resolve(root, &relative("path")) {
            Some(path) => list(&path),
            None => "refused: the path is outside the project".to_owned(),
        },
        "search" if permissions.read => search(root, &relative("query")),
        "write_file" if permissions.write => match resolve(root, &relative("path")) {
            Some(path) => {
                if let Some(parent) = path.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                match std::fs::write(&path, args["content"].as_str().unwrap_or_default()) {
                    Ok(()) => format!("wrote {} ({} bytes)", relative("path"), args["content"].as_str().map_or(0, str::len)),
                    Err(error) => format!("could not write {}: {error}", relative("path")),
                }
            }
            None => "refused: the path is outside the project".to_owned(),
        },
        "run_command" if permissions.execute => match Command::new(shell()).arg(shell_flag()).arg(relative("command")).current_dir(root).output() {
            Ok(output) => {
                let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
                text.push_str(&String::from_utf8_lossy(&output.stderr));
                format!("exit {}\n{}", output.status.code().unwrap_or(-1), truncate(text, 12_000))
            }
            Err(error) => format!("could not run the command: {error}"),
        },
        "update_todos" if permissions.write => {
            // The list is kept in the project so the next round (and the page) reads the same plan.
            let todos = args["todos"].clone();
            let path = root.join(".delcom/todos.json");
            if let Some(parent) = path.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            match std::fs::write(&path, serde_json::to_vec_pretty(&todos).unwrap_or_default()) {
                Ok(()) => format!("saved {} todos", todos.as_array().map_or(0, Vec::len)),
                Err(error) => format!("could not save the todos: {error}"),
            }
        }
        _ => format!("refused: {name} is not allowed"),
    }
}

fn shell() -> &'static str {
    if cfg!(windows) { "cmd" } else { "sh" }
}

fn shell_flag() -> &'static str {
    if cfg!(windows) { "/C" } else { "-c" }
}

/// A path inside the root: `..` that would climb out of it, and absolute paths, are refused.
fn resolve(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut path = root.to_path_buf();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(part) => path.push(part),
            Component::CurDir => {}
            Component::ParentDir => {
                if !path.pop() || !path.starts_with(root) {
                    return None;
                }
            }
            Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    path.starts_with(root).then_some(path)
}

fn list(path: &Path) -> String {
    let Ok(entries) = std::fs::read_dir(path) else {
        return format!("could not list {}", path.display());
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), ".git" | "node_modules" | "target") {
                return None;
            }
            Some(match entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false) {
                true => format!("{name}/"),
                false => name,
            })
        })
        .collect();
    names.sort();
    names.join("\n")
}

/// A plain substring search over the project's text files, bounded so one query cannot read a whole disk.
fn search(root: &Path, query: &str) -> String {
    if query.trim().is_empty() {
        return "give a query".to_owned();
    }
    let mut hits = Vec::new();
    let mut visited = 0usize;
    let mut files = Vec::new();
    walk(root, &mut visited, &mut |path| files.push(path.to_path_buf()));
    for path in &files {
        if hits.len() >= 200 {
            break;
        }
        let Ok(text) = std::fs::read_to_string(path) else { continue };
        if !text.contains(query) {
            continue;
        }
        let relative = path.strip_prefix(root).unwrap_or(path).to_string_lossy().into_owned();
        for (index, line) in text.lines().enumerate() {
            if line.contains(query) {
                hits.push(format!("{relative}:{}: {}", index + 1, line.trim()));
                if hits.len() >= 200 {
                    break;
                }
            }
        }
    }
    match hits.is_empty() {
        true => format!("no line contains {query:?}"),
        false => hits.join("\n"),
    }
}

fn walk(root: &Path, visited: &mut usize, visit: &mut impl FnMut(&Path)) {
    let Ok(entries) = std::fs::read_dir(root) else { return };
    for entry in entries.flatten() {
        if *visited > 4000 {
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | "node_modules" | "target" | "dist" | ".next" | "vendor") {
            continue;
        }
        let path = entry.path();
        match entry.file_type() {
            Ok(kind) if kind.is_dir() => walk(&path, visited, visit),
            Ok(kind) if kind.is_file() => {
                *visited += 1;
                let size = entry.metadata().map(|meta| meta.len()).unwrap_or(0);
                if size < 512_000 {
                    visit(&path);
                }
            }
            _ => {}
        }
    }
}

fn truncate(text: String, limit: usize) -> String {
    match text.len() > limit {
        true => {
            let mut cut = limit;
            while cut > 0 && !text.is_char_boundary(cut) {
                cut -= 1;
            }
            format!("{}\n… truncated at {limit} bytes", &text[..cut])
        }
        false => text,
    }
}

/// The project as the assistant sees it before it asks anything: the shape of the tree and the manifests that say
/// what the project is. This is what makes the first answer aware of the whole repository, not just the open file.
pub fn project_overview(root: &Path) -> String {
    let mut out = String::from("The project (workspace root) looks like this:\n\n");
    out.push_str(&tree(root, 0, 3, 120));
    for manifest in ["README.md", "package.json", "Cargo.toml", "composer.json", "pyproject.toml", "go.mod", "AGENTS.md"] {
        let path = root.join(manifest);
        if let Ok(text) = std::fs::read_to_string(&path) {
            out.push_str(&format!("\n\n### {manifest}\n{}", truncate(text, 6_000)));
        }
    }
    out
}

/// Two levels of the tree with the file counts of the folders left unexpanded, capped so the overview stays small.
fn tree(root: &Path, depth: usize, max_depth: usize, max_entries: usize) -> String {
    let mut lines = Vec::new();
    draw(root, depth, max_depth, max_entries, "", &mut lines);
    lines.join("\n")
}

fn draw(dir: &Path, depth: usize, max_depth: usize, max_entries: usize, prefix: &str, lines: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut items: Vec<(String, bool)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            if matches!(name.as_str(), ".git" | "node_modules" | "target" | "vendor" | "dist" | ".next") {
                return None;
            }
            let is_dir = entry.file_type().map(|kind| kind.is_dir()).unwrap_or(false);
            Some((name, is_dir))
        })
        .collect();
    items.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (name, is_dir) in items {
        if lines.len() >= max_entries {
            lines.push(format!("{prefix}…"));
            return;
        }
        if is_dir {
            let count = std::fs::read_dir(dir.join(&name)).map(|entries| entries.count()).unwrap_or(0);
            lines.push(format!("{prefix}{name}/ ({count})"));
            if depth + 1 < max_depth {
                draw(&dir.join(&name), depth + 1, max_depth, max_entries, &format!("{prefix}  "), lines);
            }
        } else {
            lines.push(format!("{prefix}{name}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_that_leaves_the_project_is_refused() {
        let root = std::env::temp_dir().join("delcom-agent-root");
        std::fs::create_dir_all(&root).unwrap();
        assert!(resolve(&root, "src/main.rs").is_some());
        assert!(resolve(&root, "../outside.txt").is_none());
        assert!(resolve(&root, "src/../../outside.txt").is_none());
        assert!(resolve(&root, "C:/Windows/win.ini").is_none());
        assert_eq!(execute("read_file", r#"{"path":"../secret"}"#, &root, Permissions::default()), "refused: the path is outside the project");
    }

    #[test]
    fn the_read_permission_gates_the_read_tools() {
        let root = std::env::temp_dir().join("delcom-agent-perm");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("a.txt"), "hello").unwrap();
        let read = Permissions { read: true, write: false, execute: false };
        let closed = Permissions { read: false, write: false, execute: false };
        assert_eq!(execute("read_file", r#"{"path":"a.txt"}"#, &root, read), "hello");
        assert_eq!(execute("read_file", r#"{"path":"a.txt"}"#, &root, closed), "refused: read_file is not allowed");
        assert_eq!(execute("write_file", r#"{"path":"b.txt","content":"x"}"#, &root, read), "refused: write_file is not allowed");
    }

    #[test]
    fn the_overview_names_the_folders_and_the_manifests() {
        let root = std::env::temp_dir().join("delcom-agent-tree");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "").unwrap();
        std::fs::write(root.join("README.md"), "# Project\nIt does things.").unwrap();
        let overview = project_overview(&root);
        assert!(overview.contains("src/ (1)"), "{overview}");
        assert!(overview.contains("It does things."), "{overview}");
    }
}
