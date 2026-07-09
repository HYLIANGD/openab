# Jira Cloud — Agent Trigger Guide

Trigger an OpenAB agent from Jira Cloud issue comments and get the result back
as a comment, with optional agent-controlled workflow transitions. Runs through
the standalone [Custom Gateway](../crates/openab-gateway/).

## How it works

1. A user comments `@openab <instruction>` (or `/openab`) on an issue
2. Jira fires a `comment_created` webhook at the gateway
3. The gateway fetches the full issue (title, description, comments, attachment
   list) via REST v2, composes a prompt, and forwards it to OAB
4. OAB dispatches the agent — one session per issue (`channel` = project key,
   `thread_id` = issue key), so follow-up triggers on the same issue continue
   the same session
5. The agent's reply is posted back as an issue comment. If the reply's final
   line is `[[jira_transition:<name>]]`, the gateway also transitions the issue.

## Setup

### 1. API credentials

Create an API token for the account the bot should act as
(https://id.atlassian.com/manage-profile/security/api-tokens). Comments and
transitions appear under this account.

### 2. Gateway environment

| Variable | Required | Default | Description |
|---|---|---|---|
| `JIRA_BASE_URL` | yes | — | `https://yourorg.atlassian.net`; enables the adapter |
| `JIRA_EMAIL` | yes | — | account email for Basic auth |
| `JIRA_API_TOKEN` | yes | — | API token for Basic auth |
| `JIRA_WEBHOOK_SECRET` | yes | — | shared secret; must appear as `?token=` on the webhook URL |
| `JIRA_WEBHOOK_PATH` | no | `/webhook/jira` | webhook endpoint path |
| `JIRA_ALLOWED_PROJECTS` | no | (all) | comma-separated project key allowlist |
| `JIRA_TRIGGER_WORDS` | no | `@openab,/openab` | comma-separated case-insensitive literal triggers |
| `JIRA_BOT_ACCOUNT_ID` | no | — | bot's accountId; enables real `@mention` triggering and hard loop prevention |
| `JIRA_DEDUPE_TTL_SECS` | no | `300` | webhook redelivery dedupe window (seconds) |

Startup fails with a clear error if `JIRA_BASE_URL` is set but a required
companion variable is missing.

Setting `JIRA_BOT_ACCOUNT_ID` is strongly recommended: without it, loop
prevention relies solely on the bot never writing trigger words into its own
comments. Find the accountId via
`GET /rest/api/2/myself` with the bot's credentials.

### 3. Expose the gateway and register the webhook

Jira Cloud requires HTTPS. For local runs:

```bash
cloudflared tunnel --url http://localhost:8080
```

Register the webhook in Jira: **Settings → System → WebHooks → Create**:

- URL: `https://<your-host>/webhook/jira?token=<JIRA_WEBHOOK_SECRET>`
- Events: **Comment → created**
- Optional JQL filter, e.g. `project = PROJ` (do this in addition to
  `JIRA_ALLOWED_PROJECTS`)

### 4. Use

Comment on any issue in an allowed project:

```
@openab investigate this bug and propose a fix
```

The agent replies as a comment. Follow-up `@openab` comments on the same issue
continue the same session. The agent can move the issue through the workflow by
ending its reply with, e.g., `[[jira_transition:In Progress]]`.

## Notes

- The prompt asks the agent to answer in Jira wiki markup so comments render
  correctly (the gateway posts via REST v2, which accepts wiki markup strings).
- Attachments are listed in the prompt as filename + download URL only; the
  agent needs its own Jira credentials to fetch contents.
- Which code repository the agent works on is governed by OAB's
  `[agent] working_dir` config, not by this adapter.
