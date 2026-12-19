//! Delcom AI: chat over any OpenAI-compatible endpoint, as a webview view in the side bar (its own activity bar
//! container, moved to the right by `Move to Secondary Side Bar`), native to the app — no extension host, no Electron.
//! A provider is a base URL, an API key and the models it serves; the settings are `<user data>/delcom-ai.json`.
//!
//! Requests run through curl as the update feed does (`crate::update`): the chat stream uses `-N` so the SSE lines
//! are read as they arrive and forwarded to the page while the answer is still being written.

use std::io::{BufRead, BufReader, Write as _};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::Sender;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use gpui::{Context, Window};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::webview_panels::WebviewPanel;
pub mod agent;
pub mod skills;

use super::view_containers::{ContainerIcon, ViewContainer};
use super::tree_view::ContributedView;
use crate::commands::Outcome;

/// The side bar container of the chat: the activity bar item's command, the view's id, and the pane's title.
pub const CONTAINER_COMMAND: &str = "workbench.view.extension.delcomAi";
pub const CONTAINER_KEY: &str = "delcomAi";
/// The view's id and its title.
pub(crate) const VIEW_ID: &str = "delcomAi.chat";
const VIEW_TITLE: &str = "Delcom AI";
const CONTAINER_TITLE: &str = "Delcom AI";
/// The activity bar container of the chat: the `workbench.view.extension.<id>` id, the key of its views.
pub(crate) const CONTAINER_ID: &str = "workbench.view.extension.delcomAi";
pub(crate) const HANDLE: &str = "delcom-ai";
const PAGE: &str = include_str!("page.html");
/// The most of a file the chat sends as context, in characters.
const CONTEXT_LIMIT: usize = 24_000;
const REQUEST_TIMEOUT_SECS: u32 = 300;

/// One provider: any server that speaks the OpenAI HTTP API.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Provider {
    pub id: String,
    pub title: String,
    /// `https://host/v1`: `/chat/completions` and `/models` are appended to it.
    pub api_base: String,
    pub api_key: String,
    pub models: Vec<String>,
    /// The context window each model reports, when the provider's `/models` says so.
    pub context_lengths: std::collections::HashMap<String, u32>,
}

/// The model the chat uses.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Active {
    pub provider: String,
    pub model: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Autocomplete {
    pub enabled: bool,
    pub model: String,
    pub max_tokens: u32,
}

impl Default for Autocomplete {
    fn default() -> Self {
        Self { enabled: false, model: String::new(), max_tokens: 64 }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Config {
    pub providers: Vec<Provider>,
    pub active: Option<Active>,
    pub autocomplete: Autocomplete,
    pub system_prompt: String,
    /// The model's context window in tokens, which the context meter measures against.
    pub context_window: u32,
    /// What the assistant may do in the project: read its files, write them, run commands.
    pub permissions: agent::Permissions,
}

impl Config {
    fn provider(&self, id: &str) -> Option<&Provider> {
        self.providers.iter().find(|provider| provider.id == id)
    }

    /// The provider and model in use: the configured pair, else the first model of the first provider.
    fn current(&self) -> Option<(&Provider, String)> {
        if let Some(active) = &self.active
            && let Some(provider) = self.provider(&active.provider)
            && !active.model.is_empty()
        {
            return Some((provider, active.model.clone()));
        }
        let provider = self.providers.first()?;
        let model = provider.models.first()?.clone();
        Some((provider, model))
    }
}

fn config_path() -> PathBuf {
    let root = crate::workbench::command_line::USER_DATA.get().cloned().unwrap_or_else(|| PathBuf::from(".rscode"));
    root.join("delcom-ai.json")
}

fn load_config() -> Config {
    std::fs::read(config_path()).ok().and_then(|bytes| serde_json::from_slice(&bytes).ok()).unwrap_or_default()
}

fn save_config(config: &Config) -> std::io::Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, serde_json::to_vec_pretty(config).unwrap_or_default())
}

static CONFIG: LazyLock<Mutex<Config>> = LazyLock::new(|| Mutex::new(load_config()));
/// The request in flight, so Stop and a second question kill it.
static CHILD: LazyLock<Mutex<Option<Child>>> = LazyLock::new(|| Mutex::new(None));

