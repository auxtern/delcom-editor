# Delcom AI and DeepSeek Harness

Delcom AI is the assistant inside Delcom Editor. This file records what was studied from
[DeepSeek Harness](https://github.com/deepseek-ai/deepseek-harness) (dsh), what Delcom AI already does the same
way, and the phased plan to run dsh plugins from the editor. It is a plan, not a claim: the phases below are the
work, and each one says how it is proved.

## What dsh is, measured

Cloned at `--depth 1` and counted:

| Thing | Size |
| --- | --- |
| Packages | 55 (`packages/*`), plus 6 apps (`apps/cli`, `apps/desktop`, `apps/web`, â€¦) |
| TypeScript | 8,424 files, about 1.86 million lines |
| Framework | Cordis: every part of the product is a plugin (model adapter, tool registry, session log, agent loop) |
| Composition | A profile stacks bundles; each package declares itself under a `dsh` field in its `package.json` |

The parts that matter here, from `docs/architecture.md`:

- `core/tools` â€” the scoped tool registry and the guarded execution pipeline (`ctx.tools`).
- `core/agent` and `core/agent-loop` â€” the agent interface and the default driver (`ctx.agents`, `ctx.agentLoop`).
- `core/session`, `core/system-prompt`, `llm/llm` â€” the append-only log, prompt assembly, and the streaming seam.
- `packages/fs`, `packages/mcp`, `packages/plan`, `packages/compaction` â€” files, MCP servers, planning, context
  compaction.

Rewriting that in Rust is not a single change: it is a second product. What is reachable from Delcom Editor is a
*host* that speaks the same ideas â€” tools, permissions, an agent loop, compaction, a plan â€” and then a
compatibility layer that lets a dsh plugin's declared tools run inside it.

## What Delcom AI already shares with dsh

| dsh | Delcom AI |
| --- | --- |
| Tool registry with schemas | `workbench/ai/agent.rs`: `tools_schema`, gated by permissions |
| Guarded execution | `agent::execute`: paths resolved inside the workspace, `..` and absolute paths refused |
| Sandbox and approval policy | `Permissions { read, write, execute }`, shown in Settings |
| Project awareness | `agent::project_overview`: the tree and the manifests, sent with every request |
| Context meter and compaction | tokenizer counts per category, warnings at 70/80/90%, summarization that keeps decisions |
| Plan workflow | Plan mode writes `.delcom/plan/{DESCRIPTION,PRD,ERD}.md` |
| Task list | `update_todos` writes `.delcom/todos.json` |

## Planning modes, as the editor shows them

The composer's mode chip asks the model for a different shape of answer: Plan (architecture and the split of work),
Agent (the implementation), Debug (the cause and the fix), Ask (consultation). The mode is part of the system
prompt, so the same conversation can change mode without losing its history.

## Phases to run dsh plugins

1. **Plugin manifest and tool host (next).** Read `<user data>/delcom-ai/plugins/*/package.json`, take the `dsh`
   field and a `contributes.tools` table, and register those tools beside the built-in ones. Proved by loading a
   sample plugin and seeing its tool in the request's `tools` array.
2. **Out-of-process plugins through Bun.** A dsh plugin is TypeScript; the editor already ships a Bun for the
   extension host. A plugin with an `entry` runs as a Bun child process and the host speaks JSON-RPC over stdio
   (`{tool, arguments}` in, `{content}` out). Proved by a sample plugin whose tool returns a computed string.
3. **Skills as files.** Read `SKILL.md` from `.agents/skills` (and a dsh-style folder) into the `/` hint list, so a
   skill name inserts its instructions into the prompt the way a harness does.
4. **Sessions and persistence.** Keep the append-only conversation dsh keeps: each turn appended to
   `<user data>/delcom-ai/sessions/<id>.jsonl`, so a reload restores exactly what happened.
5. **MCP servers.** The `mcp` package of dsh connects to Model Context Protocol servers; the same connection over
   stdio or HTTP would add their tools to the registry.
6. **Approval policy.** A per-call prompt for write and execute (allow once, allow for the session, deny) on top of
   the permission toggles.

Phases 1 and 3 are the ones that make a plugin *usable*; 2 is the one that makes an existing dsh plugin work without
a rewrite. The rest close the gap to a full harness.

## What this file is not

It is not a promise that the dsh desktop application runs inside Delcom Editor, and it does not copy dsh code: the
licence and the design belong to their authors. It is the shape of an editor-side host that speaks the same
concepts.
