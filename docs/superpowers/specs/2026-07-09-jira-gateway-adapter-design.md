# Jira Gateway Adapter — Design

Date: 2026-07-09
Status: Approved

## Goal

Trigger an OpenAB-managed coding agent (Claude Code via `claude-agent-acp`) from Jira Cloud issue comments, and deliver the agent's result back to the issue as a comment, with optional workflow transition. The end-to-end flow:

1. Jira webhook fires on issue comment created
2. Gateway decides whether the comment contains a trigger (`@openab` or `/openab`)
3. Gateway fetches issue title, description, comments, and attachment metadata via the Jira REST API
4. Gateway composes an agent prompt
5. Gateway forwards the event to OpenAB core, which reuses its existing session/dispatch logic
6. When the agent finishes: post the reply as a Jira comment; optionally transition the issue (In Progress / Review / Done)

## Decisions Made

| Question | Decision |
|---|---|
| Jira flavor | Jira Cloud (`*.atlassian.net`), email + API token Basic auth |
| Architecture | New adapter `gateway/src/adapters/jira.rs` in the Custom Gateway (Rust), following the existing adapter pattern. No OpenAB core or schema changes. |
| Deployment | Local verification first (gateway + openab + claude-agent-acp on the workstation, Cloudflare Tunnel for inbound webhooks). Kubernetes later. |
| Agent backend | Claude Code via `claude-agent-acp` (a one-line openab config concern, not adapter logic) |
| Session mapping | One issue = one agent session: `channel.id` = project key, `thread_id` = issue key. OpenAB's session pool gives multi-turn continuity per issue automatically. |
| Transitions | Agent-controlled: the agent emits `[[jira_transition:<name>]]` on the final line of its reply; the adapter parses, strips, and executes it. |
| Attachments | Listed in the prompt as filename + download URL only. No content download in v1. |

## Architecture

```
Jira Cloud ──webhook(comment_created)──▶ Gateway POST /webhook/jira
                                            │ ① verify shared secret, drop bot-authored
                                            │    comments, require trigger word
                                            │ ② fetch full issue via Jira REST API v2
                                            │ ③ compose prompt → GatewayEvent
                                            │    (platform=jira, channel=<PROJECT>,
                                            │     thread_id=<ISSUE-KEY>)
                                            ▼
                                    openab core ──ACP stdio──▶ Claude Code
                                            │   existing session pool: same issue key
                                            │   → same session (multi-turn)
                                            ▼
                                    GatewayReply(platform=jira)
                                            │ ④ parse+strip trailing [[jira_transition:…]]
                                            │ ⑤ POST comment to the issue
                                            │ ⑥ optional: transition the issue
                                            ▼
                                        Jira Cloud
```

Footprint: one new file `gateway/src/adapters/jira.rs`, one line in `adapters/mod.rs`, registration + reply-routing branch in `gateway/src/main.rs`, one doc `docs/jira.md`, README env-var table rows.

## Components (all inside `adapters/jira.rs`)

### 1. `webhook()` handler