impl super::Workbench {
    /// Adds the chat's view container and webview view to the toolbar's contributions: the container in the secondary
    /// side bar (right), its activity bar item (sparkle), and the view whose pane holds the chat page. Built in, not
    /// an extension, so the Explorer on the left and the chat on the right show at the same time.
    pub(super) fn add_ai_view(&mut self) {
        let container = ViewContainer {
            id: CONTAINER_ID,
            key: CONTAINER_KEY.to_owned(),
            title: CONTAINER_TITLE.to_owned(),
            icon: ContainerIcon::Codicon("sparkle".into()),
            location: super::layout::Part::AuxiliaryBar,
        };
        if !self.tree_views.containers.iter().any(|existing| existing.id == CONTAINER_ID) {
            self.tree_views.containers.push(container);
        }
        if !self.tree_views.views.iter().any(|existing| existing.id == VIEW_ID) {
            self.tree_views.views.push(ContributedView {
                id: VIEW_ID,
                name: VIEW_TITLE.to_owned(),
                container: CONTAINER_KEY.to_owned(),
                when: None,
                hide_by_default: false,
                collapsed: false,
                accessibility_help_content: None,
                webview: true,
            });
        }
        // A provider entry marks the view as served by the workbench instead of the extension host.
        self.register_builtin_webview_view(VIEW_ID);
    }

    /// The remote indicator's menu: this port ships no Remote-SSH, so the entries say what is missing instead of
    /// pretending a connection exists.
    pub(super) fn register_remote_commands(&mut self) {
        self.commands.register("delcom.remote.connectSsh", |workbench, _args, window, cx| {
            workbench.show_status("Remote-SSH is not part of this build yet: connect from a terminal with ssh, then open the folder.".into(), std::time::Duration::from_secs(5), window, cx);
            Outcome::done()
        });
        self.commands.register("delcom.remote.close", |workbench, _args, window, cx| {
            workbench.show_status("No remote connection is open.".into(), std::time::Duration::from_secs(3), window, cx);
            Outcome::done()
        });
    }
    pub(super) fn register_ai_commands(&mut self) {
        // The activity bar item of the chat's container: shows the side bar on the chat.
        self.commands.register(CONTAINER_COMMAND, |workbench, _args, window, cx| {
            workbench.open_ai_chat(window, cx);
            Outcome::done()
        });
        // The palette keeps its label "Delcom AI: Open Chat".
        self.commands.register("delcom.ai.openChat", |workbench, _args, window, cx| {
            workbench.open_ai_chat(window, cx);
            Outcome::done()
        });
        self.commands.register("delcom.ai.reload", |workbench, _args, _, _| {
            if let Ok(mut config) = CONFIG.lock() {
                *config = load_config();
            }
            workbench.push_ai_config();
            Outcome::done()
        });
    }

    /// Shows the chat's container in the side bar and gives its webview the focus.
    pub(super) fn open_ai_chat(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open_view_container(CONTAINER_ID, window, cx);
        // The chat lives in the secondary side bar: it shows beside the Explorer rather than replacing it.
        self.set_part_hidden(super::layout::Part::AuxiliaryBar, false, cx);
        self.expand_pane(super::view_panes::PaneContainer::Contributed(CONTAINER_ID), VIEW_ID, cx);
        self.focus_webview_panel(HANDLE, window, cx);
    }

    /// Delcom Editor opens with the chat on the right once per launch: a stored layout that hid the secondary side
    /// bar (the reference's default) does not keep it hidden, and the user's own Hide still works afterwards.
    pub(super) fn ensure_ai_bar_visible(&mut self, cx: &mut Context<Self>) {
        static SHOWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if SHOWN.swap(true, std::sync::atomic::Ordering::Relaxed) || self.is_part_visible(super::layout::Part::AuxiliaryBar) {
            return;
        }
        self.set_part_hidden(super::layout::Part::AuxiliaryBar, false, cx);
    }

    /// Whether the panel is the chat (webview_panels.rs routes its messages here).
    pub(super) fn is_ai_chat_panel(panel: &WebviewPanel) -> bool {
        panel.handle == HANDLE
    }

    /// The chat page's HTML.
    pub(super) fn ai_view_html(&self) -> String {
        ai_page(self.theme.kind.is_light())
    }

    /// The page's messages: the chat, the providers and the models they serve.
    pub(super) fn handle_ai_message(&mut self, message: &Value, window: &mut Window, cx: &mut Context<Self>) {
        match message["type"].as_str() {
            Some("ready") => self.push_ai_config(),
            Some("saveConfig") => {
                let Ok(config) = serde_json::from_value::<Config>(message["config"].clone()) else {
                    self.push_ai_event(json!({ "type": "error", "text": "Invalid configuration" }));
                    return;
                };
                *CONFIG.lock().unwrap() = config.clone();
                let saved = save_config(&config);
                self.push_ai_event(match &saved {
                    Ok(()) => json!({ "type": "saved" }),
                    Err(error) => json!({ "type": "error", "text": format!("Could not save: {error}") }),
                });
                self.push_ai_config();
            }
            Some("listModels") => {
                let provider = message["provider"].as_str().unwrap_or_default().to_owned();
                let sender = self.ai_channel(cx);
                let config = CONFIG.lock().unwrap().clone();
                std::thread::spawn(move || {
                    let _ = sender.send(list_models(&config, &provider));
                });
            }
            Some("send") => self.start_ai_chat(message, cx),
            Some("copy") => {
                let text = message["text"].as_str().unwrap_or_default().to_owned();
                if !text.is_empty() {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
                    self.push_ai_event(json!({ "type": "copied" }));
                }
            }
            Some("paste") => {
                let text = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
                if !text.is_empty() {
                    self.push_ai_event(json!({ "type": "clipboard", "text": text }));
                }
            }
            Some("measure") => self.measure_context(message),
            Some("compact") => self.start_compaction(message, cx),
            Some("writeDocs") => self.write_plan_docs(message),
            Some("listSkills") => self.push_ai_skills(),
            Some("useSkill") => self.load_skill_into_prompt(message),
            Some("openFile") => self.open_ai_path(message, window, cx),
            Some("openUrl") => self.open_ai_url(message, cx),
            Some("cancel") => {
                if let Some(mut child) = CHILD.lock().unwrap().take() {
                    let _ = child.kill();
                }
                self.push_ai_event(json!({ "type": "done", "cancelled": true }));
            }
            _ => {}
        }
    }

    /// Sends the configuration and the open editor's context to the page.
    pub(super) fn push_ai_config(&mut self) {
        let config = CONFIG.lock().unwrap().clone();
        let mut value = serde_json::to_value(&config).unwrap_or_else(|_| json!({}));
        value["type"] = json!("config");
        value["context"] = self.ai_context();
        self.push_ai_event(value);
    }

    /// The context meter: every category the page reports, counted with the model's tokenizer (cl100k_base), so the
    /// numbers are the real ones rather than an estimate, plus the room the model's window has left.
    fn measure_context(&mut self, message: &Value) {
        let window = message["window"].as_u64().unwrap_or(200_000) as usize;
        let categories = ["system", "tools", "skills", "mcp", "subagents", "summary", "conversation", "prompt"];
        let mut counted = serde_json::Map::new();
        let mut total = 0usize;
        for category in categories {
            let text = message[category].as_str().unwrap_or_default();
            let tokens = match text.is_empty() {
                true => 0,
                false => count_tokens(text),
            };
            total += tokens;
            counted.insert(category.to_owned(), json!(tokens));
        }
        self.push_ai_event(json!({ "type": "usage", "measured": counted, "total": total, "window": window }));
    }

    /// Automatic context compaction: one non-streaming request that keeps the decisions, the user's instructions and
    /// the progress, so a full conversation can continue in a much smaller window.
    fn start_compaction(&mut self, message: &Value, cx: &mut Context<Self>) {
        let transcript = message["text"].as_str().unwrap_or_default().to_owned();
        if transcript.trim().is_empty() {
            return;
        }
        let config = CONFIG.lock().unwrap().clone();
        let Some((provider, model)) = config.current().map(|(provider, model)| (provider.clone(), model)) else {
            self.push_ai_event(json!({ "type": "compaction", "error": "no provider" }));
            return;
        };
        let sender = self.ai_channel(cx);
        let url = format!("{}/chat/completions", provider.api_base.trim_end_matches('/'));
        std::thread::spawn(move || {
            let system = "Summarize this conversation for a coding assistant that must keep working afterwards. Keep: \
                the architecture decisions and their reasons, the user's explicit instructions and preferences, the work \
                already done, what is in progress, and the next step. Drop small talk and repeated code. Answer in \
                Markdown, at most 400 words.";
            let body = json!({
                "model": model,
                "messages": [
                    { "role": "system", "content": system },
                    { "role": "user", "content": transcript },
                ],
                "stream": false,
            })
            .to_string();
            match complete_once(&url, &provider.api_key, &body) {
                Ok(summary) => {
                    let _ = sender.send(json!({ "type": "compaction", "summary": summary }));
                }
                Err(error) => {
                    let _ = sender.send(json!({ "type": "compaction", "error": format!("{error:#}") }));
                }
            }
        });
    }