- Route: `POST /webhook/jira` (configurable via `JIRA_WEBHOOK_PATH`).
- Auth: compares `?token=` query parameter against `JIRA_WEBHOOK_SECRET` (Jira Cloud webhooks cannot sign requests; the secret lives in the registered URL). Mismatch → 401.
- Accepts `comment_created` events; everything else → 200 and drop.
- Filters (all drop with 200):
  - project key not in `JIRA_ALLOWED_PROJECTS` (when set)
  - comment author accountId == `JIRA_BOT_ACCOUNT_ID` (loop prevention — the adapter's own comments also fire webhooks)
  - comment body contains no trigger: any of `JIRA_TRIGGER_WORDS` (default `@openab,/openab`, case-insensitive literal match) or, when `JIRA_BOT_ACCOUNT_ID` is set, a real mention `[~accountid:<bot-id>]`
  - duplicate delivery: comment id seen within the dedupe TTL (in-memory cache, `JIRA_DEDUPE_TTL_SECS`, default 300 — same pattern as the Feishu adapter)
- Responds 200 immediately after filtering; issue fetch + prompt composition run in a spawned background task (same post-ack pattern as the LINE adapter) so Jira's webhook timeout is never hit.

### 2. `JiraClient` (REST v2, Basic auth email + API token)

REST **v2** is used deliberately: v3 comments require ADF JSON, while v2 remains fully supported on Cloud and accepts a plain-text `body` string that Jira renders as wiki markup.

- `get_issue(key)` — `GET /rest/api/2/issue/{key}?fields=summary,description,status,comment,attachment` (single call returns everything the prompt needs)
- `add_comment(key, body)` — `POST /rest/api/2/issue/{key}/comment`
- `transition_issue(key, name)` — `GET /rest/api/2/issue/{key}/transitions`, match `name` case-insensitively, then `POST` the matched transition id

### 3. Prompt composition

Stateless: every trigger sends the full issue context (survives gateway restarts and session eviction; Jira issues are small enough that the token cost is acceptable). Layout:

```
You are handling Jira issue <KEY> in project <PROJECT>.

# Issue
Title: <summary>
Status: <status>
Description:
<description>

# Comments (oldest first)
[<author> @ <timestamp>]
<body>
...

# Attachments
- <filename> (<mime>, <size>) — <download URL>

# Instruction (this comment triggered you)
[<author> @ <timestamp>]
<trigger comment body, trigger word stripped>

# Reply rules
- Write your reply in Jira wiki markup (it will be posted as an issue comment).
- To transition the issue, put [[jira_transition:<transition name>]] alone on the
  final line of your reply. Omit it to leave the status unchanged.
```

Description and comment bodies arrive as wiki-markup text on the v2 API, so no ADF conversion is needed on the inbound side either.

The directive goes at the *end* of the reply because OpenAB core parses and strips unknown `[[key:value]]` directives from the *start* of agent output; a trailing line passes through core untouched and is handled by the adapter.

### 4. `handle_reply()`

Wired into `main.rs`'s reply-routing `match` as the `"jira"` branch, mirroring wecom/googlechat.

1. Scan the reply text for `[[jira_transition:<name>]]`; strip every occurrence; remember the last value.
2. `add_comment` with the stripped text. On failure: retry once; on second failure log and stop (no transition).
3. If a transition was requested: `transition_issue`. If no transition matches the name, post a follow-up comment listing the available transition names.

`create_topic` / reaction commands from core are ignored (no-op), like the LINE adapter does.

## Configuration (environment variables)

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `JIRA_BASE_URL` | yes* | — | e.g. `https://yourorg.atlassian.net`; presence enables the adapter |
| `JIRA_EMAIL` | yes* | — | API auth user |
| `JIRA_API_TOKEN` | yes* | — | API token for Basic auth |
| `JIRA_WEBHOOK_SECRET` | yes* | — | shared secret checked against `?token=` on the webhook URL |
| `JIRA_WEBHOOK_PATH` | no | `/webhook/jira` | webhook endpoint path |
| `JIRA_ALLOWED_PROJECTS` | no | (all) | comma-separated project key allowlist |
| `JIRA_TRIGGER_WORDS` | no | `@openab,/openab` | comma-separated, case-insensitive literal triggers |
| `JIRA_BOT_ACCOUNT_ID` | no | — | enables real-mention triggering and hard loop prevention |
| `JIRA_DEDUPE_TTL_SECS` | no | `300` | webhook redelivery dedupe window |

\* all four must be set together; the adapter is enabled iff `JIRA_BASE_URL` is set, and startup fails fast with a clear error if the companions are missing.

## Error Handling

| Failure | Behavior |
|---|---|
| Webhook secret mismatch | 401, log warn |
| Malformed payload | 200 (never make Jira retry), log warn |
| `get_issue` fails | drop event, log error (nothing dispatched) |
| `add_comment` fails | retry once; then log error (agent output remains visible in openab logs) |
| Transition name not found | comment still posted; follow-up comment lists valid transitions |
| Transition API error | log error; comment already posted, no retry loop |

## Testing

Unit/integration tests colocated per repo convention, using `wiremock` like the existing gateway tests:

- trigger detection: literal words, case-insensitivity, `[~accountid:…]` mention, no-trigger drop
- loop prevention: bot-authored comment dropped
- dedupe: same comment id within TTL dropped
- `[[jira_transition:…]]` parsing: trailing line, multiple occurrences (last wins), absent
- `JiraClient` against mock server: auth header, comment post body, transition name matching (case-insensitive, not-found path)
- webhook secret: valid/invalid/missing

Manual end-to-end: run gateway + openab + `claude-agent-acp` locally, expose the gateway with `cloudflared tunnel`, register the webhook in Jira Cloud (issue comment created event, JQL-filtered to a test project), comment `@openab …` on a test issue, and verify comment + transition round-trip.

## Out of Scope (v1)

- Which code repository the agent works on — governed by openab's `[agent] working_dir` config, not the adapter
- Downloading attachment content (images into the prompt via the gateway attachment schema)
- Other webhook events (issue created/updated, mentions in descriptions)
- Kubernetes/Helm deployment of the Jira-enabled gateway
- Streaming/progress comments (one final comment per turn only)