    /// Writes the plan documents the assistant produced into `<workspace>/.delcom/plan/` (DESCRIPTION.md, PRD.md,
    /// ERD.md), so the planning modes leave their output in the repository.
    fn write_plan_docs(&mut self, message: &Value) {
        // The first workspace folder is where a plan belongs.
        let Some(workspace) = self.workspace().and_then(|workspace| workspace.folders.first()).and_then(|folder| folder.local_path()) else {
            self.push_ai_event(json!({ "type": "docs", "error": "Open a folder first" }));
            return;
        };
        let directory = workspace.join(".delcom/plan");
        if let Err(error) = std::fs::create_dir_all(&directory) {
            self.push_ai_event(json!({ "type": "docs", "error": format!("Could not create {}. Reason: {error}", directory.display()) }));
            return;
        }
        let mut written = Vec::new();
        for (key, file) in [("description", "DESCRIPTION.md"), ("prd", "PRD.md"), ("erd", "ERD.md")] {
            let text = message[key].as_str().unwrap_or_default();
            if text.trim().is_empty() {
                continue;
            }
            let path = directory.join(file);
            match std::fs::write(&path, text) {
                Ok(()) => written.push(file),
                Err(error) => {
                    self.push_ai_event(json!({ "type": "docs", "error": format!("Could not write {file}: {error}") }));
                    return;
                }
            }
        }
        self.push_ai_event(json!({ "type": "docs", "written": written, "directory": directory.to_string_lossy() }));
    }

    /// A path in an answer, opened in the editor on a Control+click: relative paths resolve against the workspace.
    fn open_ai_path(&mut self, message: &Value, window: &mut Window, cx: &mut Context<Self>) {
        let raw = message["path"].as_str().unwrap_or_default();
        if raw.is_empty() {
            return;
        }
        let path = std::path::Path::new(raw);
        let resolved = match path.is_absolute() {
            true => path.to_path_buf(),
            false => match self.workspace().and_then(|workspace| workspace.folders.first()).and_then(|folder| folder.local_path()) {
                Some(root) => root.join(path),
                None => path.to_path_buf(),
            },
        };
        if !resolved.exists() {
            self.show_status(format!("Not found: {}", resolved.display()), Duration::from_secs(4), window, cx);
            return;
        }
        self.open_file_pick(resolved, false, window, cx);
    }

    /// A URL in an answer, opened in the browser on a Control+click.
    fn open_ai_url(&mut self, message: &Value, cx: &mut Context<Self>) {
        let url = message["url"].as_str().unwrap_or_default().to_owned();
        if url.starts_with("http://") || url.starts_with("https://") {
            crate::workbench::url_handler::open_system_url(url, cx);
        }
    }
    /// The skills on disk, with the risk the static scan found, for the Settings tab.
    fn push_ai_skills(&mut self) {
        let workspace = self.workspace().and_then(|workspace| workspace.folders.first()).and_then(|folder| folder.local_path()).map(|path| path.to_path_buf());
        let user_data = crate::workbench::command_line::USER_DATA.get().cloned().unwrap_or_default();
        self.push_ai_event(skills::listing(workspace.as_deref(), &user_data));
    }

    /// Puts a skill's document in the prompt: the page asks for it when the user picks one.
    fn load_skill_into_prompt(&mut self, message: &Value) {
        let name = message["name"].as_str().unwrap_or_default();
        let workspace = self.workspace().and_then(|workspace| workspace.folders.first()).and_then(|folder| folder.local_path()).map(|path| path.to_path_buf());
        let user_data = crate::workbench::command_line::USER_DATA.get().cloned().unwrap_or_default();
        match skills::body(workspace.as_deref(), &user_data, name) {
            Some(body) => self.push_ai_event(json!({ "type": "skill", "name": name, "body": body })),
            None => self.push_ai_event(json!({ "type": "error", "text": format!("the skill {name} is gone") })),
        }
    }

    fn push_ai_event(&mut self, event: Value) {
        if let Some(webview) = self.webview_panel_mut(HANDLE).and_then(|panel| panel.webview.as_mut()) {
            webview.send("message", json!({ "message": event.to_string(), "buffers": [] }));
        }
    }

    /// What the chat sends about the open editor: its path, language and the selected text (or the file up to
    /// `CONTEXT_LIMIT` characters).
    fn ai_context(&self) -> Value {
        let Some(editor) = self.editors.active() else {
            return json!({ "path": Value::Null, "language": Value::Null, "selection": false, "text": "" });
        };
        let document = editor.document();
        let selection = editor.selection();
        let text_of = |line: &str, from: usize, to: usize| -> String { line.chars().skip(from).take(to.saturating_sub(from)).collect() };
        let text: String = if selection.is_empty() {
            document.lines.join("\n").chars().take(CONTEXT_LIMIT).collect()
        } else {
            let (start, end) = (selection.start(), selection.end());
            let last = end.line.min(document.lines.len().saturating_sub(1));
            let mut text = String::new();
            for line in start.line..=last {
                let source = &document.lines[line];
                let from = if line == start.line { start.column } else { 0 };
                let to = if line == end.line { end.column } else { source.chars().count() };
                text.push_str(&text_of(source, from, to));
                text.push('\n');
            }
            text.chars().take(CONTEXT_LIMIT).collect()
        };
        json!({
            "path": document.path.to_string_lossy(),
            "language": document.language_id,
            "selection": !selection.is_empty(),
            "text": text,
        })
    }

    /// A channel whose messages reach the page: background work sends `Value`s and this task forwards them.
    fn ai_channel(&self, cx: &mut Context<Self>) -> Sender<Value> {
        let (sender, receiver) = std::sync::mpsc::channel::<Value>();
        let entity = cx.entity().downgrade();
        cx.spawn(async move |_, cx| {
            let mut open = true;
            while open {
                while let Ok(event) = receiver.try_recv() {
                    let last = event["type"] == json!("done") || event["type"] == json!("models") || event["type"] == json!("error");
                    let _ = entity.update(cx, |workbench, _| workbench.push_ai_event(event));
                    open = !last;
                }
                cx.background_executor().timer(Duration::from_millis(40)).await;
            }
        })
        .detach();
        sender
    }

    /// Streams one answer: the provider's `/chat/completions` with the conversation and, if asked, the context.
    fn start_ai_chat(&mut self, message: &Value, cx: &mut Context<Self>) {
        let prompt = message["text"].as_str().unwrap_or_default().trim().to_owned();
        if prompt.is_empty() {
            return;
        }
        let include_context = message["includeContext"].as_bool().unwrap_or(true);
        let config = CONFIG.lock().unwrap().clone();
        let Some((provider, model)) = config.current().map(|(provider, model)| (provider.clone(), model)) else {
            self.push_ai_event(json!({ "type": "error", "text": "No provider yet: add one in Settings (base URL, API key, models)." }));
            return;
        };
        let system = if config.system_prompt.trim().is_empty() {
            "You are Delcom AI, an assistant inside the Delcom Editor. Answer about the code the user shows, briefly, and use Markdown for code.".to_owned()
        } else {
            config.system_prompt.clone()
        };
        // The work mode the composer selected: it decides what the assistant is asked to do with its answer.
        let mode = message["mode"].as_str().unwrap_or("agent");
        let instruction = match mode {
            "plan" => "Mode: PLAN. Design before code. Answer with three Markdown sections titled `## DESCRIPTION`, \
                       `## PRD` and `## ERD`: what the change is and why, the product requirements, and the data model \
                       (an ERD in a ```mermaid erDiagram block). The editor writes these sections to `.delcom/plan/` \
                       as DESCRIPTION.md, PRD.md and ERD.md. Do not write the implementation yet.",
            "debug" => "Mode: DEBUG. Find the cause before changing anything: name the failing behaviour, the smallest \
                        reproduction, the suspect code with its file, the fix, and how to verify it.",
            "ask" => "Mode: ASK. Consult only: explain and evaluate the code, its trade-offs and the risks. Propose \
                      changes but do not assume they are applied.",
            _ => "Mode: AGENT. Implement the request: give the concrete changes as complete, applicable code with the \
                  file each belongs to, then the command that proves the change works.",
        };
        // The project itself, so the first answer knows the repository and not only the open file: the shape of the
        // tree and the manifests that say what it is.
        let root = self.workspace().and_then(|workspace| workspace.folders.first()).and_then(|folder| folder.local_path()).map(|path| path.to_path_buf());
        let overview = root.as_deref().map(agent::project_overview).unwrap_or_default();
        let permissions = config.permissions;
        let permission_note = permissions.describe();
        // Every request that needs more than one step gets a task list first, and each item is checked off as it is
        // actually done: the page shows that list and the user watches the work progress through it.
        let plan_note = "Every request that needs more than one step starts with `update_todos`: the plan as concrete \
            items. Mark an item `in_progress` when you begin it and `completed` only when it is actually done, then post \
            the whole list again. Keep one item in progress at a time. A single-step answer needs no list.";
        let mut messages = vec![json!({ "role": "system", "content": format!("{system}\n\n{instruction}\n\nYou are working inside a code project. Permissions:\n{permission_note}\nUse the tools to read the project instead of guessing, and cite paths.\n\n{plan_note}") })];
        if !overview.is_empty() {
            messages.push(json!({ "role": "system", "content": overview }));
        }
        if include_context {
            let context = self.ai_context();
            let text = context["text"].as_str().unwrap_or_default();
            if !text.is_empty() {
                let path = context["path"].as_str().unwrap_or("the open file");
                let language = context["language"].as_str().unwrap_or("");
                let kind = if context["selection"] == json!(true) { "selection" } else { "file" };
                messages.push(json!({
                    "role": "system",
                    "content": format!("The user's {kind} is `{path}` ({language}):\n\n```{language}\n{text}\n```"),
                }));
            }
        }
        messages.push(json!({ "role": "user", "content": prompt }));
        let url = format!("{}/chat/completions", provider.api_base.trim_end_matches('/'));
        let sender = self.ai_channel(cx);
        if let Some(mut previous) = CHILD.lock().unwrap().take() {
            let _ = previous.kill();
        }
        std::thread::spawn(move || {
            let root = root.clone();
            if let Err(error) = run_agent(&url, &provider.api_key, model, messages, root.as_deref(), permissions, &sender) {
                let _ = sender.send(json!({ "type": "error", "text": format!("{error:#}") }));
            }
            let _ = sender.send(json!({ "type": "done" }));
        });
    }
}

/// `GET {apiBase}/models`: the ids the provider serves.
fn count_tokens(text: &str) -> usize {
    static ENCODER: LazyLock<Option<tiktoken_rs::CoreBPE>> = LazyLock::new(|| tiktoken_rs::cl100k_base().ok());
    match &*ENCODER {
        Some(encoder) => encoder.encode_ordinary(text).len(),
        // Without the encoding table the word count is the closest honest number left.
        None => text.split_whitespace().count(),
    }
}

/// One non-streaming completion, for compaction: the provider's answer text.
fn complete_once(url: &str, api_key: &str, body: &str) -> anyhow::Result<String> {
    let mut command = Command::new(crate::update::CURL);
    command.args(["-sS", "--max-time", &REQUEST_TIMEOUT_SECS.to_string(), "-X", "POST", url]);
    command.args(["-H", "Content-Type: application/json", "-H", "Accept: application/json"]);
    for header in auth_headers(api_key) {
        command.args(["-H", &header]);
    }
    command.args(["--data-binary", "@-", "-w", "\n%{http_code}"]);
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.as_bytes())?;
    }
    let output = child.wait_with_output()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let (payload, status) = text.rsplit_once('\n').unwrap_or((&text, "0"));
    anyhow::ensure!(status.trim() == "200", "HTTP {}: {payload}", status.trim());
    let value: Value = serde_json::from_str(payload)?;
    Ok(value["choices"].get(0).and_then(|choice| choice["message"]["content"].as_str()).unwrap_or_default().to_owned())
}

fn list_models(config: &Config, provider_id: &str) -> Value {
    let Some(provider) = config.provider(provider_id) else {
        return json!({ "type": "error", "text": "Unknown provider" });
    };
    if provider.api_base.trim().is_empty() {
        return json!({ "type": "error", "text": "Set the provider's base URL first" });
    }
    let url = format!("{}/models", provider.api_base.trim_end_matches('/'));
    match get_json(&url, &provider.api_key) {
        Ok(value) => {
            let entries = value["data"].as_array().cloned().unwrap_or_default();
            let models: Vec<String> = entries.iter().filter_map(|model| model["id"].as_str()).map(str::to_owned).collect();
            // Whatever each entry calls its window: the OpenAI-compatible field names in the wild.
            let lengths: serde_json::Map<String, Value> = entries
                .iter()
                .filter_map(|model| {
                    let id = model["id"].as_str()?;
                    let length = ["context_length", "context_window", "max_context_length", "max_model_len", "max_input_tokens", "context_size"]
                        .iter()
                        .find_map(|key| model[*key].as_u64())
                        .or_else(|| model["meta"].get("context_length").and_then(Value::as_u64))?;
                    Some((id.to_owned(), json!(length)))
                })
                .collect();
            json!({ "type": "models", "provider": provider_id, "models": models, "contextLengths": lengths })
        }
        Err(error) => json!({ "type": "error", "text": format!("Could not list the models: {error:#}") }),
    }
}

fn get_json(url: &str, api_key: &str) -> anyhow::Result<Value> {
    let (status, body) = crate::update::fetch_feed_with_headers(url, &auth_headers(api_key))?;
    anyhow::ensure!(status == 200, "HTTP {status}: {}", String::from_utf8_lossy(&body));
    Ok(serde_json::from_slice(&body)?)
}

fn auth_headers(api_key: &str) -> Vec<String> {
    match api_key.trim().is_empty() {
        true => Vec::new(),
        false => vec![format!("Authorization: Bearer {}", api_key.trim())],
    }
}

/// The agent loop: ask, run the tools the model calls, hand the results back, ask again, until it answers without
/// calling one. Each answer's text streams to the page as it arrives, and every tool call is reported there too.
fn run_agent(url: &str, api_key: &str, model: String, mut messages: Vec<Value>, root: Option<&std::path::Path>, permissions: agent::Permissions, sender: &Sender<Value>) -> anyhow::Result<()> {
    let tools = agent::tools_schema(permissions);
    let with_tools = permissions.any() && tools.as_array().is_some_and(|tools| !tools.is_empty());
    // A turn that works on the project posts its task list before it touches anything; a model that skips it is asked
    // once, and a turn that still refuses falls back to the list derived from the tools it calls.
    let mut todo_posted = false;
    let mut todo_nudged = false;
    let mut derived: Vec<Value> = Vec::new();
    for _round in 0..8 {
        let mut body = json!({
            "model": model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if with_tools {
            body["tools"] = tools.clone();
        }
        let mut calls: Vec<Value> = Vec::new();
        let mut content = String::new();
        stream_completion(url, api_key, &body.to_string(), sender, &mut calls, &mut content)?;
        if calls.is_empty() {
            return Ok(());
        }
        // No task list yet: ask for it before the first tool runs, once.
        let writes_todos = calls.iter().any(|call| call["name"].as_str() == Some("update_todos"));
        if writes_todos {
            todo_posted = true;
        } else if !todo_posted && !todo_nudged {
            todo_nudged = true;
            messages.push(json!({ "role": "system", "content": "Post the task list first with `update_todos`: the steps you are about to take, each `pending`. Then do the work and post the list again with each item `in_progress` while you work on it and `completed` when it is done." }));
            let _ = sender.send(json!({ "type": "todos", "todos": [] }));
            continue;
        }
        // The assistant's turn, with the calls it made, then one tool message per call.
        let calls_json: Vec<Value> = calls
            .iter()
            .map(|call| json!({ "id": call["id"], "type": "function", "function": { "name": call["name"], "arguments": call["arguments"] } }))
            .collect();
        messages.push(json!({ "role": "assistant", "content": content, "tool_calls": calls_json }));
        for call in &calls {
            let name = call["name"].as_str().unwrap_or_default();
            let arguments = call["arguments"].as_str().unwrap_or("{}");
            let _ = sender.send(json!({ "type": "tool", "name": name, "arguments": arguments, "status": "running" }));
            let result = match root {
                Some(root) => agent::execute(name, arguments, root, permissions),
                None => "refused: no project folder is open".to_owned(),
            };
            let _ = sender.send(json!({ "type": "tool", "name": name, "arguments": arguments, "status": "done", "result": truncate_result(&result) }));
            // The task list is the page's progress view: send it every time the assistant rewrites it.
            if name == "update_todos" {
                if let Ok(parsed) = serde_json::from_str::<Value>(arguments) {
                    let _ = sender.send(json!({ "type": "todos", "todos": parsed["todos"].clone() }));
                    todo_posted = true;
                }
            } else if !todo_posted {
                // The list the assistant refused to write: the work itself, in the order it ran, so the page still
                // shows what is being done and what is done.
                derived.push(json!({ "content": name, "status": "completed" }));
                let _ = sender.send(json!({ "type": "todos", "todos": derived }));
            }
            messages.push(json!({ "role": "tool", "tool_call_id": call["id"], "content": result }));
        }
    }
    let _ = sender.send(json!({ "type": "delta", "text": "\n\n_stopped after 8 tool rounds._" }));
    Ok(())
}

fn truncate_result(text: &str) -> String {
    match text.chars().count() > 600 {
        true => text.chars().take(600).collect::<String>() + "…",
        false => text.to_owned(),
    }
}

/// POSTs the chat request and reads the SSE stream, sending each delta to `sender` and collecting tool calls.
fn stream_completion(url: &str, api_key: &str, body: &str, sender: &Sender<Value>, calls: &mut Vec<Value>, content: &mut String) -> anyhow::Result<()> {
    let mut command = Command::new(crate::update::CURL);
    command.args(["-sS", "-N", "--max-time", &REQUEST_TIMEOUT_SECS.to_string(), "-X", "POST", url]);
    command.args(["-H", "Content-Type: application/json", "-H", "Accept: text/event-stream"]);
    for header in auth_headers(api_key) {
        command.args(["-H", &header]);
    }
    command.args(["--data-binary", "@-"]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let (mut child, _job) = exthost::BackgroundJob::spawn_leaf(&mut command)?;
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(body.as_bytes())?;
    }
    let stdout = child.stdout.take().ok_or_else(|| anyhow::anyhow!("curl has no output pipe"))?;
    *CHILD.lock().unwrap() = Some(child);
    let mut reader = BufReader::new(stdout);
    let mut line = String::new();
    let mut started = false;
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            break;
        }
        let Some(payload) = line.trim().strip_prefix("data:") else { continue };
        let payload = payload.trim();
        if payload == "[DONE]" {
            break;
        }
        let Ok(chunk) = serde_json::from_str::<Value>(payload) else { continue };
        if chunk["error"].is_object() {
            let text = chunk["error"]["message"].as_str().unwrap_or("the provider refused the request").to_owned();
            let _ = sender.send(json!({ "type": "error", "text": text }));
            return Ok(());
        }
        let choice = chunk["choices"].get(0).cloned().unwrap_or_default();
        // An OpenAI-compatible stream reports the request's own token counts on its last chunk
        // (`stream_options: {include_usage: true}`): those numbers are the provider's, not an estimate.
        if let Some(usage) = chunk.get("usage").filter(|usage| usage.is_object()) {
            let _ = sender.send(json!({ "type": "usage", "prompt": usage["prompt_tokens"], "completion": usage["completion_tokens"], "total": usage["total_tokens"] }));
        }
        let delta = choice["delta"]["content"].as_str().or_else(|| choice["text"].as_str()).unwrap_or_default();
        // The calls arrive in fragments: an index, a name once, and arguments split over several chunks.
        for fragment in choice["delta"]["tool_calls"].as_array().into_iter().flatten() {
            let index = fragment["index"].as_u64().unwrap_or(0) as usize;
            while calls.len() <= index {
                calls.push(json!({ "id": "", "name": "", "arguments": "" }));
            }
            let call = &mut calls[index];
            if let Some(id) = fragment["id"].as_str().filter(|id| !id.is_empty()) {
                call["id"] = json!(id);
            }
            if let Some(name) = fragment["function"]["name"].as_str().filter(|name| !name.is_empty()) {
                call["name"] = json!(name);
            }
            if let Some(part) = fragment["function"]["arguments"].as_str() {
                let joined = format!("{}{}", call["arguments"].as_str().unwrap_or_default(), part);
                call["arguments"] = json!(joined);
            }
        }
        if delta.is_empty() {
            continue;
        }
        started = true;
        content.push_str(delta);
        let _ = sender.send(json!({ "type": "delta", "text": delta }));
    }
    if !started && calls.is_empty() {
        let _ = sender.send(json!({ "type": "error", "text": "The provider sent no text: check the base URL, the API key and the model." }));
    }
    Ok(())
}

/// The page: the conversation, the model picker and the providers' settings.
fn ai_page(light: bool) -> String {
    let nonce = format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |elapsed| elapsed.as_nanos()));
    PAGE.replace("{{nonce}}", &nonce).replace("{{theme}}", if light { "light" } else { "dark" })
}
